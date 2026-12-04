//! The submission spine: one command queue per queue kind with its own fence, the record
//! workers that close command lists off the title's threads, the submit and completion threads,
//! and the title's own fences.
//!
//! A submission hands its [`Recorded`] lists to the queues and retires the allocators from the
//! record workers' pools only after every queue has passed the fence that covers them.

mod completion;
mod frame_log;
mod frames;
mod queues;
mod record;
mod spine;
mod timers;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use emax_diag::frame_log::FrameLogSink;

use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    ID3D12Device, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};

use crate::error::GpuError;
use crate::ownership::{QUEUES, QueueKind, Values};

pub use completion::SubmissionTicket;
pub use queues::TitleFence;
pub use record::{CommandRecorder, Recorded, Recorder};
pub use spine::{Item, Spine, SubmissionId, WATCHDOG};

/// How many record workers a recorder starts when the profile does not say otherwise.
const DEFAULT_RECORD_WORKERS: usize = 4;

/// How many timestamp query slots each queue gets when the frame log is on.
///
/// A frame keeps up to the frames-ahead limit of frames in flight, and one `Lists` item takes
/// one slot per queue: 64 slots cover frames ahead × batches per frame, with headroom.
/// `SpineConfig::timer_slots` is a tuning and test knob; it sizes nothing when logging is off.
pub const DEFAULT_TIMER_SLOTS: usize = 64;

/// The G1 workload copies this many bytes per submission.
const LATENCY_COPY_BYTES: u64 = 4 << 10;

/// How many submissions one G1 workload batch records, submits and waits for together.
const LATENCY_BATCH: usize = 500;

/// The queues the G1 workload round-robins over.
const LATENCY_QUEUES: [QueueKind; 3] = [QueueKind::Direct, QueueKind::Compute, QueueKind::Copy];

/// The G1 workload's title-side submit timings, in microseconds.
///
/// Percentiles are nearest-rank over the whole sorted sample: `p_k` is the `ceil(k · n)`-th
/// smallest sample (1-based), so every figure names a submission that was actually measured.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatencyReport {
    pub p50_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
}

/// The G1 workload's default budget for one batch's ticket waits.
const LATENCY_COMPLETION_DEADLINE: Duration = Duration::from_secs(30);

/// The G1 workload's tuning knobs. `Default` is the shipping profile; the injection and probe
/// fields are only reachable through the `test-memory` hook.
struct LatencyOptions {
    fail_recording_at: Option<usize>,
    hold_fence: Option<(TitleFence, u64)>,
    hold_queue: Option<QueueKind>,
    completion_deadline: Duration,
    success_probe: Option<Arc<AtomicUsize>>,
    drop_probe: Option<Arc<AtomicUsize>>,
}

impl Default for LatencyOptions {
    fn default() -> Self {
        Self {
            fail_recording_at: None,
            hold_fence: None,
            hold_queue: None,
            completion_deadline: LATENCY_COMPLETION_DEADLINE,
            success_probe: None,
            drop_probe: None,
        }
    }
}

/// The G1 workload's tuning knobs for the latency tests.
#[cfg(feature = "test-memory")]
#[doc(hidden)]
pub struct LatencyConfig {
    /// The 0-based accepted submission whose recording job returns an injected error.
    pub fail_recording_at: Option<usize>,
    /// A fence and value submissions wait on before their lists, so accepted work can be held
    /// while the workload reports a failure. Only the submissions on `hold_queue` wait when it
    /// is set; with `hold_queue` unset every queue waits.
    pub hold_fence: Option<(TitleFence, u64)>,
    /// Which queue's submissions wait on `hold_fence`. `None` holds every queue.
    pub hold_queue: Option<QueueKind>,
    /// The budget for one batch's ticket waits, taken after the batch's last enqueue.
    pub completion_deadline: Duration,
    /// Counts every ticket wait that resolves `Ok(())`.
    pub success_probe: Option<Arc<AtomicUsize>>,
    /// Counts the drop of the buffer holder that owns the source and destinations.
    pub drop_probe: Option<Arc<AtomicUsize>>,
}

#[cfg(feature = "test-memory")]
impl Default for LatencyConfig {
    fn default() -> Self {
        Self {
            fail_recording_at: None,
            hold_fence: None,
            hold_queue: None,
            completion_deadline: LATENCY_COMPLETION_DEADLINE,
            success_probe: None,
            drop_probe: None,
        }
    }
}

/// Runs the G1 submit-latency workload: `n` 4 KiB copies from one `DEFAULT` source into a
/// per-queue `DEFAULT` destination, round-robin over the three queues, recorded in batches of
/// [`LATENCY_BATCH`] and waited for after each, with only [`Spine::submit`] inside the timer.
///
/// A report covers exactly `n` submissions that the spine accepted and that completed
/// successfully. A refused enqueue, a failed recording or a completion timeout returns its
/// typed error; buffers an accepted copy may still use are handed to [`Spine::retire`] before
/// the error is returned.
#[doc(hidden)]
pub fn submit_latency_workload(spine: &Spine, n: usize) -> Result<LatencyReport, GpuError> {
    run_latency_workload(spine, n, &LatencyOptions::default())
}

/// [`submit_latency_workload`] with injection and observation hooks for the latency tests.
#[cfg(feature = "test-memory")]
#[doc(hidden)]
pub fn submit_latency_workload_with(
    spine: &Spine,
    n: usize,
    cfg: LatencyConfig,
) -> Result<LatencyReport, GpuError> {
    run_latency_workload(
        spine,
        n,
        &LatencyOptions {
            fail_recording_at: cfg.fail_recording_at,
            hold_fence: cfg.hold_fence,
            hold_queue: cfg.hold_queue,
            completion_deadline: cfg.completion_deadline,
            success_probe: cfg.success_probe,
            drop_probe: cfg.drop_probe,
        },
    )
}

fn run_latency_workload(
    spine: &Spine,
    n: usize,
    options: &LatencyOptions,
) -> Result<LatencyReport, GpuError> {
    let buffers = LatencyBuffers {
        source: latency_buffer(spine.device())?,
        // One destination per queue: two queues writing the same buffer at once is a cross-queue
        // write-after-write race, which the debug layer reports (G3 requires none). The source is
        // only ever read, so the three queues may share it.
        dests: [
            latency_buffer(spine.device())?,
            latency_buffer(spine.device())?,
            latency_buffer(spine.device())?,
        ],
        drop_probe: options.drop_probe.clone(),
    };
    let mut samples = Vec::with_capacity(n);
    let mut last_use: Values = [0; QUEUES];

    for start in (0..n).step_by(LATENCY_BATCH) {
        let end = start.saturating_add(LATENCY_BATCH).min(n);

        // Record the whole batch first: every job's allocator stays in its pool until its queue
        // has passed the submission, so the batch's recordings are the only ones live at once.
        let mut recordings = Vec::with_capacity(end - start);
        for index in start..end {
            let queue = LATENCY_QUEUES[index % LATENCY_QUEUES.len()];
            let recording = if options.fail_recording_at == Some(index) {
                spine.recorder().record(
                    queue,
                    Box::new(|_list| {
                        Err(GpuError::Record(
                            "injected latency recording failure".to_owned(),
                        ))
                    }),
                )
            } else {
                let source = buffers.source.clone();
                let dest = buffers.dests[queue as usize].clone();
                spine.recorder().record(
                    queue,
                    Box::new(move |list| {
                        // SAFETY: the list is recording and both buffers are live until the
                        // workload drops or retires its holder; a buffer in `COMMON` is promoted
                        // implicitly for a copy.
                        unsafe {
                            list.CopyBufferRegion(&dest, 0, &source, 0, LATENCY_COPY_BYTES);
                        }
                        Ok(())
                    }),
                )
            };
            recordings.push((queue, recording));
        }

        let mut tickets = Vec::with_capacity(recordings.len());
        for (queue, recording) in recordings {
            // The items are built outside the timer: only the call itself is measured.
            let held = match options.hold_queue {
                Some(kind) if kind != queue => None,
                _ => options.hold_fence.as_ref(),
            };
            let mut items = Vec::with_capacity(if held.is_some() { 2 } else { 1 });
            if let Some((fence, value)) = held {
                items.push(Item::Wait(fence.clone(), *value));
            }
            items.push(Item::Lists(vec![recording]));

            let started = Instant::now();
            let submitted = spine.submit(queue, items);
            let elapsed = started.elapsed();
            let ticket = match submitted {
                Ok(ticket) => ticket,
                Err(cause) => {
                    spine.retire(Box::new(buffers), last_use);
                    return Err(cause);
                }
            };
            samples.push(elapsed.as_secs_f64() * 1e6);
            let id = ticket.id();
            last_use[id.queue as usize] = id.value;
            tickets.push(ticket);
        }

        // The ticket waits are the workload's completion boundary; the caller keeps its own
        // frame drain after a successful run. One deadline covers the whole batch, and a spent
        // budget becomes a zero wait so the ticket still reports its typed result.
        let deadline = Instant::now()
            .checked_add(options.completion_deadline)
            .unwrap_or_else(|| Instant::now() + LATENCY_COMPLETION_DEADLINE);
        for ticket in tickets {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match ticket.wait(remaining) {
                Ok(()) => {
                    if let Some(probe) = &options.success_probe {
                        probe.fetch_add(1, Ordering::SeqCst);
                    }
                }
                Err(cause) => {
                    spine.retire(Box::new(buffers), last_use);
                    return Err(cause);
                }
            }
        }
    }

    Ok(latency_report(samples))
}

/// The source and three destinations the G1 workload's copies use, kept in one owner so an early
/// return can hand them to [`Spine::retire`] instead of freeing memory the GPU may still use.
struct LatencyBuffers {
    source: ID3D12Resource,
    dests: [ID3D12Resource; LATENCY_QUEUES.len()],
    drop_probe: Option<Arc<AtomicUsize>>,
}

impl Drop for LatencyBuffers {
    fn drop(&mut self) {
        if let Some(probe) = &self.drop_probe {
            probe.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Sorts the samples and takes the nearest-rank percentiles. An empty run reports zeros.
fn latency_report(mut samples: Vec<f64>) -> LatencyReport {
    if samples.is_empty() {
        return LatencyReport {
            p50_us: 0.0,
            p99_us: 0.0,
            max_us: 0.0,
        };
    }
    samples.sort_by(f64::total_cmp);
    LatencyReport {
        p50_us: nearest_rank(&samples, 0.50),
        p99_us: nearest_rank(&samples, 0.99),
        max_us: samples[samples.len() - 1],
    }
}

/// The `ceil(fraction · n)`-th smallest sample, 1-based, clamped to the measured range.
fn nearest_rank(sorted: &[f64], fraction: f64) -> f64 {
    let rank = ((fraction * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1]
}

/// One `DEFAULT` buffer of the workload's copy size, in the `COMMON` state.
fn latency_buffer(device: &ID3D12Device) -> Result<ID3D12Resource, GpuError> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: LATENCY_COPY_BYTES,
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
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: the heap properties, description and out slot outlive the call, the device is
    // live, and a buffer passes no optimized clear value.
    unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut buffer,
        )
    }
    .map_err(GpuError::CreateDevice)?;
    buffer.ok_or_else(|| GpuError::CreateDevice(windows::core::Error::from_hresult(E_POINTER)))
}

/// The spine's knobs. `Default` is the shipping profile.
#[derive(Debug)]
pub struct SpineConfig {
    /// How many threads close command lists. A zero becomes one worker.
    pub record_workers: usize,
    /// The frame log the spine fills. `None` disables logging: no timers, no counters and no
    /// completion messages.
    pub frame_log: Option<FrameLogSink>,
    /// Timestamp query slots per queue, a tuning and test knob. It sizes nothing when logging
    /// is off.
    pub timer_slots: usize,
}

impl Default for SpineConfig {
    fn default() -> Self {
        Self {
            record_workers: DEFAULT_RECORD_WORKERS,
            frame_log: None,
            timer_slots: DEFAULT_TIMER_SLOTS,
        }
    }
}

/// The crate-private spine pieces this crate's integration tests drive directly. Task 6's
/// `Spine` is their only shipping owner, so nothing here is reachable in a build without
/// `test-memory`.
#[cfg(feature = "test-memory")]
#[doc(hidden)]
pub mod test_support {
    use windows::Win32::Graphics::Direct3D12::{
        ID3D12CommandQueue, ID3D12Fence, ID3D12GraphicsCommandList,
    };

    use super::TitleFence;
    use super::queues::Queues;
    use super::record::{Allocator, Recorded};
    use crate::device::GpuDevice;
    use crate::error::GpuError;
    use crate::ownership::{QueueKind, Values};

    /// A [`Queues`] the tests can create, drive and inspect.
    pub struct TestQueues(Queues);

    impl TestQueues {
        pub fn new(dev: &GpuDevice) -> Result<Self, GpuError> {
            Queues::new(dev).map(Self)
        }

        pub fn queue(&self, kind: QueueKind) -> &ID3D12CommandQueue {
            self.0.queue(kind)
        }

        pub fn fence(&self, kind: QueueKind) -> &ID3D12Fence {
            self.0.fence(kind)
        }

        pub fn completed(&self) -> Values {
            self.0.completed()
        }
    }

    /// A closed recording and the allocator that must stay alive until its queue has passed the
    /// fence covering it.
    pub struct TestRecording {
        pub list: ID3D12GraphicsCommandList,
        #[expect(
            dead_code,
            reason = "the field is never read; dropping it returns the pair to its pool"
        )]
        allocator: Allocator,
    }

    /// Waits for a recording, keeping its allocator alive alongside the list.
    pub fn wait_recording(recorded: Recorded) -> Result<TestRecording, GpuError> {
        let (list, allocator) = recorded.wait()?;
        Ok(TestRecording { list, allocator })
    }

    /// The COM fence inside a [`TitleFence`], so a test can signal it from a queue.
    pub fn raw(fence: &TitleFence) -> &ID3D12Fence {
        fence.raw()
    }
}
