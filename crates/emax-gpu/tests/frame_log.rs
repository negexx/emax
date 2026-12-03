//! The spine's frame log: one record per ended frame, assembled on the completion thread.
//!
//! Every test reads the file only after `drop(spine)`, because the spine owns the sink and the
//! file is complete only once the completion thread has been joined and the sink has dropped.

#![allow(clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use emax_core::switches::TestAdapter;
use emax_diag::frame_log::{FrameError, FrameLog, FrameRecord};
use emax_gpu::ownership::QueueKind;
use emax_gpu::submit::test_support::raw;
use emax_gpu::submit::{Item, Spine, SpineConfig, TitleFence, submit_latency_workload};
use emax_gpu::{GpuDevice, GpuError, create_device};
#[cfg(feature = "synthetic-replay")]
use emax_gpu::{ReplayOptions, run_synthetic_replay_with};

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

/// A unique scratch file for one test, next to the other test scratch files.
fn scratch_file(tag: &str, extension: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "emax-gpu-frame-log-{}-{tag}.{extension}",
        std::process::id()
    ))
}

/// A unique log path for one test.
fn scratch_path(tag: &str) -> PathBuf {
    scratch_file(tag, "jsonl")
}

/// A logged spine with an explicit timer-slot count, writing to a fresh scratch file. The caller
/// reads the file only after dropping the spine.
fn logged_spine_with_slots(dev: &GpuDevice, tag: &str, timer_slots: usize) -> (Spine, PathBuf) {
    let path = scratch_path(tag);
    let sink = FrameLog::create(&path, 64).expect("the frame log opens");
    let spine = Spine::new(
        dev,
        SpineConfig {
            frame_log: Some(sink),
            timer_slots,
            ..SpineConfig::default()
        },
    )
    .expect("the spine must start");
    (spine, path)
}

/// A spine whose frame log writes to a fresh scratch file. The caller reads the file only after
/// dropping the spine.
fn logged_spine(dev: &GpuDevice, tag: &str) -> (Spine, PathBuf) {
    logged_spine_with_slots(dev, tag, emax_gpu::submit::DEFAULT_TIMER_SLOTS)
}

/// Reads every record and checks the count invariant each one must hold.
fn read_records(path: &Path) -> Vec<FrameRecord> {
    let contents = std::fs::read_to_string(path).expect("the log is readable");
    let records: Vec<FrameRecord> = contents
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is a frame record"))
        .collect();
    for record in &records {
        for (queue, totals) in [
            ("direct", &record.queues.direct),
            ("compute", &record.queues.compute),
            ("copy", &record.queues.copy),
        ] {
            assert_eq!(
                totals.submissions,
                totals.timed + totals.untimed,
                "frame {} queue {queue}: submissions must equal timed + untimed",
                record.frame
            );
        }
    }
    let _ = std::fs::remove_file(path);
    records
}

#[test]
fn three_end_frames_give_three_records_in_order() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "three-frames");

    assert_eq!(spine.end_frame(), 1);
    assert_eq!(spine.end_frame(), 2);
    assert_eq!(spine.end_frame(), 3);
    drop(spine);

    let records = read_records(&path);
    assert_eq!(
        records
            .iter()
            .map(|record| record.frame)
            .collect::<Vec<_>>(),
        vec![1, 2, 3],
        "one record per ended frame, in frame order"
    );
}

#[test]
fn an_empty_frame_has_zero_counts() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "empty-frame");

    assert_eq!(spine.end_frame(), 1);
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.frame, 1);
    assert_eq!(record.cpu.submit_ns, 0);
    assert_eq!(record.cpu.submits, 0);
    assert_eq!(record.cpu.wait_ahead_ns, 0);
    for (queue, totals) in [
        ("direct", &record.queues.direct),
        ("compute", &record.queues.compute),
        ("copy", &record.queues.copy),
    ] {
        assert_eq!(totals.submissions, 0, "queue {queue}");
        assert_eq!(totals.timed, 0, "queue {queue}");
        assert_eq!(totals.untimed, 0, "queue {queue}");
        assert_eq!(
            totals.busy_ns,
            Some(0),
            "queue {queue} that ran nothing reports Some(0)"
        );
        assert_eq!(
            totals.span_ns,
            Some(0),
            "queue {queue} that ran nothing reports Some(0)"
        );
    }
    assert_eq!(record.copy_bytes, 0);
    assert_eq!(record.error, None);
}

#[test]
fn cpu_submits_counts_submit_calls_and_queue_submissions_count_batches() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "counts");
    let fence = TitleFence::new(&dev).expect("the title fence must be created");

    for _ in 0..2 {
        let recording = spine
            .recorder()
            .record(QueueKind::Direct, Box::new(|_| Ok(())));
        spine
            .submit(QueueKind::Direct, vec![Item::Lists(vec![recording])])
            .expect("the batch submission must be accepted");
    }
    // Signal only: a submit call, but no batch reaches ExecuteCommandLists.
    spine
        .submit(QueueKind::Direct, vec![Item::Signal(fence, 1)])
        .expect("the signal-only submission must be accepted");

    spine.end_frame();
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.cpu.submits, 3, "every submit call is counted");
    assert!(
        record.cpu.submit_ns > 0,
        "the three submit calls must take measurable time, got {} ns",
        record.cpu.submit_ns
    );
    assert_eq!(
        record.queues.direct.submissions, 2,
        "only the two Lists items that reached ExecuteCommandLists count"
    );
    assert_eq!(record.queues.direct.timed, 2);
    assert_eq!(record.queues.direct.untimed, 0);
    assert_eq!(record.queues.compute.submissions, 0);
    assert_eq!(record.queues.copy.submissions, 0);
}

#[test]
fn copy_bytes_sums_declared_items() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "copy-bytes");

    spine
        .submit(QueueKind::Copy, vec![Item::CopyBytes(1_024)])
        .expect("the copy-queue declaration must be accepted");
    spine
        .submit(QueueKind::Direct, vec![Item::CopyBytes(2_048)])
        .expect("the direct-queue declaration must be accepted");

    spine.end_frame();
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.copy_bytes, 3_072);
    assert_eq!(record.cpu.submits, 2);
    assert_eq!(
        record.queues.copy.submissions, 0,
        "a CopyBytes item is not a batch"
    );
    assert_eq!(record.queues.direct.submissions, 0);
}

#[test]
fn wait_ahead_time_is_attributed_to_the_next_ended_frame() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "wait-ahead");

    // The callback holds the completion thread for long enough that the frame waiter below
    // must actually block: the frame only completes after the callback returns.
    spine
        .submit(
            QueueKind::Direct,
            vec![Item::OnComplete(Box::new(|| {
                std::thread::sleep(Duration::from_millis(100));
            }))],
        )
        .expect("the blocking submission must be accepted");
    assert_eq!(spine.end_frame(), 1);
    spine
        .wait_frames_ahead(0)
        .expect("the first frame must drain");
    assert_eq!(spine.end_frame(), 2);
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 2);
    assert_eq!(
        records[0].cpu.wait_ahead_ns, 0,
        "no wait happened before the first frame ended"
    );
    let second = &records[1];
    assert_eq!(
        second.cpu.submits, 0,
        "the second frame took no submit calls of its own"
    );
    assert_eq!(
        second.cpu.submit_ns, 0,
        "the second frame took no submit time of its own"
    );
    assert!(
        second.cpu.wait_ahead_ns > 0,
        "the wait must be attributed to the frame ended after it, got {}",
        second.cpu.wait_ahead_ns
    );
    for (queue, totals) in [
        ("direct", &second.queues.direct),
        ("compute", &second.queues.compute),
        ("copy", &second.queues.copy),
    ] {
        assert_eq!(totals.submissions, 0, "queue {queue} ran nothing");
        assert_eq!(totals.timed, 0, "queue {queue} timed nothing");
        assert_eq!(totals.untimed, 0, "queue {queue} has no untimed batch");
        assert_eq!(
            totals.busy_ns,
            Some(0),
            "queue {queue} that ran nothing reports Some(0)"
        );
        assert_eq!(
            totals.span_ns,
            Some(0),
            "queue {queue} that ran nothing reports Some(0)"
        );
    }
    assert_eq!(second.copy_bytes, 0, "the second frame declared no bytes");
    assert_eq!(second.error, None, "the second frame logged no failure");
}

#[test]
fn direct_and_compute_batches_are_timed() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "direct-compute-timed");

    // The workload round-robins Direct, Compute, Copy, so two submissions are one timed batch on
    // each of the two queues with timers.
    submit_latency_workload(&spine, 2).expect("a direct and a compute copy must complete");
    spine.end_frame();
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 1);
    for (queue, totals) in [
        ("direct", &records[0].queues.direct),
        ("compute", &records[0].queues.compute),
    ] {
        assert!(
            totals.timed >= 1,
            "the {queue} batch must be timed, got {totals:?}"
        );
        assert_eq!(
            totals.untimed, 0,
            "the only {queue} batch must take a slot: {totals:?}"
        );
        let busy = totals.busy_ns.expect("a timed batch reports its busy time");
        assert!(
            busy > 0,
            "a real {queue} copy must take a measurable time, got {busy} ns"
        );
        let span = totals.span_ns.expect("a timed batch reports its span");
        assert!(
            span >= busy,
            "one {queue} batch's span must cover its busy time: span {span}, busy {busy}"
        );
    }
}

#[test]
fn copy_queue_reports_numbers_or_null_matching_support() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "copy-timing");
    let supported = spine.copy_timestamps_supported();

    // The workload round-robins Direct, Compute, Copy, so three submissions are one batch on
    // each queue, including exactly one on the copy queue.
    submit_latency_workload(&spine, 3).expect("a direct, compute and copy copy must complete");
    spine.end_frame();
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 1);
    let copy = &records[0].queues.copy;
    assert_eq!(
        copy.submissions, 1,
        "the workload's third submission runs one copy batch"
    );
    if supported {
        assert!(
            copy.timed >= 1,
            "a supported copy queue must time its batch: {copy:?}"
        );
        assert_eq!(
            copy.untimed, 0,
            "the only copy batch must take a slot: {copy:?}"
        );
        let busy = copy
            .busy_ns
            .expect("a timed copy batch reports its busy time");
        assert!(
            busy > 0,
            "a real copy must take a measurable time, got {busy} ns"
        );
        let span = copy.span_ns.expect("a timed copy batch reports its span");
        assert!(
            span >= busy,
            "one copy batch's span must cover its busy time: span {span}, busy {busy}"
        );
    } else {
        assert_eq!(
            copy.timed, 0,
            "an unsupported copy queue must time no batch: {copy:?}"
        );
        assert!(
            copy.untimed >= 1,
            "the copy batch must count untimed: {copy:?}"
        );
        assert_eq!(
            copy.busy_ns, None,
            "an unsupported copy queue must not guess its busy time: {copy:?}"
        );
        assert_eq!(
            copy.span_ns, None,
            "an unsupported copy queue must not guess its span: {copy:?}"
        );
    }
}

#[test]
fn a_lists_item_whose_recordings_all_failed_takes_no_slot() {
    let dev = device();
    let (spine, path) = logged_spine_with_slots(&dev, "failed-recording", 1);
    let release = TitleFence::new(&dev).expect("the title fence must be created");

    let failed = spine.recorder().record(
        QueueKind::Direct,
        Box::new(|_| Err(GpuError::Record("injected recording failure".to_owned()))),
    );
    // The hold keeps the failed submission's fence value from passing until both submissions are
    // dispatched and have taken their slots. A slot wrongly taken for the failed item therefore
    // cannot be released before the good batch asks for one.
    spine
        .submit(
            QueueKind::Direct,
            vec![Item::Wait(release.clone(), 1), Item::Lists(vec![failed])],
        )
        .expect("the submission with a failing recording must be accepted");
    let good = spine
        .recorder()
        .record(QueueKind::Direct, Box::new(|_| Ok(())));
    spine
        .submit(QueueKind::Direct, vec![Item::Lists(vec![good])])
        .expect("the good batch must be accepted");
    spine
        .submit(QueueKind::Compute, vec![Item::Signal(release, 2)])
        .expect("the release must be accepted");

    spine.end_frame();
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].cpu.submits, 3,
        "every submit call counts, including the one whose recordings all failed"
    );
    let direct = &records[0].queues.direct;
    assert_eq!(
        direct.submissions, 1,
        "only the good batch reached ExecuteCommandLists"
    );
    assert!(
        direct.timed >= 1,
        "a failed Lists item must not consume the only slot: {direct:?}"
    );
    assert_eq!(
        direct.untimed, 0,
        "the good batch must be the one that took the slot: {direct:?}"
    );
}

#[test]
fn a_released_slot_is_reused_by_the_next_batch() {
    let dev = device();
    let (spine, path) = logged_spine_with_slots(&dev, "slot-reuse", 1);

    for _ in 0..2 {
        let recording = spine
            .recorder()
            .record(QueueKind::Direct, Box::new(|_| Ok(())));
        let ticket = spine
            .submit(QueueKind::Direct, vec![Item::Lists(vec![recording])])
            .expect("the batch must be accepted");
        // The ticket resolves only after the completion thread read the batch's slot and
        // released it, so the second batch below can take the same slot.
        ticket
            .wait(Duration::from_secs(10))
            .expect("the batch must complete");
    }

    spine.end_frame();
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 1);
    let direct = &records[0].queues.direct;
    assert_eq!(
        direct.timed, 2,
        "the one slot must be released after each batch and reused by the next: {direct:?}"
    );
    assert_eq!(
        direct.untimed, 0,
        "a batch after a released slot must not run untimed: {direct:?}"
    );
}

#[test]
fn exhausted_slots_count_untimed_without_blocking() {
    let dev = device();
    let (spine, path) = logged_spine_with_slots(&dev, "exhausted", 1);
    let release = TitleFence::new(&dev).expect("the title fence must be created");

    spine
        .submit(QueueKind::Direct, vec![Item::Wait(release.clone(), 1)])
        .expect("the hold must be accepted");
    for _ in 0..3 {
        let recording = spine
            .recorder()
            .record(QueueKind::Direct, Box::new(|_| Ok(())));
        spine
            .submit(QueueKind::Direct, vec![Item::Lists(vec![recording])])
            .expect("the held batch must be accepted");
    }
    spine
        .submit(QueueKind::Compute, vec![Item::Signal(release, 2)])
        .expect("the release must be accepted");

    spine.end_frame();
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 1);
    let direct = &records[0].queues.direct;
    assert!(
        direct.timed >= 1,
        "the first held batch takes the only slot: {direct:?}"
    );
    assert!(
        direct.untimed >= 1,
        "a full slot ring must count the extra batches untimed: {direct:?}"
    );
    assert_eq!(direct.submissions, direct.timed + direct.untimed);
}

#[test]
fn submissions_equal_timed_plus_untimed() {
    let dev = device();
    let (spine, path) = logged_spine_with_slots(&dev, "timed-untimed", 1);
    let release = TitleFence::new(&dev).expect("the title fence must be created");

    spine
        .submit(QueueKind::Direct, vec![Item::Wait(release.clone(), 1)])
        .expect("the hold must be accepted");
    for _ in 0..2 {
        let recording = spine
            .recorder()
            .record(QueueKind::Direct, Box::new(|_| Ok(())));
        spine
            .submit(QueueKind::Direct, vec![Item::Lists(vec![recording])])
            .expect("the held batch must be accepted");
    }
    spine
        .submit(QueueKind::Compute, vec![Item::Signal(release, 1)])
        .expect("the release must be accepted");

    spine.end_frame();
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 1);
    let direct = &records[0].queues.direct;
    assert!(direct.timed >= 1, "one batch keeps the only slot");
    assert!(direct.untimed >= 1, "the batch behind it gets none");
    assert_eq!(direct.submissions, direct.timed + direct.untimed);
    for (queue, totals) in [
        ("direct", &records[0].queues.direct),
        ("compute", &records[0].queues.compute),
        ("copy", &records[0].queues.copy),
    ] {
        assert_eq!(
            totals.submissions,
            totals.timed + totals.untimed,
            "frame 1 queue {queue}: submissions must equal timed + untimed"
        );
    }
}

#[test]
fn query_heaps_count_the_logged_queues_with_timers() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "heap-count");
    assert_eq!(
        spine.timer_heaps(),
        2 + usize::from(spine.copy_timestamps_supported()),
        "direct and compute always get a heap; copy only when it can be timed"
    );
    drop(spine);
    let _ = std::fs::remove_file(path);

    let (spine, path) = logged_spine_with_slots(&dev, "heap-count-zero", 0);
    assert_eq!(spine.timer_heaps(), 0, "zero slots creates no heaps");
    assert!(
        !spine.copy_timestamps_supported(),
        "zero slots means no timers at all, copy included"
    );
    drop(spine);
    let _ = std::fs::remove_file(path);
}

#[test]
fn no_frame_log_creates_no_query_heaps() {
    let dev = device();
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");

    assert_eq!(spine.timer_heaps(), 0);
}

#[test]
fn device_removed_writes_one_final_error_record() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "device-removed");
    let release = TitleFence::new(&dev).expect("the title fence must be created");

    // The direct queue waits on a fence the test never signals, so frames 1 and 2 end but their
    // work never completes.
    spine
        .submit(QueueKind::Direct, vec![Item::Wait(release, 1)])
        .expect("the held submission must be accepted");
    assert_eq!(spine.end_frame(), 1);
    assert_eq!(spine.end_frame(), 2);
    // Work submitted after the last end_frame belongs to the open frame, not to the record.
    spine
        .submit(QueueKind::Direct, vec![Item::CopyBytes(4_096)])
        .expect("the open frame's work must be accepted");

    spine.inject_device_removed();
    let _ = spine.wait_frames_ahead(0);
    drop(spine);

    let records = read_records(&path);
    let error_records = records
        .iter()
        .filter(|record| record.error.is_some())
        .collect::<Vec<_>>();
    assert_eq!(
        error_records.len(),
        1,
        "a failure writes exactly one error record"
    );
    let last = records
        .last()
        .expect("the error record must be the last line");
    assert_eq!(
        last.error,
        Some(FrameError::DeviceRemoved),
        "the last record must name the removed device"
    );
    assert_eq!(
        last.frame, 1,
        "the error record belongs to the oldest ended-but-incomplete frame"
    );
}

/// A title may keep a failed spine alive, or exit without tearing it down: the error record must
/// reach the file as soon as the failure is seen, not wait for `Spine::drop`. Unlike the other
/// tests, this one reads the file while the spine is still alive.
#[test]
fn a_failed_spine_writes_its_error_record_before_it_is_dropped() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "failed-alive");

    spine.inject_device_removed();
    let _ = spine.wait_frames_ahead(0);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let contents = std::fs::read_to_string(&path).unwrap_or_default();
        if contents.contains("\"error\":\"device_removed\"") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the failure's record must be on disk while the spine is still alive; got {contents:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(spine);

    let records = read_records(&path);
    let errors = records
        .iter()
        .filter(|record| record.error.is_some())
        .collect::<Vec<_>>();
    assert_eq!(errors.len(), 1, "a failure writes exactly one error record");
    let last = records
        .last()
        .expect("the error record must be the last line");
    assert_eq!(last.error, Some(FrameError::DeviceRemoved));
    assert_eq!(
        last.frame, 1,
        "the error belongs to the open frame, which no end_frame closed"
    );
    assert_eq!(
        last.cpu.submit_ns, 0,
        "the open frame's CPU totals stay zero"
    );
    assert_eq!(last.cpu.submits, 0, "the open frame's CPU totals stay zero");
    assert_eq!(
        last.cpu.wait_ahead_ns, 0,
        "the open frame's CPU totals stay zero"
    );
}

#[test]
fn dropping_the_spine_with_frames_in_flight_flushes_a_complete_file() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "in-flight");

    submit_latency_workload(&spine, 1).expect("the frame's copy must complete");
    assert_eq!(spine.end_frame(), 1);
    // Work submitted after the last end_frame is the open frame's: it is not written.
    submit_latency_workload(&spine, 1).expect("the open frame's copy must complete");
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 1, "only the ended frame is written");
    assert_eq!(records[0].frame, 1);
    assert_eq!(records[0].error, None);
}

#[test]
fn no_record_after_the_error_record() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "after-error");
    let release = TitleFence::new(&dev).expect("the title fence must be created");

    spine
        .submit(QueueKind::Direct, vec![Item::Wait(release, 1)])
        .expect("the held submission must be accepted");
    assert_eq!(spine.end_frame(), 1);

    spine.inject_device_removed();
    let _ = spine.wait_frames_ahead(0);
    // The spine has already failed; extending the log must not add a record after the error.
    let _ = spine.end_frame();
    let _ = spine.submit(QueueKind::Direct, vec![Item::CopyBytes(1_024)]);
    drop(spine);

    let records = read_records(&path);
    assert_eq!(
        records
            .iter()
            .filter(|record| record.error.is_some())
            .count(),
        1,
        "a failure writes exactly one error record"
    );
    assert_eq!(
        records.last().and_then(|record| record.error.clone()),
        Some(FrameError::DeviceRemoved),
        "the error record must stay the last line"
    );
}

/// Review Focus 1: an ended frame whose queue work completes only inside `Spine::drop`'s drain
/// is written by the completion thread's final pass, not by its normal loop.
#[test]
fn a_frame_completed_during_the_shutdown_drain_is_written_by_the_final_pass() {
    let dev = device();
    let path = scratch_path("drain-final-pass");
    let sink = FrameLog::create(&path, 64).expect("the frame log opens");
    // A long completion slice keeps the loop asleep while the spine is dropped, so the held
    // frame's work can complete only after the loop has stopped.
    let spine = Spine::with_completion_slice(
        &dev,
        SpineConfig {
            frame_log: Some(sink),
            ..SpineConfig::default()
        },
        Duration::from_secs(2),
    )
    .expect("the spine must start");
    let release = TitleFence::new(&dev).expect("the title fence must be created");
    let stopped = spine.completion_stopped_probe();

    let recording = spine
        .recorder()
        .record(QueueKind::Direct, Box::new(|_| Ok(())));
    spine
        .submit(
            QueueKind::Direct,
            vec![Item::Wait(release.clone(), 1), Item::Lists(vec![recording])],
        )
        .expect("the held batch must be accepted");
    assert_eq!(spine.end_frame(), 1);

    // Release the held queue only once the completion loop has stopped: the frame then completes
    // inside `Spine::drop`'s drain, where only the final pass can write it.
    let releaser = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !stopped.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the completion loop must stop");
            std::thread::sleep(Duration::from_millis(1));
        }
        // SAFETY: the fence is live and the test holds it; a CPU signal only sets its value.
        unsafe { raw(&release).Signal(1) }.expect("the title fence must accept the signal");
    });
    drop(spine);
    releaser.join().expect("the release thread must not panic");

    let records = read_records(&path);
    assert_eq!(
        records.len(),
        1,
        "the frame completed during the drain must be written by the final pass"
    );
    let record = &records[0];
    assert_eq!(record.frame, 1);
    assert_eq!(record.error, None);
    assert_eq!(
        record.queues.direct.submissions, 1,
        "the held batch must be counted in the frame it belongs to"
    );
}

/// A removal that surfaces only after the completion loop has stopped must still leave its one
/// record: the shutdown final pass writes it without reading a timer slot.
#[test]
fn a_removal_visible_only_at_shutdown_writes_one_device_removed_record() {
    let dev = device();
    let path = scratch_path("late-removal");
    let sink = FrameLog::create(&path, 64).expect("the frame log opens");
    let spine = Spine::with_completion_slice(
        &dev,
        SpineConfig {
            frame_log: Some(sink),
            ..SpineConfig::default()
        },
        Duration::from_secs(2),
    )
    .expect("the spine must start");

    // Move the direct fence once and wait for the loop to observe it, then let the loop re-arm
    // and sleep. The removal is injected while it is asleep, and the spine is dropped before the
    // loop runs again, so only the shutdown final pass can see it.
    spine
        .submit(QueueKind::Direct, vec![Item::CopyBytes(0)])
        .expect("the fence-moving submission must be accepted");
    let deadline = Instant::now() + Duration::from_secs(30);
    while spine.completed()[QueueKind::Direct as usize] < 1 {
        assert!(
            Instant::now() < deadline,
            "the completion loop must run once"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(50));

    spine.inject_device_removed();
    drop(spine);

    let records = read_records(&path);
    assert_eq!(
        records.len(),
        1,
        "a removal first visible in the final pass must still write its record"
    );
    let record = &records[0];
    assert_eq!(record.error, Some(FrameError::DeviceRemoved));
    assert_eq!(
        record.frame, 1,
        "no frame ended, so the record belongs to the open frame"
    );
    assert_eq!(
        record.cpu.submits, 0,
        "the open frame's CPU counters stay on the title thread"
    );
}

/// The error record with no ended frame belongs to the open frame: the next `end_frame` number,
/// the issued values and zero CPU totals, because the open frame's counters never left the title
/// thread.
#[test]
fn an_error_before_any_frame_ends_is_the_open_frame() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "open-frame-error");

    spine.inject_device_removed();
    let _ = spine.wait_frames_ahead(0);
    drop(spine);

    let records = read_records(&path);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.error, Some(FrameError::DeviceRemoved));
    assert_eq!(
        record.frame, 1,
        "the open frame is the number the next end_frame would return"
    );
    assert_eq!(record.cpu.submit_ns, 0);
    assert_eq!(record.cpu.submits, 0);
    assert_eq!(record.cpu.wait_ahead_ns, 0);
    assert_eq!(record.copy_bytes, 0);
    for (queue, totals) in [
        ("direct", &record.queues.direct),
        ("compute", &record.queues.compute),
        ("copy", &record.queues.copy),
    ] {
        assert_eq!(totals.submissions, 0, "queue {queue}");
        assert_eq!(totals.busy_ns, Some(0), "queue {queue} ran nothing");
        assert_eq!(totals.span_ns, Some(0), "queue {queue} ran nothing");
    }
}

/// A failure other than a removal ends the log with `spine_failed`, once.
#[test]
fn a_spine_failure_writes_one_spine_failed_record() {
    let dev = device();
    let (spine, path) = logged_spine(&dev, "spine-failed");
    let recording = spine
        .recorder()
        .record(QueueKind::Direct, Box::new(|_| Ok(())));
    spine.inject_panic_after_dispatch();
    spine
        .submit(QueueKind::Direct, vec![Item::Lists(vec![recording])])
        .expect("the submission must be accepted");
    spine.end_frame();
    let _ = spine.wait_frames_ahead(0);
    drop(spine);

    let records = read_records(&path);
    let errors = records
        .iter()
        .filter(|record| record.error.is_some())
        .collect::<Vec<_>>();
    assert_eq!(
        errors.len(),
        1,
        "a spine failure writes exactly one error record"
    );
    assert_eq!(errors[0].error, Some(FrameError::SpineFailed));
    assert_eq!(
        records.last().and_then(|record| record.error.clone()),
        Some(FrameError::SpineFailed),
        "the error record must be the last line"
    );
}

#[cfg(feature = "synthetic-replay")]
#[test]
fn synthetic_replay_over_three_frames_logs_three_records() {
    const FIXTURE: [u8; 16] = [
        b'E', b'M', b'X', b'R', // magic
        1, 0, // version 1
        3, 0, // width 3
        2, 0, // height 2
        1, // R8G8B8A8_UNORM
        1, // full-target clear
        17, 81, 193, 128, // the color every frame clears to
    ];
    let fixture_path = scratch_file("synthetic-three-frames", "emxr");
    std::fs::write(&fixture_path, FIXTURE).expect("the fixture is writable");
    let log_path = scratch_path("synthetic-three-frames");
    let sink = FrameLog::create(&log_path, 64).expect("the frame log opens");

    let output = run_synthetic_replay_with(
        &fixture_path,
        TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"),
        ReplayOptions {
            frames: 3,
            frame_log: Some(sink),
        },
    )
    .expect("the three-frame replay must succeed");
    let _ = std::fs::remove_file(&fixture_path);

    assert_eq!((output.width, output.height), (3, 2));
    assert_eq!(output.pixels.len(), 6, "the replay returns all six pixels");
    for (index, pixel) in output.pixels.iter().enumerate() {
        assert_eq!(pixel, &[17, 81, 193, 128], "pixel {index}");
    }

    // The replay has dropped its spine, so the file is complete and flushed.
    let records = read_records(&log_path);
    assert_eq!(records.len(), 3, "one record per replayed frame");
    assert_eq!(
        records
            .iter()
            .map(|record| record.frame)
            .collect::<Vec<_>>(),
        vec![1, 2, 3],
        "frames increase in order"
    );
    // The readback's copyable footprint: three RGBA8 pixels are 12 bytes per row, the device
    // pads the row pitch to 256 bytes, and the last row only needs its 12 used bytes.
    let row_bytes = 3u64 * 4;
    let row_pitch = row_bytes.next_multiple_of(256);
    let expected_copy_bytes = row_pitch + row_bytes;
    assert_eq!(
        expected_copy_bytes, 268,
        "a 3x2 RGBA8 footprint is 256 bytes for the first row plus 12 for the last"
    );
    for record in &records {
        let direct = &record.queues.direct;
        assert!(
            direct.timed >= 1,
            "frame {} direct batch must be timed: {direct:?}",
            record.frame
        );
        let busy = direct.busy_ns.expect("a timed frame reports its busy time");
        assert!(
            busy > 0,
            "frame {} direct busy time must be measurable, got {busy} ns",
            record.frame
        );
        assert_eq!(
            record.copy_bytes, expected_copy_bytes,
            "frame {} must declare its readback copy",
            record.frame
        );
        let copy = &record.queues.copy;
        assert_eq!(
            copy.submissions, 0,
            "frame {} copy queue ran no batches",
            record.frame
        );
        assert_eq!(
            copy.timed, 0,
            "frame {} copy queue timed nothing",
            record.frame
        );
        assert_eq!(
            copy.untimed, 0,
            "frame {} copy queue has no untimed batch",
            record.frame
        );
        assert_eq!(
            copy.busy_ns,
            Some(0),
            "frame {} copy queue ran nothing",
            record.frame
        );
        assert_eq!(
            copy.span_ns,
            Some(0),
            "frame {} copy queue ran nothing",
            record.frame
        );
    }
}
