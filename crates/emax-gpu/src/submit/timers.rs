//! Timestamp brackets for the queues the frame log measures.
//!
//! Each logged queue owns a timestamp query heap, a readback buffer that stays mapped for the
//! spine's life, one begin list and one end list per slot, and a lock-free ring of free slots.
//! The submit thread puts `[begin, ...lists, end]` in one `ExecuteCommandLists` call, without
//! waiting; the completion thread reads the two ticks once the queue's fence has passed the
//! submission they belong to, then releases the slot.
//!
//! The copy queue has timers only when the adapter reports
//! `CopyQueueTimestampQueriesSupported` and its frequency is readable; otherwise its batches run
//! untimed and the frame log reports unknown durations for them.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FEATURE_D3D12_OPTIONS3, D3D12_FEATURE_DATA_D3D12_OPTIONS3, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_READBACK, D3D12_QUERY_HEAP_DESC, D3D12_QUERY_HEAP_TYPE,
    D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP, D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
    D3D12_QUERY_TYPE_TIMESTAMP, D3D12_RANGE, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12CommandAllocator,
    ID3D12CommandList, ID3D12CommandQueue, ID3D12Device, ID3D12GraphicsCommandList,
    ID3D12PipelineState, ID3D12QueryHeap, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::core::Interface;

use super::queues::{Queues, list_type};
use crate::error::GpuError;
use crate::ownership::{QUEUES, QueueKind};

/// One queue's timers, indexed by [`QueueKind`]. Copy stays `None` when the adapter cannot
/// timestamp its queues.
pub(crate) type QueueTimerSet = [Option<Arc<QueueTimers>>; QUEUES];

/// Creates the timestamp timers for the logged queues: direct and compute always, copy only when
/// the adapter reports support. With `slots` zero the frame log still assembles records, but
/// without timers. The returned flag is true only when the copy timers exist and are usable.
pub(crate) fn create(
    dev: &ID3D12Device,
    queues: &Queues,
    slots: usize,
) -> Result<(QueueTimerSet, bool), GpuError> {
    let mut timers: QueueTimerSet = std::array::from_fn(|_| None);
    if slots == 0 {
        return Ok((timers, false));
    }
    for kind in [QueueKind::Direct, QueueKind::Compute] {
        let queue_timers = QueueTimers::new(dev, queues.queue(kind), kind, slots)?;
        timers[kind as usize] = Some(Arc::new(queue_timers));
    }
    if !copy_timestamp_queries_supported(dev) {
        return Ok((timers, false));
    }
    let copy = QueueTimers::new_copy(dev, queues.queue(QueueKind::Copy), QueueKind::Copy, slots)?;
    match copy {
        Some(queue_timers) => {
            timers[QueueKind::Copy as usize] = Some(Arc::new(queue_timers));
            Ok((timers, true))
        }
        None => Ok((timers, false)),
    }
}

/// The two ticks one timed batch's slot resolved, in the queue's timestamp units.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    pub begin: u64,
    pub end: u64,
}

/// One held slot's bracket lists, ready to execute around the batch's own lists.
pub(crate) struct TimedBatch {
    pub slot: usize,
    pub begin: ID3D12CommandList,
    pub end: ID3D12CommandList,
}

/// One queue's timestamp timers. The submit thread takes slots and executes their bracket lists;
/// the completion thread reads the ticks and releases the slots.
pub(crate) struct QueueTimers {
    /// The heap must outlive the end lists that resolve its queries.
    #[expect(
        dead_code,
        reason = "the query heap must outlive the recorded resolves, like the readback buffer"
    )]
    heap: ID3D12QueryHeap,
    readback: ID3D12Resource,
    /// The mapped start of `readback`, read on the completion thread after the queue's fence has
    /// passed. Kept mapped for the timers' whole life; `Drop` unmaps it.
    mapped: *mut u64,
    frequency: u64,
    free: FreeSlots,
    begin: Vec<ID3D12CommandList>,
    end: Vec<ID3D12CommandList>,
    /// Every bracket list's allocator, kept alive because a closed list may be executed for as
    /// long as its timers live and its allocator must not be reset in that time.
    #[expect(
        dead_code,
        reason = "dropping an allocator before its list has executed is invalid"
    )]
    allocators: Vec<ID3D12CommandAllocator>,
}

impl QueueTimers {
    fn new(
        dev: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        kind: QueueKind,
        slots: usize,
    ) -> Result<Self, GpuError> {
        let frequency = read_frequency(queue, kind)?;
        Self::with_frequency(dev, kind, slots, frequency)
    }

    /// The copy queue's timers, or `None` when the adapter cannot timestamp it. An unsupported
    /// copy queue fails `GetTimestampFrequency` with `E_FAIL`, and a zero frequency is no
    /// support either; both mean copy batches run untimed rather than failing the spine.
    fn new_copy(
        dev: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        kind: QueueKind,
        slots: usize,
    ) -> Result<Option<Self>, GpuError> {
        // SAFETY: the queue is live and the call only reads its timestamp frequency.
        let frequency = match unsafe { queue.GetTimestampFrequency() } {
            Ok(0) => return Ok(None),
            Ok(frequency) => frequency,
            Err(cause) if cause.code() == E_FAIL => return Ok(None),
            Err(cause) => {
                return Err(timer_error(
                    kind,
                    format!("reading the timestamp frequency failed: {cause}"),
                ));
            }
        };
        Self::with_frequency(dev, kind, slots, frequency).map(Some)
    }

    /// Builds the timers around an already-read frequency.
    fn with_frequency(
        dev: &ID3D12Device,
        kind: QueueKind,
        slots: usize,
        frequency: u64,
    ) -> Result<Self, GpuError> {
        let query_count = slots
            .checked_mul(2)
            .and_then(|count| u32::try_from(count).ok())
            .ok_or_else(|| timer_error(kind, "the slot count does not fit a query heap"))?;
        let byte_len = slots
            .checked_mul(2 * std::mem::size_of::<u64>())
            .ok_or_else(|| timer_error(kind, "the slot count overflows the readback buffer"))?;
        let width = u64::try_from(byte_len)
            .map_err(|_| timer_error(kind, "the readback buffer is too large"))?;

        let heap_desc = D3D12_QUERY_HEAP_DESC {
            Type: heap_type(kind),
            Count: query_count,
            NodeMask: 0,
        };
        let mut heap: Option<ID3D12QueryHeap> = None;
        // SAFETY: `heap_desc` outlives the call, the device is live, and `heap` is a valid out
        // slot for the requested interface.
        unsafe { dev.CreateQueryHeap(&heap_desc, &mut heap) }.map_err(|cause| {
            timer_error(kind, format!("creating the query heap failed: {cause}"))
        })?;
        let heap = heap.ok_or_else(|| timer_error(kind, "the device returned no query heap"))?;

        let heap_props = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: width,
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
        };
        let mut readback: Option<ID3D12Resource> = None;
        // SAFETY: the heap properties and description outlive the call, the device is live, a
        // buffer passes no optimized clear value, and the resource starts in the copy-dest state
        // that `ResolveQueryData` writes into.
        unsafe {
            dev.CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut readback,
            )
        }
        .map_err(|cause| {
            timer_error(
                kind,
                format!("creating the readback buffer failed: {cause}"),
            )
        })?;
        let readback =
            readback.ok_or_else(|| timer_error(kind, "the device returned no readback buffer"))?;

        let mut begin = Vec::with_capacity(slots);
        let mut end = Vec::with_capacity(slots);
        let mut allocators = Vec::with_capacity(slots * 2);
        for slot in 0..slots {
            let first = slot
                .checked_mul(2)
                .and_then(|index| u32::try_from(index).ok())
                .ok_or_else(|| timer_error(kind, "a query index does not fit the heap"))?;
            let (begin_list, begin_allocator) =
                bracket_list(dev, kind, &heap, &readback, first, None)?;
            begin.push(begin_list);
            allocators.push(begin_allocator);
            let (end_list, end_allocator) = bracket_list(
                dev,
                kind,
                &heap,
                &readback,
                first + 1,
                Some((first, u64::from(first) * 8)),
            )?;
            end.push(end_list);
            allocators.push(end_allocator);
        }

        let range = D3D12_RANGE {
            Begin: 0,
            End: byte_len,
        };
        let mut mapped: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: the readback resource and `range` outlive the call, and `mapped` is a valid out
        // slot for the mapped base address. The range declares the whole buffer readable by the
        // CPU; the buffer stays mapped for the timers' whole life.
        unsafe { readback.Map(0, Some(&range), Some(&mut mapped)) }.map_err(|cause| {
            timer_error(
                kind,
                format!("mapping the timer readback buffer failed: {cause}"),
            )
        })?;
        if mapped.is_null() {
            return Err(timer_error(
                kind,
                "the timer readback buffer mapped to a null pointer",
            ));
        }

        Ok(Self {
            heap,
            readback,
            mapped: mapped.cast::<u64>(),
            frequency,
            free: FreeSlots::new(slots),
            begin,
            end,
            allocators,
        })
    }

    /// The queue's timestamp frequency in Hz.
    pub(crate) fn frequency(&self) -> u64 {
        self.frequency
    }

    /// Takes a free slot and clones its bracket lists, or `None` when every slot is held. The
    /// cloned lists keep their allocators alive through the timers' own `allocators` field.
    /// Never waits.
    pub(crate) fn take(&self) -> Option<TimedBatch> {
        let slot = self.free.try_acquire()?;
        let begin = self.begin.get(slot).cloned();
        let end = self.end.get(slot).cloned();
        match (begin, end) {
            (Some(begin), Some(end)) => Some(TimedBatch { slot, begin, end }),
            _ => {
                // The ring and the list vectors are built together, so this cannot happen
                // unless the type is changed incorrectly; a slot with no bracket is released
                // rather than leaked.
                self.free.release(slot);
                None
            }
        }
    }

    /// Reads the slot's two ticks and releases it.
    ///
    /// The caller must call this only once the queue's fence has reached the submission whose
    /// end list resolved the slot, so the GPU has finished writing both ticks.
    pub(crate) fn finish(&self, slot: usize) -> Timing {
        debug_assert!(
            slot < self.free.len(),
            "a slot comes from the ring and is below its length"
        );
        let timing = {
            // SAFETY: `slot` was issued by `FreeSlots`, so `2 * slot + 1` is inside the
            // `2 * slots` u64s of the mapped readback buffer, which this owner keeps alive and
            // mapped until after every queue has passed the work that resolves it. The mapped
            // base is aligned for a `u64`, and every slot's pair starts at a multiple of 16
            // bytes. The completion thread is the only reader, and it reads only after the
            // queue's fence has passed the submission, which orders the GPU's resolve before
            // these reads. `read_volatile` keeps the compiler from reusing an earlier value.
            unsafe {
                let pair = self.mapped.add(slot * 2);
                Timing {
                    begin: pair.read_volatile(),
                    end: pair.add(1).read_volatile(),
                }
            }
        };
        self.free.release(slot);
        timing
    }
}

impl Drop for QueueTimers {
    fn drop(&mut self) {
        // SAFETY: the readback resource is live and was mapped once above. No queue can still
        // resolve into it: the spine drains every queue before its timers drop, and leaks them
        // when the GPU's state is unknown.
        unsafe { self.readback.Unmap(0, None) };
    }
}

// SAFETY: the only field that is not already `Send + Sync` is `mapped`, a pointer into the
// readback buffer this value owns. Both the submit thread and the completion thread hold an
// `Arc<QueueTimers>`; the submit thread only clones the bracket lists and never touches the
// pointer, and the completion thread reads it only after the queue's fence has passed the
// submission whose end list resolved the slot, which orders the GPU write before the read. The
// buffer outlives every clone because `QueueTimers` owns it and unmaps it only when the last
// clone drops, after which no thread can read.
unsafe impl Send for QueueTimers {}
// SAFETY: the same ownership and fence argument as the `Send` impl above: the submit thread
// never dereferences `mapped`, and the completion thread reads it only after the queue's fence
// has passed the submission that resolved the slot.
unsafe impl Sync for QueueTimers {}

/// The lock-free ring of free timer slots. One thread takes a slot per batch and the completion
/// thread releases it after reading; neither ever waits for the other.
struct FreeSlots {
    in_use: Box<[AtomicBool]>,
    next: AtomicUsize,
}

impl FreeSlots {
    fn new(slots: usize) -> Self {
        let in_use = (0..slots)
            .map(|_| AtomicBool::new(false))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            in_use,
            next: AtomicUsize::new(0),
        }
    }

    fn len(&self) -> usize {
        self.in_use.len()
    }

    fn try_acquire(&self) -> Option<usize> {
        if self.in_use.is_empty() {
            return None;
        }
        for _ in 0..self.in_use.len() {
            let index = self.next.fetch_add(1, Ordering::Relaxed) % self.in_use.len();
            if self.in_use[index]
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return Some(index);
            }
        }
        None
    }

    fn release(&self, slot: usize) {
        if let Some(free) = self.in_use.get(slot) {
            free.store(false, Ordering::Release);
        }
    }
}

/// Records and closes one bracket list for query `query`. `resolve` is `Some((start, offset))`
/// for a slot's end list, which also resolves the pair beginning at `start` into the readback
/// buffer at that byte offset.
fn bracket_list(
    dev: &ID3D12Device,
    kind: QueueKind,
    heap: &ID3D12QueryHeap,
    readback: &ID3D12Resource,
    query: u32,
    resolve: Option<(u32, u64)>,
) -> Result<(ID3D12CommandList, ID3D12CommandAllocator), GpuError> {
    // SAFETY: the device is live and the list type is a plain value.
    let allocator: ID3D12CommandAllocator = unsafe { dev.CreateCommandAllocator(list_type(kind)) }
        .map_err(|cause| {
            timer_error(kind, format!("creating a timer allocator failed: {cause}"))
        })?;
    // SAFETY: the allocator is live and matches the list type; the list starts with no pipeline
    // state bound.
    let list: ID3D12GraphicsCommandList = unsafe {
        dev.CreateCommandList(0, list_type(kind), &allocator, None::<&ID3D12PipelineState>)
    }
    .map_err(|cause| timer_error(kind, format!("creating a timer list failed: {cause}")))?;

    // SAFETY: the list is recording, the query heap matches the list's type, and `query` is
    // below the heap's query count.
    unsafe { list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, query) };
    if let Some((start, offset)) = resolve {
        // SAFETY: the list is recording, `start` and the next query are inside the heap, and the
        // readback buffer is in `COPY_DEST`, which `ResolveQueryData` requires.
        unsafe {
            list.ResolveQueryData(heap, D3D12_QUERY_TYPE_TIMESTAMP, start, 2, readback, offset)
        };
    }
    // SAFETY: the list is in the recording state and only this function has touched it.
    unsafe { list.Close() }
        .map_err(|cause| timer_error(kind, format!("closing a timer list failed: {cause}")))?;

    // SAFETY: `list` and the heap outlive the call; the cast only changes the COM interface.
    let execute = list
        .cast::<ID3D12CommandList>()
        .map_err(|cause| timer_error(kind, format!("casting a timer list failed: {cause}")))?;
    Ok((execute, allocator))
}

/// Reads a queue's timestamp frequency, rejecting the zero a queue without timestamps reports.
fn read_frequency(queue: &ID3D12CommandQueue, kind: QueueKind) -> Result<u64, GpuError> {
    // SAFETY: the queue is live and the call only reads its timestamp frequency.
    let frequency = unsafe { queue.GetTimestampFrequency() }.map_err(|cause| {
        timer_error(
            kind,
            format!("reading the timestamp frequency failed: {cause}"),
        )
    })?;
    if frequency == 0 {
        return Err(timer_error(
            kind,
            "the queue reported a zero timestamp frequency",
        ));
    }
    Ok(frequency)
}

/// The query heap type a queue's timestamps need: copy queues have their own heap type.
fn heap_type(kind: QueueKind) -> D3D12_QUERY_HEAP_TYPE {
    match kind {
        QueueKind::Copy => D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP,
        QueueKind::Direct | QueueKind::Compute => D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
    }
}

/// Whether the adapter reports copy queue timestamp support. A failed query means no support.
fn copy_timestamp_queries_supported(dev: &ID3D12Device) -> bool {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
    // SAFETY: `options` is a writable structure of exactly the size passed, the device is live,
    // and the call only fills the structure.
    let checked = unsafe {
        dev.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS3,
            (&raw mut options).cast(),
            std::mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS3>() as u32,
        )
    }
    .is_ok();
    checked && options.CopyQueueTimestampQueriesSupported.as_bool()
}

fn timer_error(kind: QueueKind, reason: impl Into<String>) -> GpuError {
    GpuError::TimerSetup {
        queue: kind,
        reason: reason.into(),
    }
}
