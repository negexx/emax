use std::collections::VecDeque;
use std::fmt::{self, Debug, Write as _};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

/// Upper bound on the combined message bytes kept per event. A truncation marker follows
/// when the cap is hit.
pub const MAX_EVENT_BYTES: usize = 2048;
const MAX_TARGET_BYTES: usize = 256;
const MAX_SPAN_BYTES: usize = 256;
const TRUNCATED_MARKER: &str = "…[truncated]";

/// One event kept by the ring.
///
/// `spans` holds the enclosing span names, root first. `message` is the `message` field
/// followed by the other fields as space-separated `k=v` pairs. Control characters are escaped, and
/// the combined text is capped at [`MAX_EVENT_BYTES`] with a truncation marker when cut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEvent {
    pub timestamp: SystemTime,
    pub level: Level,
    pub target: String,
    pub spans: Vec<String>,
    pub message: String,
}

/// Bounded buffer of the most recent events. Clones share the same storage.
///
/// ```
/// use tracing_subscriber::layer::SubscriberExt;
///
/// let ring = emax_diag::RingBuffer::new(8);
/// let subscriber = tracing_subscriber::registry().with(ring.layer());
/// tracing::subscriber::with_default(subscriber, || {
///     tracing::info!(frame = 3, "present");
/// });
/// assert_eq!(ring.snapshot().len(), 1);
/// ```
#[derive(Debug, Clone)]
pub struct RingBuffer {
    events: Arc<Mutex<VecDeque<RecordedEvent>>>,
    capacity: usize,
}

impl RingBuffer {
    /// Creates an empty ring that keeps at most `capacity` events; zero keeps nothing.
    pub fn new(capacity: usize) -> Self {
        Self {
            events: Arc::new(Mutex::new(VecDeque::new())),
            capacity,
        }
    }

    /// Returns a layer that records every event it sees into this ring. The layer and the
    /// ring share storage, so events recorded through either are visible through both.
    pub fn layer(&self) -> RingBufferLayer {
        RingBufferLayer {
            buffer: self.clone(),
        }
    }

    /// Returns a copy of the held events, oldest first. The lock is held only while copying.
    pub fn snapshot(&self) -> Vec<RecordedEvent> {
        self.lock().iter().cloned().collect()
    }

    /// Writes each held event as one line, oldest first. It takes a snapshot first and does
    /// the I/O with no lock held, so a slow writer never blocks recording.
    pub fn dump_to(&self, w: &mut impl io::Write) -> io::Result<()> {
        for event in self.snapshot() {
            let since_epoch = event
                .timestamp
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            writeln!(
                w,
                "{}.{:03} {:<5} {} [{}] {}",
                since_epoch.as_secs(),
                since_epoch.subsec_millis(),
                event.level,
                event.target,
                event.spans.join(" > "),
                event.message
            )?;
        }
        Ok(())
    }

    fn push(&self, event: RecordedEvent) {
        if self.capacity == 0 {
            return;
        }
        let mut events = self.lock();
        events.push_back(event);
        while events.len() > self.capacity {
            events.pop_front();
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<RecordedEvent>> {
        self.events.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug)]
pub struct RingBufferLayer {
    buffer: RingBuffer,
}

impl<S> Layer<S> for RingBufferLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut visitor = FieldVisitor::new();
        event.record(&mut visitor);
        let spans: Vec<String> = ctx
            .event_scope(event)
            .map(|scope| {
                scope
                    .from_root()
                    .map(|span| bounded(span.name(), MAX_SPAN_BYTES))
                    .collect()
            })
            .unwrap_or_default();
        let metadata = event.metadata();
        self.buffer.push(RecordedEvent {
            timestamp: SystemTime::now(),
            level: *metadata.level(),
            target: bounded(metadata.target(), MAX_TARGET_BYTES),
            spans,
            message: visitor.into_message(),
        });
    }
}

/// Text sink with a byte cap. It escapes control characters so an event stays on one line,
/// and refuses bytes past the cap by returning `Err`, which stops std formatters early.
struct BoundedText {
    text: String,
    limit: usize,
    truncated: bool,
}

impl BoundedText {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
            truncated: false,
        }
    }

    fn into_string(mut self) -> String {
        if self.truncated {
            self.text.push_str(TRUNCATED_MARKER);
        }
        self.text
    }
}

impl fmt::Write for BoundedText {
    // The early `Err` is deliberate: it stops std formatters from producing more output past
    // the cap. A Debug impl that unwraps write results instead of propagating them will panic
    // here.
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.truncated {
            return Err(fmt::Error);
        }
        let mut encoded = [0; 4];
        for ch in s.chars() {
            let escaped;
            let piece: &str = match ch {
                '\n' => "\\n",
                '\r' => "\\r",
                '\t' => "\\t",
                _ if ch.is_control() => {
                    escaped = ch.escape_unicode().to_string();
                    &escaped
                }
                _ => ch.encode_utf8(&mut encoded),
            };
            if self.text.len() + piece.len() > self.limit {
                self.truncated = true;
                return Err(fmt::Error);
            }
            self.text.push_str(piece);
        }
        Ok(())
    }
}

fn bounded(text: &str, limit: usize) -> String {
    let mut out = BoundedText::new(limit);
    let _ = out.write_str(text);
    out.into_string()
}

struct FieldVisitor {
    message: BoundedText,
    fields: BoundedText,
}

impl FieldVisitor {
    fn new() -> Self {
        Self {
            message: BoundedText::new(MAX_EVENT_BYTES),
            fields: BoundedText::new(MAX_EVENT_BYTES),
        }
    }

    fn push_field(&mut self, name: &str, value: &dyn Debug) {
        if !self.fields.text.is_empty() {
            let _ = self.fields.write_str(" ");
        }
        let _ = write!(self.fields, "{name}={value:?}");
    }

    fn into_message(self) -> String {
        let mut out = BoundedText::new(MAX_EVENT_BYTES);
        let _ = out.write_str(&self.message.text);
        out.truncated |= self.message.truncated;
        if !self.fields.text.is_empty() {
            if !out.text.is_empty() {
                let _ = out.write_str(" ");
            }
            let _ = out.write_str(&self.fields.text);
            out.truncated |= self.fields.truncated;
        }
        out.into_string()
    }
}

impl Visit for FieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.push_field(field.name(), value);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            let _ = self.message.write_str(value);
        } else {
            self.push_field(field.name(), &value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tracing::info;
    use tracing_subscriber::layer::SubscriberExt;

    fn capture(ring: &RingBuffer) -> tracing::Dispatch {
        tracing::Dispatch::new(tracing_subscriber::registry().with(ring.layer()))
    }

    macro_rules! forty_fields {
        ($($name:ident),* $(,)?) => {
            info!($($name = "0123456789abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789"),*)
        };
    }

    #[test]
    fn records_message_and_fields() {
        let ring = RingBuffer::new(8);
        tracing::dispatcher::with_default(&capture(&ring), || {
            info!(frame = 3, "present");
        });

        let events = ring.snapshot();
        assert_eq!(events.len(), 1);
        assert!(events[0].message.contains("present"));
        assert!(events[0].message.contains("frame=3"));
    }

    #[test]
    fn evicts_oldest_beyond_capacity() {
        let ring = RingBuffer::new(2);
        tracing::dispatcher::with_default(&capture(&ring), || {
            info!("first");
            info!("second");
            info!("third");
        });

        let messages: Vec<String> = ring.snapshot().into_iter().map(|e| e.message).collect();
        assert_eq!(messages, ["second", "third"]);
    }

    #[test]
    fn zero_capacity_retains_nothing() {
        let ring = RingBuffer::new(0);
        tracing::dispatcher::with_default(&capture(&ring), || {
            info!("dropped");
        });

        assert!(ring.snapshot().is_empty());
    }

    #[test]
    fn records_span_path() {
        let ring = RingBuffer::new(8);
        tracing::dispatcher::with_default(&capture(&ring), || {
            let outer = tracing::info_span!("outer");
            let _outer = outer.enter();
            let inner = tracing::info_span!("inner");
            let _inner = inner.enter();
            info!("inside");
        });

        assert_eq!(ring.snapshot()[0].spans, ["outer", "inner"]);
    }

    #[test]
    fn concurrent_writers_stay_bounded() {
        const WRITERS: usize = 8;
        const EVENTS: usize = 1000;
        const HALF: usize = 500;
        let ring = RingBuffer::new(64);
        let dispatch = capture(&ring);
        let barrier = Barrier::new(WRITERS);
        let active = AtomicUsize::new(WRITERS);
        let reader_saw_data = AtomicBool::new(false);

        let (snapshots, non_empty, largest) = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let (mut snapshots, mut non_empty, mut largest): (usize, usize, usize) = (0, 0, 0);
                while active.load(Ordering::Acquire) > 0 {
                    let events = ring.snapshot();
                    snapshots += 1;
                    largest = largest.max(events.len());
                    if !events.is_empty() {
                        non_empty += 1;
                        reader_saw_data.store(true, Ordering::Release);
                    }
                    ring.dump_to(&mut Vec::new())
                        .expect("writing to a Vec cannot fail");
                    std::thread::yield_now();
                }
                (snapshots, non_empty, largest)
            });
            let writers: Vec<_> = (0..WRITERS)
                .map(|writer| {
                    let dispatch = dispatch.clone();
                    let barrier = &barrier;
                    let active = &active;
                    let reader_saw_data = &reader_saw_data;
                    scope.spawn(move || {
                        tracing::dispatcher::with_default(&dispatch, || {
                            for i in 0..HALF {
                                info!(writer, i, "burst");
                            }
                            while !reader_saw_data.load(Ordering::Acquire) {
                                std::thread::yield_now();
                            }
                            for i in HALF..EVENTS - 1 {
                                info!(writer, i, "burst");
                            }
                            barrier.wait();
                            info!(writer, i = EVENTS - 1, "burst");
                        });
                        active.fetch_sub(1, Ordering::Release);
                    })
                })
                .collect();
            for writer in writers {
                writer.join().expect("writer thread panicked");
            }
            reader.join().expect("reader thread panicked")
        });

        assert!(snapshots > 0, "reader took no snapshots");
        assert!(largest <= 64, "a snapshot held {largest} events");
        assert!(
            non_empty > 0,
            "no snapshot taken while the writers were active was non-empty"
        );
        let events = ring.snapshot();
        assert_eq!(events.len(), 64);
        for writer in 0..WRITERS {
            let needle = format!("writer={writer} i={}", EVENTS - 1);
            assert!(
                events.iter().any(|e| e.message.contains(&needle)),
                "last event of writer {writer} was evicted"
            );
        }
    }

    #[test]
    fn dump_writes_one_line_per_event() {
        let ring = RingBuffer::new(8);
        tracing::dispatcher::with_default(&capture(&ring), || {
            info!("one");
            info!("two");
        });

        let mut out = Vec::new();
        ring.dump_to(&mut out)
            .expect("writing to a Vec cannot fail");
        let text = String::from_utf8(out).expect("dump is UTF-8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with(" one"));
        assert!(lines[1].ends_with(" two"));
    }

    #[test]
    fn oversized_debug_value_is_capped() {
        let ring = RingBuffer::new(8);
        let payload = "x".repeat(1 << 20);
        tracing::dispatcher::with_default(&capture(&ring), || {
            info!(payload = ?payload);
        });

        let events = ring.snapshot();
        let message = &events[0].message;
        assert!(message.len() <= MAX_EVENT_BYTES + TRUNCATED_MARKER.len());
        assert!(message.ends_with(TRUNCATED_MARKER));
    }

    #[test]
    fn oversized_byte_vec_is_capped_in_dump() {
        let ring = RingBuffer::new(8);
        let blob = vec![0xABu8; 4 << 20];
        tracing::dispatcher::with_default(&capture(&ring), || {
            info!(blob = ?blob);
        });

        let mut out = Vec::new();
        ring.dump_to(&mut out)
            .expect("writing to a Vec cannot fail");
        let text = String::from_utf8(out).expect("dump is UTF-8");
        assert!(
            text.len() < MAX_EVENT_BYTES + 512,
            "dump was {} bytes",
            text.len()
        );
        assert!(text.contains(TRUNCATED_MARKER));
    }

    #[test]
    fn many_small_fields_respect_total_cap() {
        let ring = RingBuffer::new(8);
        tracing::dispatcher::with_default(&capture(&ring), || {
            forty_fields!(
                f00, f01, f02, f03, f04, f05, f06, f07, f08, f09, f10, f11, f12, f13, f14, f15,
                f16, f17, f18, f19, f20, f21, f22, f23, f24, f25, f26, f27, f28, f29, f30, f31,
                f32, f33, f34, f35, f36, f37, f38, f39
            );
        });

        let events = ring.snapshot();
        let message = &events[0].message;
        assert!(message.starts_with("f00="));
        assert!(message.len() <= MAX_EVENT_BYTES + TRUNCATED_MARKER.len());
        assert!(message.ends_with(TRUNCATED_MARKER));
    }

    #[test]
    fn truncation_cuts_at_char_boundary() {
        let ring = RingBuffer::new(8);
        let payload = "€".repeat(1000);
        tracing::dispatcher::with_default(&capture(&ring), || {
            info!(payload = ?payload);
        });

        let events = ring.snapshot();
        let message = &events[0].message;
        assert!(message.len() <= MAX_EVENT_BYTES + TRUNCATED_MARKER.len());
        assert!(message.ends_with(TRUNCATED_MARKER));
    }

    #[test]
    fn explicit_message_string_is_stored_unquoted() {
        let ring = RingBuffer::new(8);
        tracing::dispatcher::with_default(&capture(&ring), || {
            info!(message = "explicit");
        });

        assert_eq!(ring.snapshot()[0].message, "explicit");
    }

    #[test]
    fn str_fields_stay_debug_quoted() {
        let ring = RingBuffer::new(8);
        tracing::dispatcher::with_default(&capture(&ring), || {
            info!(name = "x");
        });

        assert_eq!(ring.snapshot()[0].message, "name=\"x\"");
    }

    #[test]
    fn newline_in_message_keeps_one_dump_line() {
        let ring = RingBuffer::new(8);
        tracing::dispatcher::with_default(&capture(&ring), || {
            info!("first\nsecond\rthird");
        });

        let mut out = Vec::new();
        ring.dump_to(&mut out)
            .expect("writing to a Vec cannot fail");
        let text = String::from_utf8(out).expect("dump is UTF-8");
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("first\\nsecond\\rthird"));
    }

    #[test]
    fn control_characters_are_escaped_in_dump() {
        let ring = RingBuffer::new(8);
        tracing::dispatcher::with_default(&capture(&ring), || {
            info!("esc\u{1b}[31m nul\u{0} tab\tend");
        });

        let mut out = Vec::new();
        ring.dump_to(&mut out)
            .expect("writing to a Vec cannot fail");
        let text = String::from_utf8(out).expect("dump is UTF-8");
        let line = text.trim_end_matches('\n');
        assert!(!line.chars().any(char::is_control));
        assert!(line.ends_with("esc\\u{1b}[31m nul\\u{0} tab\\tend"));
    }

    #[test]
    fn poisoned_lock_still_records_and_snapshots() {
        let ring = RingBuffer::new(8);
        let poisoner = ring.clone();
        let handle = std::thread::spawn(move || {
            let _guard = poisoner.events.lock().expect("lock is fresh");
            panic!("poisoning the ring on purpose");
        });
        assert!(handle.join().is_err());
        assert!(ring.events.is_poisoned());

        tracing::dispatcher::with_default(&capture(&ring), || {
            info!("after poison");
        });

        let events = ring.snapshot();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message, "after poison");
    }
}
