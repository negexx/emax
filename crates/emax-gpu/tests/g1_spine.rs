//! The submission spine: the submit and completion threads, ordered completion, retirement,
//! the watchdog, device removal and the frames-in-flight bound.

#![allow(clippy::expect_used)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use emax_core::TitleVa;
use emax_core::switches::TestAdapter;
use emax_gpu::memory::{BufferLease, Event, TestTitleMemory, WindowPolicy, WindowTable};
use emax_gpu::ownership::{Home, QueueKind};
use emax_gpu::probe::commit_status;
use emax_gpu::submit::test_support::raw;
use emax_gpu::submit::{Item, Recorder, Spine, SpineConfig, SubmissionId, TitleFence, WATCHDOG};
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

/// Waits until the spine has recorded a fatal error and returns it.
fn wait_for_spine_failure(spine: &Spine) -> GpuError {
    let deadline = Instant::now() + WAIT;
    loop {
        match spine.wait_frames_ahead(0) {
            Err(error) => return error,
            Ok(()) => {
                assert!(
                    Instant::now() < deadline,
                    "the spine failure must be observed"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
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

/// The bytes a readback buffer holds after the GPU copy that filled it has finished.
fn readback_bytes(readback: &ID3D12Resource) -> Vec<u8> {
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
    unsafe { readback.Map(0, None, Some(&mut mapped)) }.expect("a readback buffer must map");
    // SAFETY: Map succeeded, so `mapped` points at `COPY_BYTES` readable bytes that stay mapped
    // until the Unmap below; the caller only reads after the fence covering the copy.
    let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), COPY_BYTES) }.to_vec();
    // SAFETY: the buffer is mapped (above) and the slice is not used past this point.
    unsafe { readback.Unmap(0, None) };
    seen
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

/// Runs `f` with the window's buffer. A lease only lends its resource, so the test adapter
/// captures the result here instead of letting it out of [`BufferLease::with_resource`].
fn with_buffer<T>(buffer: &BufferLease, f: impl FnOnce(&ID3D12Resource) -> T) -> T {
    let mut out = None;
    buffer.with_resource(|resource| out = Some(f(resource)));
    out.expect("a lease lends its buffer once")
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
        .expect("a submission blocked on a title fence must still be accepted")
        .id();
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
        .expect("the signal must be accepted")
        .id();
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
            .expect("every submission must be accepted")
            .id();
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
                        .expect("every concurrent submission must be accepted")
                        .id();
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
    let failed_id = failed.id();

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
    let later_id = later.id();

    wait_for_values(&spine, &[failed_id, later_id]);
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
        spine.completed()[QueueKind::Direct as usize] >= failed_id.value,
        "the queue fence must still signal the failed submission's value"
    );
    match failed.wait(WAIT) {
        Err(GpuError::Record(message)) => assert!(
            message.contains("intentional"),
            "the failed ticket must carry the recording's own message: {message}"
        ),
        other => panic!("a failed recording's ticket must report its error, got {other:?}"),
    }

    let after = spine
        .recorder()
        .record(QueueKind::Direct, Box::new(|_| Ok(())));
    let after = spine
        .submit(QueueKind::Direct, vec![Item::Lists(vec![after])])
        .expect("the spine must keep working after a failed recording")
        .id();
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

/// Signals a fixture title fence from the compute queue when it drops, so an assertion that
/// fires while a submission is blocked cannot leave the spine draining a queue that never moves.
struct SignalFenceOnDrop<'a> {
    spine: &'a Spine,
    fence: TitleFence,
}

impl Drop for SignalFenceOnDrop<'_> {
    fn drop(&mut self) {
        let _ = self.spine.submit(
            QueueKind::Compute,
            vec![Item::Signal(self.fence.clone(), 1)],
        );
    }
}

/// Signals a fixture title fence from the CPU when it drops, so a test that fails while work is
/// blocked on it still drains instead of waiting out the spine's drain cap per queue. Unlike
/// [`SignalFenceOnDrop`] it needs no working jobs channel.
struct SignalRawOnDrop<'a> {
    fence: &'a TitleFence,
    value: u64,
}

impl Drop for SignalRawOnDrop<'_> {
    fn drop(&mut self) {
        // SAFETY: the title fence outlives the guard; this only sets its value on the CPU and
        // leaves any GPU-side wait on it to be satisfied by the queue.
        let _ = unsafe { raw(self.fence).Signal(self.value) };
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
        .expect("the next valid submission must be accepted")
        .id();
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
fn standalone_same_device_recording_submits() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let standalone = Recorder::new(&dev, 1).expect("the standalone recorder must start");
    assert_eq!(
        spine.recorder().device_id_for_test(),
        standalone.device_id_for_test(),
        "a second recorder on the same device must report the spine recorder's device id"
    );
    let callbacks = Arc::new(AtomicUsize::new(0));

    let recording = standalone.record(QueueKind::Direct, Box::new(|_| Ok(())));
    let callback = Arc::clone(&callbacks);
    let ticket = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Lists(vec![recording]),
                Item::OnComplete(Box::new(move || {
                    callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("a recording made on the spine's device must be accepted");
    ticket
        .wait(WAIT)
        .expect("a standalone same-device recording must complete");
    wait_until("the standalone recording's callback", || {
        callbacks.load(Ordering::SeqCst) == 1
    });

    drop(standalone);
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
    let write = with_buffer(&buffer, |resource| {
        record_copy(&spine, QueueKind::Direct, resource, &upload)
    });
    let direct = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Wait(direct_fence.clone(), 1),
                Item::Lists(vec![write]),
            ],
        )
        .expect("the blocked write must be accepted")
        .id();

    let readback = committed(
        &dev,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_STATE_COPY_DEST,
        COPY_BYTES as u64,
    );
    let read = with_buffer(&buffer, |resource| {
        record_read_copy(&spine, QueueKind::Compute, &readback, resource)
    });
    let compute = spine
        .submit(
            QueueKind::Compute,
            vec![
                Item::Wait(compute_fence.clone(), 1),
                Item::Lists(vec![read]),
            ],
        )
        .expect("the blocked read must be accepted")
        .id();

    // Both recordings clone the buffer into their closures; the lease is dropped before the
    // close so the window's release, not the test, is the one that unpins the range.
    drop(buffer);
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
        .expect("the direct signal must be accepted")
        .id();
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
        .expect("the compute signal must be accepted")
        .id();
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
        // The lease must not outlive the close: it keeps the window's range pinned, so the
        // allocation could not be freed while the cycle's window retires.
        let recorded = {
            let buffer = table.buffer(id).expect("the window must have a buffer");
            with_buffer(&buffer, |resource| {
                record_copy(&spine, QueueKind::Direct, resource, &upload)
            })
        };
        last.push(
            spine
                .submit(QueueKind::Direct, vec![Item::Lists(vec![recorded])])
                .expect("the copy must be accepted")
                .id(),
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
        .expect("the blocked submission must be accepted")
        .id();
    std::thread::sleep(WATCHDOG + Duration::from_secs(1));
    assert_eq!(
        spine.watchdog_events(),
        1,
        "one stall must raise exactly one watchdog event"
    );

    let signal = spine
        .submit(QueueKind::Compute, vec![Item::Signal(fence.clone(), 1)])
        .expect("the signal must be accepted")
        .id();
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
        .expect("the touch submission must be accepted")
        .id();
    let claim = spine
        .submit(
            QueueKind::Direct,
            vec![Item::Wait(fence.clone(), 1), Item::Claim { va, len }],
        )
        .expect("the claim submission must be accepted")
        .id();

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
        .expect("the signal must be accepted")
        .id();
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
fn accepted_ledger_metadata_visible_before_worker_progress() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let id = spine.ledger().register(Home::Vram, 0x1000);
    let parked_va = 0x40_0000;
    let later_va = 0x50_0000;
    let later_va_2 = 0x50_1000;
    let len = 0x1000;

    // Park the submit thread inside the first submission's recording wait: the record worker
    // does not finish until the gate is released, so nothing the later submission enqueues can
    // have run when `submit` returns.
    let (started, started_rx) = std::sync::mpsc::channel();
    let (gate, gate_rx) = std::sync::mpsc::channel();
    let release = ReleaseOnDrop(gate);
    let parked_recording = spine.recorder().record(
        QueueKind::Compute,
        Box::new(move |_| {
            let _ = started.send(());
            let _ = gate_rx.recv();
            Ok(())
        }),
    );
    let parked = spine
        .submit(
            QueueKind::Compute,
            vec![
                Item::Lists(vec![parked_recording]),
                Item::Touch(id),
                Item::Claim { va: parked_va, len },
            ],
        )
        .expect("the parked submission must be accepted");
    started_rx
        .recv_timeout(WAIT)
        .expect("the parked recording must reach its worker");

    let later = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Touch(id),
                Item::Claim { va: later_va, len },
                Item::Claim {
                    va: later_va_2,
                    len,
                },
            ],
        )
        .expect("work queued behind the parked recording must still be accepted");
    let parked_id = parked.id();
    let later_id = later.id();

    // The moment the later enqueue returns, both accepted batches are in the ledger even though
    // the submit thread has not executed either of them. A reader needs no worker progress.
    let completed = spine.completed();
    assert_eq!(
        completed,
        [0, 0, 0],
        "the parked recording cannot have completed a queue"
    );
    assert_eq!(
        spine.ledger().last_use(id),
        Some([later_id.value, parked_id.value, 0]),
        "both accepted touches must be visible, each on its own queue"
    );
    assert!(
        spine.ledger().writes_in_flight(parked_va, len, &completed),
        "the parked submission's accepted claim must survive a later enqueue"
    );
    assert!(
        spine.ledger().writes_in_flight(later_va, len, &completed),
        "a later submission's first claim must be in flight as soon as it is accepted"
    );
    assert!(
        spine.ledger().writes_in_flight(later_va_2, len, &completed),
        "a later submission's second claim must be in flight as soon as it is accepted"
    );

    // Release the recording, let both queues pass their values, and watch the claims clear.
    drop(release);
    parked
        .wait(WAIT)
        .expect("the parked submission must complete");
    later
        .wait(WAIT)
        .expect("the later submission must complete");
    wait_for_values(&spine, &[parked_id, later_id]);
    assert_eq!(
        spine.ledger().last_use(id),
        Some([later_id.value, parked_id.value, 0]),
        "a completed touch stays recorded at its submission's value"
    );
    let completed = spine.completed();
    assert!(
        !spine.ledger().writes_in_flight(parked_va, len, &completed),
        "the parked claim must clear once its queue passes it"
    );
    assert!(
        !spine.ledger().writes_in_flight(later_va, len, &completed),
        "the later claim must clear once its queue passes it"
    );
    assert!(
        !spine.ledger().writes_in_flight(later_va_2, len, &completed),
        "the later second claim must clear once its queue passes it"
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn rejected_enqueue_leaves_ledger_unchanged() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let id = spine.ledger().register(Home::Vram, 0x1000);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let release_fence = SignalRawOnDrop {
        fence: &fence,
        value: 1,
    };
    let phantom_va = 0x60_0000;
    let prior_va = 0x70_0000;
    let len = 0x1000;

    let direct = spine
        .submit(
            QueueKind::Direct,
            vec![Item::Wait(fence.clone(), 1), Item::Touch(id)],
        )
        .expect("the blocked submission must be accepted");
    let direct_id = direct.id();
    assert_eq!(
        spine.ledger().last_use(id),
        Some([direct_id.value, 0, 0]),
        "an accepted touch is visible before the worker runs it"
    );

    // (a) A wrong-kind recording rejects the whole enqueue before anything is published.
    let (started, started_rx) = std::sync::mpsc::channel();
    let (gate, gate_rx) = std::sync::mpsc::channel();
    let release_recording = ReleaseOnDrop(gate);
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
    let rejected = spine.submit(
        QueueKind::Direct,
        vec![
            Item::Touch(id),
            Item::Claim {
                va: phantom_va,
                len,
            },
            Item::Lists(vec![wrong]),
        ],
    );
    match rejected {
        Err(GpuError::QueueMismatch {
            recorded,
            requested,
        }) => {
            assert_eq!(recorded, QueueKind::Compute);
            assert_eq!(requested, QueueKind::Direct);
        }
        other => panic!("a wrong-kind list must fail with QueueMismatch, got {other:?}"),
    }
    assert_eq!(
        spine.ledger().last_use(id),
        Some([direct_id.value, 0, 0]),
        "a preflight rejection must not touch the resource at its would-be value"
    );
    assert!(
        !spine.ledger().writes_in_flight(phantom_va, len, &[0, 0, 0]),
        "a preflight rejection must not publish a claim"
    );
    drop(release_recording);

    // (b) A jobs channel whose receiver is gone rejects the enqueue at the send. The staged
    // batch must be rolled back under the ledger lock, and a concurrent reader must not see it.
    let prior = spine
        .submit(
            QueueKind::Compute,
            vec![
                Item::Wait(fence.clone(), 1),
                Item::Claim { va: prior_va, len },
            ],
        )
        .expect("the prior claim must be accepted");
    let prior_id = prior.id();
    assert!(
        spine.ledger().writes_in_flight(prior_va, len, &[0, 0, 0]),
        "the prior claim is in flight from its own acceptance"
    );

    spine.disconnect_jobs();
    let (staged, release_send) = spine.hold_staged_enqueue();
    let release_send = ReleaseOnDrop(release_send);
    let accepted_use = [direct_id.value, 0, 0];

    std::thread::scope(|scope| {
        let (outcome_tx, outcome_rx) = std::sync::mpsc::channel();
        let spine = &spine;
        let submitter = scope.spawn(move || {
            let _ = outcome_tx.send(spine.submit(
                QueueKind::Direct,
                vec![
                    Item::Touch(id),
                    Item::Claim {
                        va: phantom_va,
                        len,
                    },
                ],
            ));
        });
        staged
            .recv_timeout(WAIT)
            .expect("the failed enqueue must stage its batch before sending");

        let (attempting, attempting_rx) = std::sync::mpsc::channel();
        let (observed_tx, observed_rx) = std::sync::mpsc::channel();
        let reader = scope.spawn(move || {
            let _ = attempting.send(());
            // Two sequential queries, each taking and releasing the ledger lock. A reader must
            // see neither a claim nor a larger last use from a staged batch.
            let in_flight = spine.ledger().writes_in_flight(phantom_va, len, &[0, 0, 0]);
            let last_use = spine.ledger().last_use(id);
            let _ = observed_tx.send((in_flight, last_use));
        });
        attempting_rx
            .recv_timeout(WAIT)
            .expect("the reader must attempt its query");

        // The submit thread holds the ledger lock from staging through the send, so the reader
        // cannot observe the staged claim or touch. A reader that finishes here either saw a
        // phantom effect or ran before the batch was staged; the message says which.
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            if reader.is_finished() {
                match observed_rx.try_recv() {
                    Ok((true, _)) => panic!(
                        "the reader observed a phantom claim from an enqueue that was not accepted"
                    ),
                    Ok((false, Some(values))) if values != accepted_use => panic!(
                        "the reader observed a phantom last use {values:?} from an enqueue that \
                         was not accepted; the prior accepted value is {accepted_use:?}"
                    ),
                    Ok((false, Some(_))) => panic!(
                        "the reader finished before the enqueue outcome was known; the ledger lock \
                         was not held across the staged window"
                    ),
                    Ok((false, None)) => panic!(
                        "the reader lost the registered resource while the enqueue was staged"
                    ),
                    Err(_) => panic!(
                        "the reader finished before the enqueue outcome was known; the ledger lock \
                         was not held across the staged window"
                    ),
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        drop(release_send);
        let result = outcome_rx
            .recv_timeout(WAIT)
            .expect("the failed enqueue must return");
        match result {
            Err(GpuError::SpineThread(thread)) => assert_eq!(thread, "emax-gpu-submit"),
            other => panic!("a disconnected jobs channel must fail the enqueue, got {other:?}"),
        }
        let (observed_claim, observed_use) = observed_rx
            .recv_timeout(WAIT)
            .expect("the reader must finish after the rollback");
        assert!(
            !observed_claim,
            "a rollback must leave no claim for a reader to observe"
        );
        assert_eq!(
            observed_use,
            Some(accepted_use),
            "a rollback must restore the prior accepted last use, never the rejected enqueue's \
             larger one"
        );
        submitter.join().expect("the submitter must not panic");
        reader.join().expect("the reader must not panic");
    });

    assert_eq!(
        spine.ledger().last_use(id),
        Some(accepted_use),
        "a rejected send must not publish its touch"
    );
    assert!(
        !spine.ledger().writes_in_flight(phantom_va, len, &[0, 0, 0]),
        "a rejected send must leave no claim behind"
    );
    assert!(
        spine.ledger().writes_in_flight(prior_va, len, &[0, 0, 0]),
        "a prior accepted claim must survive a rejected enqueue"
    );

    // The failed send never reached the channel, so it consumed no private value: the next
    // accepted submission on the queue follows the last accepted one.
    spine.restore_jobs();
    let next = spine
        .submit(QueueKind::Direct, vec![Item::OnComplete(Box::new(|| {}))])
        .expect("the restored spine must accept work")
        .id();
    assert_eq!(
        next.value,
        direct_id.value + 1,
        "a rejected send must not consume its private value"
    );

    // Let the accepted work finish: the guard signals the fence the two blocked submissions wait
    // on, then the spine drains every queue.
    drop(release_fence);
    wait_for_values(&spine, &[direct_id, prior_id, next]);
    assert_eq!(
        spine.ledger().last_use(id),
        Some([direct_id.value, 0, 0]),
        "the accepted touch stays at its submission's value"
    );
    let completed = spine.completed();
    assert!(
        !spine.ledger().writes_in_flight(prior_va, len, &completed),
        "the prior claim clears once its queue passes it"
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn staging_unwind_leaves_the_next_private_value_consecutive() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let id = spine.ledger().register(Home::Vram, 0x1000);
    let phantom_va = 0x80_0000;
    let len = 0x1000;

    // N: an accepted submission whose touch is the resource's prior last use.
    let first = spine
        .submit(QueueKind::Direct, vec![Item::Touch(id)])
        .expect("the first submission must be accepted");
    let first_id = first.id();
    let n = first_id.value;
    first
        .wait(WAIT)
        .expect("the first submission must complete");
    wait_for_values(&spine, &[first_id]);
    assert_eq!(
        spine.ledger().last_use(id),
        Some([n, 0, 0]),
        "the accepted touch is the resource's prior last use"
    );

    // A declaration batch that unwinds between staging and the send must roll back and consume
    // no private value. The hold proves the batch reached `Ledger::stage` before the seam fired:
    // the staged signal is sent from the point where the batch is applied under the ledger lock,
    // so observing it means the rollback assertions below cover an applied batch.
    let (staged, release_send) = spine.hold_staged_enqueue();
    spine.inject_panic_after_stage();
    std::thread::scope(|scope| {
        let spine = &spine;
        let submitter = scope.spawn(move || {
            catch_unwind(AssertUnwindSafe(|| {
                spine.submit(
                    QueueKind::Direct,
                    vec![
                        Item::Touch(id),
                        Item::Claim {
                            va: phantom_va,
                            len,
                        },
                    ],
                )
            }))
        });
        staged
            .recv_timeout(WAIT)
            .expect("the unwinding enqueue must stage its batch before it unwinds");
        // Let the staged enqueue proceed; the seam now panics before the send.
        drop(release_send);
        let unwound = submitter
            .join()
            .expect("the submitter must not panic outside the caught submission");
        assert!(unwound.is_err(), "the staged enqueue must unwind");
    });

    let completed = spine.completed();
    assert_eq!(
        spine.ledger().last_use(id),
        Some([n, 0, 0]),
        "the unwound enqueue must restore the prior accepted last use"
    );
    assert!(
        !spine.ledger().writes_in_flight(phantom_va, len, &completed),
        "the unwound enqueue must not publish its claim"
    );

    // The unwind poisoned the jobs and ledger mutexes; both recover, and the next accepted
    // submission gets N + 1, exactly as if the unwound enqueue never existed.
    let next = spine
        .submit(QueueKind::Direct, vec![Item::Touch(id)])
        .expect("the spine must accept work after the unwind");
    let next_id = next.id();
    assert_eq!(
        next_id.value,
        n + 1,
        "the unwound enqueue must not consume a private value"
    );
    next.wait(WAIT).expect("the next submission must complete");
    assert_eq!(
        spine.ledger().last_use(id),
        Some([next_id.value, 0, 0]),
        "the next accepted touch is published at its own value"
    );
    wait_for_values(&spine, &[first_id, next_id]);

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
                .expect("the blocked submissions must be accepted")
                .id(),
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

#[test]
fn ticket_resolves_at_private_fence() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let callbacks = Arc::new(AtomicUsize::new(0));

    let valid = spine
        .recorder()
        .record(QueueKind::Direct, Box::new(|_| Ok(())));
    let callback = Arc::clone(&callbacks);
    let ticket = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Wait(fence.clone(), 1),
                Item::Lists(vec![valid]),
                Item::OnComplete(Box::new(move || {
                    callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("the blocked submission must be accepted");
    let id = ticket.id();

    std::thread::scope(|scope| {
        let waiter = scope.spawn(move || ticket.wait(WAIT));
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !waiter.is_finished(),
            "a live ticket must not resolve while its title fence is blocked"
        );
        assert_eq!(
            callbacks.load(Ordering::SeqCst),
            0,
            "the success callback must not run before the private fence passes"
        );

        spine
            .submit(QueueKind::Compute, vec![Item::Signal(fence.clone(), 1)])
            .expect("the release signal must be accepted");
        waiter
            .join()
            .expect("the ticket waiter must not panic")
            .expect("the ticket must resolve once the private fence passes");
    });

    wait_until("the success callback", || {
        callbacks.load(Ordering::SeqCst) == 1
    });
    wait_for_values(&spine, &[id]);

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn mixed_submission_reports_first_recording_failure() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let upload = filled_upload(&dev);
    let readback = committed(
        &dev,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_STATE_COPY_DEST,
        COPY_BYTES as u64,
    );
    let callbacks = Arc::new(AtomicUsize::new(0));
    let later_calls = Arc::new(AtomicUsize::new(0));

    let first_failure = spine.recorder().record(
        QueueKind::Direct,
        Box::new(|_| Err(GpuError::Record("first recording failure".to_owned()))),
    );
    let valid = record_region(&spine, QueueKind::Direct, &readback, &upload);
    let second_failure = spine.recorder().record(
        QueueKind::Direct,
        Box::new(|_| Err(GpuError::Record("second recording failure".to_owned()))),
    );
    let callback = Arc::clone(&callbacks);
    let failed = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Lists(vec![first_failure]),
                Item::Lists(vec![valid]),
                Item::Signal(fence.clone(), 1),
                Item::Lists(vec![second_failure]),
                Item::OnComplete(Box::new(move || {
                    callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("the mixed submission must be accepted");
    let id = failed.id();

    match failed.wait(WAIT) {
        Err(GpuError::Record(message)) => assert!(
            message.contains("first recording failure"),
            "the first recording error in item order must be published: {message}"
        ),
        other => panic!("a submission with recording failures must fail, got {other:?}"),
    }
    assert_eq!(
        fence.completed(),
        1,
        "the title signal after the valid list must still run"
    );
    assert_eq!(
        readback_bytes(&readback),
        pattern(),
        "the valid copy between two failed recordings must still execute"
    );
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        callbacks.load(Ordering::SeqCst),
        0,
        "a failed submission's success callbacks must be skipped"
    );
    assert!(
        spine.completed()[QueueKind::Direct as usize] >= id.value,
        "the queue fence must still signal the failed submission's value"
    );

    let callback = Arc::clone(&later_calls);
    let later = spine
        .submit(
            QueueKind::Direct,
            vec![Item::OnComplete(Box::new(move || {
                callback.fetch_add(1, Ordering::SeqCst);
            }))],
        )
        .expect("later valid work must be accepted");
    later.wait(WAIT).expect("later valid work must complete");
    wait_until("the later success callback", || {
        later_calls.load(Ordering::SeqCst) == 1
    });

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn worker_panic_fails_only_its_ticket() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let panicking = spine.recorder().record(
        QueueKind::Direct,
        Box::new(|_| -> Result<(), GpuError> {
            panic!("intentional recording panic");
        }),
    );
    let failed = spine
        .submit(QueueKind::Direct, vec![Item::Lists(vec![panicking])])
        .expect("the panicking recording must still be accepted");
    match failed.wait(WAIT) {
        Err(GpuError::Record(message)) => assert!(
            message.contains("intentional recording panic"),
            "a worker panic must surface as the ticket's recording error: {message}"
        ),
        other => panic!("a panicking recording must fail its ticket, got {other:?}"),
    }

    let callbacks = Arc::new(AtomicUsize::new(0));
    let callback = Arc::clone(&callbacks);
    let later = spine
        .submit(
            QueueKind::Direct,
            vec![Item::OnComplete(Box::new(move || {
                callback.fetch_add(1, Ordering::SeqCst);
            }))],
        )
        .expect("later work must be accepted");
    later
        .wait(WAIT)
        .expect("a worker panic must not poison later work");
    wait_until("the later callback", || {
        callbacks.load(Ordering::SeqCst) == 1
    });

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn dropped_ticket_does_not_block_later_work() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let calls = Arc::new(AtomicUsize::new(0));

    let valid = spine
        .recorder()
        .record(QueueKind::Direct, Box::new(|_| Ok(())));
    let callback = Arc::clone(&calls);
    let dropped = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Lists(vec![valid]),
                Item::Signal(fence.clone(), 1),
                Item::OnComplete(Box::new(move || {
                    callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("the submission must be accepted");
    drop(dropped);

    let later = spine
        .submit(QueueKind::Direct, vec![Item::OnComplete(Box::new(|| {}))])
        .expect("later work must be accepted");
    later
        .wait(WAIT)
        .expect("a dropped ticket must not block later work");
    wait_until("the dropped ticket's callback", || {
        calls.load(Ordering::SeqCst) == 1
    });
    assert_eq!(
        fence.completed(),
        1,
        "the dropped ticket's GPU work must still execute"
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn callback_panic_does_not_hide_the_outcome() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let first = Arc::new(AtomicUsize::new(0));
    let later = Arc::new(AtomicUsize::new(0));

    let first_callback = Arc::clone(&first);
    let later_callback = Arc::clone(&later);
    let ticket = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::OnComplete(Box::new(move || {
                    first_callback.fetch_add(1, Ordering::SeqCst);
                    panic!("intentional callback panic");
                })),
                Item::OnComplete(Box::new(move || {
                    later_callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("the submission must be accepted");
    ticket
        .wait(WAIT)
        .expect("a callback panic must not hide a successful outcome");
    wait_until("both callbacks", || {
        first.load(Ordering::SeqCst) == 1 && later.load(Ordering::SeqCst) == 1
    });

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn ticket_preserves_published_result_after_spine_failure() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let calls = Arc::new(AtomicUsize::new(0));

    let callback = Arc::clone(&calls);
    let ticket = spine
        .submit(
            QueueKind::Direct,
            vec![Item::OnComplete(Box::new(move || {
                callback.fetch_add(1, Ordering::SeqCst);
            }))],
        )
        .expect("the submission must be accepted");
    // The callback runs only after its due result is published, so it proves the ticket already
    // holds the success that the later failure must not overwrite.
    wait_until("the published result's callback", || {
        calls.load(Ordering::SeqCst) == 1
    });

    spine.inject_device_removed();
    match wait_for_spine_failure(&spine) {
        GpuError::DeviceRemoved(_) => {}
        other => panic!("the injected failure must be DeviceRemoved, got {other:?}"),
    }

    ticket
        .wait(Duration::ZERO)
        .expect("a published result must win over a later spine failure");

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn pending_ticket_returns_fatal_device_error() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let calls = Arc::new(AtomicUsize::new(0));

    let callback = Arc::clone(&calls);
    let ticket = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Wait(fence.clone(), 1),
                Item::OnComplete(Box::new(move || {
                    callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("the blocked submission must be accepted");

    spine.inject_device_removed();
    match wait_for_spine_failure(&spine) {
        GpuError::DeviceRemoved(_) => {}
        other => panic!("the injected failure must be DeviceRemoved, got {other:?}"),
    }

    match ticket.wait(WAIT) {
        Err(GpuError::DeviceRemoved(_)) => {}
        other => panic!("a pending ticket must report the spine's fatal error, got {other:?}"),
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "a pending submission's callback must not run"
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn ticket_distinguishes_timeout_and_producer_loss() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let healthy = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let blocked = healthy
        .submit(QueueKind::Direct, vec![Item::Wait(fence.clone(), 1)])
        .expect("the blocked submission must be accepted");
    let blocked_id = blocked.id();
    match blocked.wait(Duration::from_millis(50)) {
        Err(GpuError::SubmissionTimedOut { id }) => assert_eq!(
            id, blocked_id,
            "a timeout must name the submission it stopped waiting for"
        ),
        other => panic!("a blocked ticket must time out, got {other:?}"),
    }

    // A timeout returns control without cancelling the accepted work: releasing the title fence
    // completes it, and the queue still accepts later submissions.
    let release = healthy
        .submit(QueueKind::Compute, vec![Item::Signal(fence.clone(), 1)])
        .expect("the release signal must be accepted");
    let release_id = release.id();
    wait_for_values(&healthy, &[blocked_id, release_id]);

    let later = healthy
        .submit(QueueKind::Direct, vec![Item::OnComplete(Box::new(|| {}))])
        .expect("a later submission must be accepted");
    later
        .wait(WAIT)
        .expect("the queue must keep working after a timed-out wait");

    // Producer loss: a spine dropped with work still blocked on a title fence cannot know
    // whether the work completed, so the ticket must report abandonment, not success and not a
    // manufactured fatal cause. The unreleased fence makes the drop wait out its drain cap; the
    // ticket observes the loss through the closed producer channel.
    {
        let lost = spine(&dev);
        let fence = TitleFence::new(&dev).expect("the title fence must be created");
        let ticket = lost
            .submit(QueueKind::Direct, vec![Item::Wait(fence.clone(), 1)])
            .expect("the blocked submission must be accepted");
        let id = ticket.id();
        drop(lost);
        match ticket.wait(WAIT) {
            Err(GpuError::SubmissionAbandoned { id: abandoned }) => assert_eq!(
                abandoned, id,
                "abandonment must name the submission whose producer was lost"
            ),
            other => panic!("a lost producer must not report success, got {other:?}"),
        }
    }

    drop(healthy);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn ticket_resolves_before_a_blocked_callback() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let (started, started_rx) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let release = ReleaseOnDrop(release);
    let finished = Arc::new(AtomicUsize::new(0));

    let callback_finished = Arc::clone(&finished);
    let ticket = spine
        .submit(
            QueueKind::Direct,
            vec![Item::OnComplete(Box::new(move || {
                let _ = started.send(());
                let _ = release_rx.recv();
                callback_finished.fetch_add(1, Ordering::SeqCst);
            }))],
        )
        .expect("the submission must be accepted");
    started_rx
        .recv_timeout(WAIT)
        .expect("the success callback must start once its submission is due");

    // The callback is still blocked, so only an outcome published before the callbacks can
    // answer this wait. Publishing after them would time out while the callback holds the
    // completion thread.
    ticket
        .wait(Duration::ZERO)
        .expect("the outcome must be published before its success callbacks run");

    drop(release);
    wait_until("the released callback", || {
        finished.load(Ordering::SeqCst) == 1
    });

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn failed_submission_keeps_its_valid_allocator_until_its_fence() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    // One record worker makes the pool traffic deterministic: the valid job runs first and
    // holds its pair, and the later failing job returns its own pair.
    let spine = Spine::new(
        &dev,
        SpineConfig {
            record_workers: 1,
            ..SpineConfig::default()
        },
    )
    .expect("the spine must start");
    let gate = TitleFence::new(&dev).expect("the title fence must be created");

    let valid = spine
        .recorder()
        .record(QueueKind::Direct, Box::new(|_| Ok(())));
    let failing = spine.recorder().record(
        QueueKind::Direct,
        Box::new(|_| Err(GpuError::Record("intentional".to_owned()))),
    );
    wait_until("the failed recording's pair", || {
        spine.recorder().free_pairs(QueueKind::Direct) == 1
    });
    let baseline = spine.recorder().free_pairs(QueueKind::Direct);

    let release = SignalFenceOnDrop {
        spine: &spine,
        fence: gate.clone(),
    };
    let callbacks = Arc::new(AtomicUsize::new(0));
    let callback = Arc::clone(&callbacks);
    let failed = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Lists(vec![failing]),
                Item::Lists(vec![valid]),
                Item::Wait(gate.clone(), 1),
                Item::OnComplete(Box::new(move || {
                    callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("the blocked mixed submission must be accepted");

    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        spine.completed()[QueueKind::Direct as usize],
        0,
        "the valid list's queue must still be blocked on the title fence"
    );
    assert_eq!(
        spine.recorder().free_pairs(QueueKind::Direct),
        baseline,
        "the valid allocator must stay retired while the private fence is blocked"
    );

    drop(release);
    match failed.wait(WAIT) {
        Err(GpuError::Record(message)) => assert!(
            message.contains("intentional"),
            "the failed ticket must carry the recording's own message: {message}"
        ),
        other => panic!("the failed submission's ticket must report its error, got {other:?}"),
    }
    wait_until("the valid allocator to return to its pool", || {
        spine.recorder().free_pairs(QueueKind::Direct) == baseline + 1
    });
    assert_eq!(
        callbacks.load(Ordering::SeqCst),
        0,
        "a failed submission's success callback must stay skipped"
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}
