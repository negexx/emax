//! What the heap probes share: the size search and the GPU copy check.
//!
//! The search only opens and closes heaps. GPU work is one copy of at most
//! [`MAX_SAFE_COPY_BYTES`], plus one full-size copy when the context asks for stress.
//!
//! An opened heap and its backing memory are owned by [`OpenHeap`], which releases them in
//! the only safe order: heap released, device checked, fence round trip, backing freed.

use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{WAIT_EVENT, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_FENCE_FLAG_NONE,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
    D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_GENERIC_READ,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue,
    ID3D12Device3, ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Heap, ID3D12PipelineState,
    ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::{HRESULT, Interface};

use super::MAX_SAFE_COPY_BYTES;
use super::bisect::largest_success;
use super::context::{
    Halt, InjectedOom, ProbeContext, alive, commit_headroom, halt_from_gpu_error, physical_free,
    record_commit_snapshot, step,
};
use super::memory::MappedView;
use super::outcome::{MeasuredValue, Measurements, Record, Verdict, hresult_hex};
use super::stress_copy::{STRESS_CHUNK_BYTES, StressReport, chunked_copy, stress_mismatch};
use crate::device::{GpuDevice, OwnedEvent};
use crate::error::GpuError;

pub(super) const MIB: u64 = 1 << 20;
const GRANULARITY: u64 = 64 << 10;
const SMALLEST_HEAP: u64 = 64 * MIB;
const LARGEST_HEAP: u64 = 4096 * MIB;
const NEAR_LARGEST_HEAP: u64 = 4095 * MIB;
/// The probe must leave the machine usable. No size is ever tried unless the system could
/// commit it with this much to spare, both at the start of the search (a hard cap on the
/// search) and right before each allocation. A failed `OpenExistingHeapFromAddress` near the
/// commit limit (E_OUTOFMEMORY) was also seen to keep its commit charge for the rest of the
/// process, which this keeps the search away from.
pub(crate) const COMMIT_MARGIN: u64 = 2048 * MIB;
const ERROR_COMMITMENT_LIMIT: i32 = 0x8007_05AF_u32 as i32;
const SAFE_COPY_WAIT_MS: u32 = 10_000;
const SETTLE_POLLS: u32 = 10;
const SETTLE_PAUSE: Duration = Duration::from_millis(100);

/// Where a probe's heap memory comes from and how it is opened.
pub(super) trait HeapSource {
    type Backing;

    /// Whether, in default mode, the copy-check heap is opened at the largest size the search
    /// found (the address source) or sized just to the copy (the leaky file-mapping sources).
    const FINAL_HEAP_AT_MAX: bool;

    fn create(bytes: usize) -> Result<Self::Backing, GpuError>;

    fn open_raw(
        device: &ID3D12Device3,
        backing: &Self::Backing,
    ) -> windows::core::Result<ID3D12Heap>;

    /// The backing memory as the CPU sees it, for verifying what the GPU wrote. Empty when the
    /// source has no CPU view.
    fn view(backing: &Self::Backing) -> MappedView<'_>;
}

/// An opened heap together with the memory behind it. Dropping it releases the heap first, then
/// checks the device and does a fence round trip so the runtime has let go of the heap, and only
/// then frees the backing (struct fields drop after `Drop::drop`, in declaration order).
pub(super) struct OpenHeap<'d, S: HeapSource> {
    dev: &'d GpuDevice,
    heap: ManuallyDrop<ID3D12Heap>,
    released: bool,
    backing: S::Backing,
}

impl<'d, S: HeapSource> OpenHeap<'d, S> {
    /// On failure no heap exists and `backing` is dropped here.
    pub(super) fn open(
        dev: &'d GpuDevice,
        device3: &ID3D12Device3,
        backing: S::Backing,
    ) -> windows::core::Result<Self> {
        let heap = S::open_raw(device3, &backing)?;
        Ok(Self {
            dev,
            heap: ManuallyDrop::new(heap),
            released: false,
            backing,
        })
    }

    fn heap(&self) -> &ID3D12Heap {
        &self.heap
    }

    fn view(&self) -> MappedView<'_> {
        S::view(&self.backing)
    }

    /// Releases the heap, checks the device, and waits for the GPU, in that order. The backing
    /// is freed when `self` drops after this returns, even on `Err`.
    fn release_in_order(&mut self) -> Result<(), Halt> {
        if self.released {
            return Ok(());
        }
        self.released = true;
        // SAFETY: `released` makes this run at most once, and nothing reads `heap` afterwards:
        // the only callers are `close` and `Drop`, both of which end the value's use.
        unsafe { ManuallyDrop::drop(&mut self.heap) };
        fence_round_trip(self.dev)
    }

    /// Normal teardown, reporting a lost device or a failed fence.
    pub(super) fn close(mut self) -> Result<(), Halt> {
        self.release_in_order()
    }

    /// Gives up the heap and its backing for good, never releasing them. Used when the GPU may
    /// still be using the memory, where freeing it would be a use-after-free.
    fn leak(self) {
        std::mem::forget(self);
    }

    /// The chunked stress copy of the first `bytes` of the heap; see [`chunked_copy`].
    fn stress_copy_check(&self, bytes: u64, report: &mut StressReport) -> Result<(), CopyFailure> {
        self.chunked_copy_check(bytes, STRESS_CHUNK_BYTES, report)
    }

    pub(super) fn chunked_copy_check(
        &self,
        bytes: u64,
        chunk_bytes: u64,
        report: &mut StressReport,
    ) -> Result<(), CopyFailure> {
        chunked_copy(
            self.dev,
            self.heap(),
            self.view(),
            bytes,
            chunk_bytes,
            report,
        )
    }

    /// GPU-copies `bytes` into this heap and verifies them through the CPU view.
    fn copy_check(&self, bytes: u64, wait_ms: u32) -> Result<CopyReport, CopyFailure> {
        copy_and_verify(self.dev, self.heap(), self.view(), bytes, wait_ms)
    }

    /// Test seam: the chunked stress copy over an arbitrary plan, for the deliberate-overlap
    /// test.
    #[cfg(test)]
    pub(super) fn chunked_copy_check_with_plan(
        &self,
        plan: &[super::stress_copy::Chunk],
        report: &mut StressReport,
    ) -> Result<(), CopyFailure> {
        super::stress_copy::chunked_copy_with_plan(self.dev, self.heap(), self.view(), plan, report)
    }

    /// Ends a failed copy check: leaks everything if the GPU may still be using the memory,
    /// otherwise closes in order. Returns the halt to report.
    fn settle_failure(self, failure: CopyFailure) -> Halt {
        if failure.gpu_busy {
            self.leak();
        } else {
            drop(self);
        }
        failure.halt
    }
}

impl<S: HeapSource> Drop for OpenHeap<'_, S> {
    fn drop(&mut self) {
        let _ = self.release_in_order();
    }
}

/// A failed copy check. `gpu_busy` is set when the work was already submitted, so the GPU may
/// still read or write the heap's memory.
pub(super) struct CopyFailure {
    pub(super) halt: Halt,
    gpu_busy: bool,
}

impl CopyFailure {
    pub(super) fn busy(halt: Halt) -> Self {
        Self {
            halt,
            gpu_busy: true,
        }
    }
}

impl From<Halt> for CopyFailure {
    fn from(halt: Halt) -> Self {
        Self {
            halt,
            gpu_busy: false,
        }
    }
}

enum Attempt {
    Opened {
        ms: f64,
    },
    /// Not tried: the system's commit headroom was too small for the size plus a margin.
    CommitLimited,
    AllocFailed(i32),
    OpenFailed(i32),
}

impl Attempt {
    fn opened(&self) -> bool {
        matches!(self, Attempt::Opened { .. })
    }
}

fn fence_round_trip(dev: &GpuDevice) -> Result<(), Halt> {
    alive(dev)?;
    match dev.fence_round_trip() {
        Ok(()) => alive(dev),
        Err(e) => {
            alive(dev)?;
            Err(halt_from_gpu_error("fence", &e))
        }
    }
}

/// The kernel gives a closed heap's commit charge back a little after the handle closes, so a
/// commit-limit failure right after the previous attempt may be that lag and not a real limit.
/// Retry for about a second before calling it a failure.
fn create_with_retry<S: HeapSource>(bytes: usize) -> Result<S::Backing, GpuError> {
    const RETRIES: u32 = 10;
    const PAUSE: Duration = Duration::from_millis(100);
    let mut result = S::create(bytes);
    for _ in 0..RETRIES {
        match &result {
            Err(e) if e.hresult() == ERROR_COMMITMENT_LIMIT => {
                std::thread::sleep(PAUSE);
                result = S::create(bytes);
            }
            _ => break,
        }
    }
    result
}

/// One open/close cycle. The heap is released, then the device is checked and a fence round
/// trip done, and only then is the backing memory freed.
fn attempt<S: HeapSource>(
    dev: &GpuDevice,
    device3: &ID3D12Device3,
    bytes: u64,
) -> Result<Attempt, Halt> {
    if commit_headroom().is_some_and(|headroom| headroom < bytes + COMMIT_MARGIN) {
        return Ok(Attempt::CommitLimited);
    }
    let backing = match create_with_retry::<S>(bytes as usize) {
        Ok(backing) => backing,
        Err(e) => {
            alive(dev)?;
            return Ok(Attempt::AllocFailed(e.hresult()));
        }
    };
    let start = Instant::now();
    let opened = OpenHeap::<S>::open(dev, device3, backing);
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    match opened {
        Ok(open) => {
            open.close()?;
            Ok(Attempt::Opened { ms })
        }
        Err(e) => {
            alive(dev)?;
            Ok(Attempt::OpenFailed(e.code().0))
        }
    }
}

/// Where the search stops: the lower of the caller's ceiling and what the commit headroom
/// allows. `commit_limited_max` is set when the headroom, not the ceiling, set the top.
#[derive(Debug, PartialEq, Eq)]
struct SearchTop {
    top: u64,
    commit_limited_max: Option<u64>,
}

fn search_top(ceiling: u64, headroom: Option<u64>) -> SearchTop {
    let ceiling = ceiling.min(LARGEST_HEAP) / GRANULARITY * GRANULARITY;
    let cap =
        headroom.map(|headroom| headroom.saturating_sub(COMMIT_MARGIN) / GRANULARITY * GRANULARITY);
    match cap {
        Some(cap) if cap < ceiling => SearchTop {
            top: cap,
            commit_limited_max: Some(cap),
        },
        _ => SearchTop {
            top: ceiling,
            commit_limited_max: None,
        },
    }
}

/// `top_limit` is the search cap set by the headroom at the start. A size skipped for lack of
/// headroom in the middle of the search limits the result the same way, at that size.
fn commit_limited_max(top_limit: Option<u64>, tried: &[(u64, Attempt)]) -> Option<u64> {
    top_limit.or_else(|| {
        tried
            .iter()
            .filter(|(_, result)| matches!(result, Attempt::CommitLimited))
            .map(|(size, _)| *size)
            .min()
    })
}

struct Search {
    max_bytes: u64,
    ok_4095_mib: bool,
    ok_4096_mib: bool,
    open_ms: f64,
    /// Stage and HRESULT of the smallest failing size above `max_bytes`.
    fail_above_max: Option<(&'static str, i32)>,
    attempts: u32,
    /// Set when the commit headroom, not a driver or runtime failure, bounded the search. The
    /// real maximum is then at least `max_bytes` and may be as large as this.
    commit_limited_max: Option<u64>,
}

fn search<S: HeapSource>(
    dev: &GpuDevice,
    device3: &ID3D12Device3,
    ceiling: u64,
) -> Result<Search, Halt> {
    let mut tried: Vec<(u64, Attempt)> = Vec::new();
    let mut try_size = |bytes: u64| -> Result<bool, Halt> {
        let result = attempt::<S>(dev, device3, bytes)?;
        let ok = result.opened();
        tried.push((bytes, result));
        Ok(ok)
    };

    let SearchTop {
        top,
        commit_limited_max: top_limit,
    } = search_top(ceiling, commit_headroom());

    let max_bytes = if top < SMALLEST_HEAP || !try_size(SMALLEST_HEAP)? {
        0
    } else if top == SMALLEST_HEAP {
        SMALLEST_HEAP
    } else if top < LARGEST_HEAP {
        if try_size(top)? {
            top
        } else {
            largest_success(SMALLEST_HEAP, top, GRANULARITY, &mut try_size)?
        }
    } else {
        let ok_4096 = try_size(LARGEST_HEAP)?;
        let ok_4095 = try_size(NEAR_LARGEST_HEAP)?;
        if ok_4096 {
            LARGEST_HEAP
        } else {
            let (low, high) = if ok_4095 {
                (NEAR_LARGEST_HEAP, LARGEST_HEAP)
            } else {
                (SMALLEST_HEAP, NEAR_LARGEST_HEAP)
            };
            largest_success(low, high, GRANULARITY, &mut try_size)?
        }
    };

    let succeeded = |size: u64| {
        tried
            .iter()
            .any(|(tried_size, result)| *tried_size == size && result.opened())
    };
    let open_ms = tried
        .iter()
        .find_map(|(size, result)| match result {
            Attempt::Opened { ms } if *size == max_bytes => Some(*ms),
            _ => None,
        })
        .unwrap_or(0.0);
    let fail_above_max = tried
        .iter()
        .filter(|(size, result)| *size > max_bytes && !result.opened())
        .min_by_key(|(size, _)| *size)
        .map(|(_, result)| match result {
            Attempt::CommitLimited => ("commit_headroom", ERROR_COMMITMENT_LIMIT),
            Attempt::AllocFailed(hresult) => ("alloc", *hresult),
            Attempt::OpenFailed(hresult) => ("open", *hresult),
            Attempt::Opened { .. } => ("open", 0),
        });
    Ok(Search {
        max_bytes,
        ok_4095_mib: succeeded(NEAR_LARGEST_HEAP),
        ok_4096_mib: succeeded(LARGEST_HEAP),
        open_ms,
        fail_above_max,
        attempts: tried.len() as u32,
        commit_limited_max: commit_limited_max(top_limit, &tried),
    })
}

/// What the copy-check phase will do, decided from the headroom right before it allocates.
#[derive(Debug, PartialEq, Eq)]
struct FinalPlan {
    /// Size of the heap to open for the copy check; `None` means the margin leaves no room.
    heap_bytes: Option<u64>,
    /// Why a smaller heap than the plan wanted was chosen, if one was.
    fell_back: Option<&'static str>,
    stress: StressPlan,
}

#[derive(Debug, PartialEq, Eq)]
enum StressPlan {
    Off,
    Run,
    Skip(&'static str),
}

const STRESS_SKIPPED_FOR_COMMIT: &str = "commit headroom below max_bytes + chunk + margin";
const STRESS_SKIPPED_FOR_PHYSICAL: &str = "free physical memory below max_bytes + chunk + margin";
const COMMIT_FALLBACK_REASON: &str =
    "commit headroom below max_bytes + margin; copied into a copy_bytes heap";
const PHYSICAL_FALLBACK_REASON: &str =
    "free physical memory below max_bytes + margin; copied into a copy_bytes heap";
/// An opened heap pins its pages in physical memory, which the commit headroom does not show
/// (a runner with little RAM had 8 GB of commit free and still ran out of memory). The big
/// copy-check heap is only opened with this much physical memory to spare.
const PHYSICAL_MARGIN: u64 = 1024 * MIB;

fn final_heap_plan(
    headroom: Option<u64>,
    physical_free: Option<u64>,
    max_bytes: u64,
    copy_bytes: u64,
    at_max: bool,
    stress: bool,
) -> FinalPlan {
    let fits_commit =
        |bytes: u64| headroom.is_none_or(|headroom| headroom >= bytes + COMMIT_MARGIN);
    let fits_physical =
        |bytes: u64| physical_free.is_none_or(|free| free >= bytes + PHYSICAL_MARGIN);
    let stress_plan = if !stress {
        StressPlan::Off
    } else if !fits_commit(max_bytes + STRESS_CHUNK_BYTES) {
        StressPlan::Skip(STRESS_SKIPPED_FOR_COMMIT)
    } else if !fits_physical(max_bytes + STRESS_CHUNK_BYTES) {
        StressPlan::Skip(STRESS_SKIPPED_FOR_PHYSICAL)
    } else {
        StressPlan::Run
    };
    let desired = if stress_plan == StressPlan::Run || at_max {
        max_bytes
    } else {
        copy_bytes
    };
    let (heap_bytes, fell_back) = if fits_commit(desired) && fits_physical(desired) {
        (Some(desired), None)
    } else if fits_commit(copy_bytes) {
        let reason = if fits_commit(desired) {
            PHYSICAL_FALLBACK_REASON
        } else {
            COMMIT_FALLBACK_REASON
        };
        (Some(copy_bytes), Some(reason))
    } else {
        (None, None)
    };
    FinalPlan {
        heap_bytes,
        fell_back,
        stress: stress_plan,
    }
}

const HR_E_OUTOFMEMORY: i32 = 0x8007_000E_u32 as i32;
const HR_NOT_ENOUGH_MEMORY: i32 = 0x8007_0008_u32 as i32;

/// Out-of-memory in the sense that matters here: the machine ran out of something, not the
/// driver refusing a request. Covers E_OUTOFMEMORY, ERROR_NOT_ENOUGH_MEMORY and the commit
/// limit.
fn is_out_of_memory(hresult: i32) -> bool {
    hresult == HR_E_OUTOFMEMORY
        || hresult == HR_NOT_ENOUGH_MEMORY
        || hresult == ERROR_COMMITMENT_LIMIT
}

/// What to do when the copy check fails with `hresult` at `stage`, against a heap of
/// `heap_bytes`.
#[derive(Debug, PartialEq, Eq)]
enum OomAction {
    /// A real failure: report it.
    Fail,
    /// Retry the copy against a heap of just `copy_bytes`; carries the reason to record.
    Fallback(String),
    /// Out of memory even at the smallest heap: an environment limit, not a failure.
    Skip,
}

/// Safe mode treats running out of memory as a limit of the machine. Against a bigger-than-needed
/// heap it falls back to a copy-sized one; if that is already what failed, it gives up without
/// calling it a failure. Stress mode, and every other error, stays a failure.
fn on_copy_oom(
    stage: &str,
    hresult: i32,
    stress: bool,
    heap_bytes: u64,
    copy_bytes: u64,
) -> OomAction {
    if stress || !is_out_of_memory(hresult) {
        OomAction::Fail
    } else if heap_bytes > copy_bytes {
        OomAction::Fallback(format!(
            "out of memory at {stage} with a max_bytes heap; copied into a copy_bytes heap"
        ))
    } else {
        OomAction::Skip
    }
}

/// The failure [`InjectedOom`] stands in for.
fn injected_oom(ctx: &ProbeContext, heap_bytes: u64, copy_bytes: u64) -> Option<Halt> {
    let inject = match ctx.injected_oom {
        InjectedOom::Never => false,
        InjectedOom::WhenLargerThanCopy => heap_bytes > copy_bytes,
        InjectedOom::Always => true,
    };
    inject.then_some(Halt::Failed {
        stage: "create_upload_buffer",
        hresult: HR_E_OUTOFMEMORY,
    })
}

/// One heap opened and copied into; on failure everything is already released or leaked as the
/// failure demands, and the halt is returned.
struct CopyAttempt<'d, S: HeapSource> {
    open: OpenHeap<'d, S>,
    report: CopyReport,
}

fn try_copy_at<'d, S: HeapSource>(
    ctx: &ProbeContext,
    dev: &'d GpuDevice,
    device3: &ID3D12Device3,
    heap_bytes: u64,
    copy_bytes: u64,
    physical_key: &str,
    m: &mut Measurements,
) -> Result<CopyAttempt<'d, S>, Halt> {
    let backing = create_with_retry::<S>(heap_bytes as usize)
        .map_err(|e| halt_from_gpu_error("alloc", &e))?;
    let open = step(dev, "open_heap", OpenHeap::<S>::open(dev, device3, backing))?;
    if let Some(free) = physical_free() {
        m.record(physical_key, MeasuredValue::Bytes(free));
    }
    if ctx.debug_layer {
        clear_validation_messages(dev)?;
    }
    let result = match injected_oom(ctx, heap_bytes, copy_bytes) {
        Some(halt) => Err(CopyFailure::from(halt)),
        None => open.copy_check(copy_bytes, SAFE_COPY_WAIT_MS),
    };
    match result {
        Ok(report) => Ok(CopyAttempt { open, report }),
        Err(failure) => {
            record_debug_layer_errors(dev, m);
            // Closes in order (heap, device check, fence, backing), or leaks if the GPU is busy.
            Err(open.settle_failure(failure))
        }
    }
}

enum CopyPhase<'d, S: HeapSource> {
    Copied {
        open: OpenHeap<'d, S>,
        report: CopyReport,
    },
    /// Out of memory even for the smallest heap.
    Skipped,
}

/// Opens a heap of `planned_heap` bytes and copies into it. If that runs out of memory (safe
/// mode only), the heap is released in order and the copy retried against a `copy_bytes` heap;
/// `copy_heap_bytes` records the size actually used and `copy_heap_fallback_reason` why it
/// shrank. `initial_fallback` is the reason when the plan had already picked the smaller heap.
fn copy_with_fallback<'d, S: HeapSource>(
    ctx: &ProbeContext,
    dev: &'d GpuDevice,
    device3: &ID3D12Device3,
    planned_heap: u64,
    copy_bytes: u64,
    initial_fallback: Option<String>,
    m: &mut Measurements,
) -> Result<CopyPhase<'d, S>, Halt> {
    let mut heap_bytes = planned_heap;
    let mut fallback = initial_fallback;
    let mut first = true;
    loop {
        let key = if first {
            "physical_free_after_open"
        } else {
            "physical_free_after_fallback_open"
        };
        match try_copy_at::<S>(ctx, dev, device3, heap_bytes, copy_bytes, key, m) {
            Ok(CopyAttempt { open, report }) => {
                m.record("copy_heap_bytes", MeasuredValue::Bytes(heap_bytes));
                if let Some(reason) = fallback {
                    m.record("copy_heap_fallback_reason", MeasuredValue::Text(reason));
                }
                return Ok(CopyPhase::Copied { open, report });
            }
            Err(halt @ Halt::Failed { stage, hresult }) => {
                match on_copy_oom(stage, hresult, ctx.stress, heap_bytes, copy_bytes) {
                    OomAction::Fallback(reason) => {
                        fallback = Some(reason);
                        heap_bytes = copy_bytes;
                        first = false;
                    }
                    OomAction::Skip => return Ok(CopyPhase::Skipped),
                    OomAction::Fail => return Err(halt),
                }
            }
            Err(halt) => return Err(halt),
        }
    }
}

/// Stage names for the three ways a fence wait can end without the fence being reached.
pub(super) struct WaitStages {
    pub timeout: &'static str,
    pub failed: &'static str,
    pub other: &'static str,
}

/// Why a fence wait did not return `WAIT_OBJECT_0`: a lost device wins, then a timeout, a
/// failed wait (with the thread's last error) and anything else (an abandoned wait) are told
/// apart.
pub(super) fn wait_failure_halt(dev: &GpuDevice, wait: WAIT_EVENT, stages: WaitStages) -> Halt {
    if let Err(removed) = alive(dev) {
        return removed;
    }
    classify_wait(wait, &stages)
}

fn classify_wait(wait: WAIT_EVENT, stages: &WaitStages) -> Halt {
    if wait == WAIT_TIMEOUT {
        Halt::Failed {
            stage: stages.timeout,
            hresult: HRESULT::from_win32(WAIT_TIMEOUT.0).0,
        }
    } else if wait == WAIT_FAILED {
        Halt::Failed {
            stage: stages.failed,
            hresult: windows::core::Error::from_thread().code().0,
        }
    } else {
        Halt::Failed {
            stage: stages.other,
            hresult: HRESULT::from_win32(wait.0).0,
        }
    }
}

pub(super) fn expected_word(index: usize) -> u32 {
    (index as u32).wrapping_mul(0x9E37_79B1) ^ 0xA5A5_A5A5
}

pub(super) fn buffer_desc(bytes: u64) -> D3D12_RESOURCE_DESC {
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
        Flags: D3D12_RESOURCE_FLAG_NONE,
        ..Default::default()
    }
}

struct CopyReport {
    copy_ms: f64,
    verified: bool,
}

/// Fills an upload buffer with a pattern, GPU-copies it into a buffer placed at offset 0 of
/// `heap`, waits, and checks the pattern through `view`, the CPU's own mapping of the same
/// memory. Every step is followed by a device-removed check.
fn copy_and_verify(
    dev: &GpuDevice,
    heap: &ID3D12Heap,
    view: MappedView<'_>,
    bytes: u64,
    wait_ms: u32,
) -> Result<CopyReport, CopyFailure> {
    let upload_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    };
    let desc = buffer_desc(bytes);

    let mut upload: Option<ID3D12Resource> = None;
    // SAFETY: the properties, description and out slot outlive the call; the device is live.
    step(dev, "create_upload_buffer", unsafe {
        dev.device.CreateCommittedResource(
            &upload_props,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            None,
            &mut upload,
        )
    })?;
    let upload = upload.ok_or(Halt::Failed {
        stage: "create_upload_buffer",
        hresult: windows::Win32::Foundation::E_POINTER.0,
    })?;

    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
    step(dev, "map_upload_buffer", unsafe {
        upload.Map(0, None, Some(&mut mapped))
    })?;
    // SAFETY: Map succeeded, so `mapped` points at `bytes` writable bytes that stay mapped
    // until the Unmap below; nothing else references them.
    let staging = unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), bytes as usize) };
    for (index, chunk) in staging.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        chunk.copy_from_slice(&expected_word(index).to_le_bytes());
    }
    // SAFETY: the resource is mapped (above) and `staging` is not used past this point.
    unsafe { upload.Unmap(0, None) };

    // Heaps opened from existing memory carry D3D12_HEAP_FLAG_SHARED_CROSS_ADAPTER, so buffers
    // placed in them must say ALLOW_CROSS_ADAPTER.
    let placed_desc = D3D12_RESOURCE_DESC {
        Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
        ..desc
    };
    let mut placed: Option<ID3D12Resource> = None;
    // SAFETY: `heap` is a live open heap at least `bytes` long; the description and out slot
    // outlive the call.
    step(dev, "create_placed_buffer", unsafe {
        dev.device.CreatePlacedResource(
            heap,
            0,
            &placed_desc,
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut placed,
        )
    })?;
    let placed = placed.ok_or(Halt::Failed {
        stage: "create_placed_buffer",
        hresult: windows::Win32::Foundation::E_POINTER.0,
    })?;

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
    // SAFETY: both resources are live buffers of `bytes` bytes in the states set at creation
    // (COPY_DEST for the destination, GENERIC_READ for the source); the list is recording.
    unsafe { list.CopyBufferRegion(&placed, 0, &upload, 0, bytes) };
    // SAFETY: the list is in the recording state.
    step(dev, "close_list", unsafe { list.Close() })?;

    // SAFETY: the device is live; the arguments are plain values.
    let fence: ID3D12Fence = step(dev, "create_fence", unsafe {
        dev.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)
    })?;
    let event = step(dev, "create_event", OwnedEvent::new())?;
    let command_list = step(dev, "cast_list", list.cast::<ID3D12CommandList>())?;
    // SAFETY: `fence` and `event.0` are live. This is the last fallible step before submission,
    // so if it fails nothing was submitted and the guard may close the handle; every failure
    // after submission leaks the event because the runtime may still signal it. No fault seam
    // makes `Signal`, `SetEventOnCompletion` or `WaitForSingleObject` fail, so this ordering is
    // the only testable guarantee.
    step(dev, "set_event", unsafe {
        fence.SetEventOnCompletion(1, event.0)
    })?;

    // When the GPU may still be using what was submitted, nothing it touches may be released:
    // forget every object (the event too, since the GPU may still signal it).
    macro_rules! leak_gpu_objects {
        () => {
            std::mem::forget((event, upload, placed, queue, allocator, list, fence))
        };
    }

    let start = Instant::now();
    // SAFETY: the list is closed and its resources and allocator are live. On the normal path
    // the execution finishes (the fence wait below) before this function returns. If signalling
    // or the wait fails, the GPU may still be reading or writing the heap's memory, so those
    // failures are returned as `CopyFailure::busy` (the caller must leak the heap and its
    // backing instead of freeing them) and every object submitted is leaked here.
    unsafe { queue.ExecuteCommandLists(&[Some(command_list)]) };
    // SAFETY: `queue` and `fence` are live.
    if let Err(halt) = step(dev, "signal", unsafe { queue.Signal(&fence, 1) }) {
        leak_gpu_objects!();
        return Err(CopyFailure::busy(halt));
    }
    // SAFETY: `event.0` is a valid event handle owned by the guard.
    let wait = unsafe { WaitForSingleObject(event.0, wait_ms) };
    if wait != WAIT_OBJECT_0 {
        let halt = wait_failure_halt(
            dev,
            wait,
            WaitStages {
                timeout: "copy_wait",
                failed: "copy_wait_failed",
                other: "copy_wait_unexpected",
            },
        );
        leak_gpu_objects!();
        return Err(CopyFailure::busy(halt));
    }
    let copy_ms = start.elapsed().as_secs_f64() * 1000.0;
    // The fence has completed, so the GPU is idle even if the device was lost afterwards.
    alive(dev)?;

    // SAFETY: the fence above has completed, so every GPU write to this heap is done, and this
    // function submits no work after the verification.
    let view = unsafe { view.bytes_after_fence() };
    let verified = view[..bytes as usize]
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .all(|(index, chunk)| *chunk == expected_word(index).to_le_bytes());
    Ok(CopyReport { copy_ms, verified })
}

pub(super) fn validation_error_count(dev: &GpuDevice) -> Result<u64, Halt> {
    dev.validation_errors()
        .map(|errors| errors.len() as u64)
        .map_err(|e| halt_from_gpu_error("validation_queue", &e))
}

pub(super) fn clear_validation_messages(dev: &GpuDevice) -> Result<(), Halt> {
    dev.clear_validation_messages()
        .map_err(|e| halt_from_gpu_error("validation_queue", &e))
}

/// Keeps the debug layer's first error messages with a failed outcome, so the cause of a
/// rejected call is in the JSON and not only on a console that is gone by then.
pub(super) fn record_debug_layer_errors(dev: &GpuDevice, m: &mut Measurements) {
    const MAX_MESSAGES: usize = 3;
    const MAX_CHARS: usize = 300;
    if let Ok(errors) = dev.validation_errors()
        && !errors.is_empty()
    {
        let text = errors
            .iter()
            .rev()
            .take(MAX_MESSAGES)
            .map(|message| message.chars().take(MAX_CHARS).collect::<String>())
            .collect::<Vec<_>>()
            .join(" | ");
        m.record("debug_layer_errors", MeasuredValue::Text(text));
    }
}

/// Runs the whole heap probe for one heap source.
pub(super) fn run_heap_probe<S: HeapSource>(
    ctx: &ProbeContext,
    dev: &GpuDevice,
    ceiling: u64,
    m: &mut Measurements,
) -> Result<Verdict, Halt> {
    let Ok(device3) = dev.device.cast::<ID3D12Device3>() else {
        return Ok(Verdict::Unsupported(
            "ID3D12Device3 is not available".to_owned(),
        ));
    };

    if let Some(headroom) = commit_headroom() {
        m.record("commit_headroom_start", MeasuredValue::Bytes(headroom));
    }
    m.record("search_ceiling", MeasuredValue::Bytes(ceiling));
    let found = search::<S>(dev, &device3, ceiling)?;
    if let Some(headroom) = commit_headroom() {
        m.record(
            "commit_headroom_after_search",
            MeasuredValue::Bytes(headroom),
        );
    }
    m.record("max_bytes", MeasuredValue::Bytes(found.max_bytes));
    m.record("ok_4095_mib", MeasuredValue::Bool(found.ok_4095_mib));
    m.record("ok_4096_mib", MeasuredValue::Bool(found.ok_4096_mib));
    m.record(
        "open_attempts",
        MeasuredValue::U64(u64::from(found.attempts)),
    );
    if let Some(limit) = found.commit_limited_max {
        m.record("commit_limited_max", MeasuredValue::Bytes(limit));
    }
    if let Some((stage, hresult)) = found.fail_above_max {
        m.record(
            "fail_stage_above_max",
            MeasuredValue::Text(stage.to_owned()),
        );
        m.record("fail_hresult_above_max", MeasuredValue::Hresult(hresult));
    }
    if found.max_bytes == 0 {
        return Ok(match found.fail_above_max {
            Some(("commit_headroom", _)) => Verdict::Skipped(
                "commit headroom is below the safety margin, so no heap size was tried".to_owned(),
            ),
            Some((stage, hresult)) => Verdict::Unsupported(format!(
                "a {} MiB heap could not be opened (stage {stage}, hresult {})",
                SMALLEST_HEAP / MIB,
                hresult_hex(hresult)
            )),
            None if found.commit_limited_max.is_some() => Verdict::Skipped(
                "commit headroom is below the safety margin, so no heap size was tried".to_owned(),
            ),
            None => Verdict::Unsupported("no heap size could be opened".to_owned()),
        });
    }
    m.record("open_ms", MeasuredValue::Millis(found.open_ms));

    // The commit headroom can shrink between the search and here, so the margin is checked
    // again before the final allocation, and stress needs room for the heap and one upload
    // chunk.
    let copy_bytes = found.max_bytes.min(MAX_SAFE_COPY_BYTES);
    let plan = final_heap_plan(
        commit_headroom(),
        physical_free(),
        found.max_bytes,
        copy_bytes,
        S::FINAL_HEAP_AT_MAX,
        ctx.stress,
    );
    if let StressPlan::Skip(reason) = plan.stress {
        m.record(
            "stress_skipped_reason",
            MeasuredValue::Text(reason.to_owned()),
        );
    }
    let Some(planned_heap) = plan.heap_bytes else {
        return Ok(Verdict::Skipped(
            "commit headroom is below the safety margin for the copy-check heap".to_owned(),
        ));
    };
    if let Some(free) = physical_free() {
        m.record("physical_free_before_copy", MeasuredValue::Bytes(free));
    }
    let planned_fallback = plan.fell_back.map(str::to_owned);
    let (open, report) = match copy_with_fallback::<S>(
        ctx,
        dev,
        &device3,
        planned_heap,
        copy_bytes,
        planned_fallback,
        m,
    )? {
        CopyPhase::Copied { open, report } => (open, report),
        CopyPhase::Skipped => {
            return Ok(Verdict::Skipped(
                "insufficient memory for the safe copy".to_owned(),
            ));
        }
    };
    m.record("copy_bytes", MeasuredValue::Bytes(copy_bytes));
    m.record("copy_ms", MeasuredValue::Millis(report.copy_ms));
    m.record("copy_verified", MeasuredValue::Bool(report.verified));
    if ctx.debug_layer {
        m.record(
            "copy_validation_errors",
            MeasuredValue::U64(validation_error_count(dev)?),
        );
    }

    let mut stress_failed = false;
    if plan.stress == StressPlan::Run {
        m.record(
            "stress_planned_bytes",
            MeasuredValue::Bytes(found.max_bytes),
        );
        m.record(
            "stress_chunk_bytes",
            MeasuredValue::Bytes(STRESS_CHUNK_BYTES),
        );
        m.record(
            "stress_source",
            MeasuredValue::Text(format!(
                "{} MiB upload buffer, re-filled per chunk",
                STRESS_CHUNK_BYTES / MIB
            )),
        );

        let mut stress = StressReport::default();
        let result = open.stress_copy_check(found.max_bytes, &mut stress);
        m.record(
            "stress_chunks",
            MeasuredValue::U64(u64::from(stress.chunks_planned)),
        );
        m.record(
            "stress_chunks_done",
            MeasuredValue::U64(u64::from(stress.chunks_done)),
        );
        m.record(
            "stress_copied_bytes",
            MeasuredValue::Bytes(stress.copied_bytes),
        );
        m.record("stress_copy_ms", MeasuredValue::Millis(stress.total_ms));
        m.record(
            "stress_max_chunk_ms",
            MeasuredValue::Millis(stress.max_chunk_ms),
        );
        m.record(
            "stress_verified_chunks",
            MeasuredValue::U64(u64::from(stress.verified_chunks)),
        );
        m.record(
            "stress_view_verified_chunks",
            MeasuredValue::U64(u64::from(stress.view_verified_chunks)),
        );
        m.record(
            "stress_final_view_verified_chunks",
            MeasuredValue::U64(u64::from(stress.final_view_verified_chunks)),
        );
        m.record("stress_device_ok", MeasuredValue::Bool(alive(dev).is_ok()));
        if let Err(failure) = result {
            record_debug_layer_errors(dev, m);
            return Err(open.settle_failure(failure));
        }
        stress_failed = stress_mismatch(&stress, !open.view().is_empty());
    }

    open.close()?;
    if stress_failed {
        return Ok(Verdict::Unsupported(
            "stress copy samples did not match".to_owned(),
        ));
    }
    Ok(if report.verified {
        Verdict::Supported
    } else {
        Verdict::Unsupported("the GPU copy did not appear in the original memory".to_owned())
    })
}

/// Opens exactly one heap of `heap_bytes`, GPU-copies `copy_bytes` into it (none if 0, for a
/// source with no CPU view to verify through), and releases everything again. Used to measure,
/// from outside the process, what one open/close of a heap source leaves behind. Records
/// system commit before the open, with the heap open, right after the close, and after
/// about a second of polling.
pub(super) fn open_once_and_copy<S: HeapSource>(
    dev: &GpuDevice,
    heap_bytes: u64,
    copy_bytes: u64,
    m: &mut Measurements,
) -> Result<Verdict, Halt> {
    let Ok(device3) = dev.device.cast::<ID3D12Device3>() else {
        return Ok(Verdict::Unsupported(
            "ID3D12Device3 is not available".to_owned(),
        ));
    };
    if commit_headroom().is_some_and(|headroom| headroom < heap_bytes + COMMIT_MARGIN) {
        return Ok(Verdict::Skipped(
            "commit headroom is below the safety margin, so the heap was not opened".to_owned(),
        ));
    }
    m.record("heap_bytes", MeasuredValue::Bytes(heap_bytes));
    record_commit_snapshot(m, "before_open");

    let backing = create_with_retry::<S>(heap_bytes as usize)
        .map_err(|e| halt_from_gpu_error("alloc", &e))?;
    let open = step(
        dev,
        "open_heap",
        OpenHeap::<S>::open(dev, &device3, backing),
    )?;
    record_commit_snapshot(m, "open");
    let verified = if copy_bytes == 0 {
        m.record("copy_skipped", MeasuredValue::Bool(true));
        true
    } else {
        let report = match open.copy_check(copy_bytes, SAFE_COPY_WAIT_MS) {
            Ok(report) => report,
            Err(failure) => return Err(open.settle_failure(failure)),
        };
        m.record("copy_bytes", MeasuredValue::Bytes(copy_bytes));
        m.record("copy_ms", MeasuredValue::Millis(report.copy_ms));
        m.record("copy_verified", MeasuredValue::Bool(report.verified));
        report.verified
    };
    open.close()?;
    record_commit_snapshot(m, "closed");
    for _ in 0..SETTLE_POLLS {
        std::thread::sleep(SETTLE_PAUSE);
    }
    record_commit_snapshot(m, "settled");
    Ok(if verified {
        Verdict::Supported
    } else {
        Verdict::Unsupported("the GPU copy did not appear in the original memory".to_owned())
    })
}

/// Opens a heap over `source`'s freshly created backing of `bytes` and reports whether the
/// open succeeded, as an HRESULT on failure. Used for single-shot checks outside the search.
pub(super) fn try_open_once<S: HeapSource>(
    dev: &GpuDevice,
    device3: &ID3D12Device3,
    bytes: u64,
) -> Result<Result<(), i32>, Halt> {
    match attempt::<S>(dev, device3, bytes)? {
        Attempt::Opened { .. } => Ok(Ok(())),
        Attempt::CommitLimited => Ok(Err(ERROR_COMMITMENT_LIMIT)),
        Attempt::AllocFailed(hresult) | Attempt::OpenFailed(hresult) => Ok(Err(hresult)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::WAIT_ABANDONED_0;

    const GIB: u64 = 1 << 30;

    #[test]
    fn search_top_is_the_ceiling_when_commit_is_plentiful() {
        let top = search_top(256 * MIB, Some(20 * GIB));
        assert_eq!(
            top,
            SearchTop {
                top: 256 * MIB,
                commit_limited_max: None
            }
        );
        assert_eq!(search_top(256 * MIB, None).top, 256 * MIB);
    }

    #[test]
    fn search_top_is_cut_to_headroom_minus_margin_and_flagged() {
        let headroom = 2 * GIB + 700 * MIB + 5 * 1024;
        let top = search_top(LARGEST_HEAP, Some(headroom));
        assert_eq!(top.top, 700 * MIB, "rounded down to 64 KiB");
        assert_eq!(top.commit_limited_max, Some(700 * MIB));
    }

    #[test]
    fn search_top_never_exceeds_the_ceiling() {
        for ceiling in [64 * MIB, 128 * MIB, 256 * MIB, LARGEST_HEAP] {
            assert!(search_top(ceiling, Some(100 * GIB)).top <= ceiling);
            assert!(search_top(ceiling, None).top <= ceiling);
        }
        assert_eq!(search_top(10 * LARGEST_HEAP, None).top, LARGEST_HEAP);
    }

    #[test]
    fn search_top_is_zero_when_headroom_is_inside_the_margin() {
        let top = search_top(LARGEST_HEAP, Some(COMMIT_MARGIN - 1));
        assert_eq!(top.top, 0);
        assert_eq!(top.commit_limited_max, Some(0));
    }

    #[test]
    fn a_ceiling_below_the_cap_is_not_reported_as_commit_limited() {
        let top = search_top(128 * MIB, Some(3 * GIB));
        assert_eq!(top.top, 128 * MIB);
        assert_eq!(top.commit_limited_max, None);
    }

    #[test]
    fn a_mid_search_commit_skip_sets_commit_limited_max() {
        let tried = vec![
            (64 * MIB, Attempt::Opened { ms: 1.0 }),
            (900 * MIB, Attempt::CommitLimited),
            (700 * MIB, Attempt::CommitLimited),
            (800 * MIB, Attempt::OpenFailed(-1)),
        ];
        assert_eq!(commit_limited_max(None, &tried), Some(700 * MIB));
        assert_eq!(
            commit_limited_max(Some(512 * MIB), &tried),
            Some(512 * MIB),
            "the start-of-search cap wins"
        );
        assert_eq!(commit_limited_max(None, &tried[..1]), None);
    }

    #[test]
    fn the_final_heap_follows_max_for_the_address_source_with_room_to_spare() {
        let plan = final_heap_plan(Some(20 * GIB), None, 4000 * MIB, 64 * MIB, true, false);
        assert_eq!(plan.heap_bytes, Some(4000 * MIB));
        assert_eq!(plan.stress, StressPlan::Off);
    }

    #[test]
    fn the_final_heap_is_sized_to_the_copy_for_file_mapping_sources() {
        let plan = final_heap_plan(Some(20 * GIB), None, 256 * MIB, 64 * MIB, false, false);
        assert_eq!(plan.heap_bytes, Some(64 * MIB));
    }

    #[test]
    fn the_final_heap_falls_back_to_the_copy_size_when_the_margin_is_gone() {
        let headroom = 4000 * MIB + COMMIT_MARGIN - 1;
        let plan = final_heap_plan(Some(headroom), None, 4000 * MIB, 64 * MIB, true, false);
        assert_eq!(plan.heap_bytes, Some(64 * MIB));
    }

    #[test]
    fn no_final_heap_is_opened_when_even_the_copy_size_breaks_the_margin() {
        let plan = final_heap_plan(
            Some(64 * MIB + COMMIT_MARGIN - 1),
            None,
            256 * MIB,
            64 * MIB,
            true,
            false,
        );
        assert_eq!(plan.heap_bytes, None);
    }

    #[test]
    fn stress_needs_room_for_the_heap_and_one_upload_chunk() {
        let max = 4000 * MIB;
        let enough = max + STRESS_CHUNK_BYTES + COMMIT_MARGIN;
        let plan = final_heap_plan(Some(enough), None, max, 64 * MIB, true, true);
        assert_eq!(plan.stress, StressPlan::Run);
        assert_eq!(plan.heap_bytes, Some(max));

        let plan = final_heap_plan(Some(enough - 1), None, max, 64 * MIB, true, true);
        assert_eq!(plan.stress, StressPlan::Skip(STRESS_SKIPPED_FOR_COMMIT));
        assert_eq!(plan.heap_bytes, Some(max), "the default copy still runs");

        let plan = final_heap_plan(Some(enough - 1), None, max, 64 * MIB, false, true);
        assert_eq!(plan.stress, StressPlan::Skip(STRESS_SKIPPED_FOR_COMMIT));
        assert_eq!(plan.heap_bytes, Some(64 * MIB));
    }

    #[test]
    fn unknown_headroom_never_blocks_the_plan() {
        let plan = final_heap_plan(None, None, 4000 * MIB, 64 * MIB, true, true);
        assert_eq!(plan.heap_bytes, Some(4000 * MIB));
        assert_eq!(plan.stress, StressPlan::Run);
    }

    fn stages() -> WaitStages {
        WaitStages {
            timeout: "t",
            failed: "f",
            other: "o",
        }
    }

    #[test]
    fn a_timeout_is_reported_as_a_timeout() {
        let halt = classify_wait(WAIT_TIMEOUT, &stages());
        assert_eq!(
            halt,
            Halt::Failed {
                stage: "t",
                hresult: HRESULT::from_win32(WAIT_TIMEOUT.0).0
            }
        );
    }

    #[test]
    fn a_failed_wait_is_not_labelled_a_timeout() {
        let Halt::Failed { stage, .. } = classify_wait(WAIT_FAILED, &stages()) else {
            panic!("expected a failure");
        };
        assert_eq!(stage, "f");
    }

    #[test]
    fn any_other_wait_result_has_its_own_stage() {
        let Halt::Failed { stage, hresult } = classify_wait(WAIT_ABANDONED_0, &stages()) else {
            panic!("expected a failure");
        };
        assert_eq!(stage, "o");
        assert_eq!(hresult, HRESULT::from_win32(WAIT_ABANDONED_0.0).0);
    }

    #[test]
    fn out_of_memory_class_hresults_are_recognised() {
        assert!(is_out_of_memory(HR_E_OUTOFMEMORY));
        assert!(is_out_of_memory(ERROR_COMMITMENT_LIMIT));
        assert!(is_out_of_memory(0x8007_0008_u32 as i32));
        assert!(!is_out_of_memory(0x8007_0057_u32 as i32), "E_INVALIDARG");
        assert!(!is_out_of_memory(0));
    }

    #[test]
    fn an_oom_against_the_big_heap_falls_back_to_the_copy_sized_heap() {
        let action = on_copy_oom(
            "create_upload_buffer",
            HR_E_OUTOFMEMORY,
            false,
            4000 * MIB,
            64 * MIB,
        );
        assert_eq!(
            action,
            OomAction::Fallback(
                "out of memory at create_upload_buffer with a max_bytes heap; copied into a copy_bytes heap"
                    .to_owned()
            )
        );
    }

    #[test]
    fn an_oom_against_the_copy_sized_heap_skips_instead_of_failing() {
        assert_eq!(
            on_copy_oom("alloc", ERROR_COMMITMENT_LIMIT, false, 64 * MIB, 64 * MIB),
            OomAction::Skip
        );
    }

    #[test]
    fn stress_mode_never_falls_back_or_skips() {
        assert_eq!(
            on_copy_oom(
                "create_upload_buffer",
                HR_E_OUTOFMEMORY,
                true,
                4000 * MIB,
                64 * MIB
            ),
            OomAction::Fail
        );
    }

    #[test]
    fn a_failure_that_is_not_out_of_memory_stays_a_failure() {
        assert_eq!(
            on_copy_oom(
                "create_placed_buffer",
                0x8007_0057_u32 as i32,
                false,
                4000 * MIB,
                64 * MIB
            ),
            OomAction::Fail
        );
    }

    #[test]
    fn the_plan_reports_when_the_headroom_forced_a_smaller_heap() {
        let low = 4000 * MIB + COMMIT_MARGIN - 1;
        assert_eq!(
            final_heap_plan(Some(low), None, 4000 * MIB, 64 * MIB, true, false).fell_back,
            Some(COMMIT_FALLBACK_REASON)
        );
        assert_eq!(
            final_heap_plan(Some(20 * GIB), None, 4000 * MIB, 64 * MIB, true, false).fell_back,
            None
        );
        assert_eq!(
            final_heap_plan(Some(low), None, 4000 * MIB, 64 * MIB, false, false).fell_back,
            None,
            "a source that sizes the heap to the copy was never asking for the big one"
        );
        assert_eq!(
            final_heap_plan(Some(1), None, 4000 * MIB, 64 * MIB, true, false).fell_back,
            None,
            "no room even for the copy heap is a skip, not a fallback"
        );
    }

    #[test]
    fn a_pinned_heap_needs_free_physical_memory_as_well_as_commit() {
        let max = 4000 * MIB;
        let enough_physical = max + PHYSICAL_MARGIN;
        let plan = final_heap_plan(
            Some(20 * GIB),
            Some(enough_physical),
            max,
            64 * MIB,
            true,
            false,
        );
        assert_eq!(plan.heap_bytes, Some(max));
        assert_eq!(plan.fell_back, None);

        let plan = final_heap_plan(
            Some(20 * GIB),
            Some(enough_physical - 1),
            max,
            64 * MIB,
            true,
            false,
        );
        assert_eq!(plan.heap_bytes, Some(64 * MIB));
        assert_eq!(plan.fell_back, Some(PHYSICAL_FALLBACK_REASON));
    }

    #[test]
    fn the_commit_reason_wins_when_both_commit_and_physical_memory_are_short() {
        let plan = final_heap_plan(
            Some(4000 * MIB + COMMIT_MARGIN - 1),
            Some(GIB),
            4000 * MIB,
            64 * MIB,
            true,
            false,
        );
        assert_eq!(plan.fell_back, Some(COMMIT_FALLBACK_REASON));
    }

    #[test]
    fn unknown_physical_memory_never_blocks_the_plan() {
        let plan = final_heap_plan(Some(20 * GIB), None, 4000 * MIB, 64 * MIB, true, false);
        assert_eq!(plan.heap_bytes, Some(4000 * MIB));
    }

    #[test]
    fn stress_is_skipped_when_physical_memory_cannot_hold_the_heap_and_a_chunk() {
        let max = 4000 * MIB;
        let plan = final_heap_plan(
            Some(40 * GIB),
            Some(max + STRESS_CHUNK_BYTES + PHYSICAL_MARGIN - 1),
            max,
            64 * MIB,
            true,
            true,
        );
        assert_eq!(plan.stress, StressPlan::Skip(STRESS_SKIPPED_FOR_PHYSICAL));
        let plan = final_heap_plan(
            Some(40 * GIB),
            Some(max + STRESS_CHUNK_BYTES + PHYSICAL_MARGIN),
            max,
            64 * MIB,
            true,
            true,
        );
        assert_eq!(plan.stress, StressPlan::Run);
    }
}
