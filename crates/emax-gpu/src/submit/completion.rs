//! Completion tickets: one bounded outcome slot per accepted submission.
//!
//! [`Spine::submit`](super::Spine::submit) returns a [`SubmissionTicket`] that resolves when the
//! submission's private queue fence reaches its value. A caller may drop it without waiting: the
//! accepted GPU work and its callbacks are unaffected. The ticket never manufactures success;
//! only a due completion notice publishes `Ok(())`, and a lost producer or an expired wait is a
//! typed error.

use std::fmt;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

use super::frames::Progress;
use super::spine::{Shared, SubmissionId};
use crate::error::GpuError;

/// How long a ticket wait sleeps before it re-checks the spine's fatal and stopping state. A
/// slice this short lets a consumer see a spine failure without waiting for a stalled completion
/// producer to publish anything.
const WAIT_SLICE: Duration = Duration::from_millis(10);

/// One submission's terminal outcome; `Ok(())` only ever comes from its due completion notice.
pub(super) type Outcome = Result<(), GpuError>;
/// The sending half of one outcome slot, carried through the job and its completion notice.
pub(super) type OutcomeSender = Sender<Outcome>;
/// The receiving half of one outcome slot, held by the submission's ticket.
pub(super) type OutcomeReceiver = Receiver<Outcome>;

/// The outcome slot of one accepted submission: its own due notice sends exactly once.
pub(super) fn channel() -> (OutcomeSender, OutcomeReceiver) {
    mpsc::channel()
}

/// A submission's completion ticket: the id [`Spine::submit`](super::Spine::submit) assigned and
/// the one-shot slot its terminal outcome arrives in.
pub struct SubmissionTicket {
    id: SubmissionId,
    outcome: OutcomeReceiver,
    progress: Arc<Progress>,
    shared: Arc<Shared>,
}

impl SubmissionTicket {
    pub(super) fn new(
        id: SubmissionId,
        outcome: OutcomeReceiver,
        progress: Arc<Progress>,
        shared: Arc<Shared>,
    ) -> Self {
        Self {
            id,
            outcome,
            progress,
            shared,
        }
    }

    /// The queue and private fence value [`Spine::submit`](super::Spine::submit) assigned.
    pub fn id(&self) -> SubmissionId {
        self.id
    }

    /// Waits up to `timeout` for the submission's terminal outcome.
    ///
    /// A result already published by a due completion notice wins over anything that happened
    /// after it. An outstanding submission returns the spine's recorded fatal cause, or
    /// [`GpuError::SubmissionAbandoned`] when its producer shut down without one. Expiring the
    /// budget returns [`GpuError::SubmissionTimedOut`] and leaves the accepted work running. A
    /// zero timeout only checks for an already-available outcome. The wait holds no submit,
    /// completion or retirement lock.
    pub fn wait(self, timeout: Duration) -> Result<(), GpuError> {
        let Self {
            id,
            outcome,
            progress,
            shared,
        } = self;
        let started = Instant::now();
        loop {
            match outcome.try_recv() {
                Ok(result) => return result,
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return Err(lost(id, &progress)),
            }
            if let Some(error) = progress.error() {
                // The notice may have published between the check above and this read; the
                // published value still wins over the fatal error.
                return match outcome.try_recv() {
                    Ok(result) => result,
                    Err(_) => Err(error),
                };
            }
            if shared.stopping() {
                // The fatal cause or a published outcome may have landed after the checks
                // above. Either wins over stopping; only a value actually published by a due
                // notice can answer this wait with success.
                if let Ok(result) = outcome.try_recv() {
                    return result;
                }
                if let Some(error) = progress.error() {
                    return Err(error);
                }
                return Err(GpuError::SubmissionAbandoned { id });
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return Err(GpuError::SubmissionTimedOut { id });
            }
            match outcome.recv_timeout((timeout - elapsed).min(WAIT_SLICE)) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(lost(id, &progress)),
            }
        }
    }
}

impl fmt::Debug for SubmissionTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubmissionTicket")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// The error for an outcome slot whose producer is gone: the recorded fatal cause when the spine
/// left one, otherwise typed abandonment. Never success.
fn lost(id: SubmissionId, progress: &Progress) -> GpuError {
    progress
        .error()
        .unwrap_or(GpuError::SubmissionAbandoned { id })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ownership::QueueKind;

    const DIRECT_ONE: SubmissionId = SubmissionId {
        queue: QueueKind::Direct,
        value: 1,
    };

    /// A ticket over a fresh outcome slot and the given spine state. The returned sender is kept
    /// alive by each test so an empty slot is `Empty`, never `Disconnected`.
    fn stopped_ticket(
        progress: Arc<Progress>,
        shared: Arc<Shared>,
    ) -> (SubmissionTicket, OutcomeSender) {
        let (sender, outcome) = channel();
        let ticket = SubmissionTicket::new(DIRECT_ONE, outcome, progress, shared);
        (ticket, sender)
    }

    fn stopped_shared() -> Arc<Shared> {
        let shared = Arc::new(Shared::new(100));
        shared.stop();
        shared
    }

    #[test]
    fn stopping_prefers_a_recorded_fatal_cause() {
        let progress = Arc::new(Progress::new());
        progress.fail(GpuError::DeviceRemoved(0x887A_0005_u32 as i32));
        let (ticket, _sender) = stopped_ticket(progress, stopped_shared());

        match ticket.wait(Duration::ZERO) {
            Err(GpuError::DeviceRemoved(_)) => {}
            other => panic!("a stopped spine with a fatal cause must report it, got {other:?}"),
        }
    }

    #[test]
    fn stopping_prefers_a_published_outcome() {
        let (ticket, sender) = stopped_ticket(Arc::new(Progress::new()), stopped_shared());
        assert!(
            sender.send(Ok(())).is_ok(),
            "the outcome slot must accept its one result"
        );

        match ticket.wait(Duration::ZERO) {
            Ok(()) => {}
            Err(other) => panic!("a published outcome must win over stopping, got {other:?}"),
        }
    }

    #[test]
    fn stopping_without_a_fatal_cause_is_abandoned() {
        let (ticket, _sender) = stopped_ticket(Arc::new(Progress::new()), stopped_shared());

        match ticket.wait(Duration::ZERO) {
            Err(GpuError::SubmissionAbandoned { id }) => assert_eq!(
                id, DIRECT_ONE,
                "abandonment must name the submission whose producer stopped"
            ),
            other => panic!("a stopped spine without a cause must be abandoned, got {other:?}"),
        }
    }
}
