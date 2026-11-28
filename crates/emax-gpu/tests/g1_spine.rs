//! The submission spine: the submit and completion threads, ordered completion, retirement,
//! the watchdog, device removal and the frames-in-flight bound.

#![allow(clippy::expect_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use emax_core::TitleVa;
use emax_core::switches::TestAdapter;
use emax_gpu::memory::{Event, TestTitleMemory, WindowPolicy, WindowTable};
use emax_gpu::ownership::{Home, QueueKind};
use emax_gpu::probe::commit_status;
use emax_gpu::submit::test_support::raw;
use emax_gpu::submit::{Item, Spine, SpineConfig, SubmissionId, TitleFence, WATCHDOG};
use emax_gpu::{GpuDevice, GpuError, create_device};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_READBACK,
    D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATES,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::GetCurrentProcess;

const MIB: u64 = 1 << 20;
const TEST_WINDOW_BYTES: u64 = 256 * MIB;
/// The G4 gate: the settled process commit may differ from the start by this much.
const COMMIT_TOLERANCE: u64 = 16 * MIB;
/// The G4 system-wide gate: the settled system commit may differ from the start by this much.
const SYSTEM_COMMIT_TOLERANCE: u64 = 1 << 30;
const COPY_BYTES: usize = 64 << 10;
const WAIT: Duration = Duration::from_secs(30);

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

fn spine(dev: &GpuDevice) -> Spine {
    Spine::new(dev, SpineConfig::default()).expect("the spine must start")
}

/// The completion slice the wake-up tests run the spine with. A missed wake then costs about
/// this long, so it stands far above the scheduler noise of a shared CI runner (tens of ms).
const WAKE_TEST_SLICE: Duration = Duration::from_secs(2);
/// The most a prompt wake may lag in the wake-up tests: well under [`WAKE_TEST_SLICE`], well
/// over runner noise. A lag this long means the completion thread waited out its slice.
const WAKE_LIMIT: Duration = Duration::from_secs(1);

/// A spine whose completion slice is [`WAKE_TEST_SLICE`], for the tests that prove every
/// completion wakes the completion thread instead of waiting for its slice to time out.
fn wake_spine(dev: &GpuDevice) -> Spine {
    Spine::with_completion_slice(dev, SpineConfig::default(), WAKE_TEST_SLICE)
        .expect("the spine must start")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Waits until every queue has passed the value in its submission id.
fn wait_for_values(spine: &Spine, ids: &[SubmissionId]) {
    wait_until("the submitted fence values", || {
        let completed = spine.completed();
        ids.iter()
            .all(|id| completed[id.queue as usize] >= id.value)
    });
}

/// Each callback's lag after the release that let it run, in callback order. An `Instant` is
/// monotonic, so a callback recorded before its release means it ran early and cannot vouch for
/// the wake that was under test; that is a failure, not a zero-length lag.
fn lags_after_release(callbacks: &[(u64, Instant)], released: &[Instant]) -> Vec<Duration> {
    callbacks
        .iter()
        .map(|(value, at)| {
            let release = released[(*value - 1) as usize];
            assert!(
                *at >= release,
                "the callback for {value} ran before its release at {release:?}"
            );
            at.duration_since(release)
        })
        .collect()
}

/// This process's own commit charge (`PagefileUsage`), the memory the window cycles are charged
/// against. The system-wide figure `commit_status` reports also moves with every other process
/// on the machine, so the gate cannot read it alone.
fn process_commit() -> u64 {
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: `counters` is a valid out slot whose `cb` is its size, and `GetCurrentProcess`
    // returns this process's pseudo-handle; the call only reads the process's counters.
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) }
        .expect("the process memory counters must be available");
    counters.PagefileUsage as u64
}

/// The copy check's pattern: byte `i` is `(i * 37 + 11) as u8`.
fn pattern() -> Vec<u8> {
    (0..COPY_BYTES)
        .map(|index| (index.wrapping_mul(37).wrapping_add(11)) as u8)
        .collect()
}

fn buffer_desc(bytes: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

fn committed(
    dev: &GpuDevice,
    heap_type: D3D12_HEAP_TYPE,
    state: D3D12_RESOURCE_STATES,
    bytes: u64,
) -> ID3D12Resource {
    let props = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: the properties, description and out slot outlive the call; the device is live.
    unsafe {
        dev.device.CreateCommittedResource(
            &props,
            D3D12_HEAP_FLAG_NONE,
            &buffer_desc(bytes),
            state,
            None,
            &mut resource,
        )
    }
    .expect("a committed buffer must be created");
    resource.expect("a successful create reports a resource")
}

/// An upload buffer holding the pattern.
fn filled_upload(dev: &GpuDevice) -> ID3D12Resource {
    let expected = pattern();
    let upload = committed(
        dev,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_STATE_GENERIC_READ,
        COPY_BYTES as u64,
    );
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
    unsafe { upload.Map(0, None, Some(&mut mapped)) }.expect("an upload buffer must map");
    // SAFETY: Map succeeded, so `mapped` points at `COPY_BYTES` writable bytes that stay mapped
    // until the Unmap below; nothing else references them.
    unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), COPY_BYTES) }
        .copy_from_slice(&expected);
    // SAFETY: the buffer is mapped (above) and the slice is not used past this point.
    unsafe { upload.Unmap(0, None) };
    upload
}

/// Records a copy of the pattern into `dest` at offset 0. Both buffers are in the `COMMON`
/// state, which D3D12 promotes implicitly to `COPY_DEST`/`COPY_SOURCE` for buffers.
fn record_copy(
    spine: &Spine,
    queue: QueueKind,
    dest: &ID3D12Resource,
    upload: &ID3D12Resource,
) -> emax_gpu::submit::Recorded {
    record_region(spine, queue, dest, upload)
}

/// Records a copy from `source` into `dest` at offset 0: the read-only direction, so a window's
/// buffer can be used on a second queue without a cross-queue write.
fn record_read_copy(
    spine: &Spine,
    queue: QueueKind,
    dest: &ID3D12Resource,
    source: &ID3D12Resource,
) -> emax_gpu::submit::Recorded {
    record_region(spine, queue, dest, source)
}

fn record_region(
    spine: &Spine,
    queue: QueueKind,
    dest: &ID3D12Resource,
    source: &ID3D12Resource,
) -> emax_gpu::submit::Recorded {
    let dest = dest.clone();
    let source = source.clone();
    spine.recorder().record(
        queue,
        Box::new(move |list| {
            // SAFETY: the list is recording, and both resources are live for the whole call.
            unsafe {
                list.CopyBufferRegion(&dest, 0, &source, 0, COPY_BYTES as u64);
            }
            Ok(())
        }),
    )
}

fn title_bytes(va: TitleVa) -> Vec<u8> {
    // SAFETY: `va` lies inside memory the test double allocated and keeps mapped for the whole
    // test, and every call happens after the fence that covers the GPU writes to it.
    unsafe { std::slice::from_raw_parts(va.get() as usize as *const u8, COPY_BYTES) }.to_vec()
}

fn unpinned(memory: &TestTitleMemory, va: TitleVa) -> bool {
    memory
        .events()
        .iter()
        .any(|(event, at)| *event == Event::Unpinned && *at == va)
}

/// Waits for an `Unpinned` of `va` among the events recorded after `seen`. A freed allocation's
/// address can be handed out again, so a window must be told apart from an earlier one's event.
fn wait_for_unpinned_after(memory: &TestTitleMemory, va: TitleVa, seen: usize) {
    wait_until("the window to unpin", || {
        memory
            .events()
            .iter()
            .skip(seen)
            .any(|(event, at)| *event == Event::Unpinned && *at == va)
    });
}

#[test]
fn submit_returns_before_the_gpu_runs_it() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let callbacks = Arc::new(AtomicUsize::new(0));

    let first_callback = Arc::clone(&callbacks);
    let started = Instant::now();
    let first = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Wait(fence.clone(), 1),
                Item::OnComplete(Box::new(move || {
                    first_callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("a submission blocked on a title fence must still be accepted");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1),
        "submit must not wait for the GPU: took {elapsed:?}"
    );
    assert_eq!(
        callbacks.load(Ordering::SeqCst),
        0,
        "the submission is blocked on the title fence, so its callback cannot have run"
    );

    let second_callback = Arc::clone(&callbacks);
    let second = spine
        .submit(
            QueueKind::Compute,
            vec![
                Item::Signal(fence.clone(), 1),
                Item::OnComplete(Box::new(move || {
                    second_callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("the signal must be accepted");
    wait_for_values(&spine, &[first, second]);
    wait_until("both callbacks", || callbacks.load(Ordering::SeqCst) == 2);

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn on_complete_runs_in_submission_order_per_queue() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let log = Arc::new(Mutex::new(Vec::<(QueueKind, u64)>::new()));
    let queues = [QueueKind::Direct, QueueKind::Compute, QueueKind::Copy];
    let mut ids = Vec::with_capacity(300);

    for index in 0..300u64 {
        let queue = queues[index as usize % queues.len()];
        let log = Arc::clone(&log);
        let id = spine
            .submit(
                queue,
                vec![Item::OnComplete(Box::new(move || {
                    lock(&log).push((queue, index));
                }))],
            )
            .expect("every submission must be accepted");
        ids.push(id);
    }

    wait_until("every completion callback", || lock(&log).len() == 300);

    let log = lock(&log);
    for queue in queues {
        let values: Vec<u64> = log
            .iter()
            .filter(|(kind, _)| *kind == queue)
            .map(|(_, index)| ids[*index as usize].value)
            .collect();
        assert_eq!(
            values,
            (1..=100).collect::<Vec<u64>>(),
            "queue {queue:?} must complete its submissions in order"
        );
    }
    drop(log);

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn concurrent_submits_keep_their_values_in_order() {
    const PRODUCERS: u64 = 2;
    const PER_PRODUCER: u64 = 100;

    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let values = Arc::new(Mutex::new(vec![0u64; (PRODUCERS * PER_PRODUCER) as usize]));
    let log = Arc::new(Mutex::new(Vec::<usize>::new()));

    std::thread::scope(|scope| {
        for producer in 0..PRODUCERS {
            let spine = &spine;
            let values = Arc::clone(&values);
            let log = Arc::clone(&log);
            scope.spawn(move || {
                for iteration in 0..PER_PRODUCER {
                    let index = (producer * PER_PRODUCER + iteration) as usize;
                    let callback_log = Arc::clone(&log);
                    let id = spine
                        .submit(
                            QueueKind::Direct,
                            vec![Item::OnComplete(Box::new(move || {
                                lock(&callback_log).push(index);
                            }))],
                        )
                        .expect("every concurrent submission must be accepted");
                    lock(&values)[index] = id.value;
                }
            });
        }
    });

    wait_until("every completion callback", || {
        lock(&log).len() == (PRODUCERS * PER_PRODUCER) as usize
    });
    let values = lock(&values).clone();
    let observed: Vec<u64> = lock(&log).iter().map(|index| values[*index]).collect();
    assert_eq!(
        observed,
        (1..=PRODUCERS * PER_PRODUCER).collect::<Vec<u64>>(),
        "two producers must reach the queue in the order their values were assigned"
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn a_failed_recording_skips_only_its_submission() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let failed_calls = Arc::new(AtomicUsize::new(0));
    let later_calls = Arc::new(AtomicUsize::new(0));

    let failing = spine.recorder().record(
        QueueKind::Direct,
        Box::new(|_| Err(GpuError::Record("intentional".to_owned()))),
    );
    let callback = Arc::clone(&failed_calls);
    let failed = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Lists(vec![failing]),
                Item::OnComplete(Box::new(move || {
                    callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("the failing submission must still be accepted");

    let succeeding = spine
        .recorder()
        .record(QueueKind::Direct, Box::new(|_| Ok(())));
    let callback = Arc::clone(&later_calls);
    let later = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Lists(vec![succeeding]),
                Item::OnComplete(Box::new(move || {
                    callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("the later submission must be accepted");

    wait_for_values(&spine, &[failed, later]);
    wait_until("the later submission's callback", || {
        later_calls.load(Ordering::SeqCst) == 1
    });
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        failed_calls.load(Ordering::SeqCst),
        0,
        "a failed submission's callbacks must be skipped, not run"
    );
    assert!(
        spine.completed()[QueueKind::Direct as usize] >= failed.value,
        "the queue fence must still signal the failed submission's value"
    );

    let after = spine
        .recorder()
        .record(QueueKind::Direct, Box::new(|_| Ok(())));
    let after = spine
        .submit(QueueKind::Direct, vec![Item::Lists(vec![after])])
        .expect("the spine must keep working after a failed recording");
    wait_for_values(&spine, &[after]);

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

/// Releases a recording worker held behind a fixture gate when it drops, so an assertion that
/// fires while the worker is parked cannot make the recorder's shutdown wait forever.
struct ReleaseOnDrop(std::sync::mpsc::Sender<()>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

#[test]
fn queue_mismatch_is_rejected_before_fence_assignment() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let rejected_calls = Arc::new(AtomicUsize::new(0));
    let next_calls = Arc::new(AtomicUsize::new(0));

    // The copy is recorded for Compute but the submission asks for Direct. Its worker parks on
    // the gate, so submit can only return the mismatch by reading the recorded kind, not by
    // waiting for the recording.
    let (started, started_rx) = std::sync::mpsc::channel();
    let (gate, gate_rx) = std::sync::mpsc::channel();
    let release = ReleaseOnDrop(gate);
    let wrong = spine.recorder().record(
        QueueKind::Compute,
        Box::new(move |_| {
            let _ = started.send(());
            let _ = gate_rx.recv();
            Ok(())
        }),
    );
    started_rx
        .recv_timeout(WAIT)
        .expect("the wrong-kind recording must reach its worker");
    let valid = spine
        .recorder()
        .record(QueueKind::Direct, Box::new(|_| Ok(())));
    let rejected = Arc::clone(&rejected_calls);
    let items = vec![
        Item::Signal(fence.clone(), 1),
        Item::Lists(vec![valid]),
        Item::Lists(vec![wrong]),
        Item::OnComplete(Box::new(move || {
            rejected.fetch_add(1, Ordering::SeqCst);
        })),
    ];

    std::thread::scope(|scope| {
        let spine = &spine;
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let submitter = scope.spawn(move || {
            let _ = result_tx.send(spine.submit(QueueKind::Direct, items));
        });
        let result = result_rx
            .recv_timeout(WAIT)
            .expect("a queue mismatch must be rejected without waiting for its recording");
        match result {
            Err(GpuError::QueueMismatch {
                recorded,
                requested,
            }) => {
                assert_eq!(recorded, QueueKind::Compute);
                assert_eq!(requested, QueueKind::Direct);
            }
            other => panic!("a wrong-kind list must fail with QueueMismatch, got {other:?}"),
        }
        // The error reached the caller while the worker was still parked, so the mismatch was
        // rejected from the recorded kind alone. Release the worker before joining it.
        drop(release);
        submitter
            .join()
            .expect("the submitting thread must not panic");
    });

    assert_eq!(
        fence.completed(),
        0,
        "a rejected submission must not execute its title signal"
    );

    let next = Arc::clone(&next_calls);
    let accepted = spine
        .submit(
            QueueKind::Direct,
            vec![Item::OnComplete(Box::new(move || {
                next.fetch_add(1, Ordering::SeqCst);
            }))],
        )
        .expect("the next valid submission must be accepted");
    assert_eq!(
        accepted.value, 1,
        "the rejected submission must not consume a private fence value"
    );
    assert_eq!(accepted.queue, QueueKind::Direct);
    wait_for_values(&spine, &[accepted]);
    wait_until("the next submission's callback", || {
        next_calls.load(Ordering::SeqCst) == 1
    });
    assert_eq!(
        rejected_calls.load(Ordering::SeqCst),
        0,
        "a rejected submission's success callback must never run"
    );
    assert_eq!(
        fence.completed(),
        0,
        "a rejected submission must never execute its title signal"
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn unpinned_waits_for_the_last_use_on_every_queue() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let va = memory.alloc_whole(4 * MIB).expect("a whole allocation");
    let spine = spine(&dev);
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let id = table.open(va, 4 * MIB).expect("a whole window must open");
    let buffer = table.buffer(id).expect("the window must have a buffer");
    let upload = filled_upload(&dev);
    let direct_fence = TitleFence::new(&dev).expect("the direct title fence must be created");
    let compute_fence = TitleFence::new(&dev).expect("the compute title fence must be created");

    // The direct queue writes the pattern into the window; the compute queue only reads it, so
    // no two queues ever write the same buffer.
    let write = record_copy(&spine, QueueKind::Direct, &buffer, &upload);
    let direct = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Wait(direct_fence.clone(), 1),
                Item::Lists(vec![write]),
            ],
        )
        .expect("the blocked write must be accepted");

    let readback = committed(
        &dev,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_STATE_COPY_DEST,
        COPY_BYTES as u64,
    );
    let read = record_read_copy(&spine, QueueKind::Compute, &readback, &buffer);
    let compute = spine
        .submit(
            QueueKind::Compute,
            vec![
                Item::Wait(compute_fence.clone(), 1),
                Item::Lists(vec![read]),
            ],
        )
        .expect("the blocked read must be accepted");

    table.close(id, &spine);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va)],
        "a window whose work on every queue is still blocked on a title fence must not unpin"
    );

    // Release the direct queue only: the compute queue's last use is still unsignalled, so the
    // window must stay pinned.
    let release_direct = spine
        .submit(QueueKind::Copy, vec![Item::Signal(direct_fence.clone(), 1)])
        .expect("the direct signal must be accepted");
    wait_for_values(&spine, &[direct, release_direct]);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va)],
        "the window must not unpin until the compute queue has passed its last use too"
    );

    let release_compute = spine
        .submit(
            QueueKind::Copy,
            vec![Item::Signal(compute_fence.clone(), 1)],
        )
        .expect("the compute signal must be accepted");
    wait_for_values(&spine, &[compute, release_compute]);
    wait_until("the window to unpin", || unpinned(&memory, va));

    assert_eq!(
        title_bytes(va),
        pattern(),
        "the GPU copy must land in the title's own view"
    );
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
    unsafe { readback.Map(0, None, Some(&mut mapped)) }.expect("a readback buffer must map");
    // SAFETY: Map succeeded, so `mapped` points at `COPY_BYTES` readable bytes that stay mapped
    // until the Unmap below; the compute queue's copy finished before its fence was observed.
    let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), COPY_BYTES) }.to_vec();
    // SAFETY: the buffer is mapped (above) and the slice is not used past this point.
    unsafe { readback.Unmap(0, None) };
    assert_eq!(
        seen,
        pattern(),
        "the compute queue's read copy must see the pattern after the direct queue wrote it"
    );

    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn window_open_close_cycles_return_commit() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let spine = spine(&dev);
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let before = process_commit();
    let system_before = commit_status().expect("the commit figures").total_bytes;
    let mut peak = before;
    let mut last = Vec::new();

    for _ in 0..20 {
        let va = memory
            .alloc_whole(TEST_WINDOW_BYTES)
            .expect("a whole 256 MiB allocation");
        let id = table
            .open(va, TEST_WINDOW_BYTES)
            .expect("a whole 256 MiB window must open");
        let upload = filled_upload(&dev);
        // The buffer clone must not outlive the close: a placed resource keeps its heap alive,
        // and a heap opened from an address keeps the allocation's pages from being freed.
        let recorded = {
            let buffer = table.buffer(id).expect("the window must have a buffer");
            record_copy(&spine, QueueKind::Direct, &buffer, &upload)
        };
        last.push(
            spine
                .submit(QueueKind::Direct, vec![Item::Lists(vec![recorded])])
                .expect("the copy must be accepted"),
        );
        let seen = memory.events().len();
        table.close(id, &spine);

        // The heap pins the pages while it stands: the allocation may be freed only once the
        // window's retirement has passed and its release has run.
        wait_for_unpinned_after(&memory, va, seen);
        assert!(
            memory.free_whole(va),
            "the allocation must be free once its window unpinned"
        );
        peak = peak.max(process_commit());
    }

    wait_for_values(&spine, &last);
    let mut settled = process_commit();
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(100));
        settled = process_commit();
    }
    let system_settled = commit_status().expect("the commit figures").total_bytes;
    let delta = settled as i64 - before as i64;
    let system_delta = system_settled as i64 - system_before as i64;
    eprintln!(
        "G4 commit: process before {before}, peak {peak}, settled {settled}, delta {delta:+}; \
         system before {system_before}, settled {system_settled}, delta {system_delta:+}"
    );
    assert!(
        (delta.unsigned_abs()) <= COMMIT_TOLERANCE,
        "settled process commit changed by {delta:+} bytes, more than {COMMIT_TOLERANCE}"
    );
    assert!(
        system_delta.unsigned_abs() <= SYSTEM_COMMIT_TOLERANCE,
        "settled system commit changed by {system_delta:+} bytes, more than \
         {SYSTEM_COMMIT_TOLERANCE}"
    );

    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn a_never_signalled_wait_raises_one_watchdog_event() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");

    let blocked = spine
        .submit(QueueKind::Direct, vec![Item::Wait(fence.clone(), 1)])
        .expect("the blocked submission must be accepted");
    std::thread::sleep(WATCHDOG + Duration::from_secs(1));
    assert_eq!(
        spine.watchdog_events(),
        1,
        "one stall must raise exactly one watchdog event"
    );

    let signal = spine
        .submit(QueueKind::Compute, vec![Item::Signal(fence.clone(), 1)])
        .expect("the signal must be accepted");
    wait_for_values(&spine, &[blocked, signal]);
    assert_eq!(
        spine.watchdog_events(),
        1,
        "a stall that ends must not count again"
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn device_removal_fails_pending_work_and_leaks_retired_objects() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");

    struct Counted {
        drops: Arc<AtomicUsize>,
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    let drops = Arc::new(AtomicUsize::new(0));
    spine.retire(
        Box::new(Counted {
            drops: Arc::clone(&drops),
        }),
        [1, 0, 0],
    );
    let _pending = spine
        .submit(QueueKind::Direct, vec![Item::Wait(fence.clone(), 1)])
        .expect("the blocked submission must be accepted");
    spine.end_frame();

    spine.inject_device_removed();
    match spine.wait_frames_ahead(0) {
        Err(GpuError::DeviceRemoved(_)) => {}
        other => panic!("a removed device must fail the waiter, got {other:?}"),
    }
    match spine.submit(QueueKind::Direct, Vec::new()) {
        Err(GpuError::DeviceRemoved(_)) => {}
        other => panic!("a later submit must fail with DeviceRemoved, got {other:?}"),
    }

    let started = Instant::now();
    drop(spine);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "drop after removal must not drain: took {elapsed:?}"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        0,
        "retired objects must be leaked, not dropped, after removal"
    );

    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn touch_and_claim_reach_the_ledger_while_blocked() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let id = spine.ledger().register(Home::Vram, 0x1000);
    let va = 0x10_0000;
    let len = 0x1000;

    let touch = spine
        .submit(
            QueueKind::Direct,
            vec![Item::Wait(fence.clone(), 1), Item::Touch(id)],
        )
        .expect("the touch submission must be accepted");
    let claim = spine
        .submit(
            QueueKind::Direct,
            vec![Item::Wait(fence.clone(), 1), Item::Claim { va, len }],
        )
        .expect("the claim submission must be accepted");

    wait_until("the ledger touch", || {
        spine.ledger().last_use(id) == Some([touch.value, 0, 0])
    });
    wait_until("the ledger claim", || {
        spine.ledger().writes_in_flight(va, len, &spine.completed())
    });
    assert_eq!(
        spine.completed()[QueueKind::Direct as usize],
        0,
        "the submissions are blocked on an unsignalled title fence"
    );

    let signal = spine
        .submit(QueueKind::Compute, vec![Item::Signal(fence.clone(), 1)])
        .expect("the signal must be accepted");
    wait_for_values(&spine, &[touch, claim, signal]);
    assert!(
        !spine.ledger().writes_in_flight(va, len, &spine.completed()),
        "a claim its queue has passed is no longer in flight"
    );
    assert_eq!(
        spine.ledger().last_use(id),
        Some([touch.value, 0, 0]),
        "the touch stays recorded at the submission's value"
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn a_burst_tail_completes_without_waiting_for_the_slice() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = wake_spine(&dev);
    let gate = TitleFence::new(&dev).expect("the gate fence must be created");
    let callbacks = Arc::new(Mutex::new(Vec::<(u64, Instant)>::new()));

    // The five submissions are all noticed before any of them completes, so the completion
    // thread sees a burst and each completion after the first must still wake it.
    for value in 1..=5u64 {
        let callbacks = Arc::clone(&callbacks);
        spine
            .submit(
                QueueKind::Direct,
                vec![
                    Item::Wait(gate.clone(), value),
                    Item::OnComplete(Box::new(move || {
                        lock(&callbacks).push((value, Instant::now()));
                    })),
                ],
            )
            .expect("the blocked submissions must be accepted");
    }
    std::thread::sleep(Duration::from_millis(300));

    let mut released = Vec::with_capacity(5);
    for value in 1..=5u64 {
        spine
            .submit(QueueKind::Copy, vec![Item::Signal(gate.clone(), value)])
            .expect("the gate signals must be accepted");
        released.push(Instant::now());
        std::thread::sleep(Duration::from_millis(30));
    }

    std::thread::sleep(Duration::from_millis(400));

    let callbacks = lock(&callbacks).clone();
    assert_eq!(
        callbacks
            .iter()
            .map(|(value, _)| *value)
            .collect::<Vec<_>>(),
        (1..=5).collect::<Vec<u64>>(),
        "every callback must have run, in submission order"
    );
    let lags = lags_after_release(&callbacks, &released);
    eprintln!("completion lags after release: {lags:?}");
    for ((value, _), lag) in callbacks.iter().zip(&lags) {
        assert!(
            *lag < WAKE_LIMIT,
            "the callback for {value} ran {lag:?} after its release, more than {WAKE_LIMIT:?}; \
             lags: {lags:?}"
        );
    }

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn a_burst_released_without_queue_wakes_completes_promptly() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = wake_spine(&dev);
    let gate = TitleFence::new(&dev).expect("the gate fence must be created");
    let callbacks = Arc::new(Mutex::new(Vec::<(u64, Instant)>::new()));

    // Nothing is submitted on Compute or Copy, so no queue's own completion event can fire: the
    // only wake source for each release below is the Direct fence's event, which makes this a
    // deterministic guard for the arming rule.
    for value in 1..=5u64 {
        let callbacks = Arc::clone(&callbacks);
        spine
            .submit(
                QueueKind::Direct,
                vec![
                    Item::Wait(gate.clone(), value),
                    Item::OnComplete(Box::new(move || {
                        lock(&callbacks).push((value, Instant::now()));
                    })),
                ],
            )
            .expect("the blocked submissions must be accepted");
    }
    std::thread::sleep(Duration::from_millis(300));

    let mut released = Vec::with_capacity(5);
    for value in 1..=5u64 {
        released.push(Instant::now());
        // SAFETY: the title fence is live; this only sets its value on the CPU and the Direct
        // queue's waits on it are GPU-side, so no queue is driven that could wake the thread.
        unsafe { raw(&gate).Signal(value) }.expect("the gate must be signalled from the CPU");
        std::thread::sleep(Duration::from_millis(30));
    }

    std::thread::sleep(Duration::from_millis(400));

    let callbacks = lock(&callbacks).clone();
    assert_eq!(
        callbacks
            .iter()
            .map(|(value, _)| *value)
            .collect::<Vec<_>>(),
        (1..=5).collect::<Vec<u64>>(),
        "every callback must have run, in submission order"
    );
    let lags = lags_after_release(&callbacks, &released);
    eprintln!("completion lags without queue wakes: {lags:?}");
    for ((value, _), lag) in callbacks.iter().zip(&lags) {
        assert!(
            *lag < WAKE_LIMIT,
            "the callback for {value} ran {lag:?} after its release, more than {WAKE_LIMIT:?} without a \
             queue wake; lags: {lags:?}"
        );
    }

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn a_caught_up_queue_wakes_on_the_next_submission() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = wake_spine(&dev);
    let first_ran = Arc::new(AtomicUsize::new(0));
    let second_ran = Arc::new(Mutex::new(None::<Instant>));

    let first = Arc::clone(&first_ran);
    spine
        .submit(
            QueueKind::Direct,
            vec![Item::OnComplete(Box::new(move || {
                first.fetch_add(1, Ordering::SeqCst);
            }))],
        )
        .expect("the first submission must be accepted");
    wait_until("the first callback", || {
        first_ran.load(Ordering::SeqCst) == 1
    });

    // The completion thread has now seen the queue caught up and is parked on its slice; the
    // next submission's value must wake it through the event armed while caught up.
    std::thread::sleep(Duration::from_millis(45));

    let second = Arc::clone(&second_ran);
    let submitted = Instant::now();
    spine
        .submit(
            QueueKind::Direct,
            vec![Item::OnComplete(Box::new(move || {
                *lock(&second) = Some(Instant::now());
            }))],
        )
        .expect("the second submission must be accepted");
    wait_until("the second callback", || lock(&second_ran).is_some());

    let ran = *lock(&second_ran);
    let ran = ran.expect("the second callback recorded its instant");
    assert!(
        ran >= submitted,
        "the second callback ran before its submission at {submitted:?}"
    );
    let lag = ran.duration_since(submitted);
    eprintln!("caught-up submission lag: {lag:?}");
    assert!(
        lag < WAKE_LIMIT,
        "a submission after the queue caught up waited {lag:?} for its callback, more than {WAKE_LIMIT:?}"
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn an_idle_submission_never_waits_for_the_slice() {
    const SUBMISSIONS: usize = 300;
    const LIMIT: Duration = WAKE_LIMIT;

    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = wake_spine(&dev);
    let ran = Arc::new(Mutex::new(None::<Instant>));
    let mut latencies = Vec::with_capacity(SUBMISSIONS);

    // Every submission is alone on a caught-up queue, so the completion thread is parked with
    // its event armed for the next value that queue will pass. The queue passing that value
    // must wake it in time to run the submission's callback, whichever side of the signal the
    // notice lands on the CPU.
    for _ in 0..SUBMISSIONS {
        std::thread::sleep(Duration::from_millis(5));
        let callback = Arc::clone(&ran);
        let submitted = Instant::now();
        spine
            .submit(
                QueueKind::Direct,
                vec![Item::OnComplete(Box::new(move || {
                    *lock(&callback) = Some(Instant::now());
                }))],
            )
            .expect("an idle submission must be accepted");
        wait_until("the idle submission's callback", || lock(&ran).is_some());
        let at = lock(&ran)
            .take()
            .expect("the callback recorded its instant");
        assert!(
            at >= submitted,
            "the callback ran before its submission at {submitted:?}"
        );
        latencies.push(at.duration_since(submitted));
    }

    let mut sorted = latencies.clone();
    sorted.sort_unstable();
    let p50 = sorted[sorted.len() / 2];
    let p99 = sorted[sorted.len() * 99 / 100];
    let max = *sorted.last().expect("the loop recorded a latency");
    eprintln!("idle submission latencies: p50 {p50:?}, p99 {p99:?}, max {max:?}");
    let late: Vec<(usize, Duration)> = latencies
        .iter()
        .enumerate()
        .filter(|(_, latency)| **latency >= LIMIT)
        .map(|(index, latency)| (index + 1, *latency))
        .collect();
    eprintln!("over {LIMIT:?}: {late:?}");

    for (index, latency) in latencies.iter().enumerate() {
        assert!(
            *latency < LIMIT,
            "submission {} ran {latency:?} after it was submitted, more than {LIMIT:?}; \
             p50 {p50:?}, p99 {p99:?}, max {max:?}",
            index + 1
        );
    }

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn frames_ahead_blocks_only_at_the_bound() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let mut ids = Vec::new();

    for _ in 0..3 {
        ids.push(
            spine
                .submit(QueueKind::Direct, vec![Item::Wait(fence.clone(), 1)])
                .expect("the blocked submissions must be accepted"),
        );
        spine.end_frame();
    }

    let started = Instant::now();
    spine
        .wait_frames_ahead(3)
        .expect("three frames ahead is within a bound of three");
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "the bound itself must not block: took {:?}",
        started.elapsed()
    );

    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let started = Instant::now();
            let result = spine.wait_frames_ahead(2);
            (result.is_ok(), started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !waiter.is_finished(),
            "three unfinished frames must block a bound of two"
        );

        let signal = spine
            .submit(QueueKind::Compute, vec![Item::Signal(fence.clone(), 1)])
            .expect("the signal must be accepted");
        wait_for_values(&spine, &ids);
        let _ = signal;

        let (ok, elapsed) = waiter.join().expect("the waiter must not panic");
        assert!(ok, "the waiter must succeed once the frames complete");
        assert!(
            elapsed < WAIT,
            "the waiter must wake on progress, took {elapsed:?}"
        );
    });

    spine
        .wait_frames_ahead(0)
        .expect("every frame is complete, so no bound blocks");

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}
