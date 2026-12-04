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
    CpuTotals, FrameError, FrameLogSink, FrameRecord, QueueSet, QueueTotals, SCHEMA_VERSION,
};

use super::timers::Timing;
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
    /// Each queue's timestamp frequency, read once when its timers were created. `None` means
    /// the queue has no timers, so its batches can never be timed.
    frequencies: [Option<u64>; QUEUES],
    /// The number and values of the last frame the title ended. A failure record that belongs to
    /// the open frame is numbered from this one.
    last_frame: u64,
    last_values: Values,
    /// Set once the failure record has been sent: nothing after it is written.
    stopped: bool,
}

struct PendingFrame {
    frame: u64,
    values: Values,
    cpu: CpuTotals,
}

/// A dispatched submission whose timer slot a failure leaves unread. Its batches and declared
/// bytes still count, but the batch counts untimed rather than report a guessed duration.
pub(super) struct Unread {
    pub(super) queue: QueueKind,
    pub(super) value: u64,
    pub(super) batches: u64,
    pub(super) copy_bytes: u64,
}

/// What one completed submission adds to the frame that owns its fence value.
struct Contribution {
    value: u64,
    /// Every `Lists` item that reached `ExecuteCommandLists`.
    batches: u64,
    copy_bytes: u64,
    /// The ticks of each batch that held a timer slot, in execution order.
    timed: Vec<Timing>,
}

impl FrameAssembly {
    pub(super) fn new(sink: Arc<FrameLogSink>, frequencies: [Option<u64>; QUEUES]) -> Self {
        Self {
            sink,
            pending: VecDeque::new(),
            contributions: std::array::from_fn(|_| VecDeque::new()),
            frequencies,
            last_frame: 0,
            last_values: [0; QUEUES],
            stopped: false,
        }
    }

    /// Records one completed submission's declared bytes, executed batches and the ticks of the
    /// batches a timer measured. Notices for a queue arrive in fence-value order, so the queue's
    /// contributions stay ordered.
    pub(super) fn record_notice(
        &mut self,
        queue: QueueKind,
        value: u64,
        batches: u64,
        copy_bytes: u64,
        timed: Vec<Timing>,
    ) {
        self.contributions[queue as usize].push_back(Contribution {
            value,
            batches,
            copy_bytes,
            timed,
        });
    }

    /// Queues a frame the title ended, remembering it as the last one for the failure record.
    pub(super) fn frame_ended(&mut self, frame: u64, values: Values, cpu: CpuTotals) {
        self.last_frame = frame;
        self.last_values = values;
        self.pending.push_back(PendingFrame { frame, values, cpu });
    }

    /// Sends every pending frame, in order, whose queues have completed and whose notices have
    /// all arrived.
    pub(super) fn finish_ready(&mut self, completed: &Values, issued: &Values) {
        if self.stopped {
            return;
        }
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

    /// Writes the one record a failure leaves behind and stops: nothing after it is sent.
    ///
    /// The record belongs to the oldest ended frame not yet written, which may already be complete:
    /// a failure reads no further notices, and a removal makes every fence read complete, so no
    /// frame is flushed ahead of it. When every ended frame has finished, it belongs to the open
    /// frame, numbered as the next `end_frame` would be and
    /// bounded by the highest issued notice. It carries the totals recorded up to the chosen
    /// frame's values, plus the dispatched submissions in `unread`. No timer slot is read after
    /// a failure, so an unread batch counts untimed instead of reporting a guessed duration.
    ///
    /// The open frame's CPU counters are still on the title thread and were never ended, so they
    /// are not a completed total: an open-frame record carries zero CPU totals. The record goes
    /// through the same bounded, non-blocking sink as every other record; if the writer's queue
    /// is full it is dropped and counted like any other record, because logging never blocks a
    /// GPU thread.
    pub(super) fn fail(
        &mut self,
        error: FrameError,
        issued: &Values,
        unread: impl IntoIterator<Item = Unread>,
    ) {
        let target = match self.pending.pop_front() {
            Some(frame) => frame,
            None => PendingFrame {
                frame: self.last_frame.wrapping_add(1),
                values: *issued,
                cpu: CpuTotals {
                    submit_ns: 0,
                    submits: 0,
                    wait_ahead_ns: 0,
                },
            },
        };
        for notice in unread {
            let index = notice.queue as usize;
            if notice.value <= target.values[index] {
                self.contributions[index].push_back(Contribution {
                    value: notice.value,
                    batches: notice.batches,
                    copy_bytes: notice.copy_bytes,
                    timed: Vec::new(),
                });
            }
        }
        let mut record = self.assemble(target);
        record.error = Some(error);
        self.sink.send(record);
        self.stopped = true;
    }

    /// The number of frames the log did not write: every ended frame not yet written, plus the
    /// open frame when work was submitted after the last `end_frame`.
    pub(super) fn unfinished(&self, issued: &Values) -> usize {
        let open = usize::from((0..QUEUES).any(|index| issued[index] > self.last_values[index]));
        self.pending.len() + open
    }

    fn assemble(&mut self, frame: PendingFrame) -> FrameRecord {
        let mut totals: [QueueTotals; QUEUES] = std::array::from_fn(|_| timed_totals(0, &[], None));
        let mut copy_bytes = 0;
        for (index, queue_totals) in totals.iter_mut().enumerate() {
            let mut batches = 0;
            let mut timed = Vec::new();
            while self.contributions[index]
                .front()
                .is_some_and(|contribution| contribution.value <= frame.values[index])
            {
                let Some(contribution) = self.contributions[index].pop_front() else {
                    break;
                };
                // `copy_bytes` is declared by the submitter, so a sum that would overflow saturates
                // instead of panicking the completion thread in a debug build.
                batches = u64::saturating_add(batches, contribution.batches);
                copy_bytes = u64::saturating_add(copy_bytes, contribution.copy_bytes);
                timed.extend(contribution.timed);
            }
            *queue_totals = timed_totals(batches, &timed, self.frequencies[index]);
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

/// A queue's totals: every batch counted, and the durations summed over the batches a timer
/// measured.
///
/// Zero batches means the queue ran nothing, which is a measured zero rather than an unknown.
/// Batches that ran without a timer make both durations unknown (`None`) when none was timed;
/// when some were timed, the durations cover only those batches.
fn timed_totals(batches: u64, timed: &[Timing], frequency: Option<u64>) -> QueueTotals {
    if batches == 0 {
        return QueueTotals {
            submissions: 0,
            timed: 0,
            untimed: 0,
            busy_ns: Some(0),
            span_ns: Some(0),
        };
    }
    let timed_count = u64::try_from(timed.len()).unwrap_or(u64::MAX);
    let untimed = batches.saturating_sub(timed_count);
    if timed.is_empty() {
        return QueueTotals {
            submissions: batches,
            timed: 0,
            untimed,
            busy_ns: None,
            span_ns: None,
        };
    }
    let mut busy_ticks: u128 = 0;
    let mut first = u64::MAX;
    let mut last = 0;
    for timing in timed {
        busy_ticks += u128::from(timing.end.saturating_sub(timing.begin));
        first = first.min(timing.begin);
        last = last.max(timing.end);
    }
    let span_ticks = u128::from(last.saturating_sub(first));
    let (busy_ns, span_ns) = match frequency {
        Some(frequency) => (
            Some(ticks_to_ns(busy_ticks, frequency)),
            Some(ticks_to_ns(span_ticks, frequency)),
        ),
        // Timed batches imply timers, so this is unreachable unless the timer set and the
        // assembly are wired inconsistently; report the durations as unknown rather than guess.
        None => (None, None),
    };
    QueueTotals {
        submissions: batches,
        timed: timed_count,
        untimed,
        busy_ns,
        span_ns,
    }
}

/// Converts a tick duration to nanoseconds. The product is carried in `u128` because a GPU's
/// timestamp can be past `u64::MAX / 1e9` ticks.
fn ticks_to_ns(ticks: u128, frequency: u64) -> u64 {
    let frequency = u128::from(frequency.max(1));
    u64::try_from(ticks.saturating_mul(1_000_000_000) / frequency).unwrap_or(u64::MAX)
}
