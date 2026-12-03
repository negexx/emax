//! Strides on the 4 GiB boundary: alignment, adoption as whole windows, and off-thread opens.

#![allow(clippy::expect_used)]

use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use emax_core::TitleVa;
use emax_core::switches::TestAdapter;
use emax_gpu::memory::{
    BufferLease, Event, STRIDE, TestTitleMemory, TitleMemory, TitleRange, WindowPolicy,
    WindowTable, reserve_strides,
};
use emax_gpu::submit::{Spine, SpineConfig};
use emax_gpu::{GpuDevice, create_device};
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_FENCE_FLAG_NONE,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_READBACK,
    D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
    D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATES, D3D12_RESOURCE_TRANSITION_BARRIER,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue,
    ID3D12Fence, ID3D12GraphicsCommandList, ID3D12PipelineState, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, PCWSTR};

const MIB: u64 = 1 << 20;
const TEST_WINDOW_BYTES: u64 = 256 * MIB;
const COPY_BYTES: usize = 1 << 20;
const COPY_OFFSET: u64 = 64 << 10;
const FENCE_WAIT_MS: u32 = 10_000;

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

/// Waits until the completion thread has dropped the window and run its release.
fn wait_for_unpinned(memory: &TestTitleMemory, va: TitleVa) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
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
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The copy check's pattern: byte `i` is `(i * 31 + 7) as u8`.
fn pattern() -> Vec<u8> {
    (0..COPY_BYTES)
        .map(|index| (index * 31 + 7) as u8)
        .collect()
}

/// The bytes the CPU sees at `va`, through the title's own view of its memory.
fn title_bytes(va: TitleVa, len: usize) -> Vec<u8> {
    // SAFETY: `va` lies inside memory the test double adopted and kept mapped for the whole
    // test, and every call happens after the fence that covers the GPU writes to it.
    unsafe { std::slice::from_raw_parts(va.get() as usize as *const u8, len) }.to_vec()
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

/// Task 2's copy oracle: copies the pattern into `dest` at `dest_offset` and back out through
/// a readback buffer, waiting for a fence, and returns what the readback buffer holds.
fn gpu_copy(dev: &GpuDevice, dest: &ID3D12Resource, dest_offset: u64) -> Vec<u8> {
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
    // SAFETY: the list is closed and its resources and allocator are live; the GPU finishes (the
    // wait below) before this function returns.
    unsafe { queue.ExecuteCommandLists(&[Some(command_list)]) };
    // SAFETY: `queue` and `fence` are live.
    unsafe { queue.Signal(&fence, 1) }.expect("the queue must signal");
    // SAFETY: `event` is a valid event handle owned here.
    let wait = unsafe { WaitForSingleObject(event, FENCE_WAIT_MS) };
    // SAFETY: `event` is the handle created above and is closed only here.
    let _ = unsafe { CloseHandle(event) };
    assert_eq!(wait, WAIT_OBJECT_0, "the copy must finish");

    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
    unsafe { readback.Map(0, None, Some(&mut mapped)) }.expect("a readback buffer must map");
    // SAFETY: Map succeeded, so `mapped` points at `bytes` readable bytes that stay mapped until
    // the Unmap below.
    let out = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), COPY_BYTES) }.to_vec();
    // SAFETY: the buffer is mapped (above) and the slice is not used past this point.
    unsafe { readback.Unmap(0, None) };
    out
}

/// Runs `f` with the window's buffer. A lease only lends its resource, so the test adapter
/// captures the result here instead of letting it out of [`BufferLease::with_resource`].
fn with_buffer<T>(buffer: &BufferLease, f: impl FnOnce(&ID3D12Resource) -> T) -> T {
    let mut out = None;
    buffer.with_resource(|resource| out = Some(f(resource)));
    out.expect("a lease lends its buffer once")
}

/// A [`TitleMemory`] whose `try_pin` parks until the test releases it, so the test can prove
/// that `open_async` returned before the open completed.
struct GatedMemory {
    inner: Arc<TestTitleMemory>,
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

// SAFETY: the wrapper delegates every acquire and release to `TestTitleMemory` without adding
// a path of its own, so it keeps the double's contract: the pin is recorded under the double's
// lock before this call returns, and this wrapper's `unpin` is the only release it arms.
unsafe impl TitleMemory for GatedMemory {
    fn try_pin(&self, va: TitleVa, len: u64) -> Option<TitleRange> {
        let _ = self.entered.send(());
        match self.release.lock() {
            Ok(release) => {
                let _ = release.recv_timeout(Duration::from_secs(10));
            }
            Err(poisoned) => {
                let _ = poisoned.into_inner().recv_timeout(Duration::from_secs(10));
            }
        }
        self.inner.try_pin(va, len)
    }

    unsafe fn unpin(&self, range: &TitleRange) {
        // SAFETY: `range` came from this wrapper's `try_pin`, which delegates the acquire to
        // `inner`, and this is its one release; the wrapper adds no other acquire or release.
        unsafe { self.inner.unpin(range) };
    }
}

#[test]
fn strides_are_aligned_and_open_whole() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");

    let strides = reserve_strides(2, TEST_WINDOW_BYTES).expect("two free strides");
    assert_eq!(strides.len(), 2);
    assert_eq!(
        strides[0].base() % STRIDE,
        0,
        "a stride starts on a 4 GiB boundary"
    );
    assert!(
        strides[0].base() >= 16 << 30,
        "strides start at 16 GiB or above"
    );
    assert_eq!(
        strides[1].base(),
        strides[0].base() + STRIDE,
        "strides are one 4 GiB stride apart"
    );
    for stride in &strides {
        assert_eq!(stride.window_bytes(), TEST_WINDOW_BYTES);
    }

    let first_base = strides[0].base();
    let second_base = strides[1].base();
    let memory = Arc::new(TestTitleMemory::new());
    for stride in strides {
        memory.adopt_stride(stride);
    }
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");

    let first = table
        .open_async(TitleVa::new(first_base), TEST_WINDOW_BYTES)
        .wait()
        .expect("the first stride must open as a whole window");
    let second = table
        .open_async(TitleVa::new(second_base), TEST_WINDOW_BYTES)
        .wait()
        .expect("the second stride must open as a whole window");

    let buffer = table
        .buffer(second)
        .expect("the second window must have a buffer");
    let readback = with_buffer(&buffer, |resource| gpu_copy(&dev, resource, COPY_OFFSET));
    assert_eq!(readback, pattern(), "the readback must hold the pattern");
    assert_eq!(
        title_bytes(TitleVa::new(second_base + COPY_OFFSET), COPY_BYTES),
        pattern(),
        "the stride's own memory must hold the pattern"
    );

    // The lease keeps its window's range pinned, so it is dropped before either window closes.
    drop(buffer);
    table.close(first, &spine);
    table.close(second, &spine);
    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn an_adopted_stride_stays_alive_after_the_callers_handle_is_gone() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let strides = reserve_strides(1, TEST_WINDOW_BYTES).expect("a free stride");
    let base = strides[0].base();
    let memory = Arc::new(TestTitleMemory::new());
    // The double owns the stride now; the caller's only handle is moved into it.
    for stride in strides {
        memory.adopt_stride(stride);
    }
    let table = WindowTable::new(&dev, memory.clone(), WindowPolicy::SHIPPING);
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");

    let id = table
        .open_async(TitleVa::new(base), TEST_WINDOW_BYTES)
        .wait()
        .expect("the adopted stride must open after its caller handle is gone");
    let buffer = table.buffer(id).expect("the window must have a buffer");
    let readback = with_buffer(&buffer, |resource| gpu_copy(&dev, resource, COPY_OFFSET));
    assert_eq!(
        readback,
        pattern(),
        "the adopted stride's memory must still hold the pattern"
    );

    drop(buffer);
    table.close(id, &spine);
    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn open_async_never_runs_on_the_caller() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let memory = Arc::new(TestTitleMemory::new());
    let va = memory.alloc_whole(MIB).expect("a whole allocation");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let table = WindowTable::new(
        &dev,
        Arc::new(GatedMemory {
            inner: memory.clone(),
            entered: entered_tx,
            release: Mutex::new(release_rx),
        }),
        WindowPolicy::SHIPPING,
    );
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");

    let ticket = table.open_async(va, MIB);
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("open_async must return before the worker reaches the acquire");
    assert_eq!(
        table.translate(va, 4096),
        None,
        "the table must stay usable while an open is in flight"
    );
    release_tx
        .send(())
        .expect("the worker must be parked in the acquire");
    let (result, thread) = ticket.wait_with_thread_name();
    let id = result.expect("the async open must succeed");
    assert_eq!(
        thread.as_deref(),
        Some("emax-gpu-open"),
        "the open must run on the emax-gpu-open worker"
    );

    table.close(id, &spine);
    wait_for_unpinned(&memory, va);
    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, va), (Event::Unpinned, va)],
        "the worker's open must pin and the close must unpin"
    );

    drop(spine);
    drop(table);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}
