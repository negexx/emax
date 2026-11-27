//! Frames in flight: the per-frame snapshot [`Spine::end_frame`](super::Spine::end_frame) records
//! and the bound [`Spine::wait_frames_ahead`](super::Spine::wait_frames_ahead) holds the title to.
//!
//! A frame is complete once every queue has passed the last value it had submitted when the
//! frame ended. Frames are recorded and pruned in order, so the queue at the front is the oldest
//! unfinished frame. The waiter is the one blocking call meant for the title's thread; it always
//! reports a spine failure rather than passing a bound it cannot prove.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};

use crate::error::GpuError;
use crate::ownership::Values;

/// The completed values, the frames in flight, and the error that ends every wait early.
pub(crate) struct Progress {
    state: Mutex<State>,
    /// Signalled whenever a frame completes or the spine fails.
    changed: Condvar,
}

struct State {
    completed: Values,
    frames: VecDeque<Values>,
    next_frame: u64,
    error: Option<GpuError>,
}

impl Progress {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                completed: [0; crate::ownership::QUEUES],
                frames: VecDeque::new(),
                next_frame: 0,
                error: None,
            }),
            changed: Condvar::new(),
        }
    }

    /// What every queue's fence has completed, as last observed by the completion thread.
    pub(crate) fn completed(&self) -> Values {
        self.lock().completed
    }

    /// The spine's fatal error, if one has been recorded.
    pub(crate) fn error(&self) -> Option<GpuError> {
        self.lock().error.clone()
    }

    /// Records the completed values and drops every frame they finish. Waiters are woken only
    /// when a frame actually completes.
    pub(crate) fn update(&self, completed: Values) {
        let mut state = self.lock();
        if state.completed == completed {
            return;
        }
        state.completed = completed;
        if prune(&mut state) {
            drop(state);
            self.changed.notify_all();
        }
    }

    /// Records the last submitted values of a new frame and returns the frame's number.
    pub(crate) fn end_frame(&self, last_submitted: Values) -> u64 {
        let mut state = self.lock();
        state.next_frame = state.next_frame.wrapping_add(1);
        let number = state.next_frame;
        state.frames.push_back(last_submitted);
        // A frame whose queues had nothing new in flight is complete at once.
        prune(&mut state);
        number
    }

    /// Blocks until at most `max` frames are unfinished, or returns the spine's error.
    pub(crate) fn wait_ahead(&self, max: u64) -> Result<(), GpuError> {
        let mut state = self.lock();
        loop {
            if let Some(error) = &state.error {
                return Err(error.clone());
            }
            prune(&mut state);
            if state.frames.len() as u64 <= max {
                return Ok(());
            }
            state = match self.changed.wait(state) {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }

    /// Records the spine's fatal error and wakes every waiter. The first error wins: a removed
    /// device is reported as `DeviceRemoved`, not as the thread failure that followed it.
    pub(crate) fn fail(&self, error: GpuError) {
        let mut state = self.lock();
        if state.error.is_none() {
            state.error = Some(error);
            drop(state);
            self.changed.notify_all();
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// Drops every finished frame from the front; returns whether any was dropped.
///
/// Frame values only grow per queue, so once the front frame is unfinished no later frame can
/// be complete.
fn prune(state: &mut State) -> bool {
    let before = state.frames.len();
    while let Some(frame) = state.frames.front() {
        let complete = frame
            .iter()
            .zip(&state.completed)
            .all(|(frame, completed)| completed >= frame);
        if !complete {
            break;
        }
        state.frames.pop_front();
    }
    state.frames.len() != before
}
