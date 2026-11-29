//! The host's event stream: one JSON object per line, plus where the lines go.
//!
//! The launcher folds these lines into `run-report.json`, so the shape here is a schema: the `event` tag is the
//! variant name in snake case, and the field names are fixed. Strings are escaped by hand, because `emax-loader` does
//! not depend on `serde` and A1 adds no dependency for five event types.
//!
//! The same module carries the two ways a run ends: the legacy `ExitProcess` after a diagnostic, and the fatal
//! [`terminate_without_detach`], which writes nothing and runs no DLL detach.

use std::io::Write;

use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

use crate::exit::{ExitCode, RuntimeCounters, TerminalKind, TerminalRecord, TerminalWord};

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
/// The cap on the whole manifest stream, including newlines. The host's sink charges each frame against it before the
/// bytes are written, so the decoder's own check can only ever confirm a stream the sender already kept inside.
pub const MAX_WIRE_BYTES: u64 = 64 * 1024 * 1024;
/// The cap on what a decoder may retain as evidence from one stream.
pub const MAX_RETAINED_BYTES: usize = 64 * 1024 * 1024;
/// The cap on import rows across a manifest, matching the PE import parser's combined entry cap.
pub const MAX_IMPORT_ROWS: usize = 262_144;
/// The cap on a DLL name in a manifest row, matching the PE import parser's name cap.
pub const MAX_DLL_BYTES: usize = 4096;
/// The cap on an import name in a manifest row, matching the PE import parser's name cap.
pub const MAX_IMPORT_NAME_BYTES: usize = 4096;
/// The cap on what the binder retains for one manifest plan: the frozen rows, the plan entries, and the two name
/// copies each row's stub or trap thunk would hold. [`MAX_IMPORT_ROWS`] says nothing about this: the same row count
/// can retain far past this cap when the DLL and import names are long, which is why the binder charges the names
/// before it clones one.
pub const MAX_BIND_RETAINED_BYTES: usize = 64 * 1024 * 1024;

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
    /// The startup manifest could not be published whole inside the wire budget, so the host refused before any title
    /// code rather than run behind evidence the launcher would reject.
    ManifestOverBudget,
    /// The boot opted into an overlay and the mount, or the publication of its file hooks, failed before any title
    /// code.
    OverlayUnavailable,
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
            Self::ManifestOverBudget => "manifest_over_budget",
            Self::OverlayUnavailable => "overlay_unavailable",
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
            "manifest_over_budget" => Some(Self::ManifestOverBudget),
            "overlay_unavailable" => Some(Self::OverlayUnavailable),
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

/// One row of the frozen bind manifest: the import at its zero-based manifest index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEntry {
    pub id: ImportId,
    pub dll: String,
    pub import: String,
    pub rule: BindRule,
}

impl ManifestEntry {
    /// This row as the wire frame the host writes.
    pub fn frame(&self) -> ManifestFrame {
        ManifestFrame::Bound {
            id: self.id,
            dll: self.dll.clone(),
            import: self.import.clone(),
            rule: self.rule,
        }
    }
}

/// The bind manifest after it was numbered and frozen.
///
/// Only the binder can build one ([`ManifestBuilder`] is crate-private) and every accessor borrows, so a later stage
/// can publish the final `Mapped` frame knowing the rows and their count cannot change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenManifest {
    entries: Vec<ManifestEntry>,
}

impl FrozenManifest {
    /// Every row, in wire order.
    pub fn entries(&self) -> &[ManifestEntry] {
        &self.entries
    }

    /// The row at its manifest index.
    pub fn entry(&self, id: ImportId) -> Option<&ManifestEntry> {
        self.entries.get(id.index())
    }

    /// The row count the final `Mapped` frame must declare.
    pub fn import_count(&self) -> u32 {
        u32::try_from(self.entries.len()).unwrap_or(u32::MAX)
    }

    /// The `Bound` frames in manifest order.
    pub fn frames(&self) -> impl Iterator<Item = ManifestFrame> + '_ {
        self.entries.iter().map(ManifestEntry::frame)
    }
}

/// Builds the manifest while the binder decides rows. The binder owns the only instance; [`Self::freeze`] consumes it,
/// so no unfrozen row set can reach the wire.
#[derive(Debug, Default)]
pub(crate) struct ManifestBuilder {
    entries: Vec<ManifestEntry>,
}

impl ManifestBuilder {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A builder that reserves room for `rows` in one fallible allocation, so the plan's retained charge is the rows
    /// it actually holds rather than a doubling vector's slack.
    pub(crate) fn with_capacity(rows: usize) -> Result<Self, std::collections::TryReserveError> {
        let mut entries = Vec::new();
        entries.try_reserve_exact(rows)?;
        Ok(Self { entries })
    }

    /// Appends one row at the next zero-based index and returns that id. `None` when the combined row cap is reached,
    /// which the binder's own cap check makes a defensive case rather than a live one.
    pub(crate) fn push(&mut self, dll: String, import: String, rule: BindRule) -> Option<ImportId> {
        if self.entries.len() >= MAX_IMPORT_ROWS {
            return None;
        }
        let id = ImportId::new(u32::try_from(self.entries.len()).ok()?);
        self.entries.push(ManifestEntry {
            id,
            dll,
            import,
            rule,
        });
        Some(id)
    }

    /// Freezes the rows. The manifest is read-only from here on.
    pub(crate) fn freeze(self) -> FrozenManifest {
        FrozenManifest {
            entries: self.entries,
        }
    }
}

/// The runtime telemetry attached to a bind: the fixed counter bank and terminal word, or nothing for the legacy
/// stdout host.
///
/// With a bank attached, a stub invocation is one saturating counter update and the thunk emits no event, allocation or
/// I/O. Without one, [`Self::record_call`] is a no-op and the thunk's legacy `stub_called` event is unchanged.
/// [`Self::publish_terminal`] is the one first-writer claim: competing paths all leave with the winner's status.
#[derive(Debug, Clone, Copy, Default)]
pub struct Telemetry {
    counters: Option<RuntimeCounters<'static>>,
}

impl Telemetry {
    /// No fixed mapping: the legacy stdout host.
    pub const fn detached() -> Self {
        Self { counters: None }
    }

    /// Attaches the host's fixed counter bank. The bank is the process-lifetime mapping every thunk can reach.
    pub fn attach(counters: RuntimeCounters<'static>) -> Self {
        Self {
            counters: Some(counters),
        }
    }

    /// True when stub calls are counted instead of reported one event per call.
    pub fn is_attached(&self) -> bool {
        self.counters.is_some()
    }

    /// Counts one stub invocation of `id` and returns the new count; `None` when detached. No allocation, no
    /// formatting, no I/O.
    pub fn record_call(&self, id: ImportId) -> Option<u64> {
        self.counters?.bump(id)
    }

    /// Claims the single terminal word for `kind` and returns the exit status the host must use: its own status when
    /// the claim wins, otherwise the status of the path that already won. Detached, it returns the path's own status
    /// without claiming, which is the legacy host's behavior.
    pub fn publish_terminal(&self, kind: TerminalKind, payload: u32) -> u32 {
        let own = terminal_status(kind, payload);
        let Some(counters) = self.counters else {
            return own;
        };
        if counters.claim(kind, payload) {
            return own;
        }
        match counters.terminal() {
            TerminalRecord::Claimed(winner) => terminal_status(winner.kind(), winner.payload()),
            TerminalRecord::Unclaimed | TerminalRecord::Unknown { .. } => own,
        }
    }

    /// The kind of the terminal word a path has claimed, or `None` when nothing has claimed it or this host has no
    /// bank. A read only: the claim itself stays [`Self::publish_terminal`]'s, so a caller can tell which path won
    /// without touching the mapping.
    pub fn claimed_kind(&self) -> Option<TerminalKind> {
        self.counters?.terminal().claimed().map(TerminalWord::kind)
    }
}

/// The process status one terminal kind implies.
fn terminal_status(kind: TerminalKind, payload: u32) -> u32 {
    match kind {
        TerminalKind::EntryReturn => payload,
        TerminalKind::UnresolvedImport => ExitCode::UnresolvedImport as u32,
        TerminalKind::StubPanic => ExitCode::LoaderFailed as u32,
    }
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

/// Ends the process with `status` without writing a diagnostic and without running any DLL detach.
///
/// `ExitProcess` gives every loaded module its `DLL_PROCESS_DETACH` notification, and a fatal trap or stub panic
/// usually runs inside a TLS callback, where the loader lock is held: a detach notification there is the hang this
/// path exists to avoid. The caller has already claimed the terminal word, so the parent still reads the run's
/// outcome from the snapshot after the process is confirmed gone; there is nothing left to report.
///
/// A refused termination cannot be reported — the terminal word has no error vocabulary — and `ExitProcess` would
/// run exactly the detach this path must skip, so the fallback is [`std::process::abort`], which ends every thread
/// without notifications as well.
pub(crate) fn terminate_without_detach(status: u32) -> ! {
    // SAFETY: `GetCurrentProcess` returns this process's own pseudo-handle, which carries full access to it, and
    // `TerminateProcess` accepts any exit code. A pseudo-handle must not be closed, and this never closes it.
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), status) };
    // `TerminateProcess` against this process does not return once it succeeds; reaching here means no termination
    // happened, and returning into the title after a fatal trap is the one thing this path must never do.
    std::process::abort()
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
    use std::sync::atomic::AtomicU64;

    use super::*;

    use crate::exit::{
        ExitCode, RuntimeCounters, SNAPSHOT_WORDS, TerminalKind, TerminalRecord, TerminalWord,
    };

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
            RefusalReason::ManifestOverBudget,
            RefusalReason::OverlayUnavailable,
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

    fn bank() -> RuntimeCounters<'static> {
        let words: &'static [AtomicU64] = Box::leak(
            (0..SNAPSHOT_WORDS)
                .map(|_| AtomicU64::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        RuntimeCounters::new(words).expect("the fixed mapping")
    }

    #[test]
    fn telemetry_counts_stub_calls_only_when_attached() {
        let counters = bank();
        let telemetry = Telemetry::attach(counters);

        assert!(telemetry.is_attached());
        assert_eq!(telemetry.record_call(ImportId::new(7)), Some(1));
        assert_eq!(telemetry.record_call(ImportId::new(7)), Some(2));
        assert_eq!(counters.count(ImportId::new(7)), Some(2));
        assert_eq!(counters.count(ImportId::new(8)), Some(0));
        assert_eq!(
            counters.terminal(),
            TerminalRecord::Unclaimed,
            "a call is not a terminal event"
        );

        let legacy = Telemetry::detached();
        assert!(!legacy.is_attached());
        assert_eq!(legacy.record_call(ImportId::new(7)), None);
    }

    #[test]
    fn a_terminal_claim_names_its_kind_and_payload() {
        for (kind, payload, status) in [
            (TerminalKind::EntryReturn, 0, 0),
            (TerminalKind::EntryReturn, 0x45, 0x45),
            (
                TerminalKind::UnresolvedImport,
                7,
                ExitCode::UnresolvedImport as u32,
            ),
            (TerminalKind::StubPanic, 9, ExitCode::LoaderFailed as u32),
        ] {
            let counters = bank();
            let telemetry = Telemetry::attach(counters);

            assert_eq!(telemetry.publish_terminal(kind, payload), status);
            assert_eq!(
                counters.terminal(),
                TerminalRecord::Claimed(TerminalWord::new(kind, payload))
            );
        }

        // The detached host returns the path's own status and claims nothing.
        assert_eq!(
            Telemetry::detached().publish_terminal(TerminalKind::UnresolvedImport, 7),
            ExitCode::UnresolvedImport as u32
        );
        assert_eq!(
            Telemetry::detached().publish_terminal(TerminalKind::EntryReturn, 0x45),
            0x45
        );
    }

    #[test]
    fn the_claimed_kind_names_the_path_that_won_and_nothing_before_it() {
        let counters = bank();
        let telemetry = Telemetry::attach(counters);
        assert_eq!(
            telemetry.claimed_kind(),
            None,
            "nothing has claimed the word yet"
        );

        assert!(counters.claim(TerminalKind::StubPanic, 9));
        assert_eq!(telemetry.claimed_kind(), Some(TerminalKind::StubPanic));

        // A later claim loses and leaves what the read reports unchanged.
        telemetry.publish_terminal(TerminalKind::EntryReturn, 0x45);
        assert_eq!(
            telemetry.claimed_kind(),
            Some(TerminalKind::StubPanic),
            "the read names the winner, not the last caller"
        );

        assert_eq!(
            Telemetry::detached().claimed_kind(),
            None,
            "the detached host has no terminal word"
        );
    }

    #[test]
    fn terminal_claims_have_one_winner_under_contention() {
        use std::collections::BTreeSet;

        let counters = bank();
        let telemetry = Telemetry::attach(counters);
        let claims = [
            (TerminalKind::EntryReturn, 0),
            (TerminalKind::UnresolvedImport, 3),
            (TerminalKind::StubPanic, 9),
        ];
        let statuses = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..12)
                .map(|index| {
                    let (kind, payload) = claims[index % claims.len()];
                    scope.spawn(move || telemetry.publish_terminal(kind, payload))
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("a claim thread did not panic"))
                .collect::<Vec<u32>>()
        });

        let distinct: BTreeSet<u32> = statuses.iter().copied().collect();
        assert_eq!(
            distinct.len(),
            1,
            "every competing path exits with the winner's status: {statuses:?}"
        );
        let TerminalRecord::Claimed(word) = counters.terminal() else {
            panic!("one claim must win: {:?}", counters.terminal());
        };
        let winner = match word.kind() {
            TerminalKind::EntryReturn => word.payload(),
            TerminalKind::UnresolvedImport => ExitCode::UnresolvedImport as u32,
            TerminalKind::StubPanic => ExitCode::LoaderFailed as u32,
        };
        assert_eq!(distinct.first().copied(), Some(winner));
    }

    #[test]
    fn the_manifest_is_numbered_in_order_and_frozen() {
        let mut builder = ManifestBuilder::new();
        assert_eq!(
            builder.push("a.dll".to_owned(), "First".to_owned(), BindRule::Hle),
            Some(ImportId::new(0))
        );
        assert_eq!(
            builder.push("b.dll".to_owned(), "Second".to_owned(), BindRule::Stub),
            Some(ImportId::new(1))
        );
        let manifest = builder.freeze();

        assert_eq!(manifest.import_count(), 2);
        let entries = manifest.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, ImportId::new(0));
        assert_eq!(entries[0].dll, "a.dll");
        assert_eq!(entries[0].import, "First");
        assert_eq!(entries[0].rule, BindRule::Hle);
        assert_eq!(entries[1].id, ImportId::new(1));
        assert_eq!(entries[1].rule, BindRule::Stub);
        assert_eq!(
            manifest
                .entry(ImportId::new(1))
                .map(|entry| entry.import.as_str()),
            Some("Second")
        );
        assert!(manifest.entry(ImportId::new(2)).is_none());

        let frames: Vec<ManifestFrame> = manifest.frames().collect();
        assert_eq!(
            frames,
            [
                ManifestFrame::Bound {
                    id: ImportId::new(0),
                    dll: "a.dll".to_owned(),
                    import: "First".to_owned(),
                    rule: BindRule::Hle,
                },
                ManifestFrame::Bound {
                    id: ImportId::new(1),
                    dll: "b.dll".to_owned(),
                    import: "Second".to_owned(),
                    rule: BindRule::Stub,
                },
            ]
        );
        for frame in frames {
            assert!(frame.to_json_line().is_ok());
        }
    }

    #[test]
    fn the_manifest_builder_stops_at_the_row_cap() {
        let mut builder = ManifestBuilder::new();
        for _ in 0..MAX_IMPORT_ROWS {
            assert!(
                builder
                    .push("d.dll".to_owned(), "f".to_owned(), BindRule::Stub)
                    .is_some()
            );
        }

        assert_eq!(
            builder.push("d.dll".to_owned(), "f".to_owned(), BindRule::Stub),
            None
        );
        assert_eq!(builder.freeze().import_count() as usize, MAX_IMPORT_ROWS);
    }
}
