#![allow(clippy::expect_used)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::DXGI_STATUS_OCCLUDED;
use windows::Win32::Foundation::{E_FAIL, S_FALSE, S_OK};
use windows::Win32::Graphics::Direct3D12::D3D12_AUTO_BREADCRUMB_NODE;
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET};

use super::dred::{self, DredError};
use super::{
    FRAMES, FirstFrameCause, FirstFrameFailure, FirstFrameOperation, WindowTarget, drive, run_loop,
};

struct ScriptedTarget {
    index: u32,
    render_cause: Option<FirstFrameCause>,
    presents: VecDeque<windows::core::HRESULT>,
    close_at_start: bool,
    close_after_presents: Option<usize>,
    minimized: bool,
    stop: bool,
    render_calls: usize,
    present_calls: usize,
    end_frames: usize,
}

impl ScriptedTarget {
    fn new(index: u32) -> Self {
        Self {
            index,
            render_cause: None,
            presents: VecDeque::new(),
            close_at_start: false,
            close_after_presents: None,
            minimized: false,
            stop: false,
            render_calls: 0,
            present_calls: 0,
            end_frames: 0,
        }
    }
}

impl WindowTarget for ScriptedTarget {
    fn adapter_name(&self) -> &str {
        "scripted"
    }

    fn back_buffer_index(&mut self) -> u32 {
        self.index
    }

    fn render(&mut self, _index: u32, _color: [f32; 4]) -> Result<(), FirstFrameCause> {
        self.render_calls += 1;
        match self.render_cause.take() {
            Some(cause) => Err(cause),
            None => Ok(()),
        }
    }

    fn present(&mut self) -> windows::core::HRESULT {
        self.present_calls += 1;
        self.presents.pop_front().unwrap_or(S_OK)
    }

    fn end_frame(&mut self) {
        self.end_frames += 1;
    }

    fn pump(&mut self) -> bool {
        if self
            .close_after_presents
            .is_some_and(|limit| self.present_calls >= limit)
        {
            self.stop = true;
        }
        self.close_at_start || self.stop
    }

    fn minimized(&mut self) -> bool {
        self.minimized
    }

    fn drain(&mut self) -> Result<(), FirstFrameCause> {
        Ok(())
    }

    fn validate(&mut self) -> Result<(), FirstFrameCause> {
        Ok(())
    }

    fn log_removal(&mut self, _reason: windows::core::HRESULT, _first_failure: &FirstFrameFailure) {
    }

    fn removed_reason(&mut self) -> windows::core::HRESULT {
        S_OK
    }

    fn release(self) {}

    fn retain(self) {
        std::mem::forget(self);
    }
}

#[test]
fn band_colors_alternate_every_thirty_accepted_frames() {
    for accepted in 0..FRAMES {
        let expected = if (accepted / 30) % 2 == 0 {
            super::RED
        } else {
            super::BLUE
        };
        assert_eq!(
            super::band_color(accepted),
            expected,
            "accepted frame {} must use its band's colour",
            accepted + 1
        );
    }
}

#[test]
fn failed_render_and_non_success_presents_do_not_count() {
    let mut target = ScriptedTarget::new(0);
    target.render_cause = Some(FirstFrameCause::Timeout);
    let stopped = run_loop(&mut target);
    assert_eq!(stopped.accepted, 0, "a failed render must not be a frame");
    assert_eq!(target.present_calls, 0, "a failed render must not present");
    assert_eq!(target.end_frames, 0, "a failed render must not end a frame");
    let failure = stopped.failure.expect("a failed render must stop the loop");
    assert_eq!(failure.operation, FirstFrameOperation::Render);
    assert!(matches!(failure.cause, FirstFrameCause::Timeout));

    let mut target = ScriptedTarget::new(1);
    target.close_after_presents = Some(1);
    target.presents.push_back(S_OK);
    let stopped = run_loop(&mut target);
    assert_eq!(stopped.accepted, 1, "one S_OK present must count once");
    assert_eq!(
        stopped.seen,
        [false, true],
        "an S_OK present must record the supplied back-buffer index"
    );
    assert_eq!(
        target.present_calls, 1,
        "one S_OK present must present once"
    );
    assert_eq!(target.end_frames, 1, "one S_OK present must end one frame");
    assert!(
        matches!(
            stopped
                .failure
                .expect("the close request must stop the loop")
                .cause,
            FirstFrameCause::EarlyClose
        ),
        "a close request after the present must stop the loop"
    );

    for (status, expected) in [
        (DXGI_STATUS_OCCLUDED, "an occluded present"),
        (S_FALSE, "an unexpected success status"),
        (E_FAIL, "a failing present"),
    ] {
        let mut target = ScriptedTarget::new(0);
        target.presents.push_back(status);
        let stopped = run_loop(&mut target);
        assert_eq!(stopped.accepted, 0, "{expected} must not count");
        assert_eq!(
            stopped.seen,
            [false, false],
            "{expected} must not record a back-buffer index"
        );
        assert_eq!(target.end_frames, 0, "{expected} must not end a frame");
        assert_eq!(target.present_calls, 1, "{expected} must present once");
        let failure = stopped.failure.expect("an incomplete present must stop");
        assert_eq!(failure.operation, FirstFrameOperation::Present);
        match (status, &failure.cause) {
            (status, FirstFrameCause::Occluded) if status == DXGI_STATUS_OCCLUDED => {}
            (status, FirstFrameCause::PresentIncomplete(hr)) if status == S_FALSE => {
                assert_eq!(*hr, S_FALSE.0)
            }
            (status, FirstFrameCause::PresentFailed(hr)) if status == E_FAIL => {
                assert_eq!(*hr, E_FAIL.0)
            }
            (status, cause) => panic!("{status:?} must map to its expected cause, got {cause:?}"),
        }
    }

    let mut target = ScriptedTarget::new(0);
    target.close_at_start = true;
    let stopped = run_loop(&mut target);
    assert_eq!(
        stopped.accepted, 0,
        "a close request must not count a frame"
    );
    assert_eq!(target.render_calls, 0, "a close request must stop renders");
    assert_eq!(
        target.present_calls, 0,
        "a close request must stop presents"
    );
    assert!(matches!(
        stopped
            .failure
            .expect("a close request must stop the loop")
            .cause,
        FirstFrameCause::EarlyClose
    ));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Render,
    Present,
    EndFrame,
    Minimized,
    Drain,
    Validate,
    LogRemoval,
    Release,
    Retain,
}

/// One logged removal: the exact HRESULT the final check passed and the run's first failure.
type LoggedRemoval = (windows::core::HRESULT, FirstFrameFailure);

struct SequencedTarget {
    log: Arc<Mutex<Vec<Step>>>,
    drops: Arc<AtomicUsize>,
    removals: Arc<Mutex<Vec<LoggedRemoval>>>,
    index: u32,
    present_limit: usize,
    presents: usize,
    present_status: windows::core::HRESULT,
    render_cause: Option<FirstFrameCause>,
    drain_error: Option<FirstFrameCause>,
    validation_error: Option<FirstFrameCause>,
    removal_reason: windows::core::HRESULT,
    minimize_after_presents: Option<usize>,
    minimizing: bool,
}

impl Drop for SequencedTarget {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

impl SequencedTarget {
    fn new(
        log: &Arc<Mutex<Vec<Step>>>,
        drops: &Arc<AtomicUsize>,
        present_limit: usize,
        drain_error: Option<FirstFrameCause>,
    ) -> Self {
        Self {
            log: Arc::clone(log),
            drops: Arc::clone(drops),
            removals: Arc::new(Mutex::new(Vec::new())),
            index: 0,
            present_limit,
            presents: 0,
            present_status: S_OK,
            render_cause: None,
            drain_error,
            validation_error: None,
            removal_reason: S_OK,
            minimize_after_presents: None,
            minimizing: false,
        }
    }

    fn record(&self, step: Step) {
        self.log
            .lock()
            .expect("the test log must not be poisoned")
            .push(step);
    }
}

impl WindowTarget for SequencedTarget {
    fn adapter_name(&self) -> &str {
        "sequenced"
    }

    fn back_buffer_index(&mut self) -> u32 {
        let index = self.index;
        self.index ^= 1;
        index
    }

    fn render(&mut self, _index: u32, _color: [f32; 4]) -> Result<(), FirstFrameCause> {
        self.record(Step::Render);
        match self.render_cause.take() {
            Some(cause) => Err(cause),
            None => Ok(()),
        }
    }

    fn present(&mut self) -> windows::core::HRESULT {
        self.record(Step::Present);
        self.presents += 1;
        self.present_status
    }

    fn end_frame(&mut self) {
        self.record(Step::EndFrame);
    }

    fn pump(&mut self) -> bool {
        self.presents >= self.present_limit
    }

    fn minimized(&mut self) -> bool {
        if self
            .minimize_after_presents
            .is_some_and(|limit| self.presents >= limit)
        {
            if !self.minimizing {
                self.record(Step::Minimized);
            }
            self.minimizing = true;
        }
        self.minimizing
    }

    fn drain(&mut self) -> Result<(), FirstFrameCause> {
        self.record(Step::Drain);
        match &self.drain_error {
            Some(cause) => Err(cause.clone()),
            None => Ok(()),
        }
    }

    fn validate(&mut self) -> Result<(), FirstFrameCause> {
        self.record(Step::Validate);
        match self.validation_error.clone() {
            Some(cause) => Err(cause),
            None => Ok(()),
        }
    }

    fn log_removal(&mut self, reason: windows::core::HRESULT, first_failure: &FirstFrameFailure) {
        self.record(Step::LogRemoval);
        self.removals
            .lock()
            .expect("the test removal log must not be poisoned")
            .push((reason, first_failure.clone()));
    }

    fn removed_reason(&mut self) -> windows::core::HRESULT {
        self.removal_reason
    }

    fn release(self) {
        self.record(Step::Release);
    }

    fn retain(self) {
        self.record(Step::Retain);
        std::mem::forget(self);
    }
}

#[test]
fn a_completed_run_still_needs_both_back_buffers() {
    let target = ScriptedTarget::new(0);
    let failure = drive(target).expect_err("one back buffer is not a complete run");
    assert_eq!(failure.accepted, FRAMES);
    assert_eq!(failure.operation, FirstFrameOperation::QueryBackBuffer);
    assert!(
        matches!(
            failure.cause,
            FirstFrameCause::BackBufferUnseen([true, false])
        ),
        "only back buffer 0 was used, got {failure:?}"
    );
}

#[test]
fn final_device_removal_after_a_confirmed_drain_fails_the_run() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let drops = Arc::new(AtomicUsize::new(0));
    let mut target = SequencedTarget::new(&log, &drops, FRAMES as usize, None);
    target.removal_reason = DXGI_ERROR_DEVICE_RESET;
    let removals = Arc::clone(&target.removals);
    let failure = drive(target).expect_err("a final removal must not be reported as success");

    assert_eq!(
        failure.accepted, FRAMES,
        "every presented frame stays accepted"
    );
    assert_eq!(
        failure.operation,
        FirstFrameOperation::Validate,
        "the final device check reports as validation"
    );
    assert!(
        matches!(
            failure.cause,
            FirstFrameCause::DeviceRemoved(hr) if hr == DXGI_ERROR_DEVICE_RESET.0
        ),
        "the final removal must keep the reset HRESULT, got {failure:?}"
    );

    let steps = log
        .lock()
        .expect("the test log must not be poisoned")
        .clone();
    assert_eq!(
        steps.iter().filter(|step| **step == Step::Render).count(),
        FRAMES as usize,
        "every accepted frame must render"
    );
    assert_eq!(
        steps.iter().filter(|step| **step == Step::Present).count(),
        FRAMES as usize,
        "every accepted frame must present"
    );
    assert_eq!(
        steps.iter().filter(|step| **step == Step::EndFrame).count(),
        FRAMES as usize,
        "every accepted frame must end its spine frame"
    );
    assert!(
        position(&steps, Step::LogRemoval) < position(&steps, Step::Release),
        "the final removal must be logged before the owners are released"
    );
    let logged = removals
        .lock()
        .expect("the test removal log must not be poisoned")
        .clone();
    assert_eq!(logged.len(), 1, "the final removal must be logged once");
    assert_eq!(
        logged[0].0, DXGI_ERROR_DEVICE_RESET,
        "the logger must receive the exact HRESULT the final check observed"
    );
    assert_eq!(logged[0].1.operation, FirstFrameOperation::Validate);
    assert_eq!(
        logged[0].1.hresult(),
        Some(DXGI_ERROR_DEVICE_RESET.0),
        "the logged first failure must be the final removal"
    );
    assert_eq!(logged[0].1.accepted, FRAMES);
    assert_eq!(
        drops.load(Ordering::SeqCst),
        1,
        "a confirmed drain releases the owner once"
    );
}

#[test]
fn close_drains_after_last_present() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let drops = Arc::new(AtomicUsize::new(0));
    let target = SequencedTarget::new(&log, &drops, 3, None);
    let failure = drive(target).expect_err("a close before 120 frames is incomplete");
    assert!(
        matches!(failure.cause, FirstFrameCause::EarlyClose),
        "a close request must report early close, got {failure:?}"
    );
    assert_eq!(
        failure.accepted, 3,
        "the close must keep the accepted count"
    );

    let steps = log
        .lock()
        .expect("the test log must not be poisoned")
        .clone();
    assert_eq!(
        steps.iter().filter(|step| **step == Step::Render).count(),
        3,
        "a close request must stop further renders"
    );
    let last_present = steps
        .iter()
        .rposition(|step| *step == Step::Present)
        .expect("the run must present");
    let drain = steps
        .iter()
        .position(|step| *step == Step::Drain)
        .expect("the run must drain");
    let release = steps
        .iter()
        .position(|step| *step == Step::Release)
        .expect("a confirmed drain must release the owners");
    assert!(
        last_present < drain,
        "the drain must be submitted after the last present"
    );
    assert!(
        drain < release,
        "the drain must be confirmed before the target is released"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        1,
        "a normal close must release the retained owner once"
    );

    let log = Arc::new(Mutex::new(Vec::new()));
    let drops = Arc::new(AtomicUsize::new(0));
    let target = SequencedTarget::new(
        &log,
        &drops,
        1,
        Some(FirstFrameCause::Gpu(crate::error::GpuError::DeviceRemoved(
            DXGI_ERROR_DEVICE_REMOVED.0,
        ))),
    );
    let failure = drive(target).expect_err("a failed drain is incomplete");
    assert!(
        matches!(failure.cause, FirstFrameCause::EarlyClose),
        "a drain failure must not replace the first error, got {failure:?}"
    );
    let steps = log
        .lock()
        .expect("the test log must not be poisoned")
        .clone();
    let drain = steps
        .iter()
        .position(|step| *step == Step::Drain)
        .expect("the run must drain");
    let retain = steps
        .iter()
        .position(|step| *step == Step::Retain)
        .expect("a failed drain must retain the owners");
    assert!(drain < retain, "a failed drain must retain after trying");
    assert!(
        !steps.contains(&Step::Release),
        "a failed drain must not release the owners"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        0,
        "a failed drain must keep the retained owner alive"
    );

    let log = Arc::new(Mutex::new(Vec::new()));
    let drops = Arc::new(AtomicUsize::new(0));
    let target = SequencedTarget::new(
        &log,
        &drops,
        FRAMES as usize,
        Some(FirstFrameCause::Gpu(crate::error::GpuError::DeviceRemoved(
            DXGI_ERROR_DEVICE_REMOVED.0,
        ))),
    );
    let failure = drive(target).expect_err("a failed drain is incomplete");
    assert_eq!(
        failure.operation,
        FirstFrameOperation::Drain,
        "a completed run's first error is its failed drain"
    );
    assert_eq!(
        failure.accepted, FRAMES,
        "the drain must follow every frame"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        0,
        "a failed final drain must retain the owners"
    );
}

#[test]
fn minimized_window_stops_before_the_next_frame_and_still_drains() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let drops = Arc::new(AtomicUsize::new(0));
    let mut target = SequencedTarget::new(&log, &drops, FRAMES as usize, None);
    target.minimize_after_presents = Some(3);
    let failure = drive(target).expect_err("a minimized window is incomplete");
    assert_eq!(
        failure.accepted, 3,
        "minimization must keep the accepted count"
    );
    assert_eq!(
        failure.operation,
        FirstFrameOperation::WindowState,
        "minimization is detected between frames"
    );
    assert!(
        matches!(failure.cause, FirstFrameCause::Minimized),
        "a minimized window must report its own cause, got {failure:?}"
    );
    assert_eq!(
        failure.hresult(),
        None,
        "minimization is a Win32 state, not an HRESULT"
    );

    let steps = log
        .lock()
        .expect("the test log must not be poisoned")
        .clone();
    assert_eq!(
        steps.iter().filter(|step| **step == Step::Render).count(),
        3,
        "minimization must stop further renders"
    );
    assert_eq!(
        steps.iter().filter(|step| **step == Step::Present).count(),
        3,
        "minimization must stop further presents"
    );
    assert_eq!(
        steps.iter().filter(|step| **step == Step::EndFrame).count(),
        3,
        "minimization must not count a frame"
    );
    let minimized = steps
        .iter()
        .position(|step| *step == Step::Minimized)
        .expect("the run must detect minimization between frames");
    assert!(
        steps[minimized + 1..]
            .iter()
            .all(|step| !matches!(step, Step::Render | Step::Present | Step::EndFrame)),
        "no frame may start after minimization, got {steps:?}"
    );
    let drain = steps
        .iter()
        .position(|step| *step == Step::Drain)
        .expect("a minimized run must still drain");
    let release = steps
        .iter()
        .position(|step| *step == Step::Release)
        .expect("a confirmed drain must release the owners");
    assert!(
        minimized < drain,
        "the drain must follow the minimized check"
    );
    assert!(
        drain < release,
        "the drain must be confirmed before the target is released"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        1,
        "a confirmed drain must release the retained owner once"
    );

    let log = Arc::new(Mutex::new(Vec::new()));
    let drops = Arc::new(AtomicUsize::new(0));
    let mut target = SequencedTarget::new(&log, &drops, 0, None);
    target.minimize_after_presents = Some(0);
    let failure = drive(target).expect_err("a close before 120 frames is incomplete");
    assert!(
        matches!(failure.cause, FirstFrameCause::EarlyClose),
        "a close request must take precedence over minimization, got {failure:?}"
    );
    assert_eq!(
        failure.operation,
        FirstFrameOperation::PumpMessages,
        "the close must stay the reported operation"
    );

    let log = Arc::new(Mutex::new(Vec::new()));
    let drops = Arc::new(AtomicUsize::new(0));
    let mut target = SequencedTarget::new(
        &log,
        &drops,
        FRAMES as usize,
        Some(FirstFrameCause::Gpu(crate::error::GpuError::DeviceRemoved(
            DXGI_ERROR_DEVICE_REMOVED.0,
        ))),
    );
    target.minimize_after_presents = Some(2);
    let failure = drive(target).expect_err("a minimized window is incomplete");
    assert!(
        matches!(failure.cause, FirstFrameCause::Minimized),
        "a minimized window must keep precedence over the failed drain, got {failure:?}"
    );
    let steps = log
        .lock()
        .expect("the test log must not be poisoned")
        .clone();
    let drain = steps
        .iter()
        .position(|step| *step == Step::Drain)
        .expect("a minimized run must drain");
    let retain = steps
        .iter()
        .position(|step| *step == Step::Retain)
        .expect("a failed drain must retain the owners");
    assert!(
        drain < retain,
        "a failed drain must retain after trying on the minimized path"
    );
    assert!(
        !steps.contains(&Step::Release),
        "a failed drain must not release the owners"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        0,
        "a failed drain must keep the retained owner alive"
    );
}

#[test]
fn dred_breadcrumb_summary_is_bounded() {
    let empty = dred::summarize(std::iter::empty());
    assert!(empty.entries.is_empty(), "no nodes must be no entries");
    assert!(!empty.truncated, "no nodes must not report truncation");
    // SAFETY: a null head is a valid empty list.
    let no_nodes = unsafe { dred::read_nodes(std::ptr::null()) };
    assert!(
        no_nodes.entries.is_empty(),
        "a null head must be no entries"
    );

    let mut nodes = vec![D3D12_AUTO_BREADCRUMB_NODE::default(); 12];
    let last_values: Vec<u32> = (0..12).collect();
    let base = nodes.as_ptr();
    let count = nodes.len();
    for (index, node) in nodes.iter_mut().enumerate() {
        node.BreadcrumbCount = index as u32 + 1;
        node.pLastBreadcrumbValue = if index == 3 {
            std::ptr::null()
        } else {
            &last_values[index] as *const u32
        };
        node.pNext = if index + 1 == count {
            std::ptr::null()
        } else {
            // SAFETY: `index + 1` is inside the allocation `base` points at.
            unsafe { base.add(index + 1) }
        };
    }
    // SAFETY: the nodes are linked through `pNext` inside one live Vec, and the head points at
    // its first element for the whole call.
    let summary = unsafe { dred::read_nodes(nodes.as_ptr()) };
    assert_eq!(
        summary.entries.len(),
        8,
        "the summary must stop at eight nodes"
    );
    assert!(
        summary.truncated,
        "more than eight nodes must report truncation"
    );
    for (index, entry) in summary.entries.iter().enumerate() {
        assert_eq!(entry.label, "breadcrumb", "every entry has a fixed label");
        assert_eq!(
            entry.breadcrumbs,
            index as u32 + 1,
            "the summary must keep the breadcrumb counts"
        );
    }
    assert_eq!(
        summary.entries[0].progress,
        Some(0),
        "a present progress pointer must be read"
    );
    assert_eq!(
        summary.entries[3].progress, None,
        "a null progress pointer must be absent, not a crash"
    );

    let original = FirstFrameFailure {
        accepted: 42,
        operation: FirstFrameOperation::Render,
        cause: FirstFrameCause::DeviceRemoved(DXGI_ERROR_DEVICE_REMOVED.0),
    };
    let report = dred::log_removal(
        DXGI_ERROR_DEVICE_REMOVED,
        Some(&original),
        Err(DredError::Query(windows::core::Error::from_hresult(E_FAIL))),
    );
    let first = report
        .first_failure
        .expect("a collection failure must keep the first failure");
    assert_eq!(
        first.accepted, original.accepted,
        "a collection failure must not change the accepted count"
    );
    assert_eq!(
        first.operation, original.operation,
        "a collection failure must not change the operation"
    );
    assert_eq!(
        first.hresult(),
        original.hresult(),
        "a collection failure must not change the original HRESULT"
    );

    let report = dred::log_removal(DXGI_ERROR_DEVICE_REMOVED, Some(&original), Ok(summary));
    let first = report
        .first_failure
        .expect("a successful collection must keep the first failure");
    assert_eq!(
        first.hresult(),
        original.hresult(),
        "a successful collection must not change the original error"
    );
}

#[test]
fn a_removal_diagnostic_keeps_the_device_hresult_and_the_first_failure() {
    let original = FirstFrameFailure {
        accepted: 42,
        operation: FirstFrameOperation::Present,
        cause: FirstFrameCause::Gpu(crate::error::GpuError::DeviceRemoved(E_FAIL.0)),
    };
    assert_ne!(
        E_FAIL, DXGI_ERROR_DEVICE_REMOVED,
        "the synthetic original must not reuse the device's own removal code"
    );
    let summary = dred::summarize([dred::NodeProgress {
        breadcrumbs: 3,
        progress: Some(1),
    }]);

    let report = dred::log_removal(
        DXGI_ERROR_DEVICE_REMOVED,
        Some(&original),
        Ok(summary.clone()),
    );
    assert_eq!(
        report.device_hresult, DXGI_ERROR_DEVICE_REMOVED,
        "the report must carry the device's own removal HRESULT"
    );
    let first = report
        .first_failure
        .expect("the report must keep the run's first failure");
    assert_eq!(first.operation, FirstFrameOperation::Present);
    assert_eq!(first.hresult(), Some(E_FAIL.0));
    assert_eq!(first.accepted, 42);
    assert_eq!(
        report
            .breadcrumbs
            .as_ref()
            .expect("a successful collection must keep the summary"),
        &summary
    );

    let report = dred::log_removal(
        DXGI_ERROR_DEVICE_REMOVED,
        Some(&original),
        Err(DredError::Query(windows::core::Error::from_hresult(E_FAIL))),
    );
    assert_eq!(
        report.device_hresult, DXGI_ERROR_DEVICE_REMOVED,
        "a DRED failure must not suppress the device HRESULT"
    );
    let first = report
        .first_failure
        .expect("a DRED failure must keep the run's first failure");
    assert_eq!(first.operation, FirstFrameOperation::Present);
    assert_eq!(first.hresult(), Some(E_FAIL.0));
    assert_eq!(first.accepted, 42);
    assert!(matches!(report.breadcrumbs, Err(DredError::Query(_))));
}

fn observe_removal(
    present_limit: usize,
    configure: impl FnOnce(&mut SequencedTarget),
) -> (FirstFrameFailure, Vec<Step>, Vec<LoggedRemoval>, usize) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let drops = Arc::new(AtomicUsize::new(0));
    let mut target = SequencedTarget::new(&log, &drops, present_limit, None);
    target.removal_reason = DXGI_ERROR_DEVICE_RESET;
    configure(&mut target);
    let removals = Arc::clone(&target.removals);
    let failure = drive(target).expect_err("the configured failure must stop the run");
    let steps = log
        .lock()
        .expect("the test log must not be poisoned")
        .clone();
    let logged = removals
        .lock()
        .expect("the test removal log must not be poisoned")
        .clone();
    (failure, steps, logged, drops.load(Ordering::SeqCst))
}

fn assert_logged_first_failure(
    logged: &[LoggedRemoval],
    reason: windows::core::HRESULT,
    expected: &FirstFrameFailure,
) {
    assert_eq!(logged.len(), 1, "the removal must be logged once");
    let (logged_reason, logged) = &logged[0];
    assert_eq!(
        *logged_reason, reason,
        "the logger must receive the exact removal HRESULT"
    );
    assert_eq!(logged.operation, expected.operation);
    assert_eq!(logged.hresult(), expected.hresult());
    assert_eq!(logged.accepted, expected.accepted);
    assert_eq!(
        format!("{:?}", logged.cause),
        format!("{:?}", expected.cause),
        "the first failure's cause must be preserved"
    );
}

fn position(steps: &[Step], step: Step) -> usize {
    steps
        .iter()
        .position(|candidate| *candidate == step)
        .unwrap_or_else(|| panic!("the log must contain {step:?}"))
}

#[test]
fn a_first_failure_survives_a_later_removal_and_is_logged_before_teardown() {
    let (failure, steps, logged, drops) =
        observe_removal(1, |target| target.present_status = E_FAIL);
    assert_eq!(failure.operation, FirstFrameOperation::Present);
    assert_eq!(failure.hresult(), Some(E_FAIL.0));
    assert_eq!(failure.accepted, 0);
    assert_logged_first_failure(&logged, DXGI_ERROR_DEVICE_RESET, &failure);
    assert!(
        position(&steps, Step::LogRemoval) < position(&steps, Step::Release),
        "the removal must be logged before the owners are released"
    );
    assert_eq!(
        drops, 1,
        "a confirmed drain releases the owner after logging"
    );

    let (failure, steps, logged, drops) = observe_removal(1, |target| {
        target.render_cause = Some(FirstFrameCause::Gpu(crate::error::GpuError::DeviceRemoved(
            E_FAIL.0,
        )));
    });
    assert_eq!(failure.operation, FirstFrameOperation::Render);
    assert_eq!(failure.accepted, 0);
    assert_logged_first_failure(&logged, DXGI_ERROR_DEVICE_RESET, &failure);
    assert!(
        position(&steps, Step::LogRemoval) < position(&steps, Step::Release),
        "a render failure must be logged before the owners are released"
    );
    assert_eq!(
        drops, 1,
        "a confirmed drain releases the owner after logging"
    );

    let (failure, steps, logged, drops) = observe_removal(FRAMES as usize, |target| {
        target.drain_error = Some(FirstFrameCause::Gpu(crate::error::GpuError::DeviceRemoved(
            E_FAIL.0,
        )));
    });
    assert_eq!(failure.operation, FirstFrameOperation::Drain);
    assert_eq!(failure.accepted, FRAMES);
    assert_eq!(failure.hresult(), Some(E_FAIL.0));
    assert_logged_first_failure(&logged, DXGI_ERROR_DEVICE_RESET, &failure);
    assert!(
        position(&steps, Step::LogRemoval) < position(&steps, Step::Retain),
        "a drain failure must be logged before the owners are retained"
    );
    assert!(
        !steps.contains(&Step::Release),
        "a failed drain must not release the owners"
    );
    assert_eq!(drops, 0, "an unconfirmed drain retains the owner");
}

#[test]
fn a_validation_failure_keeps_precedence_while_the_logger_reports_the_final_removal() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let drops = Arc::new(AtomicUsize::new(0));
    let mut target = SequencedTarget::new(&log, &drops, FRAMES as usize, None);
    target.validation_error = Some(FirstFrameCause::DeviceRemoved(DXGI_ERROR_DEVICE_REMOVED.0));
    target.removal_reason = DXGI_ERROR_DEVICE_RESET;
    let removals = Arc::clone(&target.removals);
    let failure = drive(target).expect_err("a validation removal is incomplete");

    assert_eq!(failure.operation, FirstFrameOperation::Validate);
    assert_eq!(failure.accepted, FRAMES);
    assert!(
        matches!(
            failure.cause,
            FirstFrameCause::DeviceRemoved(hr) if hr == DXGI_ERROR_DEVICE_REMOVED.0
        ),
        "the validation error must stay the first failure, got {failure:?}"
    );

    let logged = removals
        .lock()
        .expect("the test removal log must not be poisoned")
        .clone();
    assert_eq!(logged.len(), 1, "the final removal must be logged once");
    assert_eq!(
        logged[0].0, DXGI_ERROR_DEVICE_RESET,
        "the logger must receive the exact final HRESULT, not the validation one"
    );
    assert_eq!(logged[0].1.operation, FirstFrameOperation::Validate);
    assert_eq!(
        logged[0].1.hresult(),
        Some(DXGI_ERROR_DEVICE_REMOVED.0),
        "the logged first failure must keep its own HRESULT"
    );

    let steps = log
        .lock()
        .expect("the test log must not be poisoned")
        .clone();
    assert!(
        position(&steps, Step::LogRemoval) < position(&steps, Step::Release),
        "the final removal must be logged before the owners are released"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        1,
        "a confirmed drain releases the owner once"
    );
}
