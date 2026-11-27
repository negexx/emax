//! The host's event stream: one JSON object per line, plus where the lines go.
//!
//! The launcher folds these lines into `run-report.json`, so the shape here is a schema: the `event` tag is the
//! variant name in snake case, and the field names are fixed. Strings are escaped by hand, because `emax-loader` does
//! not depend on `serde` and A1 adds no dependency for five event types.

use std::io::Write;

/// `reason` of a [`Event::Trap`]: the import had no rule, so the host exits with
/// [`crate::ExitCode::UnresolvedImport`].
pub const TRAP_UNRESOLVED: &str = "unresolved_import";
/// `reason` of a [`Event::Trap`]: a stub call panicked, so the host exits with
/// [`crate::ExitCode::LoaderFailed`] after writing the diagnostic itself.
pub const TRAP_PANIC: &str = "panic";

/// One decision the host made about the title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The image is at `actual_base`; `relocated` says whether that differs from `preferred_base`.
    Mapped {
        preferred_base: u64,
        actual_base: u64,
        relocated: bool,
    },
    /// One import was resolved. `rule` is `hle`, `system_dll`, `stub`, `passthrough_unavailable` or `trap`.
    Bound {
        dll: String,
        import: String,
        rule: &'static str,
    },
    /// A stub thunk was called.
    StubCalled { dll: String, import: String },
    /// The title reached an import the host cannot continue past. `reason` is [`TRAP_UNRESOLVED`] (no rule; exit
    /// [`crate::ExitCode::UnresolvedImport`]) or [`TRAP_PANIC`] (a stub call panicked; exit
    /// [`crate::ExitCode::LoaderFailed`]), so the report keeps one shape and the exit code tells the two apart.
    Trap {
        dll: String,
        import: String,
        reason: &'static str,
    },
    /// The title returned `code`.
    Exited { code: u32 },
}

impl Event {
    /// This event as one JSON object, without the newline the sink adds.
    pub fn to_json_line(&self) -> String {
        let mut line = String::from("{\"event\":\"");
        match self {
            Self::Mapped {
                preferred_base,
                actual_base,
                relocated,
            } => {
                line.push_str("mapped\",\"preferred_base\":");
                line.push_str(&preferred_base.to_string());
                line.push_str(",\"actual_base\":");
                line.push_str(&actual_base.to_string());
                line.push_str(",\"relocated\":");
                line.push_str(if *relocated { "true" } else { "false" });
            }
            Self::Bound { dll, import, rule } => {
                line.push_str("bound\",\"dll\":");
                push_string(&mut line, dll);
                line.push_str(",\"import\":");
                push_string(&mut line, import);
                line.push_str(",\"rule\":");
                push_string(&mut line, rule);
            }
            Self::StubCalled { dll, import } => {
                line.push_str("stub_called\",\"dll\":");
                push_string(&mut line, dll);
                line.push_str(",\"import\":");
                push_string(&mut line, import);
            }
            Self::Trap {
                dll,
                import,
                reason,
            } => {
                line.push_str("trap\",\"dll\":");
                push_string(&mut line, dll);
                line.push_str(",\"import\":");
                push_string(&mut line, import);
                line.push_str(",\"reason\":");
                push_string(&mut line, reason);
            }
            Self::Exited { code } => {
                line.push_str("exited\",\"code\":");
                line.push_str(&code.to_string());
            }
        }
        line.push('}');
        line
    }
}

/// Receives every event the host emits. A title's threads call into the loader, so an implementation must be
/// callable from any of them; the loader hands one out as `&'static dyn EventSink`.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: &Event);
}

/// Writes each event as one line to stdout, under the stdout lock and flushed as it is written, so a line is never
/// interleaved with another thread's and is never lost when the process exits from inside a thunk.
pub struct StdoutSink;

impl EventSink for StdoutSink {
    fn emit(&self, event: &Event) {
        let mut stdout = std::io::stdout().lock();
        // A closed stdout cannot be reported anywhere else, and an event is diagnostic only: keep loading.
        let _ = writeln!(stdout, "{}", event.to_json_line());
        let _ = stdout.flush();
    }
}

/// Flushes stdout.
///
/// `StdoutSink` flushes every line it writes, so this is not what normally gets a trap line out. It exists because
/// the trap path ends the process with `ExitProcess` immediately after emitting, and that call does not drain a sink
/// whose write is still buffered: calling this first makes the ordering explicit and holds even for a sink that writes
/// through `std::io::stdout()` without flushing.
pub(crate) fn flush_stdout() {
    let _ = std::io::stdout().flush();
}

/// Appends `value` as a JSON string. Control characters become `\u00xx`, never raw bytes, so an event is always one
/// line.
fn push_string(line: &mut String, value: &str) {
    line.push('"');
    for character in value.chars() {
        match character {
            '"' => line.push_str("\\\""),
            '\\' => line.push_str("\\\\"),
            control if control < ' ' => {
                line.push_str(&format!("\\u{:04x}", u32::from(control)));
            }
            other => line.push(other),
        }
    }
    line.push('"');
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Mutex, PoisonError};

    use super::{Event, EventSink};

    /// A sink that keeps every event, so tests assert on the stream without touching stdout.
    #[derive(Debug, Default)]
    pub(crate) struct RecordingSink {
        events: Mutex<Vec<Event>>,
    }

    impl RecordingSink {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        /// The events emitted so far, in order.
        pub(crate) fn events(&self) -> Vec<Event> {
            let events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
            events.clone()
        }
    }

    impl EventSink for RecordingSink {
        fn emit(&self, event: &Event) {
            let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
            events.push(event.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_event_is_one_json_object_on_one_line() {
        let mapped = Event::Mapped {
            preferred_base: 0x1_4000_0000,
            actual_base: 0x1_4000_0000,
            relocated: false,
        };
        assert_eq!(
            mapped.to_json_line(),
            "{\"event\":\"mapped\",\"preferred_base\":5368709120,\"actual_base\":5368709120,\"relocated\":false}"
        );

        let bound = Event::Bound {
            dll: "kernelx.dll".to_owned(),
            import: "VirtualAlloc".to_owned(),
            rule: "hle",
        };
        assert_eq!(
            bound.to_json_line(),
            "{\"event\":\"bound\",\"dll\":\"kernelx.dll\",\"import\":\"VirtualAlloc\",\"rule\":\"hle\"}"
        );

        let stub = Event::StubCalled {
            dll: "xgameruntime.dll".to_owned(),
            import: "#7".to_owned(),
        };
        assert_eq!(
            stub.to_json_line(),
            "{\"event\":\"stub_called\",\"dll\":\"xgameruntime.dll\",\"import\":\"#7\"}"
        );

        let trap = Event::Trap {
            dll: "kernelx.dll".to_owned(),
            import: "ExitProcess".to_owned(),
            reason: TRAP_UNRESOLVED,
        };
        assert_eq!(
            trap.to_json_line(),
            "{\"event\":\"trap\",\"dll\":\"kernelx.dll\",\"import\":\"ExitProcess\",\"reason\":\"unresolved_import\"}"
        );

        let panicked = Event::Trap {
            dll: "xgameruntime.dll".to_owned(),
            import: "XTaskQueueCreate".to_owned(),
            reason: TRAP_PANIC,
        };
        assert_eq!(
            panicked.to_json_line(),
            "{\"event\":\"trap\",\"dll\":\"xgameruntime.dll\",\"import\":\"XTaskQueueCreate\",\"reason\":\"panic\"}"
        );

        assert_eq!(
            Event::Exited { code: 0x45 }.to_json_line(),
            "{\"event\":\"exited\",\"code\":69}"
        );
    }

    #[test]
    fn strings_are_escaped_so_every_event_stays_one_line() {
        let quoted = Event::Bound {
            dll: "a\"b\\c\n".to_owned(),
            import: "tab\there".to_owned(),
            rule: "stub",
        };

        assert_eq!(
            quoted.to_json_line(),
            "{\"event\":\"bound\",\"dll\":\"a\\\"b\\\\c\\u000a\",\"import\":\"tab\\u0009here\",\"rule\":\"stub\"}"
        );
    }

    #[test]
    fn the_stdout_sink_is_a_static_sink_with_no_state() {
        let sink: &'static dyn EventSink = &StdoutSink;

        assert_eq!(std::mem::size_of_val(sink), 0);
    }
}
