//! The spine's frame log: one record per ended frame, assembled on the completion thread.
//!
//! Every test reads the file only after `drop(spine)`, because the spine owns the sink and the
//! file is complete only once the completion thread has been joined and the sink has dropped.

#![allow(clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use emax_core::switches::TestAdapter;
use emax_diag::frame_log::{FrameLog, FrameRecord};
use emax_gpu::ownership::QueueKind;
use emax_gpu::submit::{Item, Spine, SpineConfig, TitleFence};
use emax_gpu::{GpuDevice, create_device};

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

/// A unique log path for one test, next to the other test scratch files.
fn scratch_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "emax-gpu-frame-log-{}-{tag}.jsonl",
        std::process::id()
    ))
}

/// A spine whose frame log writes to a fresh scratch file. The caller reads the file only after
/// dropping the spine.
fn logged_spine(dev: &GpuDevice, tag: &str) -> (Spine, PathBuf) {
    let path = scratch_path(tag);
    let sink = FrameLog::create(&path, 64).expect("the frame log opens");
    let spine = Spine::new(
        dev,
        SpineConfig {
            frame_log: Some(sink),
            ..SpineConfig::default()
        },
    )
    .expect("the spine must start");
    (spine, path)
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
    assert_eq!(
        record.queues.direct.submissions, 2,
        "only the two Lists items that reached ExecuteCommandLists count"
    );
    assert_eq!(record.queues.direct.untimed, 2);
    assert_eq!(record.queues.direct.timed, 0);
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
    assert!(
        records[1].cpu.wait_ahead_ns > 0,
        "the wait must be attributed to the frame ended after it, got {}",
        records[1].cpu.wait_ahead_ns
    );
}

#[test]
fn no_frame_log_creates_no_query_heaps() {
    let dev = device();
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");

    assert_eq!(spine.timer_heaps(), 0);
}
