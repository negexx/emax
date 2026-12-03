use std::io;

use tracing::Subscriber;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{EnvFilter, Registry};

use crate::bounded::{BoundedEventFormat, BoundedFields};
use crate::error::DiagError;
use crate::ring::RingBuffer;

/// Settings for [`init`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagConfig {
    /// `EnvFilter` directive such as `"info"` or `"gpu=debug,warn"`. The filter gates the
    /// whole subscriber, so events it drops never reach the crash ring either.
    pub filter: String,
    /// Maximum number of events kept in the crash ring.
    pub ring_capacity: usize,
    /// Also write formatted events to stderr.
    pub stderr: bool,
}

impl Default for DiagConfig {
    fn default() -> Self {
        Self {
            filter: "info".to_owned(),
            ring_capacity: 4096,
            stderr: true,
        }
    }
}

/// Keeps the crash ring reachable for the life of the process.
///
/// Dropping the guard does nothing: the global subscriber cannot be uninstalled, so the
/// ring lives until the process exits.
#[derive(Debug)]
pub struct DiagGuard {
    ring: RingBuffer,
}

impl DiagGuard {
    /// Returns the crash ring that `init` installed.
    pub fn ring(&self) -> &RingBuffer {
        &self.ring
    }
}

fn stderr_layer<S, W>(writer: W) -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'writer> fmt::MakeWriter<'writer> + 'static,
{
    fmt::layer()
        .with_writer(writer)
        .fmt_fields(BoundedFields::default())
        .event_format(BoundedEventFormat)
}

/// Installs the process-wide subscriber: the filter from `cfg.filter`, an optional stderr
/// fmt layer, and the crash ring. The filter is parsed before anything is installed, so an
/// invalid filter leaves no subscriber behind. A second call returns `AlreadyInitialised`.
pub fn init(cfg: DiagConfig) -> Result<DiagGuard, DiagError> {
    let filter = EnvFilter::try_new(&cfg.filter).map_err(|e| DiagError::InvalidFilter {
        filter: cfg.filter.clone(),
        reason: e.to_string(),
    })?;
    let ring = RingBuffer::new(cfg.ring_capacity);
    let stderr = cfg.stderr.then(|| stderr_layer(io::stderr));
    let subscriber = Registry::default()
        .with(filter)
        .with(stderr)
        .with(ring.layer());
    #[cfg(feature = "tracy")]
    let subscriber = subscriber.with(crate::bounded::BoundedTracyLayer::new());
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|_| DiagError::AlreadyInitialised)?;
    Ok(DiagGuard { ring })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::bounded::{MAX_EVENT_BYTES, MAX_SPAN_BYTES, TRUNCATED_MARKER};

    #[test]
    fn rejects_invalid_filter() {
        let cfg = DiagConfig {
            filter: "[[[".to_owned(),
            stderr: false,
            ..DiagConfig::default()
        };

        match init(cfg).err() {
            Some(DiagError::InvalidFilter { filter, reason }) => {
                assert_eq!(filter, "[[[");
                assert!(!reason.is_empty());
            }
            other => panic!("expected InvalidFilter, got {other:?}"),
        }
    }

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Captured {
        fn text(&self) -> String {
            let bytes = self.0.lock().expect("capture lock is not poisoned");
            String::from_utf8(bytes.clone()).expect("fmt output is UTF-8")
        }
    }

    impl io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("capture lock is not poisoned")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'writer> fmt::MakeWriter<'writer> for Captured {
        type Writer = Self;

        fn make_writer(&'writer self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn stderr_layer_prints_level_target_and_message() {
        let captured = Captured::default();
        let subscriber = Registry::default().with(stderr_layer(captured.clone()));

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("hello");
        });

        let text = captured.text();
        let line = text.strip_suffix('\n').expect("one complete line");
        assert!(line.contains("INFO"), "line: {line}");
        assert!(line.contains("emax_diag::init::tests"), "line: {line}");
        assert!(line.ends_with("hello"), "line: {line}");
    }

    #[test]
    fn oversized_span_field_is_bounded_on_stderr() {
        let captured = Captured::default();
        let subscriber = Registry::default().with(stderr_layer(captured.clone()));

        let payload = "y".repeat(1 << 20);
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("s", payload = payload.as_str());
            let _entered = span.enter();
            tracing::info!("inside");
        });

        let text = captured.text();
        let line = text.strip_suffix('\n').expect("one complete line");
        assert!(
            line.len() <= MAX_SPAN_BYTES + MAX_EVENT_BYTES + 1024,
            "stderr line was {} bytes",
            line.len()
        );
        assert!(line.contains("s{payload="), "line: {line}");
        assert!(line.ends_with("inside"), "line: {line}");
        assert!(
            line.contains(TRUNCATED_MARKER),
            "span field was not truncated"
        );
    }

    #[test]
    fn oversized_control_field_is_bounded_and_escaped_everywhere() {
        let ring = RingBuffer::new(8);
        let captured = Captured::default();
        let subscriber = Registry::default()
            .with(stderr_layer(captured.clone()))
            .with(ring.layer());

        let mut payload = String::new();
        while payload.len() < (1 << 20) {
            payload.push_str("\u{1b}[2J\n\u{0}");
        }

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(payload = payload.as_str(), "big");
            tracing::info!(message = payload.as_str());
        });

        let text = captured.text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "stderr event did not stay on two lines");
        for line in lines {
            assert!(
                line.len() <= MAX_EVENT_BYTES + 1024,
                "stderr line was {} bytes",
                line.len()
            );
            assert!(
                !line.chars().any(char::is_control),
                "stderr kept a raw control character"
            );
            assert!(line.contains(TRUNCATED_MARKER), "stderr was not truncated");
        }

        let events = ring.snapshot();
        assert_eq!(events.len(), 2);
        for event in &events {
            assert!(event.message.len() <= MAX_EVENT_BYTES + TRUNCATED_MARKER.len());
            assert!(!event.message.chars().any(char::is_control));
            assert!(
                event.message.contains(TRUNCATED_MARKER),
                "ring was not truncated"
            );
        }
    }
}
