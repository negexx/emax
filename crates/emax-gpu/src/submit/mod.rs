//! The submission spine: one command queue per queue kind with its own fence, the record
//! workers that close command lists off the title's threads, the submit and completion threads,
//! and the title's own fences.
//!
//! A submission hands its [`Recorded`] lists to the queues and retires the allocators from the
//! record workers' pools only after every queue has passed the fence that covers them.

mod completion;
mod frames;
mod queues;
mod record;
mod spine;

use std::time::Instant;

use tracing::error;
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    ID3D12Device, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};

use crate::error::GpuError;
use crate::ownership::QueueKind;

pub use completion::SubmissionTicket;
pub use queues::TitleFence;
pub use record::{Recorded, Recorder};
pub use spine::{Item, Spine, SubmissionId, WATCHDOG};

/// How many record workers a recorder starts when the profile does not say otherwise.
const DEFAULT_RECORD_WORKERS: usize = 4;

/// The G1 workload copies this many bytes per submission.
const LATENCY_COPY_BYTES: u64 = 4 << 10;

/// How many submissions one G1 workload batch records, submits and drains together.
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

/// Runs the G1 submit-latency workload: `n` 4 KiB copies from one `DEFAULT` source into a
/// per-queue `DEFAULT` destination, round-robin over the three queues, recorded in batches of
/// [`LATENCY_BATCH`] and drained after each, with only [`Spine::submit`] inside the timer.
///
/// A run that could not measure what it claims (a buffer could not be created, a recording
/// failed, or a submit was refused) reports `f64::INFINITY` for every percentile, so a gate
/// cannot pass on it. The failure is logged through `tracing`.
#[doc(hidden)]
pub fn submit_latency_workload(spine: &Spine, n: usize) -> LatencyReport {
    match run_latency_workload(spine, n) {
        Ok(report) => report,
        Err(cause) => {
            error!(%cause, "the submit latency workload did not run to completion");
            LatencyReport {
                p50_us: f64::INFINITY,
                p99_us: f64::INFINITY,
                max_us: f64::INFINITY,
            }
        }
    }
}

fn run_latency_workload(spine: &Spine, n: usize) -> Result<LatencyReport, GpuError> {
    let source = latency_buffer(spine.device())?;
    // One destination per queue: two queues writing the same buffer at once is a cross-queue
    // write-after-write race, which the debug layer reports (G3 requires none). The source is
    // only ever read, so the three queues may share it.
    let dests = [
        latency_buffer(spine.device())?,
        latency_buffer(spine.device())?,
        latency_buffer(spine.device())?,
    ];
    let mut samples = Vec::with_capacity(n);

    for start in (0..n).step_by(LATENCY_BATCH) {
        let end = start.saturating_add(LATENCY_BATCH).min(n);

        // Record the whole batch first: every job's allocator stays in its pool until its queue
        // has passed the submission, so the batch's recordings are the only ones live at once.
        let mut recordings = Vec::with_capacity(end - start);
        for index in start..end {
            let queue = LATENCY_QUEUES[index % LATENCY_QUEUES.len()];
            let source = source.clone();
            let dest = dests[queue as usize].clone();
            recordings.push(spine.recorder().record(
                queue,
                Box::new(move |list| {
                    // SAFETY: the list is recording, both buffers are live for the whole call,
                    // and a buffer in `COMMON` is promoted implicitly for a copy.
                    unsafe {
                        list.CopyBufferRegion(&dest, 0, &source, 0, LATENCY_COPY_BYTES);
                    }
                    Ok(())
                }),
            ));
        }

        for (offset, recording) in recordings.into_iter().enumerate() {
            let queue = LATENCY_QUEUES[(start + offset) % LATENCY_QUEUES.len()];
            // The items are built outside the timer: only the call itself is measured.
            let items = vec![Item::Lists(vec![recording])];
            let started = Instant::now();
            let submitted = spine.submit(queue, items);
            samples.push(started.elapsed().as_secs_f64() * 1e6);
            submitted?;
        }

        spine.end_frame();
        spine.wait_frames_ahead(0)?;
    }

    Ok(latency_report(samples))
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpineConfig {
    /// How many threads close command lists. A zero becomes one worker.
    pub record_workers: usize,
}

impl Default for SpineConfig {
    fn default() -> Self {
        Self {
            record_workers: DEFAULT_RECORD_WORKERS,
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
