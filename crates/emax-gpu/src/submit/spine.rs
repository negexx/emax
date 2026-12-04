//! The submission spine: the `emax-gpu-submit` thread executes submissions in the title's
//! order, and the `emax-gpu-complete` thread runs their completion callbacks, collects
//! retirement, watches for stalls and handles device removal.
//!
//! [`Spine::submit`] assigns the submission's fence value and enqueues it; it never waits for a
//! recording, the driver or the GPU. Nothing is dropped while a queue may still use it: every
//! object the spine retires is held until every queue has passed the fence value it names.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{error, info};
use windows::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::{ID3D12CommandList, ID3D12Device};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED;
use windows::Win32::System::Threading::{WaitForMultipleObjects, WaitForSingleObject};
use windows::core::Interface;

use emax_diag::frame_log::{CpuTotals, FrameError, FrameLogSink};

use super::completion::{self, OutcomeSender, SubmissionTicket};
use super::frame_log::{FrameAssembly, FrameLogHandle, Unread};
use super::frames::Progress;
use super::queues::{Queues, TitleFence};
use super::record::{Allocator, Recorded, Recorder};
use super::timers::QueueTimerSet;
use crate::device::{GpuDevice, OwnedEvent};
use crate::error::GpuError;
use crate::ownership::{Ledger, QUEUES, QueueKind, ResourceId, Retire, Retirement, Values};

/// How long a queue fence may stand still with work in flight before the watchdog logs it. The
/// watchdog never removes the device: it logs once per stall and keeps waiting.
pub const WATCHDOG: Duration = Duration::from_secs(5);

/// The completion thread's wait slice; it also bounds how often retirement is collected while
/// the GPU is quiet.
const SLICE_MS: u32 = 100;

/// The shutdown drain's cap per queue, in milliseconds.
const DRAIN_TIMEOUT_MS: u32 = 5_000;

/// How long the submit thread parks on its channel before it re-checks the spine's error flag,
/// so device removal stops it without waiting for `Spine::drop`.
const SUBMIT_PARK: Duration = Duration::from_millis(SLICE_MS as u64);

/// The submit thread's name, as it appears in a `GpuError::SpineThread`.
const SUBMIT_THREAD: &str = "emax-gpu-submit";
/// The completion thread's name, as it appears in a `GpuError::SpineThread`.
const COMPLETE_THREAD: &str = "emax-gpu-complete";

const KINDS: [QueueKind; QUEUES] = [QueueKind::Direct, QueueKind::Compute, QueueKind::Copy];

/// One thing a submission asks its queue to do, in the order the title listed it.
pub enum Item {
    /// Closed command lists executed by one `ExecuteCommandLists` when the submission runs.
    Lists(Vec<Recorded>),
    /// Signal the title's fence from the GPU once the submission's earlier work has run.
    Signal(TitleFence, u64),
    /// Wait on the GPU until the title's fence reaches this value.
    Wait(TitleFence, u64),
    /// Record that the submission uses this resource at its value. Published when the enqueue is
    /// accepted, under the ledger lock, before the submit thread can see the submission.
    Touch(ResourceId),
    /// Declare that the submission may write `[va, va + len)`, published under the same
    /// acceptance rule as [`Item::Touch`].
    Claim { va: u64, len: u64 },
    /// Declare that the submission copies `bytes` bytes. It has no GPU effect; its value is
    /// added to the frame that was open when the submission was accepted.
    CopyBytes(u64),
    /// Run this on the completion thread once the queue has passed the submission's value.
    OnComplete(Box<dyn FnOnce() + Send>),
}

/// What [`Spine::submit`] assigned and enqueued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubmissionId {
    pub queue: QueueKind,
    pub value: u64,
}

/// One submission waiting for the submit thread.
struct Submission {
    queue: QueueKind,
    value: u64,
    items: Vec<Item>,
    /// The bytes the submission declared through [`Item::CopyBytes`].
    copy_bytes: u64,
    /// The submission's one-shot outcome slot; it travels on into its completion notice.
    outcome: OutcomeSender,
}

/// What the submit thread tells the completion thread about a submission once it has executed.
struct Notice {
    queue: QueueKind,
    value: u64,
    /// `Lists` items that reached `ExecuteCommandLists` in this submission.
    batches: u64,
    /// The timer slots the timed batches hold, in execution order. Each is read and released by
    /// the completion thread once this notice's fence value has passed.
    timed: Vec<usize>,
    /// The bytes the submission declared through [`Item::CopyBytes`].
    copy_bytes: u64,
    callbacks: Vec<Box<dyn FnOnce() + Send>>,
    waits: Vec<u64>,
    error: Option<GpuError>,
    outcome: OutcomeSender,
}

/// One message to the completion thread: a submission's notice, or a frame the title ended.
///
/// Both producers use one channel so the completion thread observes an ended frame and the
/// notices up to its values without a second rendezvous.
enum CompletionMessage {
    Notice(Notice),
    FrameEnded {
        frame: u64,
        values: Values,
        cpu: CpuTotals,
    },
}

/// One step of a submission with its recordings resolved.
enum Step {
    Execute(Vec<ID3D12CommandList>),
    Signal(TitleFence, u64),
    Wait(TitleFence, u64),
    OnComplete(Box<dyn FnOnce() + Send>),
}

/// One armed gate for [`Spine::hold_staged_enqueue`]: the enqueue that stages a declaration batch
/// signals `staged` and then waits up to [`STAGED_HOLD_TIMEOUT`] for `release`.
#[cfg(feature = "test-memory")]
struct EnqueueHold {
    staged: Sender<()>,
    release: Receiver<()>,
}

/// How long a test-gated enqueue waits for its release before sending anyway. The hold is only a
/// test seam; a leaked release sender must delay an enqueue, never hang it.
#[cfg(feature = "test-memory")]
const STAGED_HOLD_TIMEOUT: Duration = Duration::from_secs(30);

/// The flags both threads share.
pub(super) struct Shared {
    stopping: AtomicBool,
    injected_removal: AtomicBool,
    /// Set when the completion thread's main loop has stopped and it is waiting for the shutdown
    /// final pass; a `test-memory` seam for the shutdown-order test.
    #[cfg(feature = "test-memory")]
    completion_stopped: Arc<AtomicBool>,
    /// Whether the next dispatched list unwinds the submit thread; a `test-memory` seam.
    #[cfg(feature = "test-memory")]
    panic_after_dispatch: AtomicBool,
    /// Whether the next enqueue that stages a declaration batch unwinds before its send; a
    /// `test-memory` seam.
    #[cfg(feature = "test-memory")]
    panic_after_stage: AtomicBool,
    watchdog_events: AtomicU64,
    /// How long the completion thread waits per wait, in milliseconds: [`SLICE_MS`] except in
    /// the wake-up tests ([`Spine::with_completion_slice`]).
    slice_ms: u32,
}

impl Shared {
    pub(super) fn new(slice_ms: u32) -> Self {
        Self {
            stopping: AtomicBool::new(false),
            injected_removal: AtomicBool::new(false),
            #[cfg(feature = "test-memory")]
            completion_stopped: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "test-memory")]
            panic_after_dispatch: AtomicBool::new(false),
            #[cfg(feature = "test-memory")]
            panic_after_stage: AtomicBool::new(false),
            watchdog_events: AtomicU64::new(0),
            slice_ms,
        }
    }

    pub(super) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    pub(super) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    fn injected_removal(&self) -> bool {
        self.injected_removal.load(Ordering::SeqCst)
    }

    fn count_watchdog(&self) {
        self.watchdog_events.fetch_add(1, Ordering::SeqCst);
    }

    fn watchdog_events(&self) -> u64 {
        self.watchdog_events.load(Ordering::SeqCst)
    }

    /// Whether a test has asked the submit thread to unwind after its next dispatched list. A
    /// shipping build has no seam and never unwinds here.
    fn panic_after_dispatch(&self) -> bool {
        #[cfg(feature = "test-memory")]
        {
            self.panic_after_dispatch.load(Ordering::SeqCst)
        }
        #[cfg(not(feature = "test-memory"))]
        {
            false
        }
    }
}

/// The title's handle on the submission spine. Dropping it drains the queues, collects the
/// retirement and joins the threads.
///
/// [`Spine::completed`] reports the completion thread's last fence read, refreshed every 100 ms
/// or sooner when a fence event fires, so it can be up to one slice stale; it is a sync point
/// for callers, not a per-query fence read.
pub struct Spine {
    device: ID3D12Device,
    recorder: Recorder,
    ledger: Arc<Ledger>,
    queues: Arc<Queues>,
    retirement: Arc<Retirement>,
    progress: Arc<Progress>,
    shared: Arc<Shared>,
    next_value: Arc<[AtomicU64; QUEUES]>,
    jobs: Mutex<Option<Sender<Submission>>>,
    /// The completion thread's inbox. `end_frame` sends its one message here when logging is on.
    messages: Sender<CompletionMessage>,
    /// Signals the completion thread that the queues are drained, so it can run its final pass
    /// and exit. Sent by `Spine::drop` after the drain; dropping it unblocks a completion thread
    /// whose spine panicked during teardown.
    final_pass: Option<Sender<()>>,
    /// The frame log's sink and open-frame CPU counters; `None` when logging is off.
    frame_log: Option<FrameLogHandle>,
    /// Each queue's timestamp timers, created with the frame log. `None` per queue when logging
    /// is off, the slot count is zero, or the adapter cannot timestamp that queue.
    timers: QueueTimerSet,
    /// Whether the copy queue's timers exist: the adapter reported copy timestamp support and
    /// its frequency was usable. False means copy batches run untimed.
    copy_timers: bool,
    /// Test hook: the real job sender while [`Spine::disconnect_jobs`] has the live slot holding
    /// one whose receiver is gone, so [`Spine::restore_jobs`] can put it back.
    #[cfg(feature = "test-memory")]
    detached_jobs: Mutex<Option<Sender<Submission>>>,
    /// Test hook: one armed [`Spine::hold_staged_enqueue`] gate, taken by the next enqueue that
    /// stages a declaration batch.
    #[cfg(feature = "test-memory")]
    staged_hold: Mutex<Option<EnqueueHold>>,
    submit_thread: Option<JoinHandle<()>>,
    complete_thread: Option<JoinHandle<()>>,
}

impl Spine {
    /// Creates the queues, the record workers and both threads.
    pub fn new(dev: &GpuDevice, cfg: super::SpineConfig) -> Result<Self, GpuError> {
        Self::start(dev, cfg, SLICE_MS)
    }

    /// Test hook: a spine whose completion thread waits `slice` per wait instead of 100 ms.
    ///
    /// The wake-up tests use a long slice so a missed wake shows as about `slice` of lag, far
    /// above any scheduler noise on a shared CI runner, while a prompt wake stays well under it.
    /// `Spine::drop` may take up to one `slice` to join the completion thread.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn with_completion_slice(
        dev: &GpuDevice,
        cfg: super::SpineConfig,
        slice: Duration,
    ) -> Result<Self, GpuError> {
        let slice_ms = u32::try_from(slice.as_millis()).unwrap_or(u32::MAX).max(1);
        Self::start(dev, cfg, slice_ms)
    }

    fn start(dev: &GpuDevice, cfg: super::SpineConfig, slice_ms: u32) -> Result<Self, GpuError> {
        let recorder = Recorder::new(dev, cfg.record_workers)?;
        let queues = Arc::new(Queues::new(dev)?);
        let ledger = Arc::new(Ledger::new());
        let retirement = Arc::new(Retirement::new());
        let progress = Arc::new(Progress::new());
        let shared = Arc::new(Shared::new(slice_ms));
        let next_value: Arc<[AtomicU64; QUEUES]> =
            Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
        let sink = cfg.frame_log.map(Arc::new);
        let frame_log = sink.map(FrameLogHandle::new);
        let complete_sink = frame_log.as_ref().map(FrameLogHandle::sink);
        let (timers, copy_timers) = if frame_log.is_some() {
            super::timers::create(&dev.device, &queues, cfg.timer_slots)?
        } else {
            (std::array::from_fn(|_| None), false)
        };
        let events = [
            OwnedEvent::new().map_err(GpuError::Fence)?,
            OwnedEvent::new().map_err(GpuError::Fence)?,
            OwnedEvent::new().map_err(GpuError::Fence)?,
        ];

        let (jobs, job_rx) = mpsc::channel();
        let (messages, message_rx) = mpsc::channel();
        let (final_pass, final_pass_rx) = mpsc::channel();

        let submit_thread = {
            let shared = Arc::clone(&shared);
            let progress = Arc::clone(&progress);
            let queues = Arc::clone(&queues);
            let retirement = Arc::clone(&retirement);
            let messages = messages.clone();
            let timers = timers.clone();
            match thread::Builder::new()
                .name(SUBMIT_THREAD.to_owned())
                .spawn(move || {
                    run_submit(
                        job_rx, shared, progress, queues, retirement, messages, timers,
                    );
                }) {
                Ok(thread) => thread,
                Err(_) => return Err(GpuError::SpineThread(SUBMIT_THREAD)),
            }
        };

        let complete_thread = {
            let shared = Arc::clone(&shared);
            let progress = Arc::clone(&progress);
            let queues = Arc::clone(&queues);
            let retirement = Arc::clone(&retirement);
            let device = dev.device.clone();
            let timers = timers.clone();
            match thread::Builder::new()
                .name(COMPLETE_THREAD.to_owned())
                .spawn(move || {
                    run_complete(
                        shared,
                        progress,
                        queues,
                        retirement,
                        device,
                        events,
                        message_rx,
                        final_pass_rx,
                        complete_sink,
                        timers,
                    );
                }) {
                Ok(thread) => thread,
                Err(_) => {
                    // Closing the job channel is what lets the already-running submit thread
                    // exit; it is joined before the error is reported.
                    drop(jobs);
                    let _ = submit_thread.join();
                    return Err(GpuError::SpineThread(COMPLETE_THREAD));
                }
            }
        };

        Ok(Self {
            device: dev.device.clone(),
            recorder,
            ledger,
            queues,
            retirement,
            progress,
            shared,
            next_value,
            jobs: Mutex::new(Some(jobs)),
            messages,
            final_pass: Some(final_pass),
            frame_log,
            timers,
            copy_timers,
            #[cfg(feature = "test-memory")]
            detached_jobs: Mutex::new(None),
            #[cfg(feature = "test-memory")]
            staged_hold: Mutex::new(None),
            submit_thread: Some(submit_thread),
            complete_thread: Some(complete_thread),
        })
    }

    /// The record workers every `Item::Lists` comes from.
    pub fn recorder(&self) -> &Recorder {
        &self.recorder
    }

    /// A COM clone of the device the spine's queues run on. The G1 latency workload creates the
    /// buffers it copies through this; nothing on the title's path needs it.
    pub(crate) fn device(&self) -> &ID3D12Device {
        &self.device
    }

    /// The direct queue the windowed smoke binds its swap chain to.
    #[cfg(feature = "presentation-smoke")]
    pub(crate) fn presentation_queue(
        &self,
    ) -> &windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue {
        self.queues.queue(QueueKind::Direct)
    }

    /// The ledger of every GPU-visible resource. Accepted submissions publish their `Touch` and
    /// `Claim` items here before they reach the submit thread.
    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// Assigns the submission's fence value and enqueues it. The value is fixed here, in call
    /// order per queue, so the queue runs submissions in the order the title called. This never
    /// waits for a recording, the driver or the GPU. A preflight rejection, a staging unwind or a
    /// failed send consumes no value: the next accepted submission on the queue gets the next
    /// consecutive one.
    ///
    /// The value is published as part of accepting the enqueue, so a last-submitted snapshot
    /// taken after this call returns includes it; an unsynchronized concurrent reader may still
    /// observe the previous value until the acceptance publishes the new one.
    ///
    /// The submission's [`Item::Touch`] and [`Item::Claim`] effects are published to the ledger
    /// as part of accepting the enqueue, before the submit thread can see the submission: a
    /// worker blocked in an earlier recording never hides accepted writes or last use. The
    /// ledger's state lock is held from staging through the send, so a reader sees the whole
    /// batch or none of it, and a batch whose send fails is rolled back before the lock is
    /// released. A submission with neither item takes no ledger lock at all.
    ///
    /// The returned [`SubmissionTicket`] resolves once the queue's private fence reaches the
    /// assigned value. Dropping it is ordinary lifecycle and changes nothing else.
    ///
    /// With the frame log on, the call's duration and count are added to the open frame before
    /// the result is returned.
    pub fn submit(&self, queue: QueueKind, items: Vec<Item>) -> Result<SubmissionTicket, GpuError> {
        let Some(frame_log) = &self.frame_log else {
            return self.enqueue(queue, items);
        };
        let started = Instant::now();
        let result = self.enqueue(queue, items);
        frame_log.cpu.record_submit(started.elapsed());
        result
    }

    /// [`Spine::submit`]'s body, without the frame log's measurement.
    fn enqueue(&self, queue: QueueKind, items: Vec<Item>) -> Result<SubmissionTicket, GpuError> {
        if let Some(error) = self.progress.error() {
            return Err(error);
        }
        // Validation, the value computation and the enqueue are one ordered step under the jobs
        // lock. Publishing a value without reaching the channel in the same order would let the
        // queue signal 6 before 5, and retirement would then free what 5 still uses. The send
        // is non-blocking (unbounded channel), and validation only reads record-time kinds, so
        // the lock is never held across a recording.
        let jobs = self.lock_jobs();
        let Some(sender) = jobs.as_ref() else {
            return Err(GpuError::SpineThread(SUBMIT_THREAD));
        };
        // Reject a wrong-kind recording before taking a value: every item belongs to this
        // enqueue, so none of it may run or consume a private value. The recorded kind is
        // known at record time, so this never waits for a recording.
        for item in &items {
            if let Item::Lists(recordings) = item {
                for recording in recordings {
                    let recorded = recording.queue_kind();
                    if recorded != queue {
                        return Err(GpuError::QueueMismatch {
                            recorded,
                            requested: queue,
                        });
                    }
                }
            }
        }
        // A managed window recording may only run on the spine whose recorder made it; an
        // ordinary recording may run on any spine whose recorder was created on the same device.
        // Checked after every queue kind, so a list that is both wrong-kind and foreign reports
        // its queue mismatch.
        for item in &items {
            if let Item::Lists(recordings) = item {
                for recording in recordings {
                    recording.admission(&self.recorder)?;
                }
            }
        }
        let mut touches: Vec<ResourceId> = Vec::new();
        let mut claims: Vec<(u64, u64)> = Vec::new();
        let mut copy_bytes = 0_u64;
        for item in &items {
            match item {
                Item::Touch(id) => touches.push(*id),
                Item::Claim { va, len } => claims.push((*va, *len)),
                Item::CopyBytes(bytes) => copy_bytes = copy_bytes.saturating_add(*bytes),
                Item::Lists(_) | Item::Signal(..) | Item::Wait(..) | Item::OnComplete(_) => {}
            }
        }
        let (outcome, published) = completion::channel();
        // The value is computed here, under the jobs lock, but published only once the channel
        // accepts the submission: a staging unwind or a failed send must leave the queue's last
        // value unchanged, so the next accepted submission still gets the next consecutive one.
        let id = SubmissionId {
            queue,
            value: self.next_value[queue as usize]
                .load(Ordering::SeqCst)
                .wrapping_add(1),
        };
        // Staged under the ledger lock, which is held through the send below. A submission with
        // no declarations skips this entirely: the ordinary workload never touches the ledger.
        let mut staged = if touches.is_empty() && claims.is_empty() {
            None
        } else {
            Some(
                self.ledger
                    .stage(id.value, queue, id.value, &touches, &claims),
            )
        };
        #[cfg(feature = "test-memory")]
        if staged.is_some() {
            self.wait_at_staged_hold();
            self.panic_after_stage();
        }
        let sent = sender.send(Submission {
            queue,
            value: id.value,
            items,
            copy_bytes,
            outcome,
        });
        match sent {
            Ok(()) => {
                // The channel accepted the submission, so its value is now the queue's last.
                // Published before the batch commit: the submit thread may already be executing
                // the submission, and `last_submitted` must not lag an accepted value.
                self.publish_value(queue, id.value);
                if let Some(batch) = staged.take() {
                    batch.commit();
                }
                drop(jobs);
                Ok(SubmissionTicket::new(
                    id,
                    published,
                    Arc::clone(&self.progress),
                    Arc::clone(&self.shared),
                ))
            }
            Err(error) => {
                // Roll the batch back and release both locks before the unsent submission is
                // dropped: its callbacks and recordings may run arbitrary drop code, which must
                // not happen under either lock.
                drop(staged);
                drop(jobs);
                drop(error);
                Err(GpuError::SpineThread(SUBMIT_THREAD))
            }
        }
    }

    /// Holds `object` until every queue has passed `last_use`. After removal the GPU's state is
    /// unknown, so the object is leaked instead of dropped.
    pub fn retire(&self, object: Box<dyn Retire>, last_use: Values) {
        if self.progress.error().is_some() {
            std::mem::forget(object);
            return;
        }
        self.retirement.retire(object, last_use);
    }

    /// What every queue's fence has completed, as last observed by the completion thread.
    pub fn completed(&self) -> Values {
        self.progress.completed()
    }

    /// Records every queue's last submitted value as the end of a frame and returns its number.
    /// A frame recorded after its `submit` calls returned includes those submissions; one
    /// accepted concurrently on another thread may still be missing from the snapshot.
    ///
    /// With the frame log on, this swaps the open frame's CPU counters to zero and sends the
    /// completion thread exactly one `FrameEnded` message; nothing else runs on the title's
    /// thread.
    pub fn end_frame(&self) -> u64 {
        let values = self.last_submitted();
        let frame = self.progress.end_frame(values);
        if let Some(frame_log) = &self.frame_log {
            let cpu = frame_log.cpu.take();
            // The completion thread may already be gone only while the spine fails; a lost
            // record is not a title-thread error.
            let _ = self
                .messages
                .send(CompletionMessage::FrameEnded { frame, values, cpu });
        }
        frame
    }

    /// Blocks until at most `max` frames are unfinished. This is the only blocking call meant
    /// for the title's thread; a spine failure is reported rather than passed silently. With
    /// the frame log on, the time spent here is attributed to the frame ended next.
    pub fn wait_frames_ahead(&self, max: u64) -> Result<(), GpuError> {
        let Some(frame_log) = &self.frame_log else {
            return self.progress.wait_ahead(max);
        };
        let started = Instant::now();
        let result = self.progress.wait_ahead(max);
        frame_log.cpu.record_wait_ahead(started.elapsed());
        result
    }

    /// How many timestamp query heaps the spine created: direct and compute each have one when
    /// timer slots exist, and the copy queue has one when the adapter supports copy timestamps.
    #[doc(hidden)]
    pub fn timer_heaps(&self) -> usize {
        self.timers.iter().filter(|timers| timers.is_some()).count()
    }

    /// Whether the spine created the copy queue's timestamp timers: the adapter reported
    /// `CopyQueueTimestampQueriesSupported` and the queue's frequency was usable. When false,
    /// copy batches run untimed and the frame log reports unknown durations for work the copy
    /// queue ran.
    #[doc(hidden)]
    pub fn copy_timestamps_supported(&self) -> bool {
        self.copy_timers
    }

    /// Test hook: makes the completion thread act as if a queue fence read `u64::MAX`.
    #[doc(hidden)]
    pub fn inject_device_removed(&self) {
        self.shared.injected_removal.store(true, Ordering::SeqCst);
    }

    /// Test hook: set once the completion thread has left its main loop and can no longer send a
    /// frame before the shutdown final pass. The shutdown-order test releases a held queue only
    /// after this, so the frame can complete only inside `Spine::drop`'s drain.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn completion_stopped_probe(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.completion_stopped)
    }

    /// Test hook: unwinds the submit thread right after it dispatches the next non-empty list,
    /// before the submission finishes, so a test can prove ownership entered retirement before
    /// the queue operations ran.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn inject_panic_after_dispatch(&self) {
        self.shared
            .panic_after_dispatch
            .store(true, Ordering::SeqCst);
    }

    /// Test hook: panics the next enqueue that stages a declaration batch, after the batch is
    /// staged and before the send, so a test can exercise the staging unwind path.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn inject_panic_after_stage(&self) {
        self.shared.panic_after_stage.store(true, Ordering::SeqCst);
    }

    /// Test hook: swaps the jobs sender for one whose receiver is gone, so the next enqueue fails
    /// at the send deterministically. The real sender is kept for [`Spine::restore_jobs`]; holding
    /// it keeps the submit thread's channel open, so only the live slot is disconnected.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn disconnect_jobs(&self) {
        let (sender, receiver) = mpsc::channel();
        drop(receiver);
        let current = {
            let mut jobs = self.lock_jobs();
            let current = jobs.take();
            *jobs = Some(sender);
            current
        };
        *self.lock_detached_jobs() = current;
    }

    /// Test hook: puts back the sender [`Spine::disconnect_jobs`] removed.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn restore_jobs(&self) {
        let original = self.lock_detached_jobs().take();
        if let Some(original) = original {
            *self.lock_jobs() = Some(original);
        }
    }

    /// Test hook: holds the next enqueue that declares ledger items between staging its batch and
    /// sending the job. Returns the receiver that signals the staged point and the sender that
    /// releases the hold; dropping the sender also releases it. An unheld enqueue is unaffected,
    /// and a hold that is never released expires after [`STAGED_HOLD_TIMEOUT`].
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn hold_staged_enqueue(&self) -> (Receiver<()>, Sender<()>) {
        let (staged, staged_rx) = mpsc::channel();
        let (release_tx, release) = mpsc::channel();
        *self.lock_staged_hold() = Some(EnqueueHold { staged, release });
        (staged_rx, release_tx)
    }

    /// Blocks a declaring enqueue at its staged point, if a test armed a hold. The caller holds
    /// the jobs and ledger locks, so a concurrent ledger reader blocks until the send outcome.
    #[cfg(feature = "test-memory")]
    fn wait_at_staged_hold(&self) {
        let hold = self.lock_staged_hold().take();
        let Some(hold) = hold else {
            return;
        };
        let _ = hold.staged.send(());
        let _ = hold.release.recv_timeout(STAGED_HOLD_TIMEOUT);
    }

    /// Panics at the staged point if a test armed [`Spine::inject_panic_after_stage`]. The caller
    /// holds the jobs and ledger locks; the batch rolls back and the candidate value is never
    /// published.
    #[cfg(feature = "test-memory")]
    fn panic_after_stage(&self) {
        if self.shared.panic_after_stage.swap(false, Ordering::SeqCst) {
            panic!("injected panic after staging a declaration batch");
        }
    }

    /// Test hook: how many stalls the watchdog has logged.
    #[doc(hidden)]
    pub fn watchdog_events(&self) -> u64 {
        self.shared.watchdog_events()
    }

    /// Every queue's last submitted value, the fence value a window retired now must wait for.
    /// A snapshot taken after an accepted `submit` returns includes that submission's value; a
    /// concurrent reader may observe the previous one until the acceptance publishes the new
    /// value.
    pub(crate) fn last_submitted(&self) -> Values {
        std::array::from_fn(|index| self.next_value[index].load(Ordering::SeqCst))
    }

    /// Publishes an accepted submission's value. The caller holds the jobs lock, so this is the
    /// queue's only writer and the stored value follows the last accepted one.
    fn publish_value(&self, queue: QueueKind, value: u64) {
        let slot = &self.next_value[queue as usize];
        debug_assert_eq!(
            slot.load(Ordering::SeqCst).wrapping_add(1),
            value,
            "an accepted value must follow the last published one"
        );
        slot.store(value, Ordering::SeqCst);
    }

    fn lock_jobs(&self) -> MutexGuard<'_, Option<Sender<Submission>>> {
        match self.jobs.lock() {
            Ok(jobs) => jobs,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    #[cfg(feature = "test-memory")]
    fn lock_detached_jobs(&self) -> MutexGuard<'_, Option<Sender<Submission>>> {
        match self.detached_jobs.lock() {
            Ok(jobs) => jobs,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    #[cfg(feature = "test-memory")]
    fn lock_staged_hold(&self) -> MutexGuard<'_, Option<EnqueueHold>> {
        match self.staged_hold.lock() {
            Ok(hold) => hold,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl Drop for Spine {
    fn drop(&mut self) {
        // Close the job channel first: the submit thread finishes what it holds, then exits.
        let jobs = self.lock_jobs().take();
        drop(jobs);
        // A disconnected sender kept for a test must not keep the channel open past this point,
        // or closing the live slot would never reach the submit thread.
        #[cfg(feature = "test-memory")]
        let detached = self.lock_detached_jobs().take();
        #[cfg(feature = "test-memory")]
        drop(detached);
        if let Some(thread) = self.submit_thread.take()
            && thread.join().is_err()
        {
            error!(thread = SUBMIT_THREAD, "the submit thread panicked");
        }

        // Stop the completion loop before the drain. Work that finishes during the drain is then
        // written only by the final pass the loop runs after it is signalled below, so a frame in
        // flight at shutdown cannot be missed. The loop may take up to one completion slice to
        // notice.
        self.shared.stop();

        // Drain every queue to its last submitted value, with a cap per queue. A queue that did
        // not drain leaves the GPU's state unknown, so its retired objects are leaked with a
        // removed device's.
        let mut drained = true;
        if self.progress.error().is_none() {
            for kind in KINDS {
                let last = self.next_value[kind as usize].load(Ordering::SeqCst);
                if !drain(self.queues.fence(kind), last) {
                    error!(
                        queue = ?kind,
                        value = last,
                        timeout_ms = DRAIN_TIMEOUT_MS,
                        "a queue did not drain; leaking what it may still use"
                    );
                    drained = false;
                }
            }
        } else {
            drained = false;
        }

        // The queues are drained: let the completion thread run its final pass and exit. Dropping
        // the sender unblocks a completion thread whose spine is unwinding before this point.
        if let Some(final_pass) = self.final_pass.take() {
            let _ = final_pass.send(());
        }
        if let Some(thread) = self.complete_thread.take()
            && thread.join().is_err()
        {
            error!(thread = COMPLETE_THREAD, "the completion thread panicked");
        }

        // The drain's wake is not proof of completion: device removal wakes drain events too, and
        // the completion thread may record the fatal cause only after a drain returned. Re-read
        // the fatal state now that the thread can no longer change it, and take the one fence
        // snapshot retirement is collected against. A late fatal cause or a removal sentinel on
        // any queue leaves the GPU's state unknown, as an unproven drain does.
        let fatal = self.progress.error();
        let completed = self.queues.completed();
        if retirement_is_safe(drained, fatal.as_ref(), &completed) {
            self.retirement.collect(&completed);
        } else {
            if drained {
                error!(
                    queue_removed = completed.contains(&u64::MAX),
                    fatal = fatal.is_some(),
                    "a drained teardown was rejected: the GPU's state is unknown, so retired \
                     objects and the queues are leaked"
                );
            }
            self.retirement.leak_all();
            // After removal the GPU's state is unknown. Releasing a queue whose work can never
            // finish waits for that work, so the queues are leaked with the retired objects.
            std::mem::forget(Arc::clone(&self.queues));
            // The timer lists may still be executing on those queues, so their timers are left
            // alive too rather than unmapping a readback buffer the GPU might still resolve.
            for timers in self.timers.iter().flatten() {
                std::mem::forget(Arc::clone(timers));
            }
        }
    }
}

/// Whether teardown may collect retirement against `completed`.
///
/// The drain is proven only when every queue passed its last submitted value, no fatal cause was
/// recorded by the end of shutdown, and no queue fence reads the device-removal sentinel.
fn retirement_is_safe(drained: bool, fatal: Option<&GpuError>, completed: &Values) -> bool {
    drained && fatal.is_none() && !completed.contains(&u64::MAX)
}

/// Blocks until `fence` reaches `value`, up to the drain cap; returns whether it did.
fn drain(fence: &windows::Win32::Graphics::Direct3D12::ID3D12Fence, value: u64) -> bool {
    if value == 0 {
        return true;
    }
    let Ok(event) = OwnedEvent::new() else {
        return false;
    };
    // SAFETY: the fence is live and `event` is a valid auto-reset event handle owned by `event`.
    if unsafe { fence.SetEventOnCompletion(value, event.0) }.is_err() {
        return false;
    }
    // SAFETY: `event` is a live auto-reset event owned by `event`.
    let wait = unsafe { WaitForSingleObject(event.0, DRAIN_TIMEOUT_MS) };
    if wait == WAIT_OBJECT_0 {
        true
    } else {
        // The fence may still signal the event later, so its handle must stay valid.
        std::mem::forget(event);
        false
    }
}

/// Reports a thread that is unwinding: the spine fails, the other thread stops, and anything
/// retired is leaked rather than dropped before a fence that will never be signalled.
struct FatalGuard {
    shared: Arc<Shared>,
    progress: Arc<Progress>,
    retirement: Arc<Retirement>,
    name: &'static str,
    disarmed: bool,
}

impl FatalGuard {
    fn new(
        shared: &Arc<Shared>,
        progress: &Arc<Progress>,
        retirement: &Arc<Retirement>,
        name: &'static str,
    ) -> Self {
        Self {
            shared: Arc::clone(shared),
            progress: Arc::clone(progress),
            retirement: Arc::clone(retirement),
            name,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for FatalGuard {
    fn drop(&mut self) {
        if self.disarmed || self.shared.stopping() {
            return;
        }
        self.progress.fail(GpuError::SpineThread(self.name));
        self.retirement.leak_all();
        self.shared.stop();
    }
}

fn run_submit(
    jobs: Receiver<Submission>,
    shared: Arc<Shared>,
    progress: Arc<Progress>,
    queues: Arc<Queues>,
    retirement: Arc<Retirement>,
    notices: Sender<CompletionMessage>,
    timers: QueueTimerSet,
) {
    let mut guard = FatalGuard::new(&shared, &progress, &retirement, SUBMIT_THREAD);
    loop {
        if shared.stopping() || progress.error().is_some() {
            break;
        }
        let submission = match jobs.recv_timeout(SUBMIT_PARK) {
            Ok(submission) => submission,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if shared.stopping() || progress.error().is_some() {
            break;
        }
        if let Err(cause) = execute(submission, &shared, &queues, &retirement, &notices, &timers) {
            error!(%cause, "the submit thread stopped on a queue failure");
            progress.fail(cause);
            break;
        }
    }
    guard.disarm();
}

/// Executes one submission on its queue, in the order the title listed its items.
///
/// `Item::Touch` and `Item::Claim` have no step here: the accepting enqueue published them to the
/// ledger before the submission could reach this thread.
fn execute(
    submission: Submission,
    shared: &Shared,
    queues: &Queues,
    retirement: &Retirement,
    notices: &Sender<CompletionMessage>,
    timers: &QueueTimerSet,
) -> Result<(), GpuError> {
    let Submission {
        queue,
        value,
        items,
        copy_bytes,
        outcome,
    } = submission;
    let mut steps = Vec::with_capacity(items.len());
    let mut allocators: Vec<Allocator> = Vec::new();
    let mut waits = Vec::new();
    let mut failed = None;
    let mut batches = 0;
    let mut timed_slots: Vec<usize> = Vec::new();

    // Step 1: wait every recording. A failed recording's lists are skipped, but the submission
    // still reaches the queue so later submissions keep their order.
    for item in items {
        match item {
            Item::Lists(recorded) => {
                let mut lists = Vec::with_capacity(recorded.len());
                for recording in recorded {
                    match recording.wait() {
                        Ok((list, allocator)) => match list.cast::<ID3D12CommandList>() {
                            Ok(list) => {
                                lists.push(list);
                                allocators.push(allocator);
                            }
                            Err(cause) => {
                                failed.get_or_insert(GpuError::Record(format!(
                                    "a closed list was not a command list: {cause}"
                                )));
                            }
                        },
                        Err(cause) => {
                            failed.get_or_insert(cause);
                        }
                    }
                }
                steps.push(Step::Execute(lists));
            }
            Item::Signal(fence, at) => steps.push(Step::Signal(fence, at)),
            Item::Wait(fence, at) => {
                waits.push(at);
                steps.push(Step::Wait(fence, at));
            }
            Item::Touch(_) | Item::Claim { .. } | Item::CopyBytes(_) => {}
            Item::OnComplete(callback) => steps.push(Step::OnComplete(callback)),
        }
    }

    // Step 2: retire every resolved allocator, and the window each holds, against this
    // submission's private value before any queue operation runs. An unwind or a failed queue
    // operation after this point then leaks them instead of dropping them while their lists may
    // still execute.
    let mut last_use = [0; QUEUES];
    last_use[queue as usize] = value;
    for allocator in allocators {
        retirement.retire(Box::new(allocator), last_use);
    }

    // Step 3 to 5: one queue operation per item, in order, so a `Wait` listed before a copy keeps
    // the copy behind the GPU-side wait.
    let mut callbacks = Vec::new();
    let mut queue_ops = Ok(());
    for step in steps {
        match step {
            Step::Execute(lists) => {
                if lists.is_empty() {
                    continue;
                }
                // One `ExecuteCommandLists` per `Lists` item, not per submission: a submission
                // with `[Wait, Lists]` must keep its wait GPU-side ahead of the lists, which
                // executing every submission's lists together would break.
                //
                // A batch that takes a timer slot becomes `[begin, ...lists, end]` in the same
                // call. With no free slot it runs untimed; this never waits for one.
                let timed = timers[queue as usize]
                    .as_ref()
                    .and_then(|timers| timers.take());
                let mut execute: Vec<Option<ID3D12CommandList>> =
                    Vec::with_capacity(lists.len() + if timed.is_some() { 2 } else { 0 });
                if let Some(timed) = &timed {
                    execute.push(Some(timed.begin.clone()));
                }
                execute.extend(lists.into_iter().map(Some));
                if let Some(timed) = &timed {
                    execute.push(Some(timed.end.clone()));
                }
                // SAFETY: every list was admitted for this device and this queue kind by
                // `Spine::submit`'s recorder and queue checks and was closed by its record worker;
                // the bracket lists are closed by their queue's timers. Every allocator that owns
                // a list, with the window hold it carries, was retired against `value` in step 2
                // (the timers' own allocators outlive the queues), and this queue signals `value`
                // only after the lists. The call enqueues the lists and never waits on the GPU.
                unsafe { queues.queue(queue).ExecuteCommandLists(&execute) };
                batches += 1;
                if let Some(timed) = timed {
                    timed_slots.push(timed.slot);
                }
                if shared.panic_after_dispatch() {
                    // A `test-memory` seam: the lists are dispatched, and everything they use
                    // must already be in retirement for the unwinding fatal path to leak it.
                    panic!("injected submit-thread panic after queue dispatch");
                }
            }
            Step::Signal(fence, at) => {
                // SAFETY: the title fence and the queue are live; this enqueues a GPU-side
                // signal and never waits on the CPU.
                if let Err(cause) = unsafe { queues.queue(queue).Signal(fence.raw(), at) } {
                    queue_ops = Err(GpuError::Fence(cause));
                    break;
                }
            }
            Step::Wait(fence, at) => {
                // SAFETY: the title fence and the queue are live; this enqueues a GPU-side wait
                // and never waits on the CPU.
                if let Err(cause) = unsafe { queues.queue(queue).Wait(fence.raw(), at) } {
                    queue_ops = Err(GpuError::Fence(cause));
                    break;
                }
            }
            Step::OnComplete(callback) => callbacks.push(callback),
        }
    }

    // Step 6: publish the notice before the queue's fence is signalled. The completion thread
    // may read the fence as passed the moment the signal executes; a notice sent after the
    // signal can miss the wake that observation costs, and the callback then waits out the
    // completion thread's slice. Sent first, the notice is in the channel whenever the fence
    // can show the value.
    let _ = notices.send(CompletionMessage::Notice(Notice {
        queue,
        value,
        batches,
        timed: timed_slots,
        copy_bytes,
        callbacks,
        waits,
        error: failed,
        outcome,
    }));

    // Step 7: signal the queue's own fence with the submission's value, after the notice.
    if queue_ops.is_ok() {
        // SAFETY: the queue and its own fence are live; this enqueues the signal after every
        // operation above and never waits.
        if let Err(cause) = unsafe { queues.queue(queue).Signal(queues.fence(queue), value) } {
            queue_ops = Err(GpuError::Fence(cause));
        }
    }

    queue_ops
}

#[expect(
    clippy::too_many_arguments,
    reason = "the completion thread's entry point takes each shared handle plus its own events, \
              inbox and sink; they have no smaller common owner"
)]
fn run_complete(
    shared: Arc<Shared>,
    progress: Arc<Progress>,
    queues: Arc<Queues>,
    retirement: Arc<Retirement>,
    device: ID3D12Device,
    events: [OwnedEvent; QUEUES],
    messages: Receiver<CompletionMessage>,
    final_pass: Receiver<()>,
    frame_sink: Option<Arc<FrameLogSink>>,
    timers: QueueTimerSet,
) {
    let mut guard = FatalGuard::new(&shared, &progress, &retirement, COMPLETE_THREAD);
    let mut armed: Values = [0; QUEUES];
    let mut issued: Values = [0; QUEUES];
    let mut previous: Values = [0; QUEUES];
    let mut pending: [VecDeque<Notice>; QUEUES] = std::array::from_fn(|_| VecDeque::new());
    let frequencies =
        std::array::from_fn(|index| timers[index].as_ref().map(|timers| timers.frequency()));
    let mut frame_log = frame_sink.map(|sink| FrameAssembly::new(sink, frequencies));
    let mut stall_since: [Option<Instant>; QUEUES] = [None; QUEUES];
    let mut stall_logged = [false; QUEUES];

    loop {
        if shared.stopping() {
            break;
        }
        if let Some(cause) = progress.error() {
            fail_spine(&shared, &progress, &retirement, &device, cause);
            break;
        }
        if shared.injected_removal() {
            let reason = device_reason(&device);
            error!(
                reason = ?reason,
                "device removal injected; failing pending work and leaking retired objects"
            );
            fail_spine(
                &shared,
                &progress,
                &retirement,
                &device,
                GpuError::DeviceRemoved(reason),
            );
            break;
        }

        // Take every message the producers have published. Notices for one queue arrive in
        // submission order because one thread sends them in that order. A notice is always sent
        // before its fence value is signalled, so a wake caused by a value passing happens after
        // that value's notice is in the channel: the drain that follows the wake runs it, and
        // the arming below never leaves it for a slice with no later wake.
        take_messages(&messages, &mut issued, &mut pending, &mut frame_log);

        let completed = queues.completed();
        if completed.contains(&u64::MAX) {
            let reason = device_reason(&device);
            error!(
                reason = ?reason,
                "a queue fence reports a removed device; failing pending work"
            );
            fail_spine(
                &shared,
                &progress,
                &retirement,
                &device,
                GpuError::DeviceRemoved(reason),
            );
            break;
        }

        for index in 0..QUEUES {
            loop {
                let due = pending[index]
                    .front()
                    .is_some_and(|notice| notice.value <= completed[index]);
                if !due {
                    break;
                }
                if let Some(notice) = pending[index].pop_front() {
                    record_contribution(&notice, &timers, &mut frame_log);
                    run_notice(notice);
                }
            }
        }

        progress.update(completed);
        retirement.collect(&completed);
        if let Some(frame_log) = &mut frame_log {
            frame_log.finish_ready(&completed, &issued);
        }
        watchdog(
            &shared,
            &pending,
            &issued,
            &completed,
            &mut previous,
            &mut stall_since,
            &mut stall_logged,
        );

        // Arm each queue's event for the next value its fence will pass, so every completion of
        // a burst noticed before the queue moved wakes this thread. While submissions are
        // outstanding that is the next unfinished value; once the queue is caught up it is the
        // next submission's value, so the first submission after a quiet period still wakes the
        // thread instead of waiting out the slice. An event armed for a value that is already
        // passed fires at once and costs one extra slice.
        let mut arm_failed = None;
        for index in 0..QUEUES {
            let target = if completed[index] < issued[index] {
                completed[index] + 1
            } else {
                issued[index].saturating_add(1)
            };
            if target == armed[index] {
                continue;
            }
            // SAFETY: the fence is live and `events[index]` is a valid auto-reset event handle
            // owned by this thread; the registration is one-shot and the handle outlives it.
            if let Err(cause) = unsafe {
                queues
                    .fence(KINDS[index])
                    .SetEventOnCompletion(target, events[index].0)
            } {
                arm_failed = Some((index, cause));
                break;
            }
            armed[index] = target;
        }
        if let Some((index, cause)) = arm_failed {
            error!(queue = ?KINDS[index], %cause, "arming a completion event failed");
            fail_spine(
                &shared,
                &progress,
                &retirement,
                &device,
                queue_error(cause, &device),
            );
            break;
        }

        let handles: [HANDLE; QUEUES] = std::array::from_fn(|index| events[index].0);
        // SAFETY: every handle is a live auto-reset event owned by this thread.
        let wait = unsafe { WaitForMultipleObjects(&handles, false, shared.slice_ms) };
        if wait == WAIT_FAILED {
            let reason = device_reason(&device);
            error!(reason = ?reason, "waiting for the queue fences failed");
            fail_spine(
                &shared,
                &progress,
                &retirement,
                &device,
                GpuError::DeviceRemoved(reason),
            );
            break;
        }
    }

    #[cfg(feature = "test-memory")]
    shared.completion_stopped.store(true, Ordering::SeqCst);

    // A failed spine must leave its one diagnostic record before anything waits on the
    // shutdown-only final-pass signal: a retained spine may never send it. The messages sent just
    // before the loop ended still carry the frame that owns the record, so drain them first. No
    // timer slot is read here: a failed spine's readback is no longer trustworthy.
    if let Some(cause) = progress.error() {
        take_messages(&messages, &mut issued, &mut pending, &mut frame_log);
        if let Some(frame_log) = &mut frame_log {
            frame_log.fail(
                frame_error(&cause),
                &issued,
                pending.iter().flatten().map(unread),
            );
        }
        // Fence registrations may still be outstanding for values the queue never reaches; the
        // event handles must stay valid for them, so they are leaked with the spine.
        std::mem::forget(events);
        guard.disarm();
        return;
    }

    // `Spine::drop` stops this loop before it drains the queues, then signals the final pass.
    // Waiting for that signal is what makes the drain's completions visible only to the final
    // pass below, never to the loop that has already stopped.
    let _ = final_pass.recv();

    // A normal shutdown's last records need the messages sent just before the loop ended: drain
    // them once, then take one of the paths below. A failure that surfaced only after the loop
    // stopped still takes the post-recv match's failure path.
    take_messages(&messages, &mut issued, &mut pending, &mut frame_log);
    let completed = queues.completed();
    // A removal may surface only after the loop stopped: during the drain, or an injected removal
    // the loop exited before observing. Its one record is written here, without reading a timer
    // slot, because a removed device's readback is no longer trustworthy.
    let removal = completed.contains(&u64::MAX) || shared.injected_removal();
    match progress.error() {
        Some(cause) => {
            // A failed spine writes exactly one record, then stops. A timer slot is no longer
            // safe to read, so the batches whose notices were drained above count untimed.
            if let Some(frame_log) = &mut frame_log {
                frame_log.fail(
                    frame_error(&cause),
                    &issued,
                    pending.iter().flatten().map(unread),
                );
            }
        }
        None if removal => {
            if let Some(frame_log) = &mut frame_log {
                frame_log.fail(
                    FrameError::DeviceRemoved,
                    &issued,
                    pending.iter().flatten().map(unread),
                );
            }
            log_unfinished(&frame_log, &issued);
        }
        None => {
            // A normal shutdown drains every queue before signalling the final pass, so finish
            // every frame that is now complete before this thread exits: the tests read the file
            // after the spine drops.
            if frame_log.is_some() {
                // The drain has passed every submission, so every notice it queued is now due.
                // The shutdown pass finishes records only: it does not run callbacks or publish
                // outcomes, as before.
                for index in 0..QUEUES {
                    while pending[index]
                        .front()
                        .is_some_and(|notice| notice.value <= completed[index])
                    {
                        let Some(notice) = pending[index].pop_front() else {
                            break;
                        };
                        record_contribution(&notice, &timers, &mut frame_log);
                    }
                }
                if let Some(frame_log) = &mut frame_log {
                    frame_log.finish_ready(&completed, &issued);
                }
            }
            log_unfinished(&frame_log, &issued);
        }
    }

    // Fence registrations may still be outstanding for values the queue never reaches; the
    // event handles must stay valid for them, so they are leaked with the spine.
    std::mem::forget(events);
    guard.disarm();
}

/// Takes every published completion message. Notices keep their per-queue order: one is queued
/// on arrival and its timer slots are read and its frame-log contribution recorded only once the
/// queue's completed value reaches it, in [`record_contribution`].
fn take_messages(
    messages: &Receiver<CompletionMessage>,
    issued: &mut Values,
    pending: &mut [VecDeque<Notice>; QUEUES],
    frame_log: &mut Option<FrameAssembly>,
) {
    loop {
        match messages.try_recv() {
            Ok(CompletionMessage::Notice(notice)) => {
                let index = notice.queue as usize;
                issued[index] = issued[index].max(notice.value);
                pending[index].push_back(notice);
            }
            Ok(CompletionMessage::FrameEnded { frame, values, cpu }) => {
                if let Some(frame_log) = frame_log {
                    frame_log.frame_ended(frame, values, cpu);
                }
            }
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
        }
    }
}

/// Hands one due notice's contribution to the frame log, reading and releasing the timer slots
/// its timed batches hold. Only called once the queue's fence has reached `notice.value`.
fn record_contribution(
    notice: &Notice,
    timers: &QueueTimerSet,
    frame_log: &mut Option<FrameAssembly>,
) {
    let Some(frame_log) = frame_log else {
        return;
    };
    let timed = match timers[notice.queue as usize].as_ref() {
        Some(queue_timers) => notice
            .timed
            .iter()
            .map(|&slot| queue_timers.finish(slot))
            .collect(),
        None => Vec::new(),
    };
    frame_log.record_notice(
        notice.queue,
        notice.value,
        notice.batches,
        notice.copy_bytes,
        timed,
    );
}

/// The unread notice a failure records as an untimed contribution.
fn unread(notice: &Notice) -> Unread {
    Unread {
        queue: notice.queue,
        value: notice.value,
        batches: notice.batches,
        copy_bytes: notice.copy_bytes,
    }
}

/// Logs how many frames the shutdown did not write.
fn log_unfinished(frame_log: &Option<FrameAssembly>, issued: &Values) {
    if let Some(frame_log) = frame_log {
        info!(
            frames = frame_log.unfinished(issued),
            "frames unfinished at shutdown; their records are not written"
        );
    }
}

fn run_notice(notice: Notice) {
    let Notice {
        queue,
        value,
        callbacks,
        error,
        outcome,
        ..
    } = notice;
    if let Some(cause) = error {
        error!(
            queue = ?queue,
            value,
            %cause,
            "a submission failed; its lists were not executed"
        );
        // The due failure is the submission's terminal outcome; publish it and skip the
        // success callbacks, which must not run for a failed submission.
        let _ = outcome.send(Err(cause));
        return;
    }
    // The private fence has passed, so success is due. Publish before the callbacks: they may
    // still be pending, or panic, after the caller already holds the result.
    let _ = outcome.send(Ok(()));
    for callback in callbacks {
        if catch_unwind(AssertUnwindSafe(callback)).is_err() {
            error!(
                queue = ?queue,
                value,
                "an OnComplete callback panicked"
            );
        }
    }
}

fn watchdog(
    shared: &Shared,
    pending: &[VecDeque<Notice>; QUEUES],
    issued: &Values,
    completed: &Values,
    previous: &mut Values,
    stall_since: &mut [Option<Instant>; QUEUES],
    stall_logged: &mut [bool; QUEUES],
) {
    let now = Instant::now();
    for index in 0..QUEUES {
        if completed[index] != previous[index] {
            previous[index] = completed[index];
            stall_since[index] = None;
            stall_logged[index] = false;
        }
        if issued[index] <= completed[index] {
            stall_since[index] = None;
            stall_logged[index] = false;
            continue;
        }
        let since = *stall_since[index].get_or_insert(now);
        if stall_logged[index] {
            continue;
        }
        let stalled = now.duration_since(since);
        if stalled >= WATCHDOG {
            stall_logged[index] = true;
            shared.count_watchdog();
            let waiting: Vec<u64> = pending[index]
                .front()
                .map(|notice| notice.waits.clone())
                .unwrap_or_default();
            error!(
                queue = ?KINDS[index],
                submission = issued[index],
                waits = ?waiting,
                stalled = ?stalled,
                "the GPU has not moved a queue fence; a wait may never be signalled"
            );
        }
    }
}

fn fail_spine(
    shared: &Shared,
    progress: &Progress,
    retirement: &Retirement,
    device: &ID3D12Device,
    cause: GpuError,
) {
    if matches!(cause, GpuError::DeviceRemoved(_)) {
        error!(
            reason = ?device_reason(device),
            "the device was removed; failing pending work and leaking retired objects"
        );
    }
    progress.fail(cause);
    retirement.leak_all();
    shared.stop();
}

fn device_reason(device: &ID3D12Device) -> i32 {
    // SAFETY: the device is live; the call only reads its removal reason.
    match unsafe { device.GetDeviceRemovedReason() } {
        Ok(()) => DXGI_ERROR_DEVICE_REMOVED.0,
        Err(cause) => cause.code().0,
    }
}

fn queue_error(cause: windows::core::Error, device: &ID3D12Device) -> GpuError {
    if cause.code() == DXGI_ERROR_DEVICE_REMOVED {
        GpuError::DeviceRemoved(device_reason(device))
    } else {
        GpuError::Fence(cause)
    }
}

/// The frame log's cause for a spine failure: a removed device, including a queue operation that
/// reported `DXGI_ERROR_DEVICE_REMOVED`, ends the log with `device_removed`; every other failure
/// ends it with `spine_failed`.
fn frame_error(cause: &GpuError) -> FrameError {
    match cause {
        GpuError::DeviceRemoved(_) => FrameError::DeviceRemoved,
        GpuError::Fence(error) if error.code() == DXGI_ERROR_DEVICE_REMOVED => {
            FrameError::DeviceRemoved
        }
        _ => FrameError::SpineFailed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fence_device_removal_is_a_device_removal_record() {
        let error = GpuError::Fence(windows::core::Error::from_hresult(
            DXGI_ERROR_DEVICE_REMOVED,
        ));
        assert_eq!(frame_error(&error), FrameError::DeviceRemoved);
    }

    #[test]
    fn a_fence_failure_is_a_spine_failure_record() {
        let error = GpuError::Fence(windows::core::Error::from_hresult(
            windows::Win32::Foundation::E_FAIL,
        ));
        assert_eq!(frame_error(&error), FrameError::SpineFailed);
    }

    #[test]
    fn shutdown_retirement_leaks_on_a_removal_sentinel() {
        for index in 0..QUEUES {
            let mut completed = [3, 4, 5];
            completed[index] = u64::MAX;
            assert!(
                !retirement_is_safe(true, None, &completed),
                "a removal sentinel on queue {index} must not collect retirement"
            );
        }
    }

    #[test]
    fn shutdown_retirement_leaks_on_a_late_fatal_error() {
        let healthy = [3, 4, 5];
        assert!(
            !retirement_is_safe(
                true,
                Some(&GpuError::DeviceRemoved(DXGI_ERROR_DEVICE_REMOVED.0)),
                &healthy,
            ),
            "a device removal recorded after the drain must not collect retirement"
        );
        assert!(
            !retirement_is_safe(
                true,
                Some(&GpuError::SpineThread(COMPLETE_THREAD)),
                &healthy
            ),
            "any fatal cause recorded after the drain must not collect retirement"
        );
    }

    #[test]
    fn shutdown_retirement_collects_a_healthy_drained_snapshot() {
        assert!(retirement_is_safe(true, None, &[0, 0, 0]));
        assert!(retirement_is_safe(true, None, &[u64::MAX - 1, 7, 9]));
    }

    #[test]
    fn shutdown_retirement_requires_a_proven_drain() {
        assert!(
            !retirement_is_safe(false, None, &[3, 4, 5]),
            "an unproven drain must not collect retirement even with healthy fences"
        );
    }
}
