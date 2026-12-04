//! In-place windows over title memory: opening each backing kind, translation and teardown.

#![allow(clippy::expect_used)]

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use emax_core::TitleVa;
use emax_core::switches::TestAdapter;
use emax_gpu::memory::{
    Backing, BufferLease, Event, GpuObject, MAX_WINDOW_BYTES, MAX_WINDOWS, ObjectChange,
    ReleaseObserver, TestTitleMemory, TitleMemory, TitleRange, WindowKind, WindowPolicy,
    WindowTable,
};
use emax_gpu::ownership::QueueKind;
use emax_gpu::submit::{Item, Spine, SpineConfig, TitleFence};
use emax_gpu::{GpuDevice, GpuError, create_device};
use windows::Win32::Foundation::{CloseHandle, S_OK, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_FENCE_FLAG_NONE,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_READBACK,
    D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
    D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATES, D3D12_RESOURCE_TRANSITION_BARRIER,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue,
    ID3D12Device13, ID3D12Fence, ID3D12GraphicsCommandList, ID3D12PipelineState, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, PCWSTR};

const MIB: u64 = 1 << 20;
const TEST_WINDOW_BYTES: u64 = 256 * MIB;
const COPY_BYTES: usize = 1 << 20;
const COPY_OFFSET: u64 = 64 << 10;
const GRANULARITY: u64 = 64 << 10;
const FENCE_WAIT_MS: u32 = 10_000;
/// The deadline for one managed-lifetime wait.
const WAIT: Duration = Duration::from_secs(30);

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

/// The copy check's pattern: byte `i` is `(i * 31 + 7) as u8`.
fn pattern() -> Vec<u8> {
    (0..COPY_BYTES)
        .map(|index| (index * 31 + 7) as u8)
        .collect()
}

/// The bytes the CPU sees at `va`, through the title's own view of its memory.
fn title_bytes(va: TitleVa, len: usize) -> Vec<u8> {
    // SAFETY: `va` lies inside memory the test double allocated and keeps mapped for the whole
    // test, and every call happens after the fence that covers the GPU writes to it.
    unsafe { std::slice::from_raw_parts(va.get() as usize as *const u8, len) }.to_vec()
}

/// Waits until the completion thread has dropped the window and run its release.
fn wait_for_unpinned(memory: &TestTitleMemory, va: TitleVa) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !memory
        .events()
        .iter()
        .any(|(event, at)| *event == Event::Unpinned && *at == va)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the window at {:#x} must unpin",
            va.get()
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// Waits until `va` has been unpinned `times` times, so a reopened range is not mistaken for
/// an earlier window's event.
fn wait_for_unpins(memory: &TestTitleMemory, va: TitleVa, times: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while memory
        .events()
        .iter()
        .filter(|(event, at)| *event == Event::Unpinned && *at == va)
        .count()
        < times
    {
        assert!(
            Instant::now() < deadline,
            "the window at {:#x} must unpin {times} times",
            va.get()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Runs `f` with the window's buffer. A lease only lends its resource, so the test adapter
/// captures the result here instead of letting it out of [`BufferLease::with_resource`].
fn with_buffer<T>(buffer: &BufferLease, f: impl FnOnce(&ID3D12Resource) -> T) -> T {
    let mut out = None;
    buffer.with_resource(|resource| out = Some(f(resource)));
    out.expect("a lease lends its buffer once")
}

/// Waits until the release log reports `times` releases of `object` at `va`.
fn wait_for_object(
    releases: &ReleaseLog,
    va: TitleVa,
    object: GpuObject,
    change: ObjectChange,
    times: usize,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while releases.count(va, object, change) < times {
        assert!(
            Instant::now() < deadline,
            "the window at {:#x} must report {times} {change:?} events for its {object:?}",
            va.get()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Every acquire or release recorded for `va` after the first `seen` events, in order. A freed
/// allocation's address can be handed out again, so a scenario must not read an earlier one's
/// events.
fn events_after(memory: &TestTitleMemory, seen: usize, va: TitleVa) -> Vec<Event> {
    memory
        .events()
        .into_iter()
        .skip(seen)
        .filter(|(_, at)| *at == va)
        .map(|(event, _)| event)
        .collect()
}

/// The GPU objects the window table created and released, in the order it reported them.
#[derive(Default)]
struct ReleaseLog {
    events: Mutex<Vec<(TitleVa, GpuObject, ObjectChange)>>,
    violations: Mutex<Vec<String>>,
}

impl ReleaseLog {
    fn count(&self, va: TitleVa, object: GpuObject, change: ObjectChange) -> usize {
        let events = match self.events.lock() {
            Ok(events) => events,
            Err(poisoned) => poisoned.into_inner(),
        };
        events
            .iter()
            .filter(|(at, kind, seen)| *at == va && *kind == object && *seen == change)
            .count()
    }

    /// Every object event recorded for `va`, in the order the table reported it.
    fn changes_for(&self, va: TitleVa) -> Vec<(GpuObject, ObjectChange)> {
        let events = match self.events.lock() {
            Ok(events) => events,
            Err(poisoned) => poisoned.into_inner(),
        };
        events
            .iter()
            .filter(|(at, _, _)| *at == va)
            .map(|(_, object, change)| (*object, *change))
            .collect()
    }

    fn violates(&self, message: String) {
        let mut violations = match self.violations.lock() {
            Ok(violations) => violations,
            Err(poisoned) => poisoned.into_inner(),
        };
        violations.push(message);
    }

    fn violations(&self) -> Vec<String> {
        match self.violations.lock() {
            Ok(violations) => violations.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

impl ReleaseObserver for ReleaseLog {
    fn object_event(&self, va: TitleVa, object: GpuObject, change: ObjectChange) {
        let mut events = match self.events.lock() {
            Ok(events) => events,
            Err(poisoned) => poisoned.into_inner(),
        };
        events.push((va, object, change));
    }
}

/// A [`TitleMemory`] that checks, at the moment of a release, that every GPU object the open
/// made over that range has already been released. A regression that dropped the pin before
/// the buffer, the heap or G1's view would be recorded as a violation.
struct OrderingMemory {
    inner: Arc<TestTitleMemory>,
    releases: Arc<ReleaseLog>,
}

// SAFETY: the acquire and its one release are the double's own, under the double's lock; this
// wrapper only reads the release log before delegating, so it keeps the double's contract.
unsafe impl TitleMemory for OrderingMemory {
    fn try_pin(&self, va: TitleVa, len: u64) -> Option<TitleRange> {
        self.inner.try_pin(va, len)
    }

    unsafe fn unpin(&self, range: &TitleRange) {
        for object in [GpuObject::Buffer, GpuObject::Heap, GpuObject::View] {
            let created = self.releases.count(range.va, object, ObjectChange::Created);
            let released = self
                .releases
                .count(range.va, object, ObjectChange::Released);
            if created != released {
                self.releases.violates(format!(
                    "the {object:?} of the range at {:#x} was released {released} times for \
                     {created} creations before the pin",
                    range.va.get()
                ));
            }
        }
        // SAFETY: `range` came from this wrapper's `try_pin`, which delegates to `inner`, and
        // this is its one release; the wrapper adds no other acquire or release.
        unsafe { self.inner.unpin(range) };
    }
}

/// Waits until every queue has passed the value in its submission id.
fn wait_for_values(spine: &Spine, ids: &[emax_gpu::submit::SubmissionId]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ids
        .iter()
        .all(|id| spine.completed()[id.queue as usize] >= id.value)
    {
        assert!(
            Instant::now() < deadline,
            "the submitted fence values must be reached"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// An upload buffer holding `bytes`. The caller keeps it alive until every GPU copy that names
/// it has finished.
fn upload_of(dev: &GpuDevice, bytes: &[u8]) -> ID3D12Resource {
    let upload = committed(
        dev,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_STATE_GENERIC_READ,
        bytes.len() as u64,
    );
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
    unsafe { upload.Map(0, None, Some(&mut mapped)) }.expect("an upload buffer must map");
    // SAFETY: Map succeeded, so `mapped` points at `bytes.len()` writable bytes that stay mapped
    // until the Unmap below; nothing else references them.
    unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), bytes.len()) }
        .copy_from_slice(bytes);
    // SAFETY: the buffer is mapped (above) and the slice is not used past this point.
    unsafe { upload.Unmap(0, None) };
    upload
}

/// Releases a fixture worker held behind a gate when it drops, so an assertion that fires while
/// the worker is parked cannot make the recorder's shutdown wait forever.
struct ReleaseOnDrop(mpsc::Sender<()>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Signals a fixture title fence from the copy queue when it drops or is released, so an
/// assertion that fires while a submission is blocked cannot leave the spine draining a queue
/// that never moves.
struct SignalTitleOnDrop<'a> {
    spine: &'a Spine,
    fence: Option<TitleFence>,
    value: u64,
}

impl<'a> SignalTitleOnDrop<'a> {
    fn new(spine: &'a Spine, fence: TitleFence, value: u64) -> Self {
        Self {
            spine,
            fence: Some(fence),
            value,
        }
    }

    fn release(&mut self) {
        if let Some(fence) = self.fence.take() {
            let _ = self
                .spine
                .submit(QueueKind::Copy, vec![Item::Signal(fence, self.value)]);
        }
    }
}

impl Drop for SignalTitleOnDrop<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

/// Injects the removal path when it drops, so an assertion that fires while a frame waiter is
/// blocked cannot leave that waiter joining a spine that never fails.
struct InjectRemovalOnDrop<'a>(&'a Spine);

impl Drop for InjectRemovalOnDrop<'_> {
    fn drop(&mut self) {
        self.0.inject_device_removed();
    }
}

/// Waits for the spine's recorded fatal cause.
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

fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(resource.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// What the `gpu_copy` recording did, returned without asserting: the queue's signal result, the
/// wait result, and the readback bytes only when both succeeded.
struct GpuCopyResult {
    signal: Result<(), windows::core::Error>,
    wait: windows::Win32::Foundation::WAIT_EVENT,
    readback: Option<Vec<u8>>,
}

/// Copies the pattern into `dest` at `dest_offset` and back out through a readback buffer,
/// waiting for a fence, and returns what the readback buffer holds. `dest` must be in the
/// `COMMON` state, as a window's buffer is created.
fn gpu_copy(dev: &GpuDevice, dest: &ID3D12Resource, dest_offset: u64) -> Vec<u8> {
    let result = gpu_copy_result(dev, dest, dest_offset);
    assert!(
        result.signal.is_ok(),
        "the copy must signal: {:?}",
        result.signal
    );
    assert_eq!(result.wait, WAIT_OBJECT_0, "the copy must finish");
    result
        .readback
        .expect("a successful copy must produce a readback")
}

/// The body of [`gpu_copy`], without its assertions: a test reporting a removed device or a
/// failed copy can read every outcome instead of panicking inside the helper.
fn gpu_copy_result(dev: &GpuDevice, dest: &ID3D12Resource, dest_offset: u64) -> GpuCopyResult {
    let bytes = COPY_BYTES as u64;
    let expected = pattern();

    let upload = committed(
        dev,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_STATE_GENERIC_READ,
        bytes,
    );
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
    unsafe { upload.Map(0, None, Some(&mut mapped)) }.expect("an upload buffer must map");
    // SAFETY: Map succeeded, so `mapped` points at `bytes` writable bytes that stay mapped
    // until the Unmap below; nothing else references them.
    unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), COPY_BYTES) }
        .copy_from_slice(&expected);
    // SAFETY: the buffer is mapped (above) and the slice is not used past this point.
    unsafe { upload.Unmap(0, None) };

    let readback = committed(
        dev,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_STATE_COPY_DEST,
        bytes,
    );

    let queue_desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: `queue_desc` outlives the call and the device is live.
    let queue: ID3D12CommandQueue =
        unsafe { dev.device.CreateCommandQueue(&queue_desc) }.expect("a queue must be created");
    // SAFETY: the device is live and the list type is a plain value.
    let allocator: ID3D12CommandAllocator = unsafe {
        dev.device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
    }
    .expect("an allocator must be created");
    // SAFETY: the allocator is live and matches the list type; no initial pipeline state.
    let list: ID3D12GraphicsCommandList = unsafe {
        dev.device.CreateCommandList(
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            &allocator,
            None::<&ID3D12PipelineState>,
        )
    }
    .expect("a list must be created");

    let to_dest = transition(
        dest,
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    let to_source = transition(
        dest,
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
    );
    // SAFETY: the list is recording; `dest` is a live buffer created in `COMMON`, `upload` and
    // `readback` are live buffers of `bytes` bytes in the states set above, and each barrier
    // names its live resource.
    unsafe {
        list.ResourceBarrier(&[to_dest]);
        list.CopyBufferRegion(dest, dest_offset, &upload, 0, bytes);
        list.ResourceBarrier(&[to_source]);
        list.CopyBufferRegion(&readback, 0, dest, dest_offset, bytes);
    }
    // SAFETY: the list is in the recording state.
    unsafe { list.Close() }.expect("the list must close");

    // SAFETY: the device is live; the arguments are plain values.
    let fence: ID3D12Fence = unsafe { dev.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
        .expect("a fence must be created");
    // SAFETY: no security attributes and no name are passed; the handle is owned here until it
    // is closed below.
    let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
        .expect("an event must be created");
    // SAFETY: `fence` and `event` are live.
    unsafe { fence.SetEventOnCompletion(1, event) }.expect("the fence must be armed");
    let command_list: ID3D12CommandList = list.cast().expect("a graphics list is a command list");
    // SAFETY: the list is closed and its resources and allocator are live; on the success path the
    // wait below covers the GPU's use of them before this function returns. A failed signal or wait
    // is a failing test: this helper returns the recorded outcome instead of asserting, and every
    // object still drops when it returns, as it did in the old asserting `gpu_copy` (the copy may
    // still be in flight).
    unsafe { queue.ExecuteCommandLists(&[Some(command_list)]) };
    // SAFETY: `queue` and `fence` are live.
    let signal = unsafe { queue.Signal(&fence, 1) };
    // SAFETY: `event` is a valid event handle owned here.
    let wait = unsafe { WaitForSingleObject(event, FENCE_WAIT_MS) };
    // SAFETY: `event` is the handle created above and is closed only here.
    let _ = unsafe { CloseHandle(event) };

    let readback = if signal.is_ok() && wait == WAIT_OBJECT_0 {
        let mut mapped = std::ptr::null_mut();
        // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
        unsafe { readback.Map(0, None, Some(&mut mapped)) }.expect("a readback buffer must map");
        // SAFETY: Map succeeded, so `mapped` points at `bytes` readable bytes that stay mapped
        // until the Unmap below.
        let out = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), COPY_BYTES) }.to_vec();
        // SAFETY: the buffer is mapped (above) and the slice is not used past this point.
        unsafe { readback.Unmap(0, None) };
        Some(out)
    } else {
        None
    };
    GpuCopyResult {
        signal,
        wait,
        readback,
    }
}

#[test]
fn whole_window_round_trips_a_copy() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let va = memory
        .alloc_whole(TEST_WINDOW_BYTES)
        .expect("a whole allocation");
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);

    let id = table
        .open(va, TEST_WINDOW_BYTES)
        .expect("a whole window must open");
    let buffer = table.buffer(id).expect("the window must have a buffer");

    let readback = with_buffer(&buffer, |resource| gpu_copy(&dev, resource, COPY_OFFSET));
    assert_eq!(readback, pattern(), "the readback must hold the pattern");
    assert_eq!(
        title_bytes(TitleVa::new(va.get() + COPY_OFFSET), COPY_BYTES),
        pattern(),
        "the title's own view must hold the pattern"
    );

    drop(buffer);
    table.close_without_spine_for_test(id);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn translate_stays_inside_one_window() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let va = memory
        .alloc_whole(TEST_WINDOW_BYTES)
        .expect("a whole allocation");
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");
    let id = table
        .open(va, TEST_WINDOW_BYTES)
        .expect("a whole window must open");

    // The managed job is the only shipping path to the window's GPU base.
    let (captured, captured_rx) = mpsc::channel();
    let recording = table
        .record_window(
            &spine,
            id,
            QueueKind::Direct,
            Box::new(move |_list, _buffer, gpu_va| {
                let _ = captured.send(gpu_va);
                Ok(())
            }),
        )
        .expect("the open window must admit a recording");
    let ticket = spine
        .submit(QueueKind::Direct, vec![Item::Lists(vec![recording])])
        .expect("the recording must be accepted");
    let captured_job_base = captured_rx
        .recv_timeout(WAIT)
        .expect("the recording job must run");
    ticket.wait(WAIT).expect("the recording must complete");
    assert_ne!(captured_job_base, 0, "the job must receive the GPU base");

    assert_eq!(table.translate(va, 4096), Some(captured_job_base));
    assert_eq!(
        table.translate(TitleVa::new(va.get() + TEST_WINDOW_BYTES - 4096), 4096),
        Some(captured_job_base + TEST_WINDOW_BYTES - 4096)
    );
    assert_eq!(
        table.translate(TitleVa::new(va.get() + TEST_WINDOW_BYTES - 4096), 8192),
        None,
        "a range straddling the window's end is outside it"
    );
    assert_eq!(
        table.translate(TitleVa::new(va.get() - GRANULARITY), 4096),
        None,
        "a range before the window is outside it"
    );

    table.close(id, &spine);
    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn shipping_policy_refuses_parts_and_section_views() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let (_, part) = memory
        .alloc_with_part(2 * MIB, MIB, MIB)
        .expect("an allocation with a private part");
    let section = memory.alloc_section(MIB, true).expect("a section view");
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);

    assert!(matches!(
        table.open(part, MIB),
        Err(GpuError::WindowKindGated(WindowKind::Part))
    ));
    assert!(matches!(
        table.open(section, MIB),
        Err(GpuError::WindowKindGated(WindowKind::SectionView))
    ));
    assert_eq!(
        memory.events(),
        vec![
            (Event::Pinned, part),
            (Event::Unpinned, part),
            (Event::Pinned, section),
            (Event::Unpinned, section),
        ],
        "a refused window must release exactly the range it acquired"
    );
    assert_eq!(
        memory.pinned_len(),
        0,
        "a gated open must leave no range pinned"
    );

    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn part_and_section_windows_round_trip_or_report_device13() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::measuring());
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");

    let (_, part) = memory
        .alloc_with_part(4 * MIB, MIB, 2 * MIB)
        .expect("an allocation with a private part");
    match table.open(part, 2 * MIB) {
        Ok(id) => {
            eprintln!("part window: opened on this device");
            let buffer = table
                .buffer(id)
                .expect("the part window must have a buffer");
            let readback = with_buffer(&buffer, |resource| gpu_copy(&dev, resource, COPY_OFFSET));
            assert_eq!(
                readback,
                pattern(),
                "the part's readback must hold the pattern"
            );
            assert_eq!(
                title_bytes(TitleVa::new(part.get() + COPY_OFFSET), COPY_BYTES),
                pattern(),
                "the title's own view of the part must hold the pattern"
            );
            table.close(id, &spine);
        }
        Err(GpuError::Unsupported("ID3D12Device13")) => {
            eprintln!("part window: Unsupported(ID3D12Device13)");
        }
        Err(err) => panic!("part window: unexpected error {err:?}"),
    }

    let section = memory.alloc_section(2 * MIB, true).expect("a section view");
    match table.open(section, 2 * MIB) {
        Ok(id) => {
            eprintln!("section window: opened on this device");
            let buffer = table
                .buffer(id)
                .expect("the section window must have a buffer");
            let readback = with_buffer(&buffer, |resource| gpu_copy(&dev, resource, COPY_OFFSET));
            assert_eq!(
                readback,
                pattern(),
                "the section's readback must hold the pattern"
            );
            assert_eq!(
                title_bytes(TitleVa::new(section.get() + COPY_OFFSET), COPY_BYTES),
                pattern(),
                "G1's second view must write the title's view"
            );
            table.close(id, &spine);
        }
        Err(GpuError::Unsupported("ID3D12Device13")) => {
            eprintln!("section window: Unsupported(ID3D12Device13)");
        }
        Err(err) => panic!("section window: unexpected error {err:?}"),
    }

    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

/// Observed-behaviour guard for B-M2: a lease may outlive its window while the range stays pinned,
/// and a copy recorded through the lease after the synchronous close must still round-trip to the
/// title's view. B-M2 was not reproduced: the close unmaps G1's own section view before that copy
/// is recorded, and the copy still lands in the title's view because it writes through the placed
/// buffer's own GPU mapping, which the lease's COM reference keeps alive. This pins what WARP and
/// the hardware adapter do; it is not a guarantee that the unmap-before-lease-drop order is sound.
/// If releasing the view ever invalidated the placed buffer, this test would fail.
#[test]
fn a_lease_copy_after_close_observes_the_title_view() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::measuring());

    let section = memory.alloc_section(2 * MIB, true).expect("a section view");
    let id = match table.open(section, 2 * MIB) {
        Ok(id) => id,
        Err(GpuError::Unsupported("ID3D12Device13")) => {
            eprintln!("section window: Unsupported(ID3D12Device13); B-M2 cannot be confirmed here");
            return;
        }
        Err(err) => panic!("section window: unexpected error {err:?}"),
    };
    let lease = table
        .buffer(id)
        .expect("the open window must have a buffer");

    // No queue work names the window yet: the only recording is the one below, made through the
    // lease after the synchronous close. The lease does not violate the close helper's
    // precondition.
    table.close_without_spine_for_test(id);

    let result = with_buffer(&lease, |resource| {
        gpu_copy_result(&dev, resource, COPY_OFFSET)
    });
    let removed = dev.removed_reason();
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    eprintln!(
        "removed_reason = {removed:?}; signal = {:?}; wait = {:#x}; readback_bytes = {}; \
         validation = {errors:#?}",
        result.signal,
        result.wait.0,
        result.readback.as_ref().map_or(0, Vec::len),
    );

    assert_eq!(
        removed, S_OK,
        "a lease must not leave the device reading a released section heap (signal {:?}, wait \
         {:#x}, validation {errors:#?})",
        result.signal, result.wait.0,
    );
    assert_eq!(
        result.readback,
        Some(pattern()),
        "the copy through the lease must round-trip (signal {:?}, wait {:#x}, validation \
         {errors:#?})",
        result.signal,
        result.wait.0,
    );
    assert_eq!(
        title_bytes(TitleVa::new(section.get() + COPY_OFFSET), COPY_BYTES),
        pattern(),
        "the title's own view must hold the pattern (removed {removed:?}, validation \
         {errors:#?})"
    );
    assert!(errors.is_empty(), "validation errors: {errors:#?}");

    drop(lease);
    drop(table);
}

#[test]
fn bad_ranges_are_refused_with_their_reason() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");
    let whole = memory.alloc_whole(MIB).expect("a whole allocation");

    assert!(
        matches!(table.open(whole, 0), Err(GpuError::BadRange { .. })),
        "a zero length must be refused"
    );
    assert!(
        matches!(
            table.open(TitleVa::new(u64::MAX - 65535), 131_072),
            Err(GpuError::BadRange { .. })
        ),
        "a range that overflows the address space must be refused"
    );
    assert!(
        matches!(
            table.open(TitleVa::new(whole.get() + 4096), GRANULARITY),
            Err(GpuError::BadRange { .. })
        ),
        "a misaligned va must be refused"
    );
    assert!(
        matches!(
            table.open(TitleVa::new(GRANULARITY), MAX_WINDOW_BYTES + GRANULARITY),
            Err(GpuError::BadRange { .. })
        ),
        "a range over the maximum window size must be refused"
    );

    let id = table.open(whole, MIB).expect("a whole window must open");
    assert!(
        matches!(
            table.open(TitleVa::new(whole.get() + GRANULARITY), GRANULARITY),
            Err(GpuError::WindowOverlap { .. })
        ),
        "a range overlapping an open window must be refused"
    );
    table.close(id, &spine);
    wait_for_unpinned(&memory, whole);

    for _ in 0..MAX_WINDOWS {
        let va = memory
            .alloc_whole(GRANULARITY)
            .expect("a whole 64 KiB allocation");
        table
            .open(va, GRANULARITY)
            .expect("a whole 64 KiB window must open");
    }
    let va = memory
        .alloc_whole(GRANULARITY)
        .expect("a whole 64 KiB allocation");
    assert!(
        matches!(table.open(va, GRANULARITY), Err(GpuError::TooManyWindows)),
        "a seventeenth window must be refused"
    );

    table.close_all(&spine);
    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn failed_open_unpins() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::measuring());

    let (base, part) = memory
        .alloc_with_part(2 * MIB, MIB, MIB)
        .expect("an allocation with a private part");
    assert_ne!(part, base, "the part must not be the allocation's base");

    match dev.device.cast::<ID3D12Device13>() {
        Err(_) => {
            let err = table
                .open(part, MIB)
                .expect_err("a part window needs ID3D12Device13");
            assert!(
                matches!(err, GpuError::Unsupported("ID3D12Device13")),
                "unexpected error: {err:?}"
            );
        }
        Ok(_) => {
            // SAFETY: the lied backing drives `OpenExistingHeapFromAddress` over the part's
            // address, which the device refuses before any GPU object is used; the assertion
            // below proves the open failed.
            unsafe { memory.lie_next(Backing::WholeAllocation) };
            let err = table
                .open(part, MIB)
                .expect_err("FromAddress over a non-base part must fail");
            assert!(
                matches!(err, GpuError::OpenHeap(_)),
                "unexpected error: {err:?}"
            );
            // The debug layer records the deliberate refusal; it is the failure this branch
            // provokes, so it is checked and dropped before the run's usual clean-queue check.
            let errors = dev
                .validation_errors()
                .expect("the info queue must be available");
            assert!(
                errors.iter().all(|message| message.contains("pAddress")),
                "only the deliberate refusal may be logged: {errors:#?}"
            );
            dev.clear_validation_messages()
                .expect("the info queue must be available");
        }
    }
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, part), (Event::Unpinned, part)],
        "a failed open must acquire and then release its range"
    );

    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn every_successful_acquire_is_released_once() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let releases = Arc::new(ReleaseLog::default());
    let observer: Arc<dyn ReleaseObserver> = releases.clone();
    let ordered: Arc<dyn TitleMemory> = Arc::new(OrderingMemory {
        inner: Arc::clone(&memory),
        releases: Arc::clone(&releases),
    });

    // Gated: the worker acquires before the policy refuses the kind, so the refusal releases
    // exactly the acquire it made and leaves no pin and no GPU object behind.
    let (base, part) = memory
        .alloc_with_part(2 * MIB, MIB, MIB)
        .expect("an allocation with a private part");
    let gated_section = memory.alloc_section(MIB, true).expect("a section view");
    let shipping = WindowTable::new(&dev, Arc::clone(&ordered), WindowPolicy::SHIPPING);
    shipping.observe_releases_for_test(Arc::clone(&observer));
    assert!(matches!(
        shipping.open(part, MIB),
        Err(GpuError::WindowKindGated(WindowKind::Part))
    ));
    assert!(matches!(
        shipping.open(gated_section, MIB),
        Err(GpuError::WindowKindGated(WindowKind::SectionView))
    ));
    assert_eq!(
        memory.events(),
        vec![
            (Event::Pinned, part),
            (Event::Unpinned, part),
            (Event::Pinned, gated_section),
            (Event::Unpinned, gated_section),
        ],
        "a gated open must release exactly the range it acquired"
    );
    assert_eq!(memory.pinned_len(), 0, "no pin may outlive a gated open");
    assert_eq!(
        releases.count(part, GpuObject::Heap, ObjectChange::Created),
        0,
        "a gated open must not open a heap"
    );
    assert_eq!(
        releases.count(gated_section, GpuObject::View, ObjectChange::Created),
        0,
        "a gated open must not map G1's view"
    );
    drop(shipping);
    assert!(
        memory.close_section(gated_section),
        "the gated open's release must let the title close the section's handle"
    );

    // Partial open failure after a real heap: a 1 MiB allocation is over-claimed as a 2 MiB
    // range, so `OpenExistingHeapFromAddress` makes a heap and the placed buffer then does not
    // fit. The heap must be released before the range, which `OrderingMemory::unpin` checks.
    let measuring = WindowTable::new(&dev, Arc::clone(&ordered), WindowPolicy::measuring());
    measuring.observe_releases_for_test(Arc::clone(&observer));
    let claimed = memory.alloc_whole(MIB).expect("a whole allocation");
    let before = memory.events().len();
    // SAFETY: the over-claimed range starts inside a live allocation the double owns; the open
    // that consumes it fails in `CreatePlacedResource` before any GPU use, and its heap is
    // released before the pin, as the assertions below check.
    unsafe {
        memory.lie_next_range(TitleRange {
            va: claimed,
            len: 2 * MIB,
            backing: Backing::WholeAllocation,
        })
    };
    let err = measuring
        .open(claimed, 2 * MIB)
        .expect_err("a buffer larger than its heap must fail");
    assert!(
        matches!(err, GpuError::OpenHeap(_)),
        "unexpected error: {err:?}"
    );
    // The deliberate refusal is the debug layer's expected noise for this call.
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    eprintln!("partial open failure messages: {errors:#?}");
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    assert_eq!(
        events_after(&memory, before, claimed),
        vec![Event::Pinned, Event::Unpinned],
        "a failed open must release the range it acquired"
    );
    assert_eq!(
        memory.pinned_len(),
        0,
        "a failed open must leave no range pinned"
    );
    assert_eq!(
        releases.count(claimed, GpuObject::Heap, ObjectChange::Created),
        1,
        "the failed open must have opened a heap"
    );
    assert_eq!(
        releases.count(claimed, GpuObject::Heap, ObjectChange::Released),
        1,
        "the heap must be released before the range"
    );

    // A section window really maps G1's own view: retirement must release that view and the
    // heap over it before the range, and G1's view is the only secondary mapping.
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");
    let section = memory.alloc_section(2 * MIB, true).expect("a section view");
    let seen = memory.events().len();
    match measuring.open(section, 2 * MIB) {
        Ok(id) => {
            measuring.close(id, &spine);
            wait_for_unpinned(&memory, section);
            assert_eq!(
                events_after(&memory, seen, section),
                vec![Event::Pinned, Event::Unpinned],
                "retirement must release the one acquire it made"
            );
            for object in [GpuObject::View, GpuObject::Heap] {
                assert_eq!(
                    releases.count(section, object, ObjectChange::Created),
                    1,
                    "the section window must have created its {object:?}"
                );
                assert_eq!(
                    releases.count(section, object, ObjectChange::Released),
                    1,
                    "the {object:?} must be released before the range"
                );
            }
        }
        Err(GpuError::Unsupported("ID3D12Device13")) => {
            eprintln!("section window: Unsupported(ID3D12Device13)");
            assert_eq!(
                events_after(&memory, seen, section),
                vec![Event::Pinned, Event::Unpinned]
            );
        }
        Err(err) => panic!("section window: unexpected error {err:?}"),
    }

    // Normal retirement: the acquire outlives the window's resources and every queue's last
    // use, and its release comes exactly once.
    let va = memory.alloc_whole(MIB).expect("a whole allocation");
    let seen = memory.events().len();
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let id = measuring.open(va, MIB).expect("a whole window must open");
    let buffer = measuring
        .buffer(id)
        .expect("the open window must have a buffer");
    let blocked = spine
        .submit(QueueKind::Direct, vec![Item::Wait(fence.clone(), 1)])
        .expect("the blocked submission must be accepted")
        .id();
    measuring.close(id, &spine);
    drop(buffer);

    assert!(
        measuring.buffer(id).is_none(),
        "a closed window has no buffer"
    );
    assert_eq!(
        measuring.translate(va, 4096),
        None,
        "a closed window translates no range"
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        events_after(&memory, seen, va),
        vec![Event::Pinned],
        "the acquire must outlive every queue's last use"
    );
    assert!(
        !memory.free_whole(va),
        "the acquire must keep its allocation from being freed"
    );
    assert_eq!(
        releases.count(va, GpuObject::Heap, ObjectChange::Released),
        0,
        "the heap must outlive every queue's last use"
    );

    let signal = spine
        .submit(QueueKind::Compute, vec![Item::Signal(fence.clone(), 1)])
        .expect("the signal must be accepted")
        .id();
    wait_for_values(&spine, &[blocked, signal]);
    wait_for_unpinned(&memory, va);
    assert_eq!(
        events_after(&memory, seen, va),
        vec![Event::Pinned, Event::Unpinned],
        "retirement must release the one acquire it made"
    );
    assert_eq!(
        releases.count(va, GpuObject::Heap, ObjectChange::Created),
        1
    );
    assert_eq!(
        releases.count(va, GpuObject::Heap, ObjectChange::Released),
        1,
        "the heap must be released before the range"
    );

    // A repeat acquisition of the same range gets its own single release. The range can still
    // be in the table's closing set for a moment after the provider's release, so an overlap is
    // retried rather than treated as a failure.
    let deadline = Instant::now() + Duration::from_secs(10);
    let again = loop {
        match measuring.open(va, MIB) {
            Ok(id) => break id,
            Err(GpuError::WindowOverlap { .. }) => {
                assert!(
                    Instant::now() < deadline,
                    "a released range must open again"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(err) => panic!("a released range must open again: {err:?}"),
        }
    };
    measuring.close(again, &spine);
    wait_for_unpins(&memory, va, 2);
    assert_eq!(
        events_after(&memory, seen, va),
        vec![
            Event::Pinned,
            Event::Unpinned,
            Event::Pinned,
            Event::Unpinned,
        ],
        "each acquire must have exactly one release"
    );
    assert_eq!(
        releases.count(va, GpuObject::Heap, ObjectChange::Created),
        2
    );
    assert_eq!(
        releases.count(va, GpuObject::Heap, ObjectChange::Released),
        2,
        "each acquire's heap must be released before its range"
    );

    assert_eq!(
        releases.violations(),
        Vec::<String>::new(),
        "every GPU object must be released before its range"
    );

    drop(spine);
    drop(measuring);
    assert!(
        memory.free_whole(claimed),
        "the failed open's release must leave the allocation free"
    );
    assert!(
        memory.free_whole(va),
        "the last release must let the title free the allocation"
    );
    assert!(
        memory.free_private(base),
        "the allocations the test made must still be freeable"
    );
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn a_closing_range_cannot_reopen_before_its_unpin() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let va = memory.alloc_whole(MIB).expect("a whole allocation");
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");
    let fence = TitleFence::new(&dev).expect("the title fence must be created");

    let id = table.open(va, MIB).expect("a whole window must open");
    let blocked = spine
        .submit(QueueKind::Direct, vec![Item::Wait(fence.clone(), 1)])
        .expect("the blocked submission must be accepted")
        .id();
    table.close(id, &spine);

    assert!(
        matches!(
            table.open(va, MIB),
            Err(GpuError::WindowOverlap { va: overlap }) if overlap == va.get()
        ),
        "a range whose heap is still retiring must not reopen"
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va)],
        "a closed window with queued work must not unpin"
    );

    let signal = spine
        .submit(QueueKind::Compute, vec![Item::Signal(fence.clone(), 1)])
        .expect("the signal must be accepted")
        .id();
    wait_for_values(&spine, &[blocked, signal]);
    wait_for_unpinned(&memory, va);

    // The closing range is removed immediately after the window's release; give that a
    // moment and reopen the same range.
    let deadline = Instant::now() + Duration::from_secs(10);
    let reopened = loop {
        match table.open(va, MIB) {
            Ok(reopened) => break reopened,
            Err(GpuError::WindowOverlap { .. }) => {
                assert!(
                    Instant::now() < deadline,
                    "the range must reopen once its old window has unpinned"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(err) => panic!("the reopened window must open: {err:?}"),
        }
    };
    table.close(reopened, &spine);
    wait_for_unpins(&memory, va, 2);

    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn close_all_retires_every_open_window() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");
    let mut vas = Vec::new();

    for _ in 0..3 {
        let va = memory.alloc_whole(MIB).expect("a whole allocation");
        table.open(va, MIB).expect("a whole window must open");
        vas.push(va);
    }
    table.close_all(&spine);
    for va in &vas {
        wait_for_unpinned(&memory, *va);
    }
    assert!(
        table.translate(vas[0], 4096).is_none(),
        "a window closed by close_all must be gone"
    );

    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn close_unpins_the_range() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let va = memory.alloc_whole(MIB).expect("a whole allocation");
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");

    let id = table.open(va, MIB).expect("a whole window must open");
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va)],
        "an open window pins its range"
    );
    table.close(id, &spine);
    wait_for_unpinned(&memory, va);
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va), (Event::Unpinned, va)],
        "closing a window unpins its range"
    );
    assert!(table.buffer(id).is_none(), "a closed window has no buffer");
    assert_eq!(
        table.translate(va, 4096),
        None,
        "a closed window translates"
    );

    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn a_held_lease_keeps_the_range_pinned_past_close() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let releases = Arc::new(ReleaseLog::default());
    let observer: Arc<dyn ReleaseObserver> = releases.clone();
    let ordered: Arc<dyn TitleMemory> = Arc::new(OrderingMemory {
        inner: Arc::clone(&memory),
        releases: Arc::clone(&releases),
    });
    let va = memory.alloc_whole(MIB).expect("a whole allocation");
    let table = WindowTable::new(&dev, ordered, WindowPolicy::SHIPPING);
    table.observe_releases_for_test(Arc::clone(&observer));
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");
    let fence = TitleFence::new(&dev).expect("the title fence must be created");

    let seen = memory.events().len();
    let id = table.open(va, MIB).expect("a whole window must open");
    let buffer = table
        .buffer(id)
        .expect("the open window must have a buffer");
    assert!(
        table.translate(va, MIB).is_some_and(|base| base != 0),
        "the placed buffer must have a GPU address"
    );
    assert_eq!(
        memory.pinned_len(),
        1,
        "the window's acquire must hold its range"
    );

    // Block the window's retirement behind a title fence, then close it: the window's own buffer
    // and heap are released only after the fence, while the lease still holds the buffer.
    let blocked = spine
        .submit(QueueKind::Direct, vec![Item::Wait(fence.clone(), 1)])
        .expect("the blocked submission must be accepted")
        .id();
    table.close(id, &spine);
    let signal = spine
        .submit(QueueKind::Compute, vec![Item::Signal(fence.clone(), 1)])
        .expect("the signal must be accepted")
        .id();
    wait_for_values(&spine, &[blocked, signal]);
    wait_for_object(&releases, va, GpuObject::Buffer, ObjectChange::Released, 1);
    wait_for_object(&releases, va, GpuObject::Heap, ObjectChange::Released, 1);
    std::thread::sleep(Duration::from_millis(200));

    assert_eq!(
        releases.changes_for(va),
        vec![
            (GpuObject::Heap, ObjectChange::Created),
            (GpuObject::Buffer, ObjectChange::Created),
            (GpuObject::Buffer, ObjectChange::Released),
            (GpuObject::Heap, ObjectChange::Released),
        ],
        "the window's teardown must release its buffer before its heap"
    );
    assert_eq!(
        events_after(&memory, seen, va),
        vec![Event::Pinned],
        "the lease must keep the range pinned after the window's teardown"
    );
    assert_eq!(
        memory.pinned_len(),
        1,
        "the lease's share must be the range's only hold"
    );

    assert!(
        matches!(table.open(va, MIB), Err(GpuError::WindowOverlap { .. })),
        "the closing range must stay reserved while the lease holds its pin"
    );

    drop(buffer);
    wait_for_unpinned(&memory, va);
    assert_eq!(
        events_after(&memory, seen, va),
        vec![Event::Pinned, Event::Unpinned],
        "dropping the lease must release the range exactly once"
    );
    assert_eq!(
        releases.violations(),
        Vec::<String>::new(),
        "the buffer and the heap must be released before the range"
    );

    drop(spine);
    drop(table);
    assert!(
        memory.free_whole(va),
        "the last release must let the title free the allocation"
    );
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

/// A managed recording admitted before close submits afterwards, writes through the window and
/// holds the pin until its private fence passes.
#[test]
fn managed_window_record_outlives_close() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let va = memory
        .alloc_whole(TEST_WINDOW_BYTES)
        .expect("a whole allocation");
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");
    let gate = TitleFence::new(&dev).expect("the title fence must be created");
    let upload = upload_of(&dev, &pattern());

    let id = table
        .open(va, TEST_WINDOW_BYTES)
        .expect("a whole window must open");
    let (started, started_rx) = mpsc::channel();
    let (gate_tx, gate_rx) = mpsc::channel();
    let release = ReleaseOnDrop(gate_tx);
    let job_upload = upload.clone();
    let recording = table
        .record_window(
            &spine,
            id,
            QueueKind::Direct,
            Box::new(move |list, buffer, _gpu_va| {
                let _ = started.send(());
                let _ = gate_rx.recv_timeout(WAIT);
                // SAFETY: the list is recording, `buffer` is the window's live placed buffer,
                // and `job_upload` is a live upload buffer the test keeps until the fence below.
                unsafe {
                    list.CopyBufferRegion(buffer, COPY_OFFSET, &job_upload, 0, COPY_BYTES as u64)
                };
                Ok(())
            }),
        )
        .expect("the open window must admit a managed recording");
    started_rx
        .recv_timeout(WAIT)
        .expect("the recording must reach its worker");
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va)],
        "the open window pins its range"
    );

    table.close(id, &spine);
    assert!(
        table.buffer(id).is_none(),
        "a closed window is gone from discovery"
    );
    assert_eq!(
        table.translate(va, 4096),
        None,
        "a closed window translates no range"
    );
    match table.record_window(&spine, id, QueueKind::Direct, Box::new(|_, _, _| Ok(()))) {
        Err(GpuError::UnknownWindow { id: unknown }) => assert_eq!(unknown, id),
        Err(other) => panic!("a closed window must report UnknownWindow, got {other:?}"),
        Ok(_) => panic!("a closed window must not admit a recording"),
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va)],
        "an admitted recording must hold the window after close"
    );

    drop(release);
    let ticket = spine
        .submit(
            QueueKind::Direct,
            vec![Item::Wait(gate.clone(), 1), Item::Lists(vec![recording])],
        )
        .expect("the admitted recording must still submit");
    let submitted = ticket.id();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        spine.completed()[QueueKind::Direct as usize],
        0,
        "the private fence must still be blocked on the title fence"
    );
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va)],
        "the window must stay pinned while its private fence is held"
    );

    let mut release_gate = SignalTitleOnDrop::new(&spine, gate, 1);
    release_gate.release();
    drop(release_gate);
    wait_for_values(&spine, &[submitted]);
    wait_for_unpinned(&memory, va);
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va), (Event::Unpinned, va)],
        "retirement must release the one acquire the window made"
    );
    assert_eq!(
        title_bytes(TitleVa::new(va.get() + COPY_OFFSET), COPY_BYTES),
        pattern(),
        "the admitted recording must perform its real write"
    );

    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

/// An abandoned recording holds its window until its worker is done; a local failure and a
/// rejected enqueue release it without consuming a private fence value.
#[test]
fn managed_window_releases_after_abandoned_recording() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");

    // An abandoned handle: the queued request keeps the window until its worker is done.
    let va = memory.alloc_whole(MIB).expect("a whole allocation");
    let id = table.open(va, MIB).expect("a whole window must open");
    let (started, started_rx) = mpsc::channel();
    let (gate_tx, gate_rx) = mpsc::channel();
    let release = ReleaseOnDrop(gate_tx);
    let abandoned = table
        .record_window(
            &spine,
            id,
            QueueKind::Copy,
            Box::new(move |_list, _buffer, _gpu_va| {
                let _ = started.send(());
                let _ = gate_rx.recv_timeout(WAIT);
                Ok(())
            }),
        )
        .expect("the open window must admit a recording");
    started_rx
        .recv_timeout(WAIT)
        .expect("the recording must reach its worker");
    drop(abandoned);
    table.close(id, &spine);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va)],
        "an abandoned recording must hold its window until its worker is done"
    );
    drop(release);
    wait_for_unpinned(&memory, va);
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va), (Event::Unpinned, va)],
        "the abandoned recording must release the window once its worker is done"
    );

    // A local recording failure surfaces as the ticket's recording error, and its window
    // releases only after the failed worker is done.
    let va2 = memory.alloc_whole(MIB).expect("a whole allocation");
    let id2 = table.open(va2, MIB).expect("a whole window must open");
    let failing = table
        .record_window(
            &spine,
            id2,
            QueueKind::Direct,
            Box::new(|_list, _buffer, _gpu_va| {
                Err(GpuError::Record("intentional managed failure".to_owned()))
            }),
        )
        .expect("the open window must admit a recording");
    let failed = spine
        .submit(QueueKind::Direct, vec![Item::Lists(vec![failing])])
        .expect("the failing recording must still be accepted");
    match failed.wait(WAIT) {
        Err(GpuError::Record(message)) => assert!(
            message.contains("intentional managed failure"),
            "the local failure must carry its own message: {message}"
        ),
        other => panic!("a local managed recording failure must surface, got {other:?}"),
    }
    table.close(id2, &spine);
    wait_for_unpinned(&memory, va2);
    assert_eq!(
        memory
            .events()
            .into_iter()
            .filter(|(_, at)| *at == va2)
            .collect::<Vec<_>>(),
        vec![(Event::Pinned, va2), (Event::Unpinned, va2)],
        "a locally failed recording must release its window after the worker is done"
    );

    // A rejected enqueue releases the window and consumes no private fence value.
    let va3 = memory.alloc_whole(MIB).expect("a whole allocation");
    let id3 = table.open(va3, MIB).expect("a whole window must open");
    let wrong = table
        .record_window(
            &spine,
            id3,
            QueueKind::Direct,
            Box::new(|_list, _buffer, _gpu_va| Ok(())),
        )
        .expect("the open window must admit a recording");
    match spine.submit(QueueKind::Compute, vec![Item::Lists(vec![wrong])]) {
        Err(GpuError::QueueMismatch {
            recorded,
            requested,
        }) => {
            assert_eq!(recorded, QueueKind::Direct);
            assert_eq!(requested, QueueKind::Compute);
        }
        Err(other) => panic!("a managed recording on the wrong queue must be refused: {other:?}"),
        Ok(_) => panic!("a managed recording on the wrong queue must not be accepted"),
    }
    let next = spine
        .submit(QueueKind::Compute, vec![Item::OnComplete(Box::new(|| {}))])
        .expect("the next valid submission must be accepted");
    assert_eq!(
        next.id().value,
        1,
        "a rejected enqueue must not consume a private fence value"
    );
    next.wait(WAIT)
        .expect("the next valid submission must complete");
    table.close(id3, &spine);
    wait_for_unpinned(&memory, va3);

    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

/// What a recording job saw of its window as the job was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct JobCleanup {
    pinned: usize,
    heaps_released: usize,
}

/// A recording job that must never run: dropping it is the job cleanup, so it records whether
/// the window's heap and pin were still held at that moment.
struct JobCleanupProbe {
    memory: Arc<TestTitleMemory>,
    releases: Arc<ReleaseLog>,
    va: TitleVa,
    observed: Arc<Mutex<Option<JobCleanup>>>,
}

impl Drop for JobCleanupProbe {
    fn drop(&mut self) {
        let cleanup = JobCleanup {
            pinned: self.memory.pinned_len(),
            heaps_released: self
                .releases
                .count(self.va, GpuObject::Heap, ObjectChange::Released),
        };
        let mut observed = match self.observed.lock() {
            Ok(observed) => observed,
            Err(poisoned) => poisoned.into_inner(),
        };
        *observed = Some(cleanup);
    }
}

/// A recording admitted before its window leaves the table but never delivered to a worker keeps
/// the window through the request's cleanup: the job's own reference holds the buffer's heap and
/// the pin until the job is dropped, even though the request's retirement hold drops first.
#[test]
fn managed_window_job_keeps_the_window_through_request_cleanup() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let releases = Arc::new(ReleaseLog::default());
    let ordered: Arc<dyn TitleMemory> = Arc::new(OrderingMemory {
        inner: Arc::clone(&memory),
        releases: Arc::clone(&releases),
    });
    let va = memory.alloc_whole(MIB).expect("a whole allocation");
    let table = WindowTable::new(&dev, ordered, WindowPolicy::SHIPPING);
    let observer: Arc<dyn ReleaseObserver> = Arc::clone(&releases) as Arc<dyn ReleaseObserver>;
    table.observe_releases_for_test(observer);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");
    let id = table.open(va, MIB).expect("a whole window must open");

    // The recorder accepts no further work, so the admitted request below is dropped by the
    // enqueue exactly as a request that never reaches a worker is.
    spine.recorder().disconnect_jobs_for_test();

    let observed = Arc::new(Mutex::new(None));
    let job_memory = Arc::clone(&memory);
    let job_releases = Arc::clone(&releases);
    let job_observed = Arc::clone(&observed);
    let _undelivered = std::thread::scope(|scope| {
        let table = &table;
        let spine = &spine;
        let (admitted, admitted_rx) = mpsc::channel();
        let (resume, resume_rx) = mpsc::channel::<()>();
        // Dropping this guard releases the pause if an assertion below fails, so the scope's join
        // cannot wait out the pause's timeout.
        let resume = ReleaseOnDrop(resume);
        table.pause_next_admission_for_test(Box::new(move || {
            let _ = admitted.send(());
            let _ = resume_rx.recv_timeout(WAIT);
        }));
        let recording = scope.spawn(move || {
            let probe = JobCleanupProbe {
                memory: job_memory,
                releases: job_releases,
                va,
                observed: job_observed,
            };
            table
                .record_window(
                    spine,
                    id,
                    QueueKind::Direct,
                    Box::new(move |_list, _buffer, _gpu_va| {
                        // The recorder is disconnected, so this job never runs; moving the probe
                        // into it leaves the request's drop as the probe's only cleanup.
                        drop(probe);
                        Ok(())
                    }),
                )
                .expect("the open window must admit a recording")
        });
        admitted_rx
            .recv_timeout(WAIT)
            .expect("the admission must pause before its request is queued");
        // `close_without_spine_for_test` is the synchronous close its precondition allows: no
        // queue work can reach this window because the recorder is disconnected and this request
        // is still paused before its enqueue.
        table.close_without_spine_for_test(id);
        assert_eq!(
            memory.pinned_len(),
            1,
            "the in-progress admission must hold the window after the table releases it"
        );
        assert_eq!(
            releases.count(va, GpuObject::Heap, ObjectChange::Released),
            0,
            "the in-progress admission must hold the window's heap"
        );
        drop(resume);
        recording
            .join()
            .expect("the recording thread must not panic")
    });

    let cleanup = observed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
        .expect("the never-run job must have been dropped");
    assert_eq!(
        cleanup,
        JobCleanup {
            pinned: 1,
            heaps_released: 0,
        },
        "the window must stay alive until its job is dropped"
    );
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va), (Event::Unpinned, va)],
        "the window must release once its job cleanup is done"
    );
    assert_eq!(
        releases.count(va, GpuObject::Heap, ObjectChange::Created),
        1,
        "the window must have opened one heap"
    );
    // `Window::drop` releases the buffer before the heap and the job captured no clone, so this
    // is the buffer→heap half of the teardown order; `OrderingMemory` checks the heap→pin half.
    assert_eq!(
        releases.count(va, GpuObject::Heap, ObjectChange::Released),
        1,
        "the heap must be released after the job and before the range"
    );
    assert_eq!(
        releases.violations(),
        Vec::<String>::new(),
        "every GPU object must be released before its range"
    );

    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

/// A recording may only submit to the spine whose recorder admitted it, and a window may only
/// admit recordings made on its own device.
#[test]
fn managed_window_rejects_foreign_spine() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let va = memory.alloc_whole(MIB).expect("a whole allocation");
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let first = Spine::new(&dev, SpineConfig::default()).expect("the first spine must start");
    let second = Spine::new(&dev, SpineConfig::default()).expect("the second spine must start");
    let id = table.open(va, MIB).expect("a whole window must open");

    let foreign = table
        .record_window(
            &first,
            id,
            QueueKind::Direct,
            Box::new(|_list, _buffer, _gpu_va| Ok(())),
        )
        .expect("the open window must admit a recording");
    match second.submit(QueueKind::Direct, vec![Item::Lists(vec![foreign])]) {
        Err(GpuError::WindowRecordingMismatch) => {}
        Err(other) => panic!("a foreign spine must refuse the recording, got {other:?}"),
        Ok(_) => panic!("a foreign spine must not accept another spine's recording"),
    }
    assert_eq!(
        second.completed()[QueueKind::Direct as usize],
        0,
        "a foreign recording must never reach the queue"
    );
    let accepted = second
        .submit(QueueKind::Direct, vec![Item::OnComplete(Box::new(|| {}))])
        .expect("the second spine must still accept its own submissions");
    assert_eq!(
        accepted.id().value,
        1,
        "a foreign recording must not consume a private fence value"
    );
    accepted
        .wait(WAIT)
        .expect("the second spine's own submission must complete");

    // A list that is both wrong-kind and foreign reports its queue mismatch.
    let both = table
        .record_window(
            &first,
            id,
            QueueKind::Compute,
            Box::new(|_list, _buffer, _gpu_va| Ok(())),
        )
        .expect("the open window must admit a recording");
    match second.submit(QueueKind::Direct, vec![Item::Lists(vec![both])]) {
        Err(GpuError::QueueMismatch {
            recorded,
            requested,
        }) => {
            assert_eq!(recorded, QueueKind::Compute);
            assert_eq!(requested, QueueKind::Direct);
        }
        Err(other) => panic!("a wrong-kind foreign list must report QueueMismatch, got {other:?}"),
        Ok(_) => panic!("a wrong-kind foreign list must not be accepted"),
    }

    // A distinct device object refuses the recording before its job or worker runs. The D3D12
    // runtime hands back the same device object for every creation on one adapter, so the probe
    // needs another adapter: WARP is always present, and hardware is probed for a WARP device. A
    // machine with only one adapter cannot exercise this branch.
    let candidates = [
        create_device(TestAdapter::Warp),
        create_device(TestAdapter::Hardware),
    ];
    if let Some(other_device) = candidates
        .into_iter()
        .flatten()
        .find(|candidate| candidate.device.as_raw() != dev.device.as_raw())
    {
        let other_spine = Spine::new(&other_device, SpineConfig::default())
            .expect("the second device's spine must start");
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        match table.record_window(
            &other_spine,
            id,
            QueueKind::Direct,
            Box::new(move |_list, _buffer, _gpu_va| {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        ) {
            Err(GpuError::WindowRecordingMismatch) => {}
            Err(other) => panic!("a foreign device must refuse the recording, got {other:?}"),
            Ok(_) => panic!("a window on another device must not admit a recording"),
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a device mismatch must be refused before its job runs"
        );
    }

    table.close(id, &first);
    wait_for_unpinned(&memory, va);

    drop(first);
    drop(second);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

/// A fatal spine retains a window whose accepted work may still run, even after the spine and
/// table are dropped. The deliberate leak is process-local: the retained window keeps the
/// provider alive, so its debug-build drop check never observes the pin.
#[test]
fn managed_window_retains_pin_on_fatal() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let va = memory.alloc_whole(MIB).expect("a whole allocation");
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");
    let gate = TitleFence::new(&dev).expect("the title fence must be created");
    let id = table.open(va, MIB).expect("a whole window must open");
    let recording = table
        .record_window(
            &spine,
            id,
            QueueKind::Direct,
            Box::new(|_list, _buffer, _gpu_va| Ok(())),
        )
        .expect("the open window must admit a recording");
    spine
        .submit(
            QueueKind::Direct,
            vec![Item::Wait(gate.clone(), 1), Item::Lists(vec![recording])],
        )
        .expect("the pending window work must be accepted");
    spine.end_frame();

    std::thread::scope(|scope| {
        let _removal = InjectRemovalOnDrop(&spine);
        let waiter = scope.spawn(|| spine.wait_frames_ahead(0));
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !waiter.is_finished(),
            "the accepted window work must be pending on its title fence"
        );
        spine.inject_device_removed();
        match waiter.join().expect("the frame waiter must not panic") {
            Err(GpuError::DeviceRemoved(_)) => {}
            other => panic!("the removal must fail the frame waiter, got {other:?}"),
        }
    });

    table.close(id, &spine);
    drop(spine);
    drop(table);
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va)],
        "a fatal spine must retain a window whose GPU work may still run"
    );
    assert_eq!(memory.pinned_len(), 1, "the retained window keeps its pin");
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
    std::mem::forget(memory);
}

/// A locally failed list leaves the valid list and the title signal intact, keeps the valid
/// window through its private fence, and an unwind after dispatch retains ownership that had
/// already entered retirement. The deliberate leak is process-local.
#[test]
fn managed_window_retains_pin_on_mixed_failure() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    // One record worker makes the pool traffic deterministic, so the unwound submission's pair
    // can be told apart from the pairs earlier recordings returned.
    let spine = Spine::new(
        &dev,
        SpineConfig {
            record_workers: 1,
            ..SpineConfig::default()
        },
    )
    .expect("the spine must start");
    let gate = TitleFence::new(&dev).expect("the title fence must be created");
    let title = TitleFence::new(&dev).expect("the title signal fence must be created");
    let upload = upload_of(&dev, &pattern());

    let va = memory.alloc_whole(MIB).expect("a whole allocation");
    let id = table.open(va, MIB).expect("a whole window must open");
    let failed = table
        .record_window(
            &spine,
            id,
            QueueKind::Direct,
            Box::new(|_list, _buffer, _gpu_va| {
                Err(GpuError::Record("intentional mixed failure".to_owned()))
            }),
        )
        .expect("the open window must admit a failing recording");
    let job_upload = upload.clone();
    let valid = table
        .record_window(
            &spine,
            id,
            QueueKind::Direct,
            Box::new(move |list, buffer, _gpu_va| {
                // SAFETY: the list is recording, `buffer` is the window's live placed buffer,
                // and `job_upload` is a live upload buffer the test keeps until the fence below.
                unsafe { list.CopyBufferRegion(buffer, 0, &job_upload, 0, COPY_BYTES as u64) };
                Ok(())
            }),
        )
        .expect("the open window must admit a valid recording");
    let ticket = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Wait(gate.clone(), 1),
                Item::Lists(vec![failed]),
                Item::Lists(vec![valid]),
                Item::Signal(title.clone(), 1),
            ],
        )
        .expect("the mixed submission must be accepted");
    let submitted = ticket.id();
    let mut release_gate = SignalTitleOnDrop::new(&spine, gate, 1);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        spine.completed()[QueueKind::Direct as usize],
        0,
        "the mixed submission must still be blocked on its title fence"
    );
    table.close(id, &spine);
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va)],
        "the valid list must keep its window through the private fence"
    );

    release_gate.release();
    drop(release_gate);
    match ticket.wait(WAIT) {
        Err(GpuError::Record(message)) => assert!(
            message.contains("intentional mixed failure"),
            "the mixed submission must report its recording failure: {message}"
        ),
        other => panic!("a mixed submission must report its recording failure, got {other:?}"),
    }
    wait_for_values(&spine, &[submitted]);
    wait_for_unpinned(&memory, va);
    assert_eq!(
        title.completed(),
        1,
        "the title signal after the valid list must still run"
    );
    assert_eq!(
        title_bytes(va, COPY_BYTES),
        pattern(),
        "the valid list must still perform its copy"
    );
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va), (Event::Unpinned, va)],
        "the valid list's window must release once its private fence passes"
    );

    // An unwind after the lists are dispatched must find the window already in retirement: the
    // window is closed first, so the allocator's keepalive is the only reference left.
    let va2 = memory.alloc_whole(MIB).expect("a whole allocation");
    let id2 = table.open(va2, MIB).expect("a whole window must open");
    // The job parks after its allocator has left the pool, so `baseline` is the settled count
    // with the unwinding recording's pair already out. That pair must never come back.
    let (started, started_rx) = mpsc::channel();
    let (gate_tx, gate_rx) = mpsc::channel();
    let release = ReleaseOnDrop(gate_tx);
    let unwound = table
        .record_window(
            &spine,
            id2,
            QueueKind::Direct,
            Box::new(move |_list, _buffer, _gpu_va| {
                let _ = started.send(());
                let _ = gate_rx.recv_timeout(WAIT);
                Ok(())
            }),
        )
        .expect("the open window must admit a recording");
    started_rx
        .recv_timeout(WAIT)
        .expect("the unwinding recording must reach its worker");
    let baseline = spine.recorder().free_pairs(QueueKind::Direct);
    drop(release);
    table.close(id2, &spine);
    spine.inject_panic_after_dispatch();
    let _ = spine
        .submit(QueueKind::Direct, vec![Item::Lists(vec![unwound])])
        .expect("the submission must be accepted before the seam fires");
    match wait_for_spine_failure(&spine) {
        GpuError::SpineThread(name) => assert_eq!(name, "emax-gpu-submit"),
        other => panic!("the injected unwind must fail the spine, got {other:?}"),
    }
    assert_eq!(
        spine.recorder().free_pairs(QueueKind::Direct),
        baseline,
        "an unwinding submission must not return its retired allocator"
    );
    drop(spine);
    drop(table);
    assert_eq!(
        memory
            .events()
            .into_iter()
            .filter(|(_, at)| *at == va2)
            .collect::<Vec<_>>(),
        vec![(Event::Pinned, va2)],
        "an unwind after dispatch must retain the window it had already retired"
    );
    assert_eq!(memory.pinned_len(), 1, "the unwound window keeps its pin");
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
    std::mem::forget(memory);
}

/// A closing window counts against the window cap and keeps its range reserved until its last
/// reference releases it.
#[test]
fn managed_window_counts_closing_entries_until_release() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");

    let mut ids = Vec::with_capacity(MAX_WINDOWS);
    let mut vas = Vec::with_capacity(MAX_WINDOWS);
    for _ in 0..MAX_WINDOWS {
        let va = memory
            .alloc_whole(GRANULARITY)
            .expect("a whole 64 KiB allocation");
        ids.push(
            table
                .open(va, GRANULARITY)
                .expect("a whole 64 KiB window must open"),
        );
        vas.push(va);
    }

    // A managed recording keeps its window's last reference alive past close, so the closing
    // tombstone must count towards the cap and keep the range reserved.
    let (started, started_rx) = mpsc::channel();
    let (gate_tx, gate_rx) = mpsc::channel();
    let release = ReleaseOnDrop(gate_tx);
    let held = table
        .record_window(
            &spine,
            ids[0],
            QueueKind::Copy,
            Box::new(move |_list, _buffer, _gpu_va| {
                let _ = started.send(());
                let _ = gate_rx.recv_timeout(WAIT);
                Ok(())
            }),
        )
        .expect("the open window must admit a recording");
    started_rx
        .recv_timeout(WAIT)
        .expect("the recording must reach its worker");
    table.close(ids[0], &spine);
    drop(release);
    assert!(
        table.buffer(ids[0]).is_none(),
        "a closed window is gone from discovery"
    );

    let extra = memory
        .alloc_whole(GRANULARITY)
        .expect("a whole 64 KiB allocation");
    assert!(
        matches!(
            table.open(extra, GRANULARITY),
            Err(GpuError::TooManyWindows)
        ),
        "a closing window must count against the window cap"
    );
    assert!(
        matches!(
            table.open(vas[0], GRANULARITY),
            Err(GpuError::WindowOverlap { va: overlap }) if overlap == vas[0].get()
        ),
        "a closing range must stay reserved until its last reference releases it"
    );

    drop(held);
    wait_for_unpinned(&memory, vas[0]);
    let deadline = Instant::now() + WAIT;
    let reopened = loop {
        match table.open(vas[0], GRANULARITY) {
            Ok(id) => break id,
            Err(GpuError::WindowOverlap { .. }) => {
                assert!(Instant::now() < deadline, "a released range must reopen");
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(err) => panic!("a released range must reopen: {err:?}"),
        }
    };

    assert!(
        table.buffer(reopened).is_some(),
        "the reopened window must be open before the close"
    );
    table.close_all(&spine);
    for va in &vas {
        wait_for_unpinned(&memory, *va);
    }
    wait_for_unpins(&memory, vas[0], 2);
    assert!(
        table.translate(vas[0], 4096).is_none(),
        "the reopened window must be closed with the rest"
    );

    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}
