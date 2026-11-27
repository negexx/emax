//! The submission spine: the submit and completion threads, ordered completion, retirement,
//! the watchdog, device removal and the frames-in-flight bound.

#![allow(clippy::expect_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use emax_core::switches::TestAdapter;
use emax_gpu::memory::{Event, TestTitleMemory, WindowPolicy, WindowTable};
use emax_gpu::ownership::QueueKind;
use emax_gpu::probe::commit_status;
use emax_gpu::submit::{Item, Spine, SpineConfig, SubmissionId, TitleFence, WATCHDOG};
use emax_gpu::{GpuDevice, GpuError, create_device};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_UPLOAD,
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_STATE_GENERIC_READ,
    D3D12_RESOURCE_STATES, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::GetCurrentProcess;

const MIB: u64 = 1 << 20;
const TEST_WINDOW_BYTES: u64 = 256 * MIB;
/// The G4 gate: the settled process commit may differ from the start by this much.
const COMMIT_TOLERANCE: u64 = 16 * MIB;
const COPY_BYTES: usize = 64 << 10;
const WAIT: Duration = Duration::from_secs(30);

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

fn spine(dev: &GpuDevice) -> Spine {
    Spine::new(dev, SpineConfig::default()).expect("the spine must start")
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

/// Records a copy of the pattern into the window buffer at offset 0. Both buffers are in the
/// `COMMON` state, which D3D12 promotes implicitly to `COPY_DEST`/`COPY_SOURCE` for buffers.
fn record_copy(
    spine: &Spine,
    queue: QueueKind,
    dest: &ID3D12Resource,
    upload: &ID3D12Resource,
) -> emax_gpu::submit::Recorded {
    let dest = dest.clone();
    let upload = upload.clone();
    spine.recorder().record(
        queue,
        Box::new(move |list| {
            // SAFETY: the list is recording, and both resources are live for the whole call.
            unsafe {
                list.CopyBufferRegion(&dest, 0, &upload, 0, COPY_BYTES as u64);
            }
            Ok(())
        }),
    )
}

fn title_bytes(va: u64) -> Vec<u8> {
    // SAFETY: `va` lies inside memory the test double allocated and keeps mapped for the whole
    // test, and every call happens after the fence that covers the GPU writes to it.
    unsafe { std::slice::from_raw_parts(va as usize as *const u8, COPY_BYTES) }.to_vec()
}

fn unpinned(memory: &TestTitleMemory, va: u64) -> bool {
    memory
        .events()
        .iter()
        .any(|(event, at)| *event == Event::Unpinned && *at == va)
}

/// Waits for an `Unpinned` of `va` among the events recorded after `seen`. A freed allocation's
/// address can be handed out again, so a window must be told apart from an earlier one's event.
fn wait_for_unpinned_after(memory: &TestTitleMemory, va: u64, seen: usize) {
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
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let callbacks = Arc::new(AtomicUsize::new(0));

    let recorded = record_copy(&spine, QueueKind::Direct, &buffer, &upload);
    let callback = Arc::clone(&callbacks);
    let copy = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Wait(fence.clone(), 1),
                Item::Lists(vec![recorded]),
                Item::OnComplete(Box::new(move || {
                    callback.fetch_add(1, Ordering::SeqCst);
                })),
            ],
        )
        .expect("the blocked copy must be accepted");

    table.close(id, &spine);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va)],
        "a window whose copy is still blocked on a title fence must not unpin"
    );
    assert_eq!(
        callbacks.load(Ordering::SeqCst),
        0,
        "the copy cannot have run while its wait is unsignalled"
    );

    let signal = spine
        .submit(QueueKind::Compute, vec![Item::Signal(fence.clone(), 1)])
        .expect("the signal must be accepted");
    wait_for_values(&spine, &[copy, signal]);
    wait_until("the copy's callback", || {
        callbacks.load(Ordering::SeqCst) == 1
    });
    assert_eq!(
        title_bytes(va),
        pattern(),
        "the GPU copy must land in the title's own view"
    );
    wait_until("the window to unpin", || unpinned(&memory, va));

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
        // window's retirement has passed and `unpinned` has run.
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
    eprintln!(
        "G4 commit: process before {before}, peak {peak}, settled {settled}, delta {delta:+}; \
         system before {system_before}, settled {system_settled}"
    );
    assert!(
        (delta.unsigned_abs()) <= COMMIT_TOLERANCE,
        "settled process commit changed by {delta:+} bytes, more than {COMMIT_TOLERANCE}"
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
