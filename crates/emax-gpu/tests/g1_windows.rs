//! In-place windows over title memory: opening each backing kind, translation and teardown.

#![allow(clippy::expect_used)]

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::time::{Duration, Instant};

use emax_core::switches::TestAdapter;
use emax_gpu::memory::{
    Backing, Event, MAX_WINDOW_BYTES, MAX_WINDOWS, TestTitleMemory, WindowKind, WindowPolicy,
    WindowTable,
};
use emax_gpu::ownership::QueueKind;
use emax_gpu::submit::{Item, Spine, SpineConfig, TitleFence};
use emax_gpu::{GpuDevice, GpuError, create_device};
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
fn title_bytes(va: u64, len: usize) -> Vec<u8> {
    // SAFETY: `va` lies inside memory the test double allocated and keeps mapped for the whole
    // test, and every call happens after the fence that covers the GPU writes to it.
    unsafe { std::slice::from_raw_parts(va as usize as *const u8, len) }.to_vec()
}

/// Waits until the completion thread has dropped the window and run its `unpinned`.
fn wait_for_unpinned(memory: &TestTitleMemory, va: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !memory
        .events()
        .iter()
        .any(|(event, at)| *event == Event::Unpinned && *at == va)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the window at {va:#x} must unpin"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// Waits until `va` has been unpinned `times` times, so a reopened range is not mistaken for
/// an earlier window's event.
fn wait_for_unpins(memory: &TestTitleMemory, va: u64, times: usize) {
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
            "the window at {va:#x} must unpin {times} times"
        );
        std::thread::sleep(Duration::from_millis(2));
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

/// Copies the pattern into `dest` at `dest_offset` and back out through a readback buffer,
/// waiting for a fence, and returns what the readback buffer holds. `dest` must be in the
/// `COMMON` state, as a window's buffer is created.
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

    let readback = gpu_copy(&dev, &buffer, COPY_OFFSET);
    assert_eq!(readback, pattern(), "the readback must hold the pattern");
    assert_eq!(
        title_bytes(va + COPY_OFFSET, COPY_BYTES),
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
    let id = table
        .open(va, TEST_WINDOW_BYTES)
        .expect("a whole window must open");
    let buffer = table.buffer(id).expect("the window must have a buffer");
    // SAFETY: the buffer is live; the call only reads its GPU virtual address.
    let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };

    assert_eq!(table.translate(va, 4096), Some(gpu_va));
    assert_eq!(
        table.translate(va + TEST_WINDOW_BYTES - 4096, 4096),
        Some(gpu_va + TEST_WINDOW_BYTES - 4096)
    );
    assert_eq!(
        table.translate(va + TEST_WINDOW_BYTES - 4096, 8192),
        None,
        "a range straddling the window's end is outside it"
    );
    assert_eq!(
        table.translate(va - GRANULARITY, 4096),
        None,
        "a range before the window is outside it"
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
    assert!(
        memory.events().is_empty(),
        "a refused window must never pin its range: {:?}",
        memory.events()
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
            let readback = gpu_copy(&dev, &buffer, COPY_OFFSET);
            assert_eq!(
                readback,
                pattern(),
                "the part's readback must hold the pattern"
            );
            assert_eq!(
                title_bytes(part + COPY_OFFSET, COPY_BYTES),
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
            let readback = gpu_copy(&dev, &buffer, COPY_OFFSET);
            assert_eq!(
                readback,
                pattern(),
                "the section's readback must hold the pattern"
            );
            assert_eq!(
                title_bytes(section + COPY_OFFSET, COPY_BYTES),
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
            table.open(u64::MAX - 65535, 131_072),
            Err(GpuError::BadRange { .. })
        ),
        "a range that overflows the address space must be refused"
    );
    assert!(
        matches!(
            table.open(whole + 4096, GRANULARITY),
            Err(GpuError::BadRange { .. })
        ),
        "a misaligned va must be refused"
    );
    assert!(
        matches!(
            table.open(GRANULARITY, MAX_WINDOW_BYTES + GRANULARITY),
            Err(GpuError::BadRange { .. })
        ),
        "a range over the maximum window size must be refused"
    );

    let id = table.open(whole, MIB).expect("a whole window must open");
    assert!(
        matches!(
            table.open(whole + GRANULARITY, GRANULARITY),
            Err(GpuError::WindowOverlap { .. })
        ),
        "a range overlapping an open window must be refused"
    );
    table.close(id, &spine);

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
            memory.lie_next(Backing::WholeAllocation);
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
        "a failed open must pin and then unpin its range"
    );

    drop(table);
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
        .expect("the blocked submission must be accepted");
    table.close(id, &spine);

    assert!(
        matches!(
            table.open(va, MIB),
            Err(GpuError::WindowOverlap { va: overlap }) if overlap == va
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
        .expect("the signal must be accepted");
    wait_for_values(&spine, &[blocked, signal]);
    wait_for_unpinned(&memory, va);

    // The closing range is removed immediately after the window's `unpinned`; give that a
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
