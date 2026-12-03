//! The G1 gates: the title-side submit latency (G1) and cross-queue fence ordering (the first
//! half of G2).

#![allow(clippy::expect_used, clippy::print_stdout)]

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use emax_core::switches::TestAdapter;
use emax_diag::frame_log::FrameLog;
use emax_gpu::ownership::QueueKind;
use emax_gpu::submit::{Item, Spine, SpineConfig, TitleFence, submit_latency_workload};
use emax_gpu::{GpuDevice, create_device};

/// The G1 workload: 10,000 submissions, as the spec's gate row states.
const SUBMISSIONS: usize = 10_000;
/// The G1 gate: the title-side `submit`'s p99, in microseconds.
const P99_GATE_US: f64 = 50.0;
/// One `Signal` on the first queue and one `Wait` on the second per pair.
const PAIRS: u64 = 1_000;
/// The fixed seed of this test's 64-bit LCG, so the wait/signal order is reproducible.
const SEED: u64 = 0x2545_F491_4F6C_DD1D;
/// The longest a drain or a callback wait may take before the test fails.
const TIMEOUT: Duration = Duration::from_secs(30);

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

fn spine(dev: &GpuDevice) -> Spine {
    Spine::new(dev, SpineConfig::default()).expect("the spine must start")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// One step of the test's 64-bit LCG (PCG's multiplier and increment).
fn next(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state
}

/// Submits one fence item on `queue` with a completion callback that logs `(queue, pair)`.
fn submit_logged(
    spine: &Spine,
    queue: QueueKind,
    item: Item,
    log: &Arc<Mutex<Vec<(QueueKind, u64)>>>,
    pair: u64,
) {
    let log = Arc::clone(log);
    spine
        .submit(
            queue,
            vec![
                item,
                Item::OnComplete(Box::new(move || lock(&log).push((queue, pair)))),
            ],
        )
        .expect("every ordering submission must be accepted");
}

#[test]
fn g1_submit_p99_under_50us() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);

    let report = submit_latency_workload(&spine, SUBMISSIONS)
        .expect("the G1 workload must complete every submission");
    println!(
        "G1 submit latency: p50 {} us, p99 {} us, max {} us",
        report.p50_us, report.p99_us, report.max_us
    );
    assert!(
        report.p99_us < P99_GATE_US,
        "the title-side submit p99 must be under {P99_GATE_US} us, was {} us",
        report.p99_us
    );

    spine.end_frame();
    spine
        .wait_frames_ahead(0)
        .expect("every submitted frame must drain");

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn g1_submit_p99_under_50us_with_frame_log() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let log_path = std::env::temp_dir().join(format!(
        "emax-gpu-g1-gate-frame-log-{}.jsonl",
        std::process::id()
    ));
    let spine = Spine::new(
        &dev,
        SpineConfig {
            frame_log: Some(FrameLog::create(&log_path, 256).expect("the frame log opens")),
            ..SpineConfig::default()
        },
    )
    .expect("the spine must start");

    let report = submit_latency_workload(&spine, SUBMISSIONS)
        .expect("the G1 workload must complete every submission");
    println!(
        "G1 submit latency with the frame log on: p50 {} us, p99 {} us, max {} us",
        report.p50_us, report.p99_us, report.max_us
    );
    assert!(
        report.p99_us < P99_GATE_US,
        "the title-side submit p99 with the frame log on must be under {P99_GATE_US} us, was {} us",
        report.p99_us
    );

    spine.end_frame();
    spine
        .wait_frames_ahead(0)
        .expect("every submitted frame must drain");

    drop(spine);
    let log = std::fs::read_to_string(&log_path).expect("the frame log is readable after the drop");
    assert!(
        log.contains("\"submits\":10000"),
        "the gate's frame must reach the log: {log:?}"
    );
    let _ = std::fs::remove_file(&log_path);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn g1_cross_queue_order_holds() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    let signal_queue = QueueKind::Direct;
    let wait_queue = QueueKind::Compute;
    let log = Arc::new(Mutex::new(Vec::<(QueueKind, u64)>::new()));

    // Exactly half the pairs enqueue the `Wait` before its `Signal`: the LCG ranks every pair
    // and the 500 lowest ranks wait first. The seed is fixed, so the order is reproducible.
    let mut state = SEED;
    let mut ranked: Vec<(u64, u64)> = (1..=PAIRS).map(|pair| (next(&mut state), pair)).collect();
    ranked.sort_unstable();
    let mut wait_first = vec![false; PAIRS as usize + 1];
    for (_, pair) in ranked.iter().take(PAIRS as usize / 2) {
        wait_first[*pair as usize] = true;
    }

    for pair in 1..=PAIRS {
        if wait_first[pair as usize] {
            submit_logged(
                &spine,
                wait_queue,
                Item::Wait(fence.clone(), pair),
                &log,
                pair,
            );
            submit_logged(
                &spine,
                signal_queue,
                Item::Signal(fence.clone(), pair),
                &log,
                pair,
            );
        } else {
            submit_logged(
                &spine,
                signal_queue,
                Item::Signal(fence.clone(), pair),
                &log,
                pair,
            );
            submit_logged(
                &spine,
                wait_queue,
                Item::Wait(fence.clone(), pair),
                &log,
                pair,
            );
        }
    }

    spine.end_frame();
    spine
        .wait_frames_ahead(0)
        .expect("the queues must drain past every wait");
    wait_until("every completion callback", || {
        lock(&log).len() == (PAIRS as usize) * 2
    });

    let completed = lock(&log);
    for queue in [signal_queue, wait_queue] {
        let observed: Vec<u64> = completed
            .iter()
            .filter(|(kind, _)| *kind == queue)
            .map(|(_, pair)| *pair)
            .collect();
        assert_eq!(
            observed,
            (1..=PAIRS).collect::<Vec<u64>>(),
            "queue {queue:?} must complete its submissions in order"
        );
    }
    drop(completed);

    assert_eq!(
        spine.watchdog_events(),
        0,
        "a wait whose signal is enqueued later must not stall a queue for the watchdog"
    );

    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}
