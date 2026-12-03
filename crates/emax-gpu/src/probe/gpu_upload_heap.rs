//! Probe 3: whether `D3D12_HEAP_TYPE_GPU_UPLOAD` exists on this runtime and driver, and what a
//! buffer in it can do.
//!
//! The probe is not destructive: its buffers are committed resources that are released when it
//! ends, and the system commit figures are recorded before and after to show it.
//!
//! GPU upload heaps need an Agility runtime of 1.613 or later; under the OS runtime the
//! `OPTIONS16` query usually fails or reports no support, which is an `Unsupported` result.

use std::time::Instant;

use windows::Win32::Foundation::{E_POINTER, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_FEATURE_DATA_D3D12_OPTIONS16,
    D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_GPU_UPLOAD,
    D3D12_HEAP_TYPE_READBACK, D3D12_RANGE, D3D12_RESOURCE_STATE_COMMON,
    D3D12_RESOURCE_STATE_COPY_DEST, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue,
    ID3D12Fence, ID3D12GraphicsCommandList, ID3D12PipelineState, ID3D12Resource,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::Interface;

use super::context::{
    Halt, ProbeContext, alive, commit_headroom, halt_from_gpu_error, machine_info_for,
    record_commit_snapshot, step,
};
use super::feature_matrix::query;
use super::heap_common::{
    COMMIT_MARGIN, buffer_desc, clear_validation_messages, expected_word,
    record_debug_layer_errors, validation_error_count,
};
use super::outcome::{
    MeasuredValue, Measurements, ProbeName, ProbeOutcome, Record, Verdict, conclude, hresult_hex,
};
use crate::device::{GpuDevice, OwnedEvent};
use crate::error::GpuError;

const MIB: u64 = 1 << 20;
/// The correctness copy: small, so it is a handful of microseconds of GPU work.
const COPY_BYTES: u64 = MIB;
/// Creation only, no GPU work: whether a buffer larger than the classic 256 MiB BAR window can
/// live in a GPU upload heap.
const LARGE_BUFFER_BYTES: u64 = 512 * MIB;
const COPY_WAIT_MS: u32 = 10_000;

fn heap_props(
    heap_type: windows::Win32::Graphics::Direct3D12::D3D12_HEAP_TYPE,
) -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    }
}

fn create_buffer(
    dev: &GpuDevice,
    stage: &'static str,
    heap_type: windows::Win32::Graphics::Direct3D12::D3D12_HEAP_TYPE,
    bytes: u64,
    state: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource, Halt> {
    let props = heap_props(heap_type);
    let desc = buffer_desc(bytes);
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: the properties, description and out slot outlive the call; the device is live.
    step(dev, stage, unsafe {
        dev.device.CreateCommittedResource(
            &props,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            state,
            None,
            &mut resource,
        )
    })?;
    resource.ok_or(Halt::Failed {
        stage,
        hresult: E_POINTER.0,
    })
}

/// A failed copy. `gpu_busy` means the work was submitted and may still be running, so the
/// resources it names must be leaked, not released.
struct CopyFailure {
    halt: Halt,
    gpu_busy: bool,
}

impl From<Halt> for CopyFailure {
    fn from(halt: Halt) -> Self {
        Self {
            halt,
            gpu_busy: false,
        }
    }
}

/// Copies `bytes` from `src` to `dst` on a direct queue and waits for the fence. On a failure
/// after submission, everything the GPU may still touch is leaked and `gpu_busy` is set.
fn copy_and_wait(
    dev: &GpuDevice,
    dst: &ID3D12Resource,
    src: &ID3D12Resource,
    bytes: u64,
) -> Result<f64, CopyFailure> {
    let queue_desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: `queue_desc` outlives the call and the device is live.
    let queue: ID3D12CommandQueue = step(dev, "create_queue", unsafe {
        dev.device.CreateCommandQueue(&queue_desc)
    })?;
    // SAFETY: the device is live and the list type is a plain value.
    let allocator: ID3D12CommandAllocator = step(dev, "create_allocator", unsafe {
        dev.device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
    })?;
    // SAFETY: the allocator is live and matches the list type; no initial pipeline state.
    let list: ID3D12GraphicsCommandList = step(dev, "create_list", unsafe {
        dev.device.CreateCommandList(
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            &allocator,
            None::<&ID3D12PipelineState>,
        )
    })?;
    // SAFETY: both resources are live buffers of at least `bytes` bytes. `dst` was created in
    // COPY_DEST; `src` is in COMMON, from which a buffer is promoted to COPY_SOURCE implicitly.
    // The list is recording.
    unsafe { list.CopyBufferRegion(dst, 0, src, 0, bytes) };
    // SAFETY: the list is in the recording state.
    step(dev, "close_list", unsafe { list.Close() })?;
    // SAFETY: the device is live; the arguments are plain values.
    let fence: ID3D12Fence = step(dev, "create_fence", unsafe {
        dev.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)
    })?;
    let event = step(dev, "create_event", OwnedEvent::new())?;
    let command_list = step(dev, "cast_list", list.cast::<ID3D12CommandList>())?;
    // SAFETY: `fence` and `event.0` are live. Registration happens before submission, so a
    // failure here leaves nothing submitted and the event guard may close the handle; after
    // submission the event is leaked on every failure because the runtime may still signal it.
    // No fault seam makes `Signal`, `SetEventOnCompletion` or `WaitForSingleObject` fail, so
    // this ordering is the only testable guarantee.
    step(dev, "set_event", unsafe {
        fence.SetEventOnCompletion(1, event.0)
    })?;

    let start = Instant::now();
    // SAFETY: the list is closed and its resources and allocator are live. Once submitted, any
    // failure leaks the queue, allocator, list, fence and event (below), and the caller leaks the
    // buffers, because the GPU may still be using them.
    unsafe { queue.ExecuteCommandLists(&[Some(command_list)]) };
    let leak_all = |event: OwnedEvent| {
        std::mem::forget(event);
        std::mem::forget(fence.clone());
        std::mem::forget(list.clone());
        std::mem::forget(allocator.clone());
        std::mem::forget(queue.clone());
    };
    // SAFETY: `queue` and `fence` are live.
    if let Err(e) = unsafe { queue.Signal(&fence, 1) } {
        leak_all(event);
        let halt = alive(dev)
            .err()
            .unwrap_or(halt_from_gpu_error("signal", &GpuError::Fence(e)));
        return Err(CopyFailure {
            halt,
            gpu_busy: true,
        });
    }
    // SAFETY: `event.0` is a valid event handle owned by the guard.
    let wait = unsafe { WaitForSingleObject(event.0, COPY_WAIT_MS) };
    if wait != WAIT_OBJECT_0 {
        leak_all(event);
        let halt = alive(dev).err().unwrap_or(Halt::Failed {
            stage: "copy_wait",
            hresult: windows::core::HRESULT::from_win32(wait.0).0,
        });
        return Err(CopyFailure {
            halt,
            gpu_busy: true,
        });
    }
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    alive(dev)?;
    Ok(ms)
}

fn fill_pattern(dev: &GpuDevice, buffer: &ID3D12Resource, bytes: u64) -> Result<(), Halt> {
    let mut mapped = std::ptr::null_mut();
    // An empty read range says the CPU will not read: the memory is write-combined.
    let no_reads = D3D12_RANGE { Begin: 0, End: 0 };
    // SAFETY: `mapped` is a valid out slot and `no_reads` outlives the call; subresource 0 of a
    // buffer is its only one.
    step(dev, "map_gpu_upload", unsafe {
        buffer.Map(0, Some(&no_reads), Some(&mut mapped))
    })?;
    // SAFETY: Map succeeded, so `mapped` points at `bytes` writable bytes that stay mapped
    // until the Unmap below; nothing else references them. The memory is only written, never
    // read, because upload memory is write-combined.
    let staging = unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), bytes as usize) };
    for (index, chunk) in staging.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        chunk.copy_from_slice(&expected_word(index).to_le_bytes());
    }
    // SAFETY: the resource is mapped (above) and `staging` is not used past this point.
    unsafe { buffer.Unmap(0, None) };
    Ok(())
}

fn readback_matches(dev: &GpuDevice, readback: &ID3D12Resource, bytes: u64) -> Result<bool, Halt> {
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; the read range is left to default (whole buffer).
    step(dev, "map_readback", unsafe {
        readback.Map(0, None, Some(&mut mapped))
    })?;
    // SAFETY: Map succeeded, so `mapped` points at `bytes` readable bytes that stay mapped until
    // the Unmap below; the GPU copy has completed (the fence was waited on).
    let data = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), bytes as usize) };
    let ok = data
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .all(|(index, chunk)| *chunk == expected_word(index).to_le_bytes());
    // SAFETY: the resource is mapped (above) and `data` is not used past this point.
    unsafe { readback.Unmap(0, None) };
    Ok(ok)
}

/// Writes a pattern through the CPU into a GPU upload buffer, copies it on the GPU to a readback
/// buffer and checks it. Returns whether the pattern arrived intact.
fn small_copy(dev: &GpuDevice, ctx: &ProbeContext, m: &mut Measurements) -> Result<bool, Halt> {
    let upload = create_buffer(
        dev,
        "create_gpu_upload_buffer",
        D3D12_HEAP_TYPE_GPU_UPLOAD,
        COPY_BYTES,
        D3D12_RESOURCE_STATE_COMMON,
    )?;
    let readback = create_buffer(
        dev,
        "create_readback_buffer",
        D3D12_HEAP_TYPE_READBACK,
        COPY_BYTES,
        D3D12_RESOURCE_STATE_COPY_DEST,
    )?;
    fill_pattern(dev, &upload, COPY_BYTES)?;
    if ctx.debug_layer {
        clear_validation_messages(dev)?;
    }
    let ms = match copy_and_wait(dev, &readback, &upload, COPY_BYTES) {
        Ok(ms) => ms,
        Err(failure) => {
            record_debug_layer_errors(dev, m);
            if failure.gpu_busy {
                std::mem::forget(upload);
                std::mem::forget(readback);
            }
            return Err(failure.halt);
        }
    };
    m.record("copy_bytes", MeasuredValue::Bytes(COPY_BYTES));
    m.record("copy_ms", MeasuredValue::Millis(ms));
    let verified = readback_matches(dev, &readback, COPY_BYTES)?;
    m.record("copy_verified", MeasuredValue::Bool(verified));
    if ctx.debug_layer {
        m.record(
            "copy_validation_errors",
            MeasuredValue::U64(validation_error_count(dev)?),
        );
    }
    Ok(verified)
}

/// Creation only: a buffer too large for the classic 256 MiB BAR window. A refusal is a
/// measurement, not a probe failure; only a lost device is.
fn large_buffer(dev: &GpuDevice, ctx: &ProbeContext, m: &mut Measurements) -> Result<(), Halt> {
    m.record(
        "large_buffer_bytes",
        MeasuredValue::Bytes(LARGE_BUFFER_BYTES),
    );
    if commit_headroom().is_some_and(|headroom| headroom < LARGE_BUFFER_BYTES + COMMIT_MARGIN) {
        m.record(
            "large_buffer",
            MeasuredValue::Text("Skipped: commit headroom is below the safety margin".to_owned()),
        );
        return Ok(());
    }
    if ctx.debug_layer {
        clear_validation_messages(dev)?;
    }
    let start = Instant::now();
    let created = create_buffer(
        dev,
        "create_large_buffer",
        D3D12_HEAP_TYPE_GPU_UPLOAD,
        LARGE_BUFFER_BYTES,
        D3D12_RESOURCE_STATE_COMMON,
    );
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    match created {
        Ok(buffer) => {
            m.record("large_buffer_ok", MeasuredValue::Bool(true));
            m.record("large_buffer_create_ms", MeasuredValue::Millis(ms));
            // No GPU work ever referenced the buffer, so releasing it here is safe.
            drop(buffer);
        }
        Err(Halt::Failed { hresult, .. }) => {
            m.record("large_buffer_ok", MeasuredValue::Bool(false));
            m.record("large_buffer_hresult", MeasuredValue::Hresult(hresult));
            if ctx.debug_layer {
                record_debug_layer_errors(dev, m);
            }
        }
        Err(removed) => return Err(removed),
    }
    alive(dev)
}

fn probe(ctx: &ProbeContext, dev: &GpuDevice, m: &mut Measurements) -> Result<Verdict, Halt> {
    let info = machine_info_for(dev).map_err(|e| halt_from_gpu_error("machine_info", &e))?;
    m.record("dedicated_vram", MeasuredValue::Bytes(info.dedicated_vram));
    m.record("runtime", MeasuredValue::Text(info.runtime.clone()));

    let supported = match query(&dev.device, D3D12_FEATURE_DATA_D3D12_OPTIONS16::default()) {
        Ok(options) => options.GPUUploadHeapSupported.as_bool(),
        Err(e) => {
            m.record("gpu_upload_heap_supported", MeasuredValue::Bool(false));
            return Ok(Verdict::Unsupported(format!(
                "OPTIONS16 query failed with {} on runtime {}",
                hresult_hex(e.code().0),
                info.runtime
            )));
        }
    };
    m.record("gpu_upload_heap_supported", MeasuredValue::Bool(supported));
    if !supported {
        return Ok(Verdict::Unsupported(format!(
            "OPTIONS16.GPUUploadHeapSupported is false on runtime {}",
            info.runtime
        )));
    }

    let verified = small_copy(dev, ctx, m)?;
    large_buffer(dev, ctx, m)?;
    Ok(if verified {
        Verdict::Supported
    } else {
        Verdict::Unsupported("the GPU copy did not match what the CPU wrote".to_owned())
    })
}

pub(super) fn run(ctx: &ProbeContext) -> Result<ProbeOutcome, GpuError> {
    let dev = ctx.device()?;
    let mut m = Vec::new();
    record_commit_snapshot(&mut m, "before");
    let result = probe(ctx, &dev, &mut m);
    record_commit_snapshot(&mut m, "after");
    Ok(conclude(
        ProbeName::GpuUploadHeap,
        ctx.debug_layer,
        m,
        result,
    ))
}
