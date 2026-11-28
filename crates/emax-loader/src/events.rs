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

/// The schema version of the v2 manifest. One [`ManifestFrame::Session`] starts the stream and fixes the version for
/// every frame after it.
pub const WIRE_VERSION: u32 = 2;
/// The cap on one encoded manifest frame, excluding its newline.
pub const MAX_FRAME_BYTES: usize = 64 * 1024;
/// The cap on the whole manifest stream, including newlines.
pub const MAX_WIRE_BYTES: u64 = 64 * 1024 * 1024;
/// The cap on what a decoder may retain as evidence from one stream.
pub const MAX_RETAINED_BYTES: usize = 64 * 1024 * 1024;
/// The cap on import rows across a manifest, matching the PE import parser's combined entry cap.
pub const MAX_IMPORT_ROWS: usize = 262_144;
/// The cap on a DLL name in a manifest row, matching the PE import parser's name cap.
pub const MAX_DLL_BYTES: usize = 4096;
/// The cap on an import name in a manifest row, matching the PE import parser's name cap.
pub const MAX_IMPORT_NAME_BYTES: usize = 4096;

/// The zero-based manifest index of one import. The counter bank and every terminal trap payload use this id, so a
/// stub call never needs to name a DLL or an import string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ImportId(u32);

impl ImportId {
    pub const fn new(index: u32) -> Self {
        Self(index)
    }

    pub const fn get(self) -> u32 {
        self.0
    }

    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// The rule that resolved one import. These tokens are the manifest's fixed vocabulary and match the strings the
/// legacy [`Event::Bound`] writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindRule {
    Hle,
    SystemDll,
    Stub,
    PassthroughUnavailable,
    Trap,
}

impl BindRule {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hle => "hle",
            Self::SystemDll => "system_dll",
            Self::Stub => "stub",
            Self::PassthroughUnavailable => "passthrough_unavailable",
            Self::Trap => "trap",
        }
    }

    /// Parses a rule token. An unknown token is refused, not carried through as text.
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "hle" => Some(Self::Hle),
            "system_dll" => Some(Self::SystemDll),
            "stub" => Some(Self::Stub),
            "passthrough_unavailable" => Some(Self::PassthroughUnavailable),
            "trap" => Some(Self::Trap),
            _ => None,
        }
    }
}

/// Why the host refused startup before any title code ran. The tokens are the manifest's fixed vocabulary; the fold
/// reports one of them as a loader refusal, never as a trap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReason {
    /// Preferred-base-required mode found the preferred base in use.
    PreferredBaseUnavailable,
    /// The image has to move but its relocations cannot be applied.
    RelocationUnavailable,
    /// The file or the mapped image is over the 2 GiB cap.
    ImageOverCap,
    /// The TLS template plus zero fill is over the 1 MiB cap.
    TlsBlockOverCap,
    /// The load config declares a guarded form this slice does not support.
    UnsupportedLoadConfig,
    /// The image declares a feature this slice cannot prepare.
    UnsupportedImage,
    /// The second read disagrees with the validated prefix.
    PrefixChanged,
    /// Reserving, mapping or protecting the image failed.
    MappingFailed,
    /// Resolving and writing the import plan failed.
    BindingFailed,
}

impl RefusalReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreferredBaseUnavailable => "preferred_base_unavailable",
            Self::RelocationUnavailable => "relocation_unavailable",
            Self::ImageOverCap => "image_over_cap",
            Self::TlsBlockOverCap => "tls_block_over_cap",
            Self::UnsupportedLoadConfig => "unsupported_load_config",
            Self::UnsupportedImage => "unsupported_image",
            Self::PrefixChanged => "prefix_changed",
            Self::MappingFailed => "mapping_failed",
            Self::BindingFailed => "binding_failed",
        }
    }

    /// Parses a refusal token. An unknown token is refused, so a diagnostic cannot smuggle text into the report.
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "preferred_base_unavailable" => Some(Self::PreferredBaseUnavailable),
            "relocation_unavailable" => Some(Self::RelocationUnavailable),
            "image_over_cap" => Some(Self::ImageOverCap),
            "tls_block_over_cap" => Some(Self::TlsBlockOverCap),
            "unsupported_load_config" => Some(Self::UnsupportedLoadConfig),
            "unsupported_image" => Some(Self::UnsupportedImage),
            "prefix_changed" => Some(Self::PrefixChanged),
            "mapping_failed" => Some(Self::MappingFailed),
            "binding_failed" => Some(Self::BindingFailed),
            _ => None,
        }
    }
}

/// One frame of the v2 startup manifest: a [`Self::Session`] first, zero or more [`Self::Bound`] rows in manifest
/// order, then exactly one terminal [`Self::Mapped`] or [`Self::Refused`] before title code runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestFrame {
    Session {
        version: u32,
    },
    Bound {
        id: ImportId,
        dll: String,
        import: String,
        rule: BindRule,
    },
    Mapped {
        preferred_base: u64,
        actual_base: u64,
        relocated: bool,
        import_count: u32,
    },
    Refused {
        reason: RefusalReason,
    },
}

impl ManifestFrame {
    /// This frame as one JSON object, without the newline the writer adds. The caps are enforced here, so a writer
    /// can never publish a frame the launcher would reject.
    pub fn to_json_line(&self) -> Result<String, WireError> {
        let mut line = String::from("{\"frame\":\"");
        match self {
            Self::Session { version } => {
                if *version != WIRE_VERSION {
                    return Err(WireError::UnsupportedVersion { version: *version });
                }
                line.push_str("session\",\"version\":");
                line.push_str(&version.to_string());
            }
            Self::Bound {
                id,
                dll,
                import,
                rule,
            } => {
                check_len("dll", dll, MAX_DLL_BYTES)?;
                check_len("import", import, MAX_IMPORT_NAME_BYTES)?;
                line.push_str("bound\",\"id\":");
                line.push_str(&id.get().to_string());
                line.push_str(",\"dll\":");
                push_string(&mut line, dll);
                line.push_str(",\"import\":");
                push_string(&mut line, import);
                line.push_str(",\"rule\":");
                push_string(&mut line, rule.as_str());
            }
            Self::Mapped {
                preferred_base,
                actual_base,
                relocated,
                import_count,
            } => {
                if *relocated != (*preferred_base != *actual_base) {
                    return Err(WireError::InconsistentMapping);
                }
                if *import_count as usize > MAX_IMPORT_ROWS {
                    return Err(WireError::ImportCountOutOfRange {
                        count: *import_count,
                    });
                }
                line.push_str("mapped\",\"preferred_base\":");
                line.push_str(&preferred_base.to_string());
                line.push_str(",\"actual_base\":");
                line.push_str(&actual_base.to_string());
                line.push_str(",\"relocated\":");
                line.push_str(if *relocated { "true" } else { "false" });
                line.push_str(",\"import_count\":");
                line.push_str(&import_count.to_string());
            }
            Self::Refused { reason } => {
                line.push_str("refused\",\"reason\":");
                push_string(&mut line, reason.as_str());
            }
        }
        line.push('}');
        if line.len() > MAX_FRAME_BYTES {
            return Err(WireError::FrameTooLarge { len: line.len() });
        }
        Ok(line)
    }
}

/// Why a manifest frame cannot be encoded. Every variant is a local validation failure: no input text is carried
/// back, and the size is reported as a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    /// The only encodable schema version is [`WIRE_VERSION`].
    UnsupportedVersion { version: u32 },
    /// A string field is over its byte cap.
    StringTooLong { field: &'static str, len: usize },
    /// The encoded frame is over [`MAX_FRAME_BYTES`].
    FrameTooLarge { len: usize },
    /// The import count is over [`MAX_IMPORT_ROWS`].
    ImportCountOutOfRange { count: u32 },
    /// The relocated flag disagrees with whether the bases differ.
    InconsistentMapping,
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedVersion { version } => {
                write!(f, "manifest version {version} cannot be encoded")
            }
            Self::StringTooLong { field, len } => {
                write!(f, "manifest {field} is {len} bytes, over its cap")
            }
            Self::FrameTooLarge { len } => {
                write!(f, "manifest frame is {len} bytes, over its cap")
            }
            Self::ImportCountOutOfRange { count } => {
                write!(f, "manifest import count {count} is over its cap")
            }
            Self::InconsistentMapping => {
                f.write_str("the relocated flag disagrees with the frame's bases")
            }
        }
    }
}

impl std::error::Error for WireError {}

/// Rejects a string field over its cap before it is encoded.
fn check_len(field: &'static str, value: &str, cap: usize) -> Result<(), WireError> {
    if value.len() > cap {
        return Err(WireError::StringTooLong {
            field,
            len: value.len(),
        });
    }
    Ok(())
}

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
    fn manifest_frames_encode_under_their_caps() {
        assert_eq!(
            ManifestFrame::Session {
                version: WIRE_VERSION
            }
            .to_json_line(),
            Ok(r#"{"frame":"session","version":2}"#.to_owned())
        );
        assert_eq!(
            ManifestFrame::Bound {
                id: ImportId::new(3),
                dll: "a\"b\\c\n".to_owned(),
                import: "tab\there".to_owned(),
                rule: BindRule::Stub,
            }
            .to_json_line(),
            Ok(r#"{"frame":"bound","id":3,"dll":"a\"b\\c\u000a","import":"tab\u0009here","rule":"stub"}"#
                .to_owned())
        );
        assert_eq!(
            ManifestFrame::Mapped {
                preferred_base: 0x1_4000_0000,
                actual_base: 0x1_6000_0000,
                relocated: true,
                import_count: 3,
            }
            .to_json_line(),
            Ok(concat!(
                r#"{"frame":"mapped","preferred_base":5368709120,"actual_base":5905580032,"#,
                r#""relocated":true,"import_count":3}"#
            )
            .to_owned())
        );
        assert_eq!(
            ManifestFrame::Refused {
                reason: RefusalReason::PreferredBaseUnavailable,
            }
            .to_json_line(),
            Ok(r#"{"frame":"refused","reason":"preferred_base_unavailable"}"#.to_owned())
        );

        assert_eq!(
            ManifestFrame::Session { version: 3 }.to_json_line(),
            Err(WireError::UnsupportedVersion { version: 3 })
        );
        assert_eq!(
            ManifestFrame::Bound {
                id: ImportId::new(0),
                dll: "d".repeat(MAX_DLL_BYTES + 1),
                import: "f".to_owned(),
                rule: BindRule::Stub,
            }
            .to_json_line(),
            Err(WireError::StringTooLong {
                field: "dll",
                len: MAX_DLL_BYTES + 1,
            })
        );
        assert_eq!(
            ManifestFrame::Bound {
                id: ImportId::new(0),
                dll: "k.dll".to_owned(),
                import: "i".repeat(MAX_IMPORT_NAME_BYTES + 1),
                rule: BindRule::Stub,
            }
            .to_json_line(),
            Err(WireError::StringTooLong {
                field: "import",
                len: MAX_IMPORT_NAME_BYTES + 1,
            })
        );
        assert_eq!(
            ManifestFrame::Mapped {
                preferred_base: 0x1_4000_0000,
                actual_base: 0x1_4000_0000,
                relocated: false,
                import_count: MAX_IMPORT_ROWS as u32 + 1,
            }
            .to_json_line(),
            Err(WireError::ImportCountOutOfRange {
                count: MAX_IMPORT_ROWS as u32 + 1,
            })
        );
        assert_eq!(
            ManifestFrame::Mapped {
                preferred_base: 0x1_4000_0000,
                actual_base: 0x1_4000_0000,
                relocated: true,
                import_count: 0,
            }
            .to_json_line(),
            Err(WireError::InconsistentMapping)
        );

        // Even the largest valid frame stays under the per-frame cap.
        let largest = ManifestFrame::Bound {
            id: ImportId::new(MAX_IMPORT_ROWS as u32 - 1),
            dll: "d".repeat(MAX_DLL_BYTES),
            import: "i".repeat(MAX_IMPORT_NAME_BYTES),
            rule: BindRule::PassthroughUnavailable,
        };
        let line = largest.to_json_line().expect("the largest frame fits");
        assert!(line.len() <= MAX_FRAME_BYTES);

        // The rule and refusal tokens are one fixed vocabulary shared by the encoder and the decoder.
        for rule in [
            BindRule::Hle,
            BindRule::SystemDll,
            BindRule::Stub,
            BindRule::PassthroughUnavailable,
            BindRule::Trap,
        ] {
            assert_eq!(BindRule::parse(rule.as_str()), Some(rule));
        }
        assert_eq!(BindRule::parse("no_such_rule"), None);
        for reason in [
            RefusalReason::PreferredBaseUnavailable,
            RefusalReason::RelocationUnavailable,
            RefusalReason::ImageOverCap,
            RefusalReason::TlsBlockOverCap,
            RefusalReason::UnsupportedLoadConfig,
            RefusalReason::UnsupportedImage,
            RefusalReason::PrefixChanged,
            RefusalReason::MappingFailed,
            RefusalReason::BindingFailed,
        ] {
            assert_eq!(RefusalReason::parse(reason.as_str()), Some(reason));
        }
        assert_eq!(RefusalReason::parse("no_such_reason"), None);

        assert_eq!(ImportId::new(7).get(), 7);
    }

    #[test]
    fn the_stdout_sink_is_a_static_sink_with_no_state() {
        let sink: &'static dyn EventSink = &StdoutSink;

        assert_eq!(std::mem::size_of_val(sink), 0);
    }
}
