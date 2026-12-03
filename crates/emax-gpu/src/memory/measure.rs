//! The G1 measurements the user runs on the card, as `(key, value)` pairs so one JSON writer
//! serves every subcommand.
//!
//! Each routine reports what it measured and why something was left out; a home the adapter or
//! runtime refuses is a text reason, never a fabricated number. `section_view` is opt-in because
//! it can lose commit until reboot (ADR 0003); its cross-process `commit_lost_bytes` meter is a
//! `--commit` child of this process, as the probes do it.
//!
//! The routines run on the device the caller passes. The example creates that device without
//! the debug layer where a validation layer would distort a measurement (`aligned_window`'s
//! open time, `home_bandwidth`), and with it where an HRESULT is the result.

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::Win32::Foundation::{
    CloseHandle, E_POINTER, HANDLE, INVALID_HANDLE_VALUE, S_OK, WAIT_OBJECT_0,
};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
    D3D12_FEATURE_D3D12_OPTIONS16, D3D12_FEATURE_DATA_D3D12_OPTIONS16, D3D12_FENCE_FLAG_NONE,
    D3D12_HEAP_DESC, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE,
    D3D12_HEAP_TYPE_CUSTOM, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_GPU_UPLOAD,
    D3D12_HEAP_TYPE_READBACK, D3D12_HEAP_TYPE_UPLOAD, D3D12_MEMORY_POOL_L0, D3D12_QUERY_HEAP_DESC,
    D3D12_QUERY_HEAP_TYPE_TIMESTAMP, D3D12_QUERY_TYPE_TIMESTAMP, D3D12_RANGE, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
    D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_FLAGS, D3D12_RESOURCE_STATE_COMMON,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATES,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue,
    ID3D12Device, ID3D12Device3, ID3D12Device13, ID3D12Fence, ID3D12GraphicsCommandList,
    ID3D12Heap, ID3D12PipelineState, ID3D12QueryHeap, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    MapViewOfFile3, PAGE_PROTECTION_FLAGS, PAGE_READWRITE, SEC_COMMIT, SEC_RESERVE,
    UnmapViewOfFile, VIRTUAL_ALLOCATION_TYPE, VirtualAlloc,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::{Error, HRESULT, Interface, PCWSTR};

use emax_core::TitleVa;

use super::stride::{check_headroom, reserve_strides};
use super::{TestTitleMemory, TitleMemory, WindowPolicy, WindowTable};
use crate::device::{GpuDevice, OwnedEvent};
use crate::error::GpuError;
use crate::probe::context::commit_headroom;
use crate::probe::{CommitStatus, commit_status, hresult_hex};
use crate::submit::{Spine, SpineConfig, submit_latency_workload};

pub type Measurements = Vec<(String, Value)>;

/// A failed GPU step. `gpu_busy` is set when the work had already been submitted and may still
/// be running, so the caller must leak, never free, everything that work could still touch.
struct GpuStepFailure {
    error: GpuError,
    gpu_busy: bool,
}

impl GpuStepFailure {
    fn busy(error: GpuError) -> Self {
        Self {
            error,
            gpu_busy: true,
        }
    }
}

impl From<GpuError> for GpuStepFailure {
    fn from(error: GpuError) -> Self {
        Self {
            error,
            gpu_busy: false,
        }
    }
}

const MIB: u64 = 1 << 20;
/// The size `from_address_rules` and `section_view` allocate, as the spec's table fixes it.
const TRIAL_BYTES: u64 = 256 * MIB;
/// The copy `aligned_window` verifies at the start of its allocation.
const WINDOW_COPY_BYTES: u64 = 64 * MIB;
/// One bandwidth sample: the spec's 256 MiB.
const BANDWIDTH_BYTES: u64 = 256 * MIB;
/// Timed runs per home and direction; median and min are reported over them.
const BANDWIDTH_RUNS: usize = 5;
/// The G1 gate's submission count, so the example and the gate measure the same workload.
const SUBMIT_SUBMISSIONS: usize = 10_000;
const COPY_WAIT_MS: u32 = 10_000;
const SETTLE_POLLS: u32 = 10;
const SETTLE_PAUSE: Duration = Duration::from_millis(100);

/// Whether `…FromAddress` takes only the base of a whole allocation, whether `…FromAddress1`
/// takes a committed part, and whether `ID3D12Device13` is present.
#[doc(hidden)]
pub fn from_address_rules(dev: &GpuDevice) -> Result<Measurements, GpuError> {
    let memory = TestTitleMemory::new();
    let mut m = Measurements::new();

    let device13 = dev.device.cast::<ID3D12Device13>();
    push(&mut m, "device13", device13.is_ok());

    check_headroom(TRIAL_BYTES, commit_headroom())?;
    let whole = memory.alloc_whole(TRIAL_BYTES)?;
    let device3 = dev.device.cast::<ID3D12Device3>();
    let whole_ok = match &device3 {
        Ok(device3) => match open_from_address(device3, whole.get()) {
            Ok(heap) => {
                drop(heap);
                true
            }
            Err(error) => {
                push(&mut m, "whole_hresult", hresult_hex(error.code().0));
                false
            }
        },
        Err(_) => {
            push(&mut m, "whole_hresult", "ID3D12Device3 unavailable");
            false
        }
    };
    push(&mut m, "whole_ok", whole_ok);

    // A non-base address inside the same allocation: ADR 0003 says this is refused, and the
    // measurement is the refusal's code.
    let non_base_hresult = match &device3 {
        Ok(device3) => match open_from_address(device3, whole.get() + 0x1_0000) {
            Ok(heap) => {
                drop(heap);
                "opened (unexpected)".to_owned()
            }
            Err(error) => hresult_hex(error.code().0),
        },
        Err(_) => hresult_hex(GpuError::Unsupported("ID3D12Device3").hresult()),
    };
    push(&mut m, "non_base_hresult", non_base_hresult);
    // The deliberate refusal is logged by the debug layer as an error. It is this measurement's
    // expected result, not something the caller's own checks should have to filter out.
    clear_expected_messages(dev)?;

    // The whole allocation above is still live, so the part's allocation is the whole 512 MiB.
    check_headroom(2 * TRIAL_BYTES, commit_headroom())?;
    let (_, part) = memory.alloc_with_part(2 * TRIAL_BYTES, TRIAL_BYTES, TRIAL_BYTES)?;
    match &device13 {
        Ok(device13) => match open_from_address1(device13, part.get(), TRIAL_BYTES) {
            Ok(heap) => {
                drop(heap);
                push(&mut m, "part_ok", true);
            }
            Err(error) => {
                push(&mut m, "part_ok", false);
                push(&mut m, "part_hresult", hresult_hex(error.code().0));
                // A refused part is the measurement, not something the caller's own checks
                // should have to filter out of the debug layer's queue.
                clear_expected_messages(dev)?;
            }
        },
        Err(_) => {
            push(&mut m, "part_ok", false);
            push(
                &mut m,
                "part_hresult",
                hresult_hex(GpuError::Unsupported("ID3D12Device13").hresult()),
            );
        }
    }

    // The heaps are released; let the runtime let go of their pages before the double frees the
    // allocations, as the probes' `OpenHeap` teardown does.
    dev.fence_round_trip()?;
    Ok(m)
}

/// Whether a section view can stand under a heap and how much commit it costs.
///
/// Without `consent` nothing is allocated. With it, the two sections' `TRIAL_BYTES` are checked
/// against the commit margin before the first is made, because the routine can lose up to
/// 512 MiB of commit until reboot if the runtime leaks the section (ADR 0003); only the user
/// runs this.
///
/// A failure after a section is open leaves that section mapped: the process should exit, and
/// the commit the mapping leaves behind is exactly what the run is measuring.
#[doc(hidden)]
pub fn section_view(dev: &GpuDevice, consent: bool) -> Result<Measurements, GpuError> {
    if !consent {
        return Err(GpuError::Unsupported("--accept-commit-loss required"));
    }
    // Both sections commit `TRIAL_BYTES`; the check sits after the consent gate, so a caller
    // that declines loses no memory and a short machine is refused before the first section.
    check_headroom(2 * TRIAL_BYTES, commit_headroom())?;

    let meter_before = cross_process_commit();
    let before = commit_status().map(|status| status.total_bytes);
    let mut committed = open_section(dev, true)?;
    let mut reserved = open_section(dev, false)?;
    let open = commit_status().map(|status| status.total_bytes);

    let sec_commit_ok = committed.heap.is_some();
    let sec_reserve_ok = reserved.heap.is_some();
    let mut copy_seen = sec_commit_ok || sec_reserve_ok;
    let mut copy_failure = None;
    for trial in [&committed, &reserved] {
        if trial.heap.is_some() {
            match trial.copy_seen(dev) {
                Ok(seen) => copy_seen &= seen,
                Err(failure) => {
                    copy_failure = Some(failure);
                    break;
                }
            }
        }
    }
    if let Some(failure) = copy_failure {
        if failure.gpu_busy {
            // The GPU may still write one of the sections. Each trial owns its heaps, placed
            // buffers, views and section handle, so both are leaked rather than released.
            std::mem::forget((committed, reserved));
        }
        return Err(failure.error);
    }

    // The title's own view is unmapped while the heap stands on G1's second view: the measured
    // assumption is that the pages stay alive for G1 and for the title's next mapping.
    let mut unmapped_any = false;
    let mut title_unmap_ok = true;
    let mut unmap_errors = Vec::new();
    for (kind, trial) in [("commit", &mut committed), ("reserve", &mut reserved)] {
        if trial.heap.is_none() {
            continue;
        }
        unmapped_any = true;
        if let Err(error) = trial.unmap_title() {
            title_unmap_ok = false;
            unmap_errors.push(format!("{kind}: {}", hresult_hex(error.code().0)));
        }
    }
    let title_unmap_ok = unmapped_any && title_unmap_ok;
    let commit_reason = committed.open_reason();
    let reserve_reason = reserved.open_reason();

    committed.release(dev)?;
    reserved.release(dev)?;
    let closed = commit_status().map(|status| status.total_bytes);
    for _ in 0..SETTLE_POLLS {
        std::thread::sleep(SETTLE_PAUSE);
    }
    let settled = commit_status().map(|status| status.total_bytes);
    let meter_after = cross_process_commit();

    let mut m = Measurements::new();
    push(&mut m, "sec_commit_ok", sec_commit_ok);
    push(&mut m, "sec_reserve_ok", sec_reserve_ok);
    push(&mut m, "copy_seen_in_title_view", copy_seen);
    push(&mut m, "title_unmap_while_open_ok", title_unmap_ok);
    if let Some(reason) = commit_reason {
        push(&mut m, "sec_commit_reason", reason);
    }
    if let Some(reason) = reserve_reason {
        push(&mut m, "sec_reserve_reason", reason);
    }
    if !unmap_errors.is_empty() {
        push(
            &mut m,
            "title_unmap_while_open_hresult",
            unmap_errors.join(", "),
        );
    }
    if let Some(total) = before {
        push(&mut m, "commit_total_before_open", total);
    }
    if let Some(total) = open {
        push(&mut m, "commit_total_open", total);
    }
    if let Some(total) = closed {
        push(&mut m, "commit_total_closed", total);
    }
    if let Some(total) = settled {
        push(&mut m, "commit_total_settled", total);
    }
    match (meter_before, meter_after) {
        (Some(before), Some(after)) => {
            // Positive means commit the run left consumed, as `cargo xtask probe` reports it.
            match (
                i64::try_from(before.free_bytes),
                i64::try_from(after.free_bytes),
            ) {
                (Ok(before), Ok(after)) => push(&mut m, "commit_lost_bytes", before - after),
                _ => push(&mut m, "commit_lost_bytes_reason", "the meter overflowed"),
            }
        }
        _ => push(
            &mut m,
            "commit_lost_bytes_reason",
            "the commit meter child did not report",
        ),
    }
    Ok(m)
}

/// Allocates the first free 4 GiB-aligned address at or above 16 GiB, opens the heap there and
/// verifies a copy at its start. Refuses with [`GpuError::BadRange`] a window shorter than the
/// copy it verifies, and with [`GpuError::CommitHeadroom`] rather than allocate when the commit
/// headroom is short.
#[doc(hidden)]
pub fn aligned_window(dev: &GpuDevice, window_bytes: u64) -> Result<Measurements, GpuError> {
    if window_bytes < WINDOW_COPY_BYTES {
        return Err(GpuError::BadRange {
            va: 0,
            len: window_bytes,
            reason: "a window smaller than the copy aligned_window verifies",
        });
    }
    check_headroom(window_bytes, commit_headroom())?;
    let stride = reserve_strides(1, window_bytes)?
        .into_iter()
        .next()
        .ok_or(GpuError::Unsupported("no stride was reserved"))?;
    let base = stride.base();

    let concrete = Arc::new(TestTitleMemory::new());
    concrete.adopt_stride(&stride);
    let memory: Arc<dyn TitleMemory> = concrete.clone();
    let table = WindowTable::new(dev, memory, WindowPolicy::measuring());
    let started = Instant::now();
    let id = table.open(TitleVa::new(base), window_bytes)?;
    let open_ms = started.elapsed().as_secs_f64() * 1000.0;

    let buffer = table
        .buffer(id)
        .ok_or(GpuError::Unsupported("the window has no buffer"))?;
    let mut failure = None;
    buffer.with_resource(|resource| {
        if let Err(err) = gpu_fill(dev, resource, WINDOW_COPY_BYTES) {
            failure = Some(err);
        }
    });
    if let Some(failure) = failure {
        if failure.gpu_busy {
            // The GPU may still be writing the window's first `WINDOW_COPY_BYTES`. The window
            // allocation, the table that pins it, the buffer lease and the title-memory double
            // are leaked rather than released under the running copy.
            std::mem::forget((buffer, table, concrete, stride));
        }
        return Err(failure.error);
    }
    // SAFETY: `window_bytes` is at least `WINDOW_COPY_BYTES` (the guard at the top), `base` is
    // the start of the committed allocation `stride` owns, and the allocation lives until the
    // stride drops at the end of this function; the GPU copy of the first `WINDOW_COPY_BYTES`
    // completed at the fence `gpu_fill` waited for.
    let view = unsafe {
        std::slice::from_raw_parts(base as usize as *const u8, WINDOW_COPY_BYTES as usize)
    };
    let copy_verified = pattern_matches(view);

    drop(buffer);
    // No queue work is in flight: the copy above was fenced before its buffer was released, so
    // the window may be released synchronously (and unpin the stride) before the table drops.
    table.close_without_spine_for_test(id);
    drop(table);
    drop(concrete);
    drop(stride);

    let mut m = Measurements::new();
    push(&mut m, "base", base);
    push(&mut m, "window_bytes", window_bytes);
    push(&mut m, "open_ms", open_ms);
    push(&mut m, "copy_verified", copy_verified);
    Ok(m)
}

/// The GPU copy bandwidth of each home of title memory: read is home → a `DEFAULT` staging
/// buffer, write is the staging buffer → home. Each figure is over [`BANDWIDTH_RUNS`] 256 MiB
/// copies timed with timestamp queries.
#[doc(hidden)]
pub fn home_bandwidth(dev: &GpuDevice) -> Result<Measurements, GpuError> {
    let mut m = Measurements::new();
    push(&mut m, "copy_bytes", BANDWIDTH_BYTES);
    push(&mut m, "runs", BANDWIDTH_RUNS as u64);
    push(&mut m, "read_direction", "home -> DEFAULT staging buffer");
    push(&mut m, "write_direction", "DEFAULT staging buffer -> home");

    check_headroom(BANDWIDTH_BYTES, commit_headroom())?;
    let staging = committed_buffer(
        dev,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_STATE_COMMON,
        BANDWIDTH_BYTES,
    )?;
    let mut lab = BandwidthLab::new(dev)?;

    let memory = TestTitleMemory::new();
    check_headroom(BANDWIDTH_BYTES, commit_headroom())?;
    let va = memory.alloc_whole(BANDWIDTH_BYTES)?;
    let device3 = dev
        .device
        .cast::<ID3D12Device3>()
        .map_err(|_| GpuError::Unsupported("ID3D12Device3"))?;
    let imported_heap = open_from_address(&device3, va.get()).map_err(GpuError::OpenHeap)?;
    let imported = placed_buffer(
        &dev.device,
        &imported_heap,
        BANDWIDTH_BYTES,
        D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
        D3D12_RESOURCE_STATE_COMMON,
    )?;
    push(
        &mut m,
        "imported_home",
        "whole VirtualAlloc allocation, OpenExistingHeapFromAddress",
    );
    if let Err(failure) = measure_home(dev, &mut lab, "imported", &imported, &staging, &mut m) {
        if failure.gpu_busy {
            // The GPU may still copy into or out of the imported allocation: the buffer, the
            // heap over the allocation, the title-memory double that owns it, the lab and the
            // staging buffer are leaked rather than freed under the copy.
            std::mem::forget((imported, imported_heap, memory, lab, staging));
        }
        return Err(failure.error);
    }
    drop(imported);
    drop(imported_heap);
    dev.fence_round_trip()?;
    drop(memory);

    match custom_l0_home(dev) {
        Ok(Ok((heap, buffer))) => {
            push(
                &mut m,
                "custom_l0_home",
                "CreateHeap CUSTOM/WRITE_BACK/L0, placed buffer",
            );
            if let Err(failure) =
                measure_home(dev, &mut lab, "custom_l0", &buffer, &staging, &mut m)
            {
                if failure.gpu_busy {
                    std::mem::forget((buffer, heap, lab, staging));
                }
                return Err(failure.error);
            }
            drop(buffer);
            drop(heap);
        }
        Ok(Err(reason)) => {
            push(&mut m, "custom_l0_unsupported", reason);
            clear_expected_messages(dev)?;
        }
        Err(error) => return Err(error),
    }

    check_headroom(BANDWIDTH_BYTES, commit_headroom())?;
    let vram = committed_buffer(
        dev,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_STATE_COMMON,
        BANDWIDTH_BYTES,
    )?;
    push(&mut m, "default_home", "committed DEFAULT heap (VRAM)");
    if let Err(failure) = measure_home(dev, &mut lab, "default", &vram, &staging, &mut m) {
        if failure.gpu_busy {
            std::mem::forget((vram, lab, staging));
        }
        return Err(failure.error);
    }
    drop(vram);

    if let Err(failure) = measure_gpu_upload(dev, &mut lab, &staging, &mut m) {
        if failure.gpu_busy {
            std::mem::forget((lab, staging));
        }
        return Err(failure.error);
    }

    Ok(m)
}

/// The spine's title-side submit latency over the G1 gate's workload.
///
/// A workload that cannot complete successfully propagates its typed error; a caller never
/// receives percentiles for a run that did not finish.
#[doc(hidden)]
pub fn submit_latency(dev: &GpuDevice) -> Result<Measurements, GpuError> {
    let spine = Spine::new(dev, SpineConfig::default())?;
    let report = submit_latency_workload(&spine, SUBMIT_SUBMISSIONS)?;
    spine.end_frame();
    spine.wait_frames_ahead(0)?;
    drop(spine);

    let mut m = Measurements::new();
    push(&mut m, "submissions", SUBMIT_SUBMISSIONS as u64);
    for (key, value) in [
        ("p50_us", report.p50_us),
        ("p99_us", report.p99_us),
        ("max_us", report.max_us),
    ] {
        m.push((key.to_owned(), json!(value)));
    }
    Ok(m)
}

fn push(m: &mut Measurements, key: impl Into<String>, value: impl Into<Value>) {
    m.push((key.into(), value.into()));
}

/// Clears the debug layer's messages after a step whose failure is this measurement's expected
/// result. A device created without the debug layer has no info queue, which is not a failure.
fn clear_expected_messages(dev: &GpuDevice) -> Result<(), GpuError> {
    match dev.clear_validation_messages() {
        Ok(()) => Ok(()),
        Err(GpuError::DebugLayerUnavailable(_)) => Ok(()),
        Err(error) => Err(error),
    }
}

/// The device's removal reason as a typed error, so a refusal is never mistaken for a removed
/// device (and a removed device never mistaken for a measured refusal).
fn device_alive(dev: &GpuDevice) -> Result<(), GpuError> {
    let reason = dev.removed_reason();
    if reason == S_OK {
        Ok(())
    } else {
        Err(GpuError::DeviceRemoved(reason.0))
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

fn committed_buffer(
    dev: &GpuDevice,
    heap_type: D3D12_HEAP_TYPE,
    state: D3D12_RESOURCE_STATES,
    bytes: u64,
) -> Result<ID3D12Resource, GpuError> {
    let properties = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    };
    let desc = buffer_desc(bytes);
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: the properties, description and out slot outlive the call; the device is live and
    // a buffer passes no optimized clear value.
    unsafe {
        dev.device.CreateCommittedResource(
            &properties,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            state,
            None,
            &mut resource,
        )
    }
    .map_err(GpuError::Memory)?;
    resource.ok_or_else(|| GpuError::Memory(Error::from_hresult(E_POINTER)))
}

fn placed_buffer(
    device: &ID3D12Device,
    heap: &ID3D12Heap,
    bytes: u64,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource, GpuError> {
    let desc = D3D12_RESOURCE_DESC {
        Flags: flags,
        ..buffer_desc(bytes)
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: `heap` is live and at least `bytes` long, offset 0 is 64 KiB aligned, and the
    // description and out slot outlive the call.
    unsafe { device.CreatePlacedResource(heap, 0, &desc, state, None, &mut resource) }
        .map_err(GpuError::OpenHeap)?;
    resource.ok_or_else(|| GpuError::OpenHeap(Error::from_hresult(E_POINTER)))
}

fn open_from_address(device3: &ID3D12Device3, va: u64) -> windows::core::Result<ID3D12Heap> {
    // SAFETY: `va` is the base of one whole committed allocation the caller keeps alive and
    // untouched while the heap stands; the call takes no size and covers all of it.
    unsafe { device3.OpenExistingHeapFromAddress(va as usize as *const c_void) }
}

fn open_from_address1(
    device13: &ID3D12Device13,
    va: u64,
    len: u64,
) -> windows::core::Result<ID3D12Heap> {
    // SAFETY: `va` is the start of one committed range of `len` bytes that the caller keeps
    // alive and untouched while the heap stands.
    unsafe { device13.OpenExistingHeapFromAddress1(va as usize as *const c_void, len as usize) }
}

/// A GPU copy of a known pattern into `dest`, waited for at a fence. The caller compares the
/// pattern through the CPU's own view of the same memory.
///
/// A failure after submission reports `gpu_busy`: the objects this call made are leaked, and
/// the caller must leak `dest` and everything behind it rather than free memory the GPU may
/// still write.
fn gpu_fill(dev: &GpuDevice, dest: &ID3D12Resource, bytes: u64) -> Result<(), GpuStepFailure> {
    check_headroom(bytes, commit_headroom())?;
    let upload = committed_buffer(
        dev,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_STATE_GENERIC_READ,
        bytes,
    )?;
    fill_pattern(&upload, bytes)?;

    // SAFETY: the device is live and the list type is a plain value.
    let allocator: ID3D12CommandAllocator = unsafe {
        dev.device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
    }
    .map_err(GpuError::Fence)?;
    // SAFETY: the allocator is live and matches the list type; no initial pipeline state.
    let list: ID3D12GraphicsCommandList = unsafe {
        dev.device.CreateCommandList(
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            &allocator,
            None::<&ID3D12PipelineState>,
        )
    }
    .map_err(GpuError::Fence)?;
    // SAFETY: the list is recording; `dest` is a live buffer of `bytes` bytes created in
    // `COMMON`, from which a copy destination is promoted implicitly, and `upload` is a live
    // upload buffer in the read state. One copy per list leaves no state hazard.
    unsafe { list.CopyBufferRegion(dest, 0, &upload, 0, bytes) };
    // SAFETY: the list is in the recording state.
    unsafe { list.Close() }.map_err(GpuError::Fence)?;

    let queue_desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: `queue_desc` outlives the call and the device is live.
    let queue: ID3D12CommandQueue =
        unsafe { dev.device.CreateCommandQueue(&queue_desc) }.map_err(GpuError::Fence)?;
    // SAFETY: the device is live; the arguments are plain values.
    let fence: ID3D12Fence =
        unsafe { dev.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.map_err(GpuError::Fence)?;
    let event = OwnedEvent::new().map_err(GpuError::Fence)?;
    // SAFETY: `fence` and `event.0` are live; the guard closes the handle on every path except a
    // failed wait, which leaks it on purpose (the GPU may still signal it).
    if let Err(error) = unsafe { fence.SetEventOnCompletion(1, event.0) } {
        return Err(GpuError::Fence(error).into());
    }
    let command_list: ID3D12CommandList = list.cast().map_err(GpuError::Fence)?;

    // SAFETY: the list is closed and its resources and allocator are live. If signalling or the
    // wait fails, the GPU may still read the objects submitted, so they are leaked here.
    unsafe { queue.ExecuteCommandLists(&[Some(command_list)]) };
    // SAFETY: `queue` and `fence` are live.
    if let Err(error) = unsafe { queue.Signal(&fence, 1) } {
        std::mem::forget((event, fence, queue, allocator, list, upload));
        device_alive(dev).map_err(GpuStepFailure::busy)?;
        return Err(GpuStepFailure::busy(GpuError::Fence(error)));
    }
    // SAFETY: `event.0` is a valid event handle owned by the guard.
    let wait = unsafe { WaitForSingleObject(event.0, COPY_WAIT_MS) };
    if wait != WAIT_OBJECT_0 {
        std::mem::forget((event, fence, queue, allocator, list, upload));
        device_alive(dev).map_err(GpuStepFailure::busy)?;
        return Err(GpuStepFailure::busy(GpuError::Fence(Error::new(
            HRESULT::from_win32(wait.0),
            "the GPU copy did not finish",
        ))));
    }
    device_alive(dev)?;
    Ok(())
}

fn fill_pattern(upload: &ID3D12Resource, bytes: u64) -> Result<(), GpuError> {
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
    unsafe { upload.Map(0, None, Some(&mut mapped)) }.map_err(GpuError::Memory)?;
    // SAFETY: Map succeeded, so `mapped` points at `bytes` writable bytes that stay mapped until
    // the Unmap below; nothing else references them.
    let staging = unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), bytes as usize) };
    for (index, chunk) in staging.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        chunk.copy_from_slice(&expected_word(index).to_le_bytes());
    }
    // SAFETY: the resource is mapped (above) and `staging` is not used past this point.
    unsafe { upload.Unmap(0, None) };
    Ok(())
}

fn expected_word(index: usize) -> u32 {
    (index as u32).wrapping_mul(0x9E37_79B1) ^ 0xA5A5_A5A5
}

fn pattern_matches(view: &[u8]) -> bool {
    view.as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .all(|(index, chunk)| *chunk == expected_word(index).to_le_bytes())
}

/// One `SEC_COMMIT` or committed `SEC_RESERVE` section with the title's own view and G1's second
/// view, plus the heap opened over the second view.
struct SectionTrial {
    section: HANDLE,
    /// The title's own view; `None` once it is unmapped.
    title_view: Option<usize>,
    g1_view: usize,
    /// Declared before `heap` so an implicit drop releases the resource before the heap it is
    /// placed in.
    buffer: Option<ID3D12Resource>,
    heap: Option<ID3D12Heap>,
    open_reason: Option<String>,
}

impl SectionTrial {
    fn open_reason(&self) -> Option<String> {
        self.open_reason.clone()
    }

    fn copy_seen(&self, dev: &GpuDevice) -> Result<bool, GpuStepFailure> {
        let (Some(buffer), Some(title)) = (&self.buffer, self.title_view) else {
            return Ok(false);
        };
        gpu_fill(dev, buffer, TRIAL_BYTES)?;
        // SAFETY: `title` is the title's own mapping of the section, kept until `release`, and
        // the GPU write to those pages was covered by the fence `gpu_fill` waited for.
        let view = unsafe { std::slice::from_raw_parts(title as *const u8, TRIAL_BYTES as usize) };
        Ok(pattern_matches(view))
    }

    fn unmap_title(&mut self) -> windows::core::Result<()> {
        let Some(title) = self.title_view.take() else {
            return Ok(());
        };
        let view = MEMORY_MAPPED_VIEW_ADDRESS {
            Value: title as *mut c_void,
        };
        // SAFETY: `title` was mapped by `open_section` and is unmapped once, here or in
        // `release`; G1's separate view keeps the section's pages alive.
        if let Err(error) = unsafe { UnmapViewOfFile(view) } {
            self.title_view = Some(title);
            return Err(error);
        }
        Ok(())
    }

    fn release(mut self, dev: &GpuDevice) -> Result<(), GpuError> {
        // The probes' teardown order: the placed buffer and the heap, then the device check and
        // a fence round trip, then the views, then the section handle.
        self.buffer = None;
        self.heap = None;
        dev.fence_round_trip()?;
        if let Some(title) = self.title_view.take() {
            // SAFETY: `title` was mapped by `open_section` and is unmapped only here or in
            // `unmap_title`, each of which clears it.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: title as *mut c_void,
                })
            }
            .map_err(GpuError::Memory)?;
        }
        // SAFETY: `g1_view` was mapped by `open_section` and is unmapped only here.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.g1_view as *mut c_void,
            })
        }
        .map_err(GpuError::Memory)?;
        // SAFETY: `section` is the handle created by `open_section`, closed only here.
        unsafe { CloseHandle(self.section) }.map_err(GpuError::Memory)?;
        Ok(())
    }
}

fn open_section(dev: &GpuDevice, committed: bool) -> Result<SectionTrial, GpuError> {
    let protection = if committed { SEC_COMMIT } else { SEC_RESERVE };
    // SAFETY: INVALID_HANDLE_VALUE asks for a pagefile-backed section; no security attributes or
    // name are passed. The returned handle is owned here until it is stored in the trial.
    let section = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            None,
            PAGE_PROTECTION_FLAGS(PAGE_READWRITE.0 | protection.0),
            (TRIAL_BYTES >> 32) as u32,
            TRIAL_BYTES as u32,
            PCWSTR::null(),
        )
    }
    .map_err(GpuError::Memory)?;

    // SAFETY: `section` is a live section handle created with write access; a zero offset and
    // zero length map all of it.
    let title = unsafe { MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 0) };
    if title.Value.is_null() {
        let error = Error::from_thread();
        // SAFETY: `section` is live, owned here and stored nowhere else.
        if let Err(cleanup) = unsafe { CloseHandle(section) } {
            tracing::warn!(%cleanup, "closing a section after its title view failed");
        }
        return Err(GpuError::Memory(error));
    }

    if !committed {
        // SAFETY: `title` is the base of a mapped SEC_RESERVE view and `TRIAL_BYTES` covers the
        // whole section; committing there makes the view's pages usable. A null return is the
        // failure case, cleaned up below.
        let base = unsafe {
            VirtualAlloc(
                Some(title.Value.cast_const()),
                TRIAL_BYTES as usize,
                MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        if base.is_null() {
            let error = Error::from_thread();
            // SAFETY: `title` is the view mapped above and `section` its live handle; neither is
            // stored anywhere else yet.
            if let Err(cleanup) = unsafe { UnmapViewOfFile(title) } {
                tracing::warn!(%cleanup, "unmapping a reserve view after its commit failed");
            }
            // SAFETY: as above; the handle is closed only on this failure path.
            if let Err(cleanup) = unsafe { CloseHandle(section) } {
                tracing::warn!(%cleanup, "closing a section after its commit failed");
            }
            return Err(GpuError::Memory(error));
        }
    }

    // SAFETY: `section` is live; `title` already commits the section's pages for the reserve
    // case, and G1's view is a second mapping of the same section.
    let g1 = unsafe {
        MapViewOfFile3(
            section,
            None,
            None,
            0,
            TRIAL_BYTES as usize,
            VIRTUAL_ALLOCATION_TYPE(0),
            PAGE_READWRITE.0,
            None,
        )
    };
    if g1.Value.is_null() {
        let error = Error::from_thread();
        // SAFETY: `title` is the view mapped above, owned here and unmapped on this path, before
        // returning.
        if let Err(cleanup) = unsafe { UnmapViewOfFile(title) } {
            tracing::warn!(%cleanup, "unmapping a title view after the second view failed");
        }
        // SAFETY: `section` is the handle created by `open_section`, owned here and closed on
        // this path, before returning.
        if let Err(cleanup) = unsafe { CloseHandle(section) } {
            tracing::warn!(%cleanup, "closing a section after its second view failed");
        }
        return Err(GpuError::Memory(error));
    }

    let mut trial = SectionTrial {
        section,
        title_view: Some(title.Value as usize),
        g1_view: g1.Value as usize,
        buffer: None,
        heap: None,
        open_reason: None,
    };

    let device13 = match dev.device.cast::<ID3D12Device13>() {
        Ok(device13) => device13,
        Err(_) => {
            trial.open_reason = Some(format!(
                "ID3D12Device13 unavailable ({})",
                hresult_hex(GpuError::Unsupported("ID3D12Device13").hresult())
            ));
            return Ok(trial);
        }
    };
    match open_from_address1(&device13, trial.g1_view as u64, TRIAL_BYTES) {
        Ok(heap) => {
            match placed_buffer(
                &dev.device,
                &heap,
                TRIAL_BYTES,
                D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
                D3D12_RESOURCE_STATE_COMMON,
            ) {
                Ok(buffer) => {
                    trial.heap = Some(heap);
                    trial.buffer = Some(buffer);
                }
                Err(error) => {
                    trial.open_reason = Some(format!(
                        "a buffer placed over the view failed with {}",
                        hresult_hex(error.hresult())
                    ));
                }
            }
        }
        Err(error) => {
            trial.open_reason = Some(format!(
                "OpenExistingHeapFromAddress1 failed with {}",
                hresult_hex(error.code().0)
            ));
        }
    }
    Ok(trial)
}

fn custom_l0_home(
    dev: &GpuDevice,
) -> Result<Result<(ID3D12Heap, ID3D12Resource), String>, GpuError> {
    check_headroom(BANDWIDTH_BYTES, commit_headroom())?;
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: BANDWIDTH_BYTES,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_NONE,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: `desc` outlives the call and the device is live.
    if let Err(error) = unsafe { dev.device.CreateHeap(&desc, &mut heap) } {
        device_alive(dev)?;
        return Ok(Err(format!(
            "CreateHeap(CUSTOM, WRITE_BACK, L0) failed with {}",
            hresult_hex(error.code().0)
        )));
    }
    let heap = heap.ok_or(GpuError::Unsupported("the custom L0 heap was not created"))?;
    match placed_buffer(
        &dev.device,
        &heap,
        BANDWIDTH_BYTES,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COMMON,
    ) {
        Ok(buffer) => Ok(Ok((heap, buffer))),
        Err(error) => {
            device_alive(dev)?;
            Ok(Err(format!(
                "a buffer placed in the CUSTOM L0 heap failed with {}",
                hresult_hex(error.hresult())
            )))
        }
    }
}

fn gpu_upload_home(dev: &GpuDevice) -> Result<Result<ID3D12Resource, String>, GpuError> {
    check_headroom(BANDWIDTH_BYTES, commit_headroom())?;
    match committed_buffer(
        dev,
        D3D12_HEAP_TYPE_GPU_UPLOAD,
        D3D12_RESOURCE_STATE_COMMON,
        BANDWIDTH_BYTES,
    ) {
        Ok(buffer) => Ok(Ok(buffer)),
        Err(GpuError::Memory(error)) => {
            device_alive(dev)?;
            Ok(Err(format!(
                "a GPU upload buffer could not be created ({})",
                hresult_hex(error.code().0)
            )))
        }
        Err(error) => Err(error),
    }
}

/// The `OPTIONS16` answer, or the reason the query could not be asked.
fn gpu_upload_supported(dev: &GpuDevice) -> Result<Result<bool, String>, GpuError> {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
    // SAFETY: `options` is a valid out slot of exactly the size passed, and the feature is the
    // one that struct belongs to.
    if let Err(error) = unsafe {
        dev.device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS16,
            (&raw mut options).cast(),
            size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS16>() as u32,
        )
    } {
        device_alive(dev)?;
        return Ok(Err(format!(
            "the OPTIONS16 query failed with {}",
            hresult_hex(error.code().0)
        )));
    }
    Ok(Ok(options.GPUUploadHeapSupported.as_bool()))
}

fn measure_gpu_upload(
    dev: &GpuDevice,
    lab: &mut BandwidthLab,
    staging: &ID3D12Resource,
    m: &mut Measurements,
) -> Result<(), GpuStepFailure> {
    let supported = match gpu_upload_supported(dev) {
        Ok(Ok(supported)) => supported,
        Ok(Err(reason)) => {
            push(m, "gpu_upload_unsupported", reason);
            return clear_expected_messages(dev).map_err(GpuStepFailure::from);
        }
        Err(error) => return Err(error.into()),
    };
    push(m, "options16_gpu_upload_heap", supported);
    if !supported {
        push(
            m,
            "gpu_upload_unsupported",
            "OPTIONS16 reports GPUUploadHeapSupported as false",
        );
        return Ok(());
    }
    match gpu_upload_home(dev) {
        Ok(Ok(buffer)) => {
            push(m, "gpu_upload_home", "committed GPU_UPLOAD heap");
            match measure_home(dev, lab, "gpu_upload", &buffer, staging, m) {
                Ok(()) => {
                    drop(buffer);
                    Ok(())
                }
                Err(failure) => {
                    if failure.gpu_busy {
                        std::mem::forget(buffer);
                    }
                    Err(failure)
                }
            }
        }
        Ok(Err(reason)) => {
            push(m, "gpu_upload_unsupported", reason);
            clear_expected_messages(dev).map_err(GpuStepFailure::from)
        }
        Err(error) => Err(error.into()),
    }
}

fn measure_home(
    dev: &GpuDevice,
    lab: &mut BandwidthLab,
    name: &str,
    home: &ID3D12Resource,
    staging: &ID3D12Resource,
    m: &mut Measurements,
) -> Result<(), GpuStepFailure> {
    let mut read = Vec::with_capacity(BANDWIDTH_RUNS);
    for _ in 0..BANDWIDTH_RUNS {
        read.push(lab.sample(dev, home, staging, BANDWIDTH_BYTES)?);
    }
    record_bandwidth(m, name, "read", &read);

    let mut write = Vec::with_capacity(BANDWIDTH_RUNS);
    for _ in 0..BANDWIDTH_RUNS {
        write.push(lab.sample(dev, staging, home, BANDWIDTH_BYTES)?);
    }
    record_bandwidth(m, name, "write", &write);
    Ok(())
}

fn record_bandwidth(m: &mut Measurements, home: &str, direction: &str, samples: &[f64]) {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let (Some(min), Some(median)) = (sorted.first(), sorted.get(sorted.len() / 2)) else {
        return;
    };
    push(m, format!("{home}_{direction}_gbps_median"), *median);
    push(m, format!("{home}_{direction}_gbps_min"), *min);
}

/// A direct queue, a command list, a two-query timestamp heap and a readback buffer: one timed
/// copy per `sample`, with the copy bracketed by `EndQuery` so only its GPU time is measured.
struct BandwidthLab {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    query_heap: ID3D12QueryHeap,
    resolve: ID3D12Resource,
    frequency: u64,
    fence: ID3D12Fence,
    event: Option<OwnedEvent>,
    value: u64,
}

impl BandwidthLab {
    fn new(dev: &GpuDevice) -> Result<Self, GpuError> {
        let queue_desc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        };
        // SAFETY: `queue_desc` outlives the call and the device is live.
        let queue: ID3D12CommandQueue =
            unsafe { dev.device.CreateCommandQueue(&queue_desc) }.map_err(GpuError::Fence)?;
        // SAFETY: the device is live and the list type is a plain value.
        let allocator: ID3D12CommandAllocator = unsafe {
            dev.device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
        }
        .map_err(GpuError::Fence)?;
        // SAFETY: the allocator is live and matches the list type; no initial pipeline state.
        let list: ID3D12GraphicsCommandList = unsafe {
            dev.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &allocator,
                None::<&ID3D12PipelineState>,
            )
        }
        .map_err(GpuError::Fence)?;
        // A freshly created list is recording and holds its allocator, which cannot be reset
        // until the list is closed; closing it here lets every sample start from the same state.
        // SAFETY: the list is in the recording state.
        unsafe { list.Close() }.map_err(GpuError::Fence)?;

        let query_desc = D3D12_QUERY_HEAP_DESC {
            Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
            Count: 2,
            NodeMask: 0,
        };
        let mut query_heap: Option<ID3D12QueryHeap> = None;
        // SAFETY: `query_desc` outlives the call and the out slot is valid.
        unsafe { dev.device.CreateQueryHeap(&query_desc, &mut query_heap) }
            .map_err(GpuError::Fence)?;
        let query_heap =
            query_heap.ok_or_else(|| GpuError::Fence(Error::from_hresult(E_POINTER)))?;
        let readback_bytes = 2 * size_of::<u64>() as u64;
        check_headroom(readback_bytes, commit_headroom())?;
        let resolve = committed_buffer(
            dev,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_STATE_COPY_DEST,
            readback_bytes,
        )?;

        // SAFETY: `queue` is live; the call only reads its timestamp frequency.
        let frequency = unsafe { queue.GetTimestampFrequency() }.map_err(GpuError::Fence)?;
        if frequency == 0 {
            return Err(GpuError::Fence(Error::new(
                E_POINTER,
                "the queue reports a zero timestamp frequency",
            )));
        }
        // SAFETY: the device is live; the arguments are plain values.
        let fence: ID3D12Fence =
            unsafe { dev.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.map_err(GpuError::Fence)?;
        let event = OwnedEvent::new().map_err(GpuError::Fence)?;
        Ok(Self {
            queue,
            allocator,
            list,
            query_heap,
            resolve,
            frequency,
            fence,
            event: Some(event),
            value: 0,
        })
    }

    /// One timed `bytes` copy from `source` to `dest`, both in `COMMON`, returning GB/s.
    fn sample(
        &mut self,
        dev: &GpuDevice,
        source: &ID3D12Resource,
        dest: &ID3D12Resource,
        bytes: u64,
    ) -> Result<f64, GpuStepFailure> {
        // SAFETY: every earlier sample waited for its fence, so the allocator's list has
        // completed and resetting it is legal; the list itself was closed.
        unsafe { self.allocator.Reset() }.map_err(GpuError::Fence)?;
        // SAFETY: `self.allocator` is live and matches the list type; no initial pipeline state.
        unsafe {
            self.list
                .Reset(&self.allocator, None::<&ID3D12PipelineState>)
        }
        .map_err(GpuError::Fence)?;
        // SAFETY: the list is recording; both buffers are live and in `COMMON`, from which a copy
        // source and destination are promoted implicitly. One copy per list leaves no hazard.
        unsafe {
            self.list
                .EndQuery(&self.query_heap, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            self.list.CopyBufferRegion(dest, 0, source, 0, bytes);
            self.list
                .EndQuery(&self.query_heap, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            self.list.ResolveQueryData(
                &self.query_heap,
                D3D12_QUERY_TYPE_TIMESTAMP,
                0,
                2,
                &self.resolve,
                0,
            );
        }
        // SAFETY: the list is in the recording state.
        unsafe { self.list.Close() }.map_err(GpuError::Fence)?;

        let event = self
            .event
            .take()
            .ok_or_else(|| GpuError::Fence(Error::from_hresult(E_POINTER)))?;
        self.value += 1;
        // SAFETY: `fence` and `event.0` are live and the event is owned by this call.
        if let Err(error) = unsafe { self.fence.SetEventOnCompletion(self.value, event.0) } {
            self.event = Some(event);
            return Err(GpuError::Fence(error).into());
        }
        let command_list: ID3D12CommandList = self.list.cast().map_err(GpuError::Fence)?;
        // SAFETY: the list is closed and its resources and allocator are live. If signalling or
        // the wait fails, the GPU may still use them, so the event is leaked (never closed under
        // a possible signal) and the failure reports `gpu_busy` so the caller leaks the lab.
        unsafe { self.queue.ExecuteCommandLists(&[Some(command_list)]) };
        // SAFETY: `self.queue` and `self.fence` are live.
        if let Err(error) = unsafe { self.queue.Signal(&self.fence, self.value) } {
            std::mem::forget(event);
            device_alive(dev).map_err(GpuStepFailure::busy)?;
            return Err(GpuStepFailure::busy(GpuError::Fence(error)));
        }
        // SAFETY: `event.0` is a valid event handle owned by this call.
        let wait = unsafe { WaitForSingleObject(event.0, COPY_WAIT_MS) };
        if wait != WAIT_OBJECT_0 {
            std::mem::forget(event);
            device_alive(dev).map_err(GpuStepFailure::busy)?;
            return Err(GpuStepFailure::busy(GpuError::Fence(Error::new(
                HRESULT::from_win32(wait.0),
                "a timestamped copy did not finish",
            ))));
        }
        self.event = Some(event);

        let mut mapped = std::ptr::null_mut();
        let read = D3D12_RANGE {
            Begin: 0,
            End: 2 * size_of::<u64>(),
        };
        // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one, and
        // `read` says the CPU will read exactly the bytes the resolve wrote.
        unsafe { self.resolve.Map(0, Some(&read), Some(&mut mapped)) }.map_err(GpuError::Memory)?;
        // SAFETY: Map succeeded, so `mapped` points at the 16 resolved bytes and stays mapped
        // until the Unmap below; the fence above covers the resolve's write.
        let (start, end) = unsafe {
            let stamps = std::slice::from_raw_parts(mapped.cast::<u64>(), 2);
            (stamps[0], stamps[1])
        };
        // SAFETY: the resource is mapped (above) and the stamps are copied out.
        unsafe { self.resolve.Unmap(0, None) };

        if end <= start {
            return Err(
                GpuError::Fence(Error::new(E_POINTER, "the timestamps did not advance")).into(),
            );
        }
        let seconds = (end - start) as f64 / self.frequency as f64;
        Ok(bytes as f64 / seconds / 1e9)
    }
}

/// The system commit as a separate process reports it, so a section's commit is measured outside
/// this process, as `examples/probe.rs --commit` is used by `cargo xtask probe`.
fn cross_process_commit() -> Option<CommitStatus> {
    let exe = std::env::current_exe().ok()?;
    let output = std::process::Command::new(exe)
        .arg("--commit")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let value: Value = serde_json::from_str(text.trim()).ok()?;
    Some(CommitStatus {
        free_bytes: value.get("free_bytes")?.as_u64()?,
        total_bytes: value.get("total_bytes")?.as_u64()?,
        limit_bytes: value.get("limit_bytes")?.as_u64()?,
    })
}
