//! The stress-mode copy: the whole opened heap, written in chunks.
//!
//! A single upload buffer the size of the heap is refused by the driver (E_OUTOFMEMORY at about
//! 4 GiB even with commit to spare), so the source is one [`STRESS_CHUNK_BYTES`] upload buffer
//! that is refilled with a per-chunk pattern between submissions. Each chunk is its own
//! `ExecuteCommandLists` plus fence wait, so no single submission runs long. Verification reads
//! back small samples of every chunk, never the whole heap.

use std::mem::ManuallyDrop;
use std::time::Instant;

use windows::Win32::Foundation::{E_POINTER, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_FENCE_FLAG_NONE,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_READBACK,
    D3D12_HEAP_TYPE_UPLOAD, D3D12_RANGE, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATES,
    D3D12_RESOURCE_TRANSITION_BARRIER, ID3D12CommandAllocator, ID3D12CommandList,
    ID3D12CommandQueue, ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Heap, ID3D12PipelineState,
    ID3D12Resource,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::Interface;

use super::context::{Halt, alive, step};
use super::heap_common::{
    CopyFailure, MIB, WaitStages, buffer_desc, expected_word, wait_failure_halt,
};
use super::memory::MappedView;
use crate::device::{GpuDevice, OwnedEvent};

/// Size of the one upload buffer the stress copy streams through.
pub(super) const STRESS_CHUNK_BYTES: u64 = 256 * MIB;
/// Bytes read back at each sample position of a chunk.
const SAMPLE_BYTES: u64 = 4096;
const CHUNK_WAIT_MS: u32 = 10_000;

/// One chunk of the stress copy: where it lands in the heap and how long it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Chunk {
    pub index: u32,
    pub offset: u64,
    pub bytes: u64,
}

/// Splits `total` bytes into chunks of at most `chunk` bytes; the last one may be partial.
pub(super) fn chunk_plan(total: u64, chunk: u64) -> Vec<Chunk> {
    let mut plan = Vec::new();
    let mut offset = 0;
    while offset < total {
        let bytes = chunk.min(total - offset);
        plan.push(Chunk {
            index: plan.len() as u32,
            offset,
            bytes,
        });
        offset += bytes;
    }
    plan
}

/// The `(offset, length)` ranges read back from a chunk of `chunk_bytes`: its first, middle
/// and last 4 KiB. Short chunks get fewer, non-overlapping ranges.
pub(super) fn sample_ranges(chunk_bytes: u64) -> Vec<(u64, u64)> {
    if chunk_bytes == 0 {
        return Vec::new();
    }
    if chunk_bytes <= SAMPLE_BYTES {
        return vec![(0, chunk_bytes)];
    }
    let mut ranges = vec![(0, SAMPLE_BYTES)];
    if chunk_bytes >= 3 * SAMPLE_BYTES {
        ranges.push(((chunk_bytes / 2 - SAMPLE_BYTES / 2) & !3, SAMPLE_BYTES));
    }
    let last = (chunk_bytes - SAMPLE_BYTES).max(SAMPLE_BYTES);
    ranges.push((last, chunk_bytes - last));
    ranges
}

/// The pattern word at `word` (4-byte index within the chunk) of chunk `chunk_index`, with the
/// chunk index mixed in so that every chunk is distinguishable from every other.
pub(super) fn chunk_word(chunk_index: u32, word: usize) -> u32 {
    expected_word(word)
        ^ chunk_index
            .wrapping_mul(0x85EB_CA6B)
            .wrapping_add(0x1234_5679)
}

/// What the stress copy managed, filled in as it goes so a failure still reports its progress.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct StressReport {
    pub chunks_planned: u32,
    pub chunks_done: u32,
    /// Sum of the sizes of the chunks that completed.
    pub copied_bytes: u64,
    pub total_ms: f64,
    pub max_chunk_ms: f64,
    /// Chunks whose GPU readback samples matched the pattern.
    pub verified_chunks: u32,
    /// Chunks whose samples, read through the CPU view of the same memory right after the
    /// chunk, matched as well.
    pub view_verified_chunks: u32,
    /// Chunks whose samples still matched through the CPU view after the last chunk was written.
    pub final_view_verified_chunks: u32,
}

fn heap_props(kind: D3D12_HEAP_TYPE) -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES {
        Type: kind,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    }
}

fn resource_barrier(
    list: &ID3D12GraphicsCommandList,
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) {
    let mut barrier = D3D12_RESOURCE_BARRIER {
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
    };
    // SAFETY: the list is recording and the barrier names a live resource moving from `before`
    // to the state the recorded work next needs.
    unsafe { list.ResourceBarrier(std::slice::from_ref(&barrier)) };
    // SAFETY: the call has returned, so nothing reads the barrier; its nested `ManuallyDrop`
    // resource field is the barrier's only owner, and releasing it here keeps the cloned COM
    // reference balanced.
    unsafe {
        let transition = &mut *barrier.Anonymous.Transition;
        ManuallyDrop::drop(&mut transition.pResource);
    }
}

fn create_buffer(
    dev: &GpuDevice,
    stage: &'static str,
    kind: D3D12_HEAP_TYPE,
    bytes: u64,
    state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource, Halt> {
    let props = heap_props(kind);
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

/// Writes chunk `index`'s pattern into the first `bytes` bytes at `mapped`.
///
/// # Safety
/// `mapped` must point at `bytes` writable bytes that nothing else (including the GPU) is
/// reading or writing for the duration of the call.
unsafe fn fill_chunk(mapped: *mut u8, bytes: u64, index: u32) {
    // SAFETY: the caller guarantees `bytes` writable, unaliased bytes at `mapped`.
    let staging = unsafe { std::slice::from_raw_parts_mut(mapped, bytes as usize) };
    for (word, chunk) in staging.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        chunk.copy_from_slice(&chunk_word(index, word).to_le_bytes());
    }
}

fn matches_pattern(samples: &[u8], chunk_index: u32, first_word: usize) -> bool {
    samples
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .all(|(i, bytes)| *bytes == chunk_word(chunk_index, first_word + i).to_le_bytes())
}

/// Counts how many chunks of `plan` have their sampled bytes, read through `view`, matching the
/// pattern. CPU reads only; a chunk the view does not cover counts as not verified.
fn view_verified_chunks(view: &[u8], plan: &[Chunk]) -> u32 {
    plan.iter()
        .filter(|chunk| view_chunk_ok(view, chunk))
        .count() as u32
}

fn view_chunk_ok(view: &[u8], chunk: &Chunk) -> bool {
    view.len() as u64 >= chunk.offset + chunk.bytes
        && sample_ranges(chunk.bytes).iter().all(|(offset, len)| {
            let start = (chunk.offset + offset) as usize;
            matches_pattern(
                &view[start..start + *len as usize],
                chunk.index,
                (*offset / 4) as usize,
            )
        })
}

/// True when a finished stress copy should not be called a success: a chunk was not copied, or
/// a sample did not match through the GPU readback, or, when the CPU can see the memory
/// (`view_present`), through the view either right after the chunk or in the final pass.
pub(super) fn stress_mismatch(report: &StressReport, view_present: bool) -> bool {
    let planned = report.chunks_planned;
    report.chunks_done != planned
        || report.verified_chunks != planned
        || (view_present
            && (report.view_verified_chunks != planned
                || report.final_view_verified_chunks != planned))
}

/// Creates the placed buffer for one chunk: `chunk.bytes` long, at the chunk's offset in `heap`.
fn create_chunk_buffer(
    dev: &GpuDevice,
    heap: &ID3D12Heap,
    chunk: &Chunk,
) -> Result<ID3D12Resource, Halt> {
    // Heaps opened from existing memory carry D3D12_HEAP_FLAG_SHARED_CROSS_ADAPTER, so buffers
    // placed in them must say ALLOW_CROSS_ADAPTER.
    let desc = D3D12_RESOURCE_DESC {
        Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
        ..buffer_desc(chunk.bytes)
    };
    let mut placed: Option<ID3D12Resource> = None;
    // SAFETY: `heap` is a live open heap that covers `chunk.offset + chunk.bytes` bytes; the
    // chunk offsets are multiples of 64 KiB; the description and out slot outlive the call.
    step(dev, "stress_create_placed_buffer", unsafe {
        dev.device.CreatePlacedResource(
            heap,
            chunk.offset,
            &desc,
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut placed,
        )
    })?;
    placed.ok_or(Halt::Failed {
        stage: "stress_create_placed_buffer",
        hresult: E_POINTER.0,
    })
}

/// Copies the first `total` bytes of `heap` from a streamed pattern, `chunk_bytes` at a time, and
/// verifies samples of every chunk through a small readback buffer, and through `view` (the
/// CPU's mapping of the same memory) when there is one. Each chunk gets its own placed buffer,
/// released once that chunk's fence has passed. Progress goes into `report` as it is made.
/// Failures after the first submission are `CopyFailure::busy`, and in that case every GPU
/// object is leaked rather than released, since the GPU may still be using it.
pub(super) fn chunked_copy(
    dev: &GpuDevice,
    heap: &ID3D12Heap,
    view: MappedView<'_>,
    total: u64,
    chunk_bytes: u64,
    report: &mut StressReport,
) -> Result<(), CopyFailure> {
    let plan = chunk_plan(total, chunk_bytes);
    chunked_copy_with_plan(dev, heap, view, &plan, report)
}

/// [`chunked_copy`] over an explicit chunk plan. A plan whose chunks overlap is legal here: the
/// overlap test uses it to prove the final CPU pass notices a later write.
pub(super) fn chunked_copy_with_plan(
    dev: &GpuDevice,
    heap: &ID3D12Heap,
    view: MappedView<'_>,
    plan: &[Chunk],
    report: &mut StressReport,
) -> Result<(), CopyFailure> {
    report.chunks_planned = plan.len() as u32;
    let Some(first) = plan.first() else {
        return Ok(());
    };
    let source_bytes = plan.iter().map(|chunk| chunk.bytes).max().unwrap_or(0);

    let upload = create_buffer(
        dev,
        "stress_create_upload_chunk",
        D3D12_HEAP_TYPE_UPLOAD,
        source_bytes,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    )?;
    let readback_bytes = 3 * SAMPLE_BYTES;
    let readback = create_buffer(
        dev,
        "stress_create_readback",
        D3D12_HEAP_TYPE_READBACK,
        readback_bytes,
        D3D12_RESOURCE_STATE_COPY_DEST,
    )?;

    let mut mapped_upload = std::ptr::null_mut();
    // SAFETY: `mapped_upload` is a valid out slot; subresource 0 of a buffer is its only one.
    step(dev, "stress_map_upload", unsafe {
        upload.Map(0, None, Some(&mut mapped_upload))
    })?;
    let source = mapped_upload.cast::<u8>();
    // SAFETY: Map succeeded for `source_bytes` bytes; the GPU has not been given any work yet.
    unsafe { fill_chunk(source, first.bytes, first.index) };

    let queue_desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: `queue_desc` outlives the call and the device is live.
    let queue: ID3D12CommandQueue = step(dev, "stress_create_queue", unsafe {
        dev.device.CreateCommandQueue(&queue_desc)
    })?;
    // SAFETY: the device is live and the list type is a plain value.
    let allocator: ID3D12CommandAllocator = step(dev, "stress_create_allocator", unsafe {
        dev.device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
    })?;
    // SAFETY: the allocator is live and matches the list type; no initial pipeline state.
    let list: ID3D12GraphicsCommandList = step(dev, "stress_create_list", unsafe {
        dev.device.CreateCommandList(
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            &allocator,
            None::<&ID3D12PipelineState>,
        )
    })?;
    // SAFETY: the device is live; the arguments are plain values.
    let fence: ID3D12Fence = step(dev, "stress_create_fence", unsafe {
        dev.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)
    })?;
    let event = step(dev, "stress_create_event", OwnedEvent::new())?;
    let command_list = step(dev, "stress_cast_list", list.cast::<ID3D12CommandList>())?;

    // When the GPU may still be using what was submitted, nothing it touches may be released:
    // forget every object (the event too, since the GPU may still signal it).
    macro_rules! leak_gpu_objects {
        ($placed:expr) => {
            std::mem::forget((
                $placed,
                event,
                upload,
                readback,
                queue,
                allocator,
                list,
                fence,
                command_list,
            ))
        };
    }

    for (position, chunk) in plan.iter().enumerate() {
        if position > 0 {
            // SAFETY: the previous chunk's fence has completed, so the allocator and list are
            // idle and may be reset.
            step(dev, "stress_reset_allocator", unsafe { allocator.Reset() })?;
            // SAFETY: as above, and the allocator was just reset.
            step(dev, "stress_reset_list", unsafe {
                list.Reset(&allocator, None::<&ID3D12PipelineState>)
            })?;
        }
        let placed = create_chunk_buffer(dev, heap, chunk)?;
        let samples = sample_ranges(chunk.bytes);
        // SAFETY: all resources are live; `placed` is in COPY_DEST (set at creation), `upload`
        // in GENERIC_READ, `readback` in COPY_DEST; every range lies inside its buffer; the list
        // is recording.
        unsafe {
            list.CopyBufferRegion(&placed, 0, &upload, 0, chunk.bytes);
        }
        resource_barrier(
            &list,
            &placed,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        );
        // SAFETY: `placed` was transitioned to COPY_SOURCE just above; every sample range lies
        // inside both `placed` and its readback slot; the list is recording.
        unsafe {
            for (slot, (offset, len)) in samples.iter().enumerate() {
                list.CopyBufferRegion(
                    &readback,
                    slot as u64 * SAMPLE_BYTES,
                    &placed,
                    *offset,
                    *len,
                );
            }
        }
        resource_barrier(
            &list,
            &placed,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        // SAFETY: the list is in the recording state.
        step(dev, "stress_close_list", unsafe { list.Close() })?;

        let value = u64::from(chunk.index) + 1;
        // SAFETY: `fence` and `event.0` are live.
        step(dev, "stress_set_event", unsafe {
            fence.SetEventOnCompletion(value, event.0)
        })?;
        let start = Instant::now();
        // SAFETY: the list is closed and its resources are live. If signalling or the wait
        // fails, the GPU may still be reading or writing the heap's memory, so those failures
        // are `CopyFailure::busy` (the caller leaks the heap and its backing) and every object
        // submitted is leaked here by `leak_gpu_objects!`.
        unsafe { queue.ExecuteCommandLists(&[Some(command_list.clone())]) };
        // SAFETY: `queue` and `fence` are live.
        if let Err(halt) = step(dev, "stress_signal", unsafe { queue.Signal(&fence, value) }) {
            leak_gpu_objects!(placed);
            return Err(CopyFailure::busy(halt));
        }
        // SAFETY: `event.0` is a valid event handle owned by the guard.
        let wait = unsafe { WaitForSingleObject(event.0, CHUNK_WAIT_MS) };
        if wait != WAIT_OBJECT_0 {
            let halt = wait_failure_halt(
                dev,
                wait,
                WaitStages {
                    timeout: "stress_chunk_wait",
                    failed: "stress_chunk_wait_failed",
                    other: "stress_chunk_wait_unexpected",
                },
            );
            leak_gpu_objects!(placed);
            return Err(CopyFailure::busy(halt));
        }
        let chunk_ms = start.elapsed().as_secs_f64() * 1000.0;
        // The fence has completed, so the GPU is idle even if the device was lost afterwards.
        alive(dev)?;
        report.total_ms += chunk_ms;
        report.max_chunk_ms = report.max_chunk_ms.max(chunk_ms);
        report.chunks_done += 1;
        report.copied_bytes += chunk.bytes;
        drop(placed);

        let read_range = D3D12_RANGE {
            Begin: 0,
            End: samples.len() * SAMPLE_BYTES as usize,
        };
        let mut mapped_readback = std::ptr::null_mut();
        // SAFETY: `mapped_readback` is a valid out slot; the fence has passed, so the GPU is
        // done writing the readback buffer.
        step(dev, "stress_map_readback", unsafe {
            readback.Map(0, Some(&read_range), Some(&mut mapped_readback))
        })?;
        let mut readback_ok = true;
        for (slot, (offset, len)) in samples.iter().enumerate() {
            // SAFETY: Map succeeded for the whole readback buffer, `slot * SAMPLE_BYTES + len`
            // is inside it, and the GPU is idle.
            let got = unsafe {
                std::slice::from_raw_parts(
                    mapped_readback
                        .cast::<u8>()
                        .add(slot * SAMPLE_BYTES as usize),
                    *len as usize,
                )
            };
            readback_ok &= matches_pattern(got, chunk.index, (*offset / 4) as usize);
        }
        let no_write = D3D12_RANGE { Begin: 0, End: 0 };
        // SAFETY: the resource is mapped (above); nothing was written through the mapping.
        unsafe { readback.Unmap(0, Some(&no_write)) };
        if readback_ok {
            report.verified_chunks += 1;
        }
        // SAFETY: this chunk's fence has completed, so the GPU is not writing the heap, and the
        // slice ends before the next chunk is submitted. The whole view is passed because
        // `view_chunk_ok` adds `chunk.offset` itself.
        let view_ok = view_chunk_ok(unsafe { view.bytes_after_fence() }, chunk);
        if view_ok {
            report.view_verified_chunks += 1;
        }

        if let Some(next) = plan.get(position + 1) {
            // SAFETY: the fence for this chunk has completed, so the GPU no longer reads the
            // upload buffer, and the mapping covers `source_bytes >= next.bytes` bytes.
            unsafe { fill_chunk(source, next.bytes, next.index) };
        }
    }
    // SAFETY: the resource is mapped (above) and `source` is not used past this point.
    unsafe { upload.Unmap(0, None) };

    // Final pass, CPU reads only: every chunk's samples once more, now that all chunks have
    // been written, so a later chunk overwriting an earlier one would show.
    if !view.is_empty() {
        // SAFETY: the loop has waited out every chunk's fence, no GPU work is in flight, and
        // nothing is submitted after this point.
        let bytes = unsafe { view.bytes_after_fence() };
        report.final_view_verified_chunks = view_verified_chunks(bytes, plan);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::heap_common::OpenHeap;
    use crate::probe::heap_from_address::AddressSource;
    use crate::probe::memory::VirtualRegion;
    use emax_core::switches::TestAdapter;
    use windows::Win32::Graphics::Direct3D12::ID3D12Device3;

    const KIB: u64 = 1 << 10;

    /// Runs the chunked copy for real, but small: 40 MiB in 16 MiB chunks, which is two full
    /// chunks and a short one, well inside the 64 MiB default-mode GPU-work limit.
    #[test]
    fn chunked_copy_streams_a_small_heap_in_three_chunks_and_verifies_each() {
        let adapter = TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid");
        let dev = crate::create_device(adapter).expect("device");
        let device3 = dev.device.cast::<ID3D12Device3>().expect("ID3D12Device3");
        let total = 40 * MIB;
        let backing = VirtualRegion::commit(total as usize).expect("commit");
        let open = OpenHeap::<AddressSource>::open(&dev, &device3, backing).expect("open heap");

        dev.clear_validation_messages().expect("info queue");
        let mut report = StressReport::default();
        open.chunked_copy_check(total, 16 * MIB, &mut report)
            .unwrap_or_else(|failure| panic!("chunked copy failed: {:?}", failure.halt));

        assert_eq!(report.chunks_planned, 3);
        assert_eq!(report.chunks_done, 3);
        assert_eq!(report.verified_chunks, 3, "GPU readback samples");
        assert_eq!(report.view_verified_chunks, 3, "CPU view samples");
        assert_eq!(report.final_view_verified_chunks, 3, "final CPU pass");
        assert_eq!(report.copied_bytes, total);
        assert!(!stress_mismatch(&report, true));
        assert!(report.max_chunk_ms <= report.total_ms);
        assert_eq!(
            dev.validation_errors().expect("info queue"),
            Vec::<String>::new()
        );
        open.close().expect("close");
    }

    /// A later chunk is deliberately written at chunk 0's offset, so the final CPU pass must
    /// see that chunk 0 no longer holds its pattern. This is the GPU-path stand-in for the
    /// optimiser hazard a failing test cannot show.
    #[test]
    fn an_overlapping_chunk_fails_the_final_view_pass() {
        let adapter = TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid");
        let dev = crate::create_device(adapter).expect("device");
        let device3 = dev.device.cast::<ID3D12Device3>().expect("ID3D12Device3");
        let chunk = MIB;
        let backing = VirtualRegion::commit((2 * MIB) as usize).expect("commit");
        let open = OpenHeap::<AddressSource>::open(&dev, &device3, backing).expect("open heap");

        let plan = [
            Chunk {
                index: 0,
                offset: 0,
                bytes: chunk,
            },
            Chunk {
                index: 1,
                offset: 0,
                bytes: chunk,
            },
        ];
        dev.clear_validation_messages().expect("info queue");
        let mut report = StressReport::default();
        open.chunked_copy_check_with_plan(&plan, &mut report)
            .unwrap_or_else(|failure| panic!("chunked copy failed: {:?}", failure.halt));

        assert_eq!(report.chunks_planned, 2);
        assert_eq!(report.chunks_done, 2);
        assert_eq!(report.verified_chunks, 2, "each chunk's own readback");
        assert_eq!(
            report.view_verified_chunks, 2,
            "each chunk right after its fence"
        );
        assert_eq!(
            report.final_view_verified_chunks, 1,
            "the overlapping chunk must fail the final pass"
        );
        assert!(stress_mismatch(&report, true));
        assert_eq!(
            dev.validation_errors().expect("info queue"),
            Vec::<String>::new()
        );
        open.close().expect("close");
    }

    #[test]
    fn a_whole_number_of_chunks_has_no_partial_chunk() {
        let plan = chunk_plan(3 * STRESS_CHUNK_BYTES, STRESS_CHUNK_BYTES);
        assert_eq!(plan.len(), 3);
        for (i, chunk) in plan.iter().enumerate() {
            assert_eq!(chunk.index, i as u32);
            assert_eq!(chunk.offset, i as u64 * STRESS_CHUNK_BYTES);
            assert_eq!(chunk.bytes, STRESS_CHUNK_BYTES);
        }
    }

    #[test]
    fn the_last_chunk_is_partial_when_the_total_is_not_a_multiple() {
        let chunk = 256 * MIB;
        let plan = chunk_plan(2 * chunk + chunk / 2, chunk);
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[2].offset, 2 * chunk);
        assert_eq!(plan[2].bytes, chunk / 2);
    }

    #[test]
    fn the_largest_address_heap_is_fifteen_full_chunks_and_one_short_one() {
        let total = 4096 * MIB - 64 * KIB;
        let plan = chunk_plan(total, STRESS_CHUNK_BYTES);
        assert_eq!(plan.len(), 16);
        assert!(plan[..15].iter().all(|c| c.bytes == STRESS_CHUNK_BYTES));
        assert_eq!(plan[15].offset, 15 * STRESS_CHUNK_BYTES);
        assert_eq!(plan[15].bytes, STRESS_CHUNK_BYTES - 64 * KIB);
        assert_eq!(plan.iter().map(|c| c.bytes).sum::<u64>(), total);
    }

    #[test]
    fn chunks_tile_the_total_without_gaps_or_overlap() {
        let plan = chunk_plan(1000 * MIB + 4, STRESS_CHUNK_BYTES);
        let mut next = 0;
        for chunk in &plan {
            assert_eq!(chunk.offset, next);
            next += chunk.bytes;
        }
        assert_eq!(next, 1000 * MIB + 4);
    }

    #[test]
    fn a_total_below_one_chunk_is_a_single_short_chunk_and_zero_is_empty() {
        let plan = chunk_plan(10 * MIB, STRESS_CHUNK_BYTES);
        assert_eq!(
            plan,
            vec![Chunk {
                index: 0,
                offset: 0,
                bytes: 10 * MIB
            }]
        );
        assert!(chunk_plan(0, STRESS_CHUNK_BYTES).is_empty());
    }

    #[test]
    fn a_full_chunk_is_sampled_at_its_start_middle_and_end() {
        let ranges = sample_ranges(STRESS_CHUNK_BYTES);
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges[0], (0, SAMPLE_BYTES));
        assert_eq!(
            ranges[2],
            (STRESS_CHUNK_BYTES - SAMPLE_BYTES, SAMPLE_BYTES),
            "the last sample ends exactly at the chunk end"
        );
        let (mid, len) = ranges[1];
        assert_eq!(len, SAMPLE_BYTES);
        assert!(mid > ranges[0].0 + SAMPLE_BYTES && mid + len < ranges[2].0);
        assert_eq!(mid % 4, 0);
    }

    #[test]
    fn the_short_final_chunk_is_sampled_up_to_its_own_end() {
        let bytes = STRESS_CHUNK_BYTES - 64 * KIB;
        let ranges = sample_ranges(bytes);
        assert_eq!(ranges.len(), 3);
        let (offset, len) = ranges[2];
        assert_eq!(offset + len, bytes);
    }

    #[test]
    fn short_chunks_get_fewer_samples_that_never_overlap_or_leave_the_chunk() {
        assert_eq!(sample_ranges(1000), vec![(0, 1000)]);
        assert_eq!(sample_ranges(SAMPLE_BYTES), vec![(0, SAMPLE_BYTES)]);
        for bytes in [SAMPLE_BYTES + 4, 2 * SAMPLE_BYTES, 3 * SAMPLE_BYTES - 4] {
            let ranges = sample_ranges(bytes);
            assert_eq!(ranges.len(), 2, "{bytes}");
            assert_eq!(ranges[1].0 + ranges[1].1, bytes, "ends at the chunk end");
        }
        assert_eq!(
            sample_ranges(SAMPLE_BYTES + 4),
            vec![(0, SAMPLE_BYTES), (SAMPLE_BYTES, 4)]
        );
        for bytes in [4, 8, 4096, 4100, 8192, 12_288, 20_000, 1 << 20] {
            let ranges = sample_ranges(bytes);
            for (offset, len) in &ranges {
                assert!(*len > 0 && offset + len <= bytes, "{bytes}: {offset}+{len}");
                assert_eq!((offset % 4, len % 4), (0, 0));
                assert!(*len <= SAMPLE_BYTES, "a range must fit its readback slot");
            }
            for pair in ranges.windows(2) {
                assert!(pair[0].0 + pair[0].1 <= pair[1].0, "{bytes}: overlap");
            }
        }
    }

    #[test]
    fn every_chunk_has_its_own_pattern() {
        for word in [0usize, 1, 1023, 65_536, 67_108_863] {
            let mut seen = std::collections::HashSet::new();
            for index in 0..16 {
                assert!(
                    seen.insert(chunk_word(index, word)),
                    "chunk {index} repeats another chunk's word {word}"
                );
            }
        }
        assert_ne!(chunk_word(0, 1), chunk_word(0, 2));
        assert_eq!(chunk_word(3, 77), chunk_word(3, 77));
    }

    fn complete_report() -> StressReport {
        StressReport {
            chunks_planned: 16,
            chunks_done: 16,
            copied_bytes: 1,
            verified_chunks: 16,
            view_verified_chunks: 16,
            final_view_verified_chunks: 16,
            ..StressReport::default()
        }
    }

    #[test]
    fn a_complete_verified_stress_copy_is_not_a_mismatch() {
        assert!(!stress_mismatch(&complete_report(), true));
        assert!(!stress_mismatch(&complete_report(), false));
    }

    #[test]
    fn an_unfinished_copy_or_a_failed_readback_is_a_mismatch() {
        let mut report = complete_report();
        report.chunks_done = 15;
        assert!(stress_mismatch(&report, true));
        assert!(stress_mismatch(&report, false));
        let mut report = complete_report();
        report.verified_chunks = 15;
        assert!(stress_mismatch(&report, false));
    }

    #[test]
    fn the_view_counts_matter_only_when_a_cpu_view_exists() {
        let mut report = complete_report();
        report.view_verified_chunks = 0;
        report.final_view_verified_chunks = 0;
        assert!(stress_mismatch(&report, true));
        assert!(!stress_mismatch(&report, false));
        let mut report = complete_report();
        report.final_view_verified_chunks = 15;
        assert!(stress_mismatch(&report, true));
        assert!(!stress_mismatch(&report, false));
    }

    /// A buffer holding every chunk's pattern, for exercising the CPU-side checks.
    fn patterned_view(plan: &[Chunk]) -> Vec<u8> {
        let total = plan.iter().map(|c| c.bytes).sum::<u64>() as usize;
        let mut view = vec![0u8; total];
        for chunk in plan {
            let start = chunk.offset as usize;
            for (word, bytes) in view[start..start + chunk.bytes as usize]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .enumerate()
            {
                bytes.copy_from_slice(&chunk_word(chunk.index, word).to_le_bytes());
            }
        }
        view
    }

    #[test]
    fn the_view_check_accepts_a_correct_buffer_and_rejects_a_corrupted_sample() {
        let plan = chunk_plan(5 * 64 * KIB, 2 * 64 * KIB);
        let mut view = patterned_view(&plan);
        assert_eq!(view_verified_chunks(&view, &plan), 3);

        let hit = plan[1].offset as usize + sample_ranges(plan[1].bytes)[2].0 as usize + 10;
        view[hit] ^= 0xFF;
        assert_eq!(view_verified_chunks(&view, &plan), 2);
        assert!(!view_chunk_ok(&view, &plan[1]));
        assert!(view_chunk_ok(&view, &plan[0]));
    }

    #[test]
    fn a_chunk_overwritten_by_a_later_one_fails_the_final_pass() {
        let plan = chunk_plan(4 * 64 * KIB, 64 * KIB);
        let mut view = patterned_view(&plan);
        let second = plan[1];
        let third = plan[2];
        let (first_half, rest) = view.split_at_mut(third.offset as usize);
        first_half[second.offset as usize..][..second.bytes as usize]
            .copy_from_slice(&rest[..third.bytes as usize]);
        assert_eq!(view_verified_chunks(&view, &plan), 3);
    }

    #[test]
    fn a_view_too_short_for_the_chunks_verifies_nothing() {
        let plan = chunk_plan(2 * 64 * KIB, 64 * KIB);
        assert_eq!(view_verified_chunks(&[], &plan), 0);
        assert_eq!(
            view_verified_chunks(&patterned_view(&plan)[..64 * 1024], &plan),
            1
        );
    }
}
