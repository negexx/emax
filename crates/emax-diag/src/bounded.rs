use std::fmt::{self, Debug, Write as _};

use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::fmt::format::{DefaultFields, Writer};
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, FormattedFields};
use tracing_subscriber::registry::LookupSpan;

/// Upper bound on the combined message bytes kept per event. A truncation marker follows
/// when the cap is hit.
pub const MAX_EVENT_BYTES: usize = 2048;
pub(crate) const MAX_TARGET_BYTES: usize = 256;
pub(crate) const MAX_SPAN_BYTES: usize = 256;
pub(crate) const TRUNCATED_MARKER: &str = "…[truncated]";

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

pub(crate) fn bounded(text: &str, limit: usize) -> String {
    let mut out = BoundedText::new(limit);
    let _ = out.write_str(text);
    out.into_string()
}

/// Escapes control characters exactly as the bounded sink does, without a length cap.
pub fn escape_control(text: &str) -> String {
    bounded(text, usize::MAX)
}

pub(crate) struct FieldVisitor {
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

/// Renders the fields of `event` through [`FieldVisitor`], with its bounds and escaping.
pub(crate) fn render_event(event: &Event<'_>) -> String {
    let mut visitor = FieldVisitor::new();
    event.record(&mut visitor);
    visitor.into_message()
}

/// Formats span fields through [`BoundedText`], so a span attribute cannot grow the zone
/// name or the stderr line without limit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BoundedFields {
    limit: usize,
}

impl BoundedFields {
    fn new(limit: usize) -> Self {
        Self { limit }
    }
}

impl Default for BoundedFields {
    fn default() -> Self {
        Self::new(MAX_SPAN_BYTES)
    }
}

impl<'writer> FormatFields<'writer> for BoundedFields {
    fn format_fields<R: RecordFields>(
        &self,
        mut writer: Writer<'writer>,
        fields: R,
    ) -> fmt::Result {
        let mut text = BoundedText::new(self.limit);
        let _ = DefaultFields::default().format_fields(Writer::new(&mut text), fields);
        writer.write_str(&text.into_string())
    }

    fn add_fields(
        &self,
        current: &'writer mut FormattedFields<Self>,
        fields: &tracing::span::Record<'_>,
    ) -> fmt::Result {
        if current.fields.len() >= self.limit {
            return Ok(());
        }
        if !current.fields.is_empty() {
            // A separator is only useful when at least one field byte fits after it; otherwise
            // the stored text would end in a trailing space with no truncation marker.
            if current.fields.len() + 1 >= self.limit {
                return Ok(());
            }
            current.fields.push(' ');
        }
        let remaining = self.limit.saturating_sub(current.fields.len());
        if remaining == 0 {
            return Ok(());
        }
        let mut text = BoundedText::new(remaining);
        let _ = DefaultFields::default().format_fields(Writer::new(&mut text), fields);
        current.fields.push_str(&text.into_string());
        Ok(())
    }
}

/// Formats an event for stderr with the same bounds and escaping as the crash ring.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct BoundedEventFormat;

impl<S, N> FormatEvent<S, N> for BoundedEventFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let metadata = event.metadata();
        SystemTime.format_time(&mut writer)?;
        write!(writer, " {:>5} ", metadata.level())?;
        if let Some(scope) = ctx.event_scope() {
            for span in scope.from_root() {
                write!(writer, "{}", bounded(span.name(), MAX_SPAN_BYTES))?;
                let extensions = span.extensions();
                if let Some(fields) = extensions.get::<FormattedFields<N>>()
                    && !fields.is_empty()
                {
                    write!(writer, "{{{fields}}}")?;
                }
                write!(writer, ": ")?;
            }
        }
        write!(writer, "{}: ", bounded(metadata.target(), MAX_TARGET_BYTES))?;
        writer.write_str(&render_event(event))?;
        writer.write_str("\n")
    }
}

#[cfg(feature = "tracy")]
mod tracy {
    use std::marker::PhantomData;

    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::registry::LookupSpan;

    use super::{BoundedFields, render_event};

    #[derive(Default)]
    struct FrameMarkVisitor {
        mark: bool,
    }

    impl Visit for FrameMarkVisitor {
        fn record_bool(&mut self, field: &Field, value: bool) {
            if field.name() == "tracy.frame_mark" {
                self.mark = value;
            }
        }

        fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
    }

    #[derive(Debug, Default)]
    struct BoundedTracyConfig {
        fields: BoundedFields,
    }

    impl tracing_tracy::Config for BoundedTracyConfig {
        type Formatter = BoundedFields;

        fn formatter(&self) -> &Self::Formatter {
            &self.fields
        }
    }

    /// `TracyLayer` formats event fields into an unbounded string before its own 64 KiB cap,
    /// so events go through [`render_event`] instead. Spans still use the Tracy layer, with
    /// bounded span fields.
    pub(crate) struct BoundedTracyLayer<S> {
        spans: tracing_tracy::TracyLayer<BoundedTracyConfig>,
        client: tracing_tracy::client::Client,
        _subscriber: PhantomData<fn() -> S>,
    }

    impl<S> BoundedTracyLayer<S> {
        pub(crate) fn new() -> Self {
            Self {
                spans: tracing_tracy::TracyLayer::new(BoundedTracyConfig::default()),
                client: tracing_tracy::client::Client::start(),
                _subscriber: PhantomData,
            }
        }
    }

    impl<S> Layer<S> for BoundedTracyLayer<S>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
            self.spans.on_new_span(attrs, id, ctx);
        }

        fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
            self.spans.on_record(id, values, ctx);
        }

        fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
            self.spans.on_enter(id, ctx);
        }

        fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
            self.spans.on_exit(id, ctx);
        }

        fn on_close(&self, id: Id, ctx: Context<'_, S>) {
            self.spans.on_close(id, ctx);
        }

        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut frame_mark = FrameMarkVisitor::default();
            event.record(&mut frame_mark);
            if frame_mark.mark {
                self.client.frame_mark();
            }
            self.client.message(&render_event(event), 0);
        }
    }
}

#[cfg(feature = "tracy")]
pub(crate) use tracy::BoundedTracyLayer;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing::Subscriber;
    use tracing_subscriber::Registry;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry::LookupSpan;

    use super::*;

    #[derive(Clone, Default)]
    struct RenderSink(Arc<Mutex<Vec<String>>>);

    impl<S> Layer<S> for RenderSink
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            self.0
                .lock()
                .expect("sink lock is not poisoned")
                .push(render_event(event));
        }
    }

    #[test]
    fn rendered_event_is_bounded_and_escaped() {
        let sink = RenderSink::default();
        let subscriber = Registry::default().with(sink.clone());

        let mut payload = String::new();
        while payload.len() < (1 << 20) {
            payload.push_str("\u{1b}[2J\n\u{0}");
        }
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(payload = payload.as_str(), "big");
            tracing::info!(message = payload.as_str());
        });

        let rendered = sink.0.lock().expect("sink lock is not poisoned");
        assert_eq!(rendered.len(), 2);
        for message in rendered.iter() {
            assert!(message.len() <= MAX_EVENT_BYTES + TRUNCATED_MARKER.len());
            assert!(!message.chars().any(char::is_control));
            assert!(message.ends_with(TRUNCATED_MARKER));
        }
    }

    #[test]
    fn bounded_fields_escape_and_truncate_span_fields() {
        let mut text = BoundedText::new(MAX_SPAN_BYTES);
        let _ = write!(text, "{}\u{1b}", "x".repeat(MAX_SPAN_BYTES));
        let rendered = text.into_string();

        assert!(rendered.len() <= MAX_SPAN_BYTES + TRUNCATED_MARKER.len());
        assert!(!rendered.chars().any(char::is_control));
        assert!(rendered.ends_with(TRUNCATED_MARKER));
    }

    #[test]
    fn add_fields_caps_the_total_span_text() {
        #[derive(Clone)]
        struct RecordedText(Arc<Mutex<String>>);

        impl<S> Layer<S> for RecordedText
        where
            S: Subscriber + for<'a> LookupSpan<'a>,
        {
            fn on_record(
                &self,
                id: &tracing::span::Id,
                _values: &tracing::span::Record<'_>,
                ctx: Context<'_, S>,
            ) {
                let span = ctx.span(id).expect("the span exists");
                let extensions = span.extensions();
                if let Some(fields) = extensions.get::<FormattedFields<BoundedFields>>() {
                    *self.0.lock().expect("text lock") = fields.fields.clone();
                }
            }
        }

        let text = Arc::new(Mutex::new(String::new()));
        let subscriber = Registry::default()
            .with(tracing_subscriber::fmt::layer().fmt_fields(BoundedFields::default()))
            .with(RecordedText(Arc::clone(&text)));

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("span", field = tracing::field::Empty);
            span.record("field", "x".repeat(MAX_SPAN_BYTES).as_str());
            for _ in 0..64 {
                span.record("field", "y".repeat(1024).as_str());
            }
        });

        let stored = text.lock().expect("text lock");
        assert!(
            stored.len() <= MAX_SPAN_BYTES + TRUNCATED_MARKER.len(),
            "stored {} bytes in one span's formatted fields",
            stored.len()
        );
        assert!(
            !stored.ends_with(' '),
            "a full field must not leave a trailing separator: {stored:?}"
        );
    }

    /// Records `first` and then `second` on one span and returns the stored formatted fields.
    fn record_two_fields(first: &str, second: &str) -> String {
        #[derive(Clone)]
        struct RecordedText(Arc<Mutex<String>>);

        impl<S> Layer<S> for RecordedText
        where
            S: Subscriber + for<'a> LookupSpan<'a>,
        {
            fn on_record(
                &self,
                id: &tracing::span::Id,
                _values: &tracing::span::Record<'_>,
                ctx: Context<'_, S>,
            ) {
                let span = ctx.span(id).expect("the span exists");
                let extensions = span.extensions();
                if let Some(fields) = extensions.get::<FormattedFields<BoundedFields>>() {
                    *self.0.lock().expect("text lock") = fields.fields.clone();
                }
            }
        }

        let text = Arc::new(Mutex::new(String::new()));
        let subscriber = Registry::default()
            .with(tracing_subscriber::fmt::layer().fmt_fields(BoundedFields::default()))
            .with(RecordedText(Arc::clone(&text)));

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("span", field = tracing::field::Empty);
            span.record("field", first);
            span.record("field", second);
        });

        let stored = text.lock().expect("text lock").clone();
        stored
    }

    #[test]
    fn add_fields_stops_before_a_trailing_space() {
        // A string field is stored as `field="…"`; the first value leaves exactly
        // MAX_SPAN_BYTES - 1 stored bytes.
        let first = "x".repeat(MAX_SPAN_BYTES - 1 - "field=\"\"".len());
        let stored = record_two_fields(&first, &"y".repeat(MAX_SPAN_BYTES));

        assert_eq!(stored, format!("field=\"{first}\""));
        assert_eq!(stored.len(), MAX_SPAN_BYTES - 1);
        assert!(!stored.ends_with(' '));
    }

    #[test]
    fn add_fields_uses_the_last_byte_after_the_separator() {
        // The first value leaves exactly one byte for the separator plus one field byte.
        let first = "x".repeat(MAX_SPAN_BYTES - 2 - "field=\"\"".len());
        let stored = record_two_fields(&first, &"y".repeat(32));

        assert!(
            stored.starts_with(&format!("field=\"{first}\" ")),
            "the first value and the separator must survive: {stored:?}"
        );
        assert!(
            stored.ends_with(TRUNCATED_MARKER),
            "the truncated second field must end in the marker: {stored:?}"
        );
        assert_eq!(stored.len(), MAX_SPAN_BYTES + TRUNCATED_MARKER.len());
        assert!(!stored.ends_with(' '));
    }
}
