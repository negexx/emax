//! The spine's side of the frame log: the open frame's CPU counters, the ordered pending-frame
//! queue, and the record assembly the completion thread runs.
//!
//! The title thread only counts and sends one message per ended frame; everything that reads a
//! fence, drains a notice or writes a record happens on the completion thread.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use emax_diag::frame_log::{
    CpuTotals, FrameLogSink, FrameRecord, QueueSet, QueueTotals, SCHEMA_VERSION,
};

use crate::ownership::{QUEUES, QueueKind, Values};

/// The spine's frame log: the sink, and the counters for the frame that is currently open.
pub(super) struct FrameLogHandle {
    sink: Arc<FrameLogSink>,
    pub(super) cpu: CpuCounters,
}

impl FrameLogHandle {
    pub(super) fn new(sink: Arc<FrameLogSink>) -> Self {
        Self {
            sink,
            cpu: CpuCounters::new(),
        }
    }

    /// The completion thread's clone. The spine's own handle keeps the sink alive until the
    /// completion thread has been joined.
    pub(super) fn sink(&self) -> Arc<FrameLogSink> {
        Arc::clone(&self.sink)
    }
}

/// The open frame's CPU totals. `end_frame` swaps every counter to zero, so the next frame
/// starts clean without a second lock or a clock read on the title's hot path.
pub(super) struct CpuCounters {
    submit_ns: AtomicU64,
    submits: AtomicU64,
    wait_ahead_ns: AtomicU64,
}

impl CpuCounters {
    pub(super) fn new() -> Self {
        Self {
            submit_ns: AtomicU64::new(0),
            submits: AtomicU64::new(0),
            wait_ahead_ns: AtomicU64::new(0),
        }
    }

    pub(super) fn record_submit(&self, elapsed: Duration) {
        self.submit_ns.fetch_add(nanos(elapsed), Ordering::SeqCst);
        self.submits.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn record_wait_ahead(&self, elapsed: Duration) {
        self.wait_ahead_ns
            .fetch_add(nanos(elapsed), Ordering::SeqCst);
    }

    /// The open frame's totals, resetting every counter for the next frame.
    pub(super) fn take(&self) -> CpuTotals {
        CpuTotals {
            submit_ns: self.submit_ns.swap(0, Ordering::SeqCst),
            submits: self.submits.swap(0, Ordering::SeqCst),
            wait_ahead_ns: self.wait_ahead_ns.swap(0, Ordering::SeqCst),
        }
    }
}

fn nanos(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
}

/// The completion thread's frame log state: ended frames waiting for their work to finish, and
/// each queue's contributions waiting for the frame whose values cover them.
pub(super) struct FrameAssembly {
    sink: Arc<FrameLogSink>,
    pending: VecDeque<PendingFrame>,
    contributions: [VecDeque<Contribution>; QUEUES],
}

struct PendingFrame {
    frame: u64,
    values: Values,
    cpu: CpuTotals,
}

/// What one completed submission adds to the frame that owns its fence value.
struct Contribution {
    value: u64,
    batches: u64,
    copy_bytes: u64,
}

impl FrameAssembly {
    pub(super) fn new(sink: Arc<FrameLogSink>) -> Self {
        Self {
            sink,
            pending: VecDeque::new(),
            contributions: std::array::from_fn(|_| VecDeque::new()),
        }
    }

    /// Records one completed submission's declared bytes and executed batches. Notices for a
    /// queue arrive in fence-value order, so the queue's contributions stay ordered.
    pub(super) fn record_notice(
        &mut self,
        queue: QueueKind,
        value: u64,
        batches: u64,
        copy_bytes: u64,
    ) {
        self.contributions[queue as usize].push_back(Contribution {
            value,
            batches,
            copy_bytes,
        });
    }

    /// Queues a frame the title ended.
    pub(super) fn frame_ended(&mut self, frame: u64, values: Values, cpu: CpuTotals) {
        self.pending.push_back(PendingFrame { frame, values, cpu });
    }

    /// Sends every pending frame, in order, whose queues have completed and whose notices have
    /// all arrived.
    pub(super) fn finish_ready(&mut self, completed: &Values, issued: &Values) {
        while self
            .pending
            .front()
            .is_some_and(|frame| ready(&frame.values, completed, issued))
        {
            let Some(frame) = self.pending.pop_front() else {
                break;
            };
            let record = self.assemble(frame);
            self.sink.send(record);
        }
    }

    fn assemble(&mut self, frame: PendingFrame) -> FrameRecord {
        let mut totals: [QueueTotals; QUEUES] = std::array::from_fn(|_| untimed(0));
        let mut copy_bytes = 0;
        for (index, queue_totals) in totals.iter_mut().enumerate() {
            let mut batches = 0;
            while self.contributions[index]
                .front()
                .is_some_and(|contribution| contribution.value <= frame.values[index])
            {
                let Some(contribution) = self.contributions[index].pop_front() else {
                    break;
                };
                batches += contribution.batches;
                copy_bytes += contribution.copy_bytes;
            }
            *queue_totals = untimed(batches);
        }
        let [direct, compute, copy] = totals;
        FrameRecord {
            schema: SCHEMA_VERSION,
            frame: frame.frame,
            cpu: frame.cpu,
            queues: QueueSet {
                direct,
                compute,
                copy,
            },
            copy_bytes,
            dropped_records: 0,
            error: None,
        }
    }
}

/// Whether a frame's work has completed and every notice up to its values has arrived. The two
/// conditions are separate because notices and ended frames come from two producers: a frame
/// must not be assembled before the notice carrying its copy bytes and batch counts arrives.
fn ready(values: &Values, completed: &Values, issued: &Values) -> bool {
    (0..QUEUES).all(|index| completed[index] >= values[index] && issued[index] >= values[index])
}

/// A queue's totals when `batches` batches ran but no timer measured them: every batch is
/// untimed, and both durations are unknown. Zero batches means the queue ran nothing, which is
/// a measured zero rather than an unknown.
fn untimed(batches: u64) -> QueueTotals {
    QueueTotals {
        submissions: batches,
        timed: 0,
        untimed: batches,
        busy_ns: if batches == 0 { Some(0) } else { None },
        span_ns: if batches == 0 { Some(0) } else { None },
    }
}
