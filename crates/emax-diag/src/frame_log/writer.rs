//! Bounded writer thread for JSON Lines frame log records.

use std::fmt;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};

use crate::DiagError;
use crate::frame_log::FrameRecord;

/// Records the spine buffers between producers and the writer by default.
///
/// 256 records bound the pending queue to a few tens of KiB, while still riding out a
/// multi-second recording stall at 30 frames per second without blocking a GPU thread or
/// dropping records.
pub const DEFAULT_CAPACITY: usize = 256;

/// Creates frame log writers.
pub struct FrameLog;

impl FrameLog {
    /// Creates or truncates `path` and starts the writer thread named `emax-frame-log`.
    ///
    /// `capacity` is the number of records buffered between [`FrameLogSink::send`] and the
    /// writer; the spine uses [`DEFAULT_CAPACITY`] (256), which bounds memory and still rides
    /// out a stall without blocking. Failing to open the file or start the thread returns
    /// [`DiagError::FrameLogIo`].
    pub fn create(path: &Path, capacity: usize) -> Result<FrameLogSink, DiagError> {
        open(path, capacity, WriterConfig::default())
    }
}

#[cfg(test)]
impl FrameLog {
    fn create_with_hooks(
        path: &Path,
        capacity: usize,
        hooks: WriterHooks,
    ) -> Result<FrameLogSink, DiagError> {
        open(path, capacity, WriterConfig { hooks })
    }
}

/// The producer end of a frame log.
///
/// Sending never blocks: a full channel, or a writer that has stopped, drops the record and
/// counts it, and the count is attached to the next record the writer writes. Dropping the
/// sink closes the channel, joins the writer thread and flushes the file.
pub struct FrameLogSink {
    sender: Option<SyncSender<FrameRecord>>,
    writer: Option<JoinHandle<()>>,
    dropped: Arc<AtomicU64>,
    path: PathBuf,
}

impl FrameLogSink {
    /// Queues `record` for writing without blocking.
    pub fn send(&self, record: FrameRecord) {
        let Some(sender) = &self.sender else {
            self.dropped.fetch_add(1, Ordering::SeqCst);
            return;
        };
        match sender.try_send(record) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

impl fmt::Debug for FrameLogSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameLogSink")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Drop for FrameLogSink {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(writer) = self.writer.take()
            && let Err(error) = writer.join()
        {
            tracing::warn!(?error, "emax-frame-log writer thread panicked");
        }
    }
}

fn open(path: &Path, capacity: usize, config: WriterConfig) -> Result<FrameLogSink, DiagError> {
    let file = File::create(path).map_err(|error| DiagError::FrameLogIo {
        reason: format!("cannot create {}: {error}", path.display()),
    })?;
    let (sender, receiver) = mpsc::sync_channel(capacity);
    let dropped = Arc::new(AtomicU64::new(0));
    let writer_dropped = Arc::clone(&dropped);
    let writer = thread::Builder::new()
        .name("emax-frame-log".to_owned())
        .spawn(move || run(receiver, file, writer_dropped, config))
        .map_err(|error| DiagError::FrameLogIo {
            reason: format!("cannot spawn the emax-frame-log writer thread: {error}"),
        })?;
    Ok(FrameLogSink {
        sender: Some(sender),
        writer: Some(writer),
        dropped,
        path: path.to_path_buf(),
    })
}

#[derive(Default)]
struct WriterConfig {
    #[cfg(test)]
    hooks: WriterHooks,
}

impl WriterConfig {
    fn wait_for_release(&mut self) {
        #[cfg(test)]
        if let Some(release) = self.hooks.release.take() {
            let _ = release.recv_timeout(RELEASE_TIMEOUT);
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct WriterHooks {
    /// Holds the writer before its first receive until sent on, or for [`RELEASE_TIMEOUT`].
    release: Option<Receiver<()>>,
    /// Signals after every successful write so a test can order a later send.
    written: Option<mpsc::Sender<()>>,
    /// Fails the nth write (1-based) to exercise the I/O error path.
    fail_on_write: Option<usize>,
}

#[cfg(test)]
const RELEASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn run(
    receiver: Receiver<FrameRecord>,
    file: File,
    dropped: Arc<AtomicU64>,
    mut config: WriterConfig,
) {
    config.wait_for_release();
    #[cfg(test)]
    let mut writer = Writer {
        file: BufWriter::new(file),
        dropped,
        config,
        writes: 0,
    };
    #[cfg(not(test))]
    let mut writer = Writer {
        file: BufWriter::new(file),
        dropped,
    };
    while let Ok(record) = receiver.recv() {
        if let Err(error) = writer.write(record) {
            tracing::warn!(%error, "frame log write failed; the writer stops logging");
            return;
        }
    }
    if let Err(error) = writer.file.flush() {
        tracing::warn!(%error, "frame log flush failed on close");
    }
}

struct Writer {
    file: BufWriter<File>,
    dropped: Arc<AtomicU64>,
    #[cfg(test)]
    config: WriterConfig,
    #[cfg(test)]
    writes: usize,
}

impl Writer {
    fn write(&mut self, mut record: FrameRecord) -> io::Result<()> {
        record.dropped_records = self.dropped.swap(0, Ordering::SeqCst);
        #[cfg(test)]
        {
            self.writes += 1;
            if self.config.hooks.fail_on_write == Some(self.writes) {
                return Err(io::Error::other("injected frame log write failure"));
            }
        }
        serde_json::to_writer(&mut self.file, &record).map_err(io::Error::other)?;
        self.file.write_all(b"\n")?;
        // A failure's record is the log's last line. Flush it at once so a retained, failed spine
        // or an abrupt exit still leaves the diagnostic on disk instead of in the buffer.
        if record.error.is_some() {
            self.file.flush()?;
        }
        #[cfg(test)]
        if let Some(written) = &self.config.hooks.written {
            let _ = written.send(());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::frame_log::{CpuTotals, FrameError, QueueSet, QueueTotals, SCHEMA_VERSION};

    fn sample_record(frame: u64) -> FrameRecord {
        FrameRecord {
            schema: SCHEMA_VERSION,
            frame,
            cpu: CpuTotals {
                submit_ns: 0,
                submits: 0,
                wait_ahead_ns: 0,
            },
            queues: QueueSet {
                direct: QueueTotals {
                    submissions: 0,
                    timed: 0,
                    untimed: 0,
                    busy_ns: Some(0),
                    span_ns: Some(0),
                },
                compute: QueueTotals {
                    submissions: 0,
                    timed: 0,
                    untimed: 0,
                    busy_ns: Some(0),
                    span_ns: Some(0),
                },
                copy: QueueTotals {
                    submissions: 0,
                    timed: 0,
                    untimed: 0,
                    busy_ns: Some(0),
                    span_ns: Some(0),
                },
            },
            copy_bytes: 0,
            dropped_records: 0,
            error: None,
        }
    }

    fn scratch_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "emax-frame-log-writer-{}-{tag}.jsonl",
            std::process::id()
        ))
    }

    fn read_records(path: &Path) -> Vec<FrameRecord> {
        let contents = std::fs::read_to_string(path).expect("the log is readable");
        contents
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line is a record"))
            .collect()
    }

    #[test]
    fn writes_one_json_object_per_line() {
        let path = scratch_path("lines");
        let sink = FrameLog::create(&path, 8).expect("the frame log opens");
        for frame in 0..3 {
            sink.send(sample_record(frame));
        }
        drop(sink);

        let records = read_records(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(records.len(), 3);
        assert_eq!(
            records
                .iter()
                .map(|record| record.frame)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn an_error_record_is_on_disk_before_the_sink_closes() {
        let path = scratch_path("error-flush");
        let (written, written_rx) = mpsc::channel();
        let sink = FrameLog::create_with_hooks(
            &path,
            8,
            WriterHooks {
                release: None,
                written: Some(written),
                fail_on_write: None,
            },
        )
        .expect("the frame log opens");
        sink.send(sample_record(0));
        let mut failed = sample_record(1);
        failed.error = Some(FrameError::DeviceRemoved);
        sink.send(failed);
        for _ in 0..2 {
            written_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the writer writes both records");
        }

        // Read while the sink is still open: a failure's record must survive an exit that never
        // drops the sink.
        let records = read_records(&path);
        drop(sink);
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            records.len(),
            2,
            "both records are on disk before the sink closes"
        );
        assert_eq!(records[1].error, Some(FrameError::DeviceRemoved));
    }

    #[test]
    fn a_full_channel_drops_and_counts() {
        let path = scratch_path("drops");
        let (release, released) = mpsc::channel();
        let (written, written_rx) = mpsc::channel();
        let sink = FrameLog::create_with_hooks(
            &path,
            1,
            WriterHooks {
                release: Some(released),
                written: Some(written),
                fail_on_write: None,
            },
        )
        .expect("the frame log opens");

        // The writer is paused before its first receive, so one record fits in the channel
        // and the other four are dropped.
        for frame in 0..5 {
            sink.send(sample_record(frame));
        }
        release
            .send(())
            .expect("the writer is waiting for its release");
        written_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the first record reaches the writer");

        // A record accepted after the writer caught up carries no drops.
        sink.send(sample_record(5));
        drop(sink);

        let records = read_records(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].frame, 0);
        assert_eq!(records[0].dropped_records, 4);
        assert_eq!(records[1].frame, 5);
        assert_eq!(records[1].dropped_records, 0);
    }

    #[test]
    fn create_on_a_missing_directory_is_an_io_error() {
        let path = std::env::temp_dir()
            .join(format!("emax-frame-log-missing-{}", std::process::id()))
            .join("frame.jsonl");
        match FrameLog::create(&path, 4) {
            Err(DiagError::FrameLogIo { reason }) => {
                assert!(
                    reason.contains("frame.jsonl"),
                    "reason names the path: {reason}"
                );
            }
            other => panic!("expected FrameLogIo, got {other:?}"),
        }
    }

    #[derive(Clone, Default)]
    struct CapturedWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for CapturedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("the capture lock is not poisoned")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedWriter {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn a_write_error_stops_logging_without_panicking() {
        let captured = CapturedWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::WARN)
            .with_writer(captured.clone())
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("no other test installs a global subscriber");

        let path = scratch_path("write-error");
        let sink = FrameLog::create_with_hooks(
            &path,
            8,
            WriterHooks {
                fail_on_write: Some(2),
                ..WriterHooks::default()
            },
        )
        .expect("the frame log opens");
        for frame in 0..3 {
            sink.send(sample_record(frame));
        }
        drop(sink);

        let records = read_records(&path);
        let warnings = String::from_utf8(
            captured
                .0
                .lock()
                .expect("the capture lock is not poisoned")
                .clone(),
        )
        .expect("warnings are UTF-8");
        let _ = std::fs::remove_file(&path);
        assert_eq!(records.len(), 1, "the writer stops after the failed write");
        assert_eq!(warnings.matches("frame log write failed").count(), 1);
        assert!(
            !warnings.contains("panicked"),
            "no writer thread panicked: {warnings}"
        );
    }
}
