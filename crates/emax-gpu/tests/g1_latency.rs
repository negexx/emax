//! The G1 submit-latency workload: failed samples must invalidate the report, and buffers must be retired, not freed, while an accepted copy may still use them.

#![allow(clippy::expect_used, clippy::print_stdout)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use emax_core::switches::TestAdapter;
use emax_gpu::ownership::QueueKind;
use emax_gpu::submit::test_support::raw;
use emax_gpu::submit::{
    Item, LatencyConfig, Spine, SpineConfig, TitleFence, submit_latency_workload_with,
};
use emax_gpu::{GpuDevice, GpuError, create_device};

/// The longest a fixture wait may take before the test fails.
const TIMEOUT: Duration = Duration::from_secs(30);

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

fn spine(dev: &GpuDevice) -> Spine {
    Spine::new(dev, SpineConfig::default()).expect("the spine must start")
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Holds a fixture title fence that every workload queue waits on, and CPU-signals it when it
/// drops, so an assertion panic cannot leave the spine draining queues that never move.
struct ReleaseFence {
    fence: TitleFence,
    value: u64,
    released: bool,
}

impl ReleaseFence {
    fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.signal()
            .expect("the fixture fence must be signalled from the CPU");
    }

    fn signal(&self) -> windows::core::Result<()> {
        // SAFETY: the title fence is live; this only sets its value on the CPU while every
        // queue's wait on it is GPU-side.
        unsafe { raw(&self.fence).Signal(self.value) }
    }
}

impl Drop for ReleaseFence {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        // A failed CPU signal while the test unwinds must not double-panic and abort the
        // process, so the guard's drop is best-effort.
        let _ = self.signal();
    }
}

#[test]
fn latency_workload_rejects_a_failed_recording() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);

    let cfg = LatencyConfig {
        fail_recording_at: Some(2),
        ..LatencyConfig::default()
    };
    match submit_latency_workload_with(&spine, 8, cfg) {
        Err(GpuError::Record(message)) => assert!(
            message.contains("injected latency recording failure"),
            "the workload must report the injected recording failure, got {message}"
        ),
        other => panic!("a failed recording must fail the workload, got {other:?}"),
    }

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn latency_workload_retires_buffers_on_early_return() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let drops = Arc::new(AtomicUsize::new(0));

    let hold = TitleFence::new(&dev).expect("the hold fence must be created");
    // The guard exists before the workload call, so a panic anywhere below still releases the
    // hold and lets the spine drain.
    let mut release = ReleaseFence {
        fence: hold.clone(),
        value: 1,
        released: false,
    };
    let cfg = LatencyConfig {
        hold_fence: Some((hold, 1)),
        completion_deadline: Duration::from_millis(150),
        drop_probe: Some(Arc::clone(&drops)),
        ..LatencyConfig::default()
    };

    match submit_latency_workload_with(&spine, 8, cfg) {
        Err(GpuError::SubmissionTimedOut { .. }) => {}
        other => panic!("a workload whose work is held must time out, got {other:?}"),
    }
    assert_eq!(
        drops.load(Ordering::SeqCst),
        0,
        "the accepted copies are still held, so the buffers must be retired, not freed"
    );

    // The release is CPU-signalled, never submitted: every queue waits on this fence, so a
    // release submitted to a queue would sit behind its own wait.
    release.release();
    wait_until("the retired buffers to drop", || {
        drops.load(Ordering::SeqCst) == 1
    });

    let later = spine
        .submit(QueueKind::Direct, vec![Item::OnComplete(Box::new(|| {}))])
        .expect("the spine must accept work after a timed-out workload");
    later
        .wait(TIMEOUT)
        .expect("a later submission must complete once the hold is released");

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn latency_workload_success_counts_every_ticket() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let successes = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let cfg = LatencyConfig {
        success_probe: Some(Arc::clone(&successes)),
        drop_probe: Some(Arc::clone(&drops)),
        ..LatencyConfig::default()
    };

    let report = submit_latency_workload_with(&spine, 16, cfg)
        .expect("an uninjected latency workload must succeed");
    assert_eq!(
        successes.load(Ordering::SeqCst),
        16,
        "every accepted submission must report one successful ticket"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        1,
        "the buffers must drop exactly once after a successful run"
    );
    for (name, value) in [
        ("p50", report.p50_us),
        ("p99", report.p99_us),
        ("max", report.max_us),
    ] {
        assert!(
            value.is_finite() && value >= 0.0,
            "{name} must be a finite non-negative number, was {value}"
        );
    }
    assert!(
        report.p50_us <= report.p99_us && report.p99_us <= report.max_us,
        "the percentiles must not decrease: p50 {}, p99 {}, max {}",
        report.p50_us,
        report.p99_us,
        report.max_us
    );
    println!(
        "G1 latency workload: p50 {} us, p99 {} us, max {} us",
        report.p50_us, report.p99_us, report.max_us
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}
