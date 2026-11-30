//! The v2 launch manifest and the fold from wire evidence to a run outcome.
//!
//! The host writes the manifest as newline-delimited JSON on its own pipe: one `ManifestFrame::Session` first,
//! zero or more `ManifestFrame::Bound` rows, then exactly one terminal `ManifestFrame::Mapped` or
//! `ManifestFrame::Refused`. The stream is bounded at every level — 64 KiB per frame, 64 MiB of wire, 262,144 import
//! rows and 64 MiB of retained evidence — and the decoder keeps the evidence it saw before a fault so the report can
//! still say what was known. The host's sink applies the same cumulative wire measure before it writes a frame, so a
//! stream that reaches this decoder is one the sender already kept inside the cap.
//!
//! [`fold_outcome`] is pure: it joins the decoded manifest, the runtime snapshot and the process status the parent
//! observed on its own, and labels the run as a confirmed return, a confirmed trap, a refusal, a parent timeout, an
//! unconfirmed exit or protocol damage. A status code alone never confirms a trap or a return.

use std::io::{BufRead, BufReader, Read};
use std::mem::size_of;

use serde_json::{Map, Value};

use emax_loader::ExitCode;
use emax_loader::events::{
    BindRule, ImportId, MAX_DLL_BYTES, MAX_FRAME_BYTES, MAX_IMPORT_NAME_BYTES, MAX_IMPORT_ROWS,
    MAX_RETAINED_BYTES, MAX_WIRE_BYTES, RefusalReason, WIRE_VERSION,
};
use emax_loader::exit::{RuntimeSnapshot, TerminalKind, TerminalRecord};

/// The persisted run schema this fold's report is promoted to in Task 6.
pub const RUN_REPORT_SCHEMA_VERSION: u32 = 2;

/// The status a parent timeout returns: a reserved host code, so it can never be mistaken for a title's own return.
pub const TIMEOUT_EXIT_CODE: u32 = 0xE0A0_0004;

impl RunOutcome {
    /// The persisted token for this outcome. The report keeps tokens, never free text.
    pub fn token(self) -> &'static str {
        match self {
            Self::Returned { .. } => "returned",
            Self::Trapped { .. } => "trapped",
            Self::Refused { .. } => "refused",
            Self::TimedOut => "timed_out",
            Self::UnconfirmedExit { .. } => "unconfirmed_exit",
            Self::UnknownExit => "unknown_exit",
            Self::ProtocolDamage { .. } => "protocol_damage",
        }
    }

    /// The status the launcher itself returns for this outcome. A confirmed outcome returns the status the parent
    /// observed and the fold verified; a timeout returns its reserved code; everything unconfirmed is a launcher-side
    /// failure and returns `1`. The observed code stays in the report either way.
    pub fn launcher_status(self, observed: Option<u32>) -> u32 {
        match self {
            Self::Returned { .. } | Self::Trapped { .. } | Self::Refused { .. } => {
                observed.unwrap_or(1)
            }
            Self::TimedOut => TIMEOUT_EXIT_CODE,
            Self::UnconfirmedExit { .. } | Self::UnknownExit | Self::ProtocolDamage { .. } => 1,
        }
    }

    /// The refusal token, when the host refused startup before any title code.
    pub fn refusal(self) -> Option<&'static str> {
        match self {
            Self::Refused { reason } => Some(reason.as_str()),
            _ => None,
        }
    }
}

impl DamageReason {
    /// The persisted token for this reason.
    pub fn token(self) -> &'static str {
        match self {
            Self::ManifestFault => "manifest_fault",
            Self::MissingTerminalFrame => "missing_terminal_frame",
            Self::MissingSnapshot => "missing_snapshot",
            Self::SnapshotTooShort => "snapshot_too_short",
            Self::UnknownTerminalKind => "unknown_terminal_kind",
            Self::TerminalOutOfRange => "terminal_out_of_range",
            Self::TerminalRuleMismatch => "terminal_rule_mismatch",
            Self::ReturnStatusMismatch => "return_status_mismatch",
            Self::TrapStatusMismatch => "trap_status_mismatch",
            Self::RefusalStatusMismatch => "refusal_status_mismatch",
            Self::RefusalWithRuntimeEvidence => "refusal_with_runtime_evidence",
            Self::InconsistentMapping => "inconsistent_mapping",
        }
    }
}

/// The persisted token for which terminal path won.
pub fn terminal_kind_token(kind: emax_loader::exit::TerminalKind) -> &'static str {
    use emax_loader::exit::TerminalKind;
    match kind {
        TerminalKind::EntryReturn => "entry_return",
        TerminalKind::UnresolvedImport => "unresolved_import",
        TerminalKind::StubPanic => "stub_panic",
    }
}

/// What the decoder keeps from one manifest stream: the evidence it accepted and, when the stream is damaged, one
/// bounded reason. Evidence before a fault is retained so a report can still say how far startup got.
#[derive(Debug, Default)]
pub struct ManifestDecode {
    version: Option<u32>,
    rows: Vec<ManifestRow>,
    outcome: Option<ManifestOutcome>,
    fault: Option<ManifestFault>,
    frames: u32,
    wire_bytes: u64,
    retained_strings: usize,
}

impl ManifestDecode {
    /// The schema version the stream declared.
    pub fn version(&self) -> Option<u32> {
        self.version
    }

    /// The bound rows accepted, in manifest order.
    pub fn rows(&self) -> &[ManifestRow] {
        &self.rows
    }

    /// The terminal frame, when one was accepted.
    pub fn outcome(&self) -> Option<&ManifestOutcome> {
        self.outcome.as_ref()
    }

    /// The one reason the stream is not a complete manifest.
    pub fn fault(&self) -> Option<&ManifestFault> {
        self.fault.as_ref()
    }

    /// Frames accepted, including the session frame.
    pub fn frames(&self) -> u32 {
        self.frames
    }

    /// Bytes read from the stream, including newlines.
    pub fn wire_bytes(&self) -> u64 {
        self.wire_bytes
    }

    /// Bytes the retained evidence is charged against [`MAX_RETAINED_BYTES`]. The charge is the row vector's whole
    /// reserved capacity plus the retained strings, so it is the capacity the decoder actually holds, not a lower
    /// bound on it.
    pub fn retained_bytes(&self) -> u64 {
        self.retained_charge() as u64
    }

    /// The allocated capacity the retained evidence holds: the row vector's capacity plus every retained string's
    /// capacity. This recomputes [`Self::retained_bytes`] from the rows themselves, so a test can compare them.
    pub fn retained_capacity(&self) -> u64 {
        let rows = self
            .rows
            .capacity()
            .saturating_mul(size_of::<ManifestRow>());
        let strings: usize = self
            .rows
            .iter()
            .map(|row| row.dll.capacity().saturating_add(row.import.capacity()))
            .sum();
        rows.saturating_add(strings) as u64
    }

    fn retained_charge(&self) -> usize {
        self.rows
            .capacity()
            .saturating_mul(size_of::<ManifestRow>())
            .saturating_add(self.retained_strings)
    }

    /// True when the stream declared one version, decoded within every cap and ended with a terminal frame and its
    /// newline.
    pub fn is_complete(&self) -> bool {
        self.fault.is_none() && self.outcome.is_some() && self.version.is_some()
    }
}

/// One import the host bound, at its zero-based manifest index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestRow {
    pub id: ImportId,
    pub dll: String,
    pub import: String,
    pub rule: BindRule,
}

/// The one terminal manifest frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestOutcome {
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

/// Why a manifest stream is not a complete, trustworthy startup manifest. Each variant is a fixed reason with only
/// numeric context, so a diagnostic never echoes input text and stays short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestFault {
    /// The reader itself failed.
    Io,
    /// A frame is over the 64 KiB cap.
    OversizedFrame,
    /// The stream is over the 64 MiB wire cap.
    OversizedWire,
    /// The retained evidence is over its 64 MiB cap.
    RetainedBudget,
    /// A newline-terminated frame is not the expected JSON object.
    MalformedFrame,
    /// The stream ends in the middle of a frame.
    TruncatedFrame,
    /// The last frame is complete but has no newline: the manifest was not finished.
    MissingFinalNewline,
    /// The stream ended cleanly with no `Mapped` or `Refused` frame.
    MissingTerminal,
    /// A frame precedes the `Session` frame.
    FrameBeforeSession,
    /// More than one `Session` frame.
    DuplicateSession,
    /// A frame follows the terminal frame.
    FrameAfterTerminal,
    /// The declared schema version is not the supported one.
    UnknownVersion { version: u32 },
    /// A row's rule token is not in the fixed vocabulary.
    UnknownRule,
    /// The refusal reason token is not in the fixed vocabulary.
    UnknownRefusal,
    /// A string field is over its byte cap.
    StringTooLong { field: &'static str },
    /// More than 262,144 rows.
    ImportLimit,
    /// The row repeats an id already used.
    DuplicateImport { id: u32 },
    /// The row's id is not the next manifest index.
    OutOfOrderImport { expected: u32, found: u32 },
    /// The terminal frame's import count is not the number of rows before it.
    CountMismatch { declared: u32, rows: u32 },
    /// The relocated flag disagrees with whether the bases differ.
    InconsistentMapping,
}

impl std::fmt::Display for ManifestFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io => f.write_str("the manifest reader failed"),
            Self::OversizedFrame => f.write_str("a manifest frame is over the 64 KiB cap"),
            Self::OversizedWire => f.write_str("the manifest is over the 64 MiB wire cap"),
            Self::RetainedBudget => f.write_str("the retained manifest is over the 64 MiB cap"),
            Self::MalformedFrame => f.write_str("a manifest frame is not the expected object"),
            Self::TruncatedFrame => f.write_str("the manifest ends inside a frame"),
            Self::MissingFinalNewline => f.write_str("the final manifest frame has no newline"),
            Self::MissingTerminal => {
                f.write_str("the manifest has no final Mapped or Refused frame")
            }
            Self::FrameBeforeSession => f.write_str("a manifest frame precedes Session"),
            Self::DuplicateSession => f.write_str("the manifest has more than one Session frame"),
            Self::FrameAfterTerminal => f.write_str("a manifest frame follows the final frame"),
            Self::UnknownVersion { version } => {
                write!(f, "the manifest schema version {version} is unknown")
            }
            Self::UnknownRule => f.write_str("a manifest row has an unknown rule token"),
            Self::UnknownRefusal => f.write_str("the refusal has an unknown reason token"),
            Self::StringTooLong { field } => {
                write!(f, "a manifest {field} is over its byte cap")
            }
            Self::ImportLimit => f.write_str("the manifest is over the 262,144 import row cap"),
            Self::DuplicateImport { id } => write!(f, "the manifest repeats import id {id}"),
            Self::OutOfOrderImport { expected, found } => {
                write!(
                    f,
                    "the manifest expected import id {expected} but got {found}"
                )
            }
            Self::CountMismatch { declared, rows } => {
                write!(
                    f,
                    "the final frame declares {declared} imports but {rows} rows precede it"
                )
            }
            Self::InconsistentMapping => {
                f.write_str("the relocated flag disagrees with the final frame's bases")
            }
        }
    }
}

impl std::error::Error for ManifestFault {}

/// Rows are reserved in blocks of this many, so the vector's capacity stays within one block of its length instead of
/// doubling to twice the retained rows. The reserved capacity, not just the used rows, is charged against
/// [`MAX_RETAINED_BYTES`].
const ROW_BLOCK: usize = 4096;

/// Decodes a v2 startup manifest under fixed caps.
///
/// The decoder stops at the first fault, keeping every row, frame count and terminal frame it accepted before it. It
/// never echoes input text into [`ManifestDecode::fault`], and the retained evidence is charged against
/// [`MAX_RETAINED_BYTES`] before a row is pushed.
pub fn decode_manifest<R: Read>(reader: R) -> ManifestDecode {
    let mut decoder = ManifestDecoder {
        reader: BufReader::new(reader),
        decode: ManifestDecode::default(),
    };
    decoder.run();
    decoder.decode
}

struct ManifestDecoder<R> {
    reader: BufReader<R>,
    decode: ManifestDecode,
}

impl<R: Read> ManifestDecoder<R> {
    fn run(&mut self) {
        loop {
            match self.read_line() {
                Ok(Some((line, terminated))) => {
                    if let Err(fault) = self.ingest(&line, terminated) {
                        self.decode.fault = Some(fault);
                        return;
                    }
                }
                Ok(None) => {
                    if self.decode.outcome.is_none() {
                        self.decode.fault = Some(ManifestFault::MissingTerminal);
                    }
                    return;
                }
                Err(fault) => {
                    self.decode.fault = Some(fault);
                    return;
                }
            }
        }
    }

    /// One newline-delimited frame, plus whether the newline was present. A non-empty tail at EOF is returned once,
    /// with `false`, so it can still be kept as evidence.
    fn read_line(&mut self) -> Result<Option<(Vec<u8>, bool)>, ManifestFault> {
        let mut line = Vec::new();
        loop {
            let (consumed, terminated, eof) = {
                let available = self.reader.fill_buf().map_err(|_| ManifestFault::Io)?;
                if available.is_empty() {
                    (0, false, true)
                } else {
                    let newline = available.iter().position(|byte| *byte == b'\n');
                    let take = newline.unwrap_or(available.len());
                    let consumed = newline.map_or(available.len(), |index| index + 1);
                    if line.len() + take > MAX_FRAME_BYTES {
                        return Err(ManifestFault::OversizedFrame);
                    }
                    line.extend_from_slice(&available[..take]);
                    (consumed, newline.is_some(), false)
                }
            };
            if consumed > 0 {
                // The bytes are charged in the iteration that read them, including the unterminated tail, before
                // either the frame or the EOF is returned.
                self.decode.wire_bytes = self.decode.wire_bytes.saturating_add(consumed as u64);
                if self.decode.wire_bytes > MAX_WIRE_BYTES {
                    return Err(ManifestFault::OversizedWire);
                }
                self.reader.consume(consumed);
            }
            if eof {
                return if line.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some((line, false)))
                };
            }
            if terminated {
                return Ok(Some((line, true)));
            }
        }
    }

    /// Parses one frame and applies it. An unterminated final frame is applied first, so its evidence survives the
    /// newline fault.
    fn ingest(&mut self, line: &[u8], terminated: bool) -> Result<(), ManifestFault> {
        let fault = if terminated {
            ManifestFault::MalformedFrame
        } else {
            ManifestFault::TruncatedFrame
        };
        let text = std::str::from_utf8(line).map_err(|_| fault)?;
        let value: Value = serde_json::from_str(text).map_err(|_| fault)?;
        self.ingest_frame(&value)?;
        self.decode.frames = self.decode.frames.saturating_add(1);
        if terminated {
            Ok(())
        } else {
            Err(ManifestFault::MissingFinalNewline)
        }
    }

    fn ingest_frame(&mut self, value: &Value) -> Result<(), ManifestFault> {
        let object = value.as_object().ok_or(ManifestFault::MalformedFrame)?;
        let tag = object
            .get("frame")
            .and_then(Value::as_str)
            .ok_or(ManifestFault::MalformedFrame)?;
        if self.decode.outcome.is_some() {
            return Err(ManifestFault::FrameAfterTerminal);
        }
        if self.decode.version.is_none() && tag != "session" {
            return Err(ManifestFault::FrameBeforeSession);
        }
        match tag {
            "session" => self.session_frame(object),
            "bound" => self.bound_frame(object),
            "mapped" => self.mapped_frame(object),
            "refused" => self.refused_frame(object),
            _ => Err(ManifestFault::MalformedFrame),
        }
    }

    fn session_frame(&mut self, object: &Map<String, Value>) -> Result<(), ManifestFault> {
        exact_keys(object, &["frame", "version"])?;
        let version = u32_field(object, "version")?;
        if self.decode.version.is_some() {
            return Err(ManifestFault::DuplicateSession);
        }
        if version != WIRE_VERSION {
            return Err(ManifestFault::UnknownVersion { version });
        }
        self.decode.version = Some(version);
        Ok(())
    }

    fn bound_frame(&mut self, object: &Map<String, Value>) -> Result<(), ManifestFault> {
        exact_keys(object, &["frame", "id", "dll", "import", "rule"])?;
        let id = ImportId::new(u32_field(object, "id")?);
        let dll = string_field(object, "dll")?;
        let import = string_field(object, "import")?;
        let rule =
            BindRule::parse(string_field(object, "rule")?).ok_or(ManifestFault::UnknownRule)?;
        if dll.len() > MAX_DLL_BYTES {
            return Err(ManifestFault::StringTooLong { field: "dll" });
        }
        if import.len() > MAX_IMPORT_NAME_BYTES {
            return Err(ManifestFault::StringTooLong { field: "import" });
        }
        let next = u32::try_from(self.decode.rows.len()).map_err(|_| ManifestFault::ImportLimit)?;
        if id.get() != next {
            return Err(if id.get() < next {
                ManifestFault::DuplicateImport { id: id.get() }
            } else {
                ManifestFault::OutOfOrderImport {
                    expected: next,
                    found: id.get(),
                }
            });
        }
        if self.decode.rows.len() >= MAX_IMPORT_ROWS {
            return Err(ManifestFault::ImportLimit);
        }
        let row = ManifestRow {
            id,
            dll: dll.to_owned(),
            import: import.to_owned(),
            rule,
        };
        if self.decode.rows.len() == self.decode.rows.capacity() {
            let additional = (MAX_IMPORT_ROWS - self.decode.rows.len()).min(ROW_BLOCK);
            self.decode
                .rows
                .try_reserve_exact(additional)
                .map_err(|_| ManifestFault::RetainedBudget)?;
        }
        let retained = self
            .decode
            .retained_strings
            .saturating_add(row.dll.capacity())
            .saturating_add(row.import.capacity())
            .saturating_add(
                self.decode
                    .rows
                    .capacity()
                    .saturating_mul(size_of::<ManifestRow>()),
            );
        if retained > MAX_RETAINED_BYTES {
            return Err(ManifestFault::RetainedBudget);
        }
        self.decode.retained_strings = self
            .decode
            .retained_strings
            .saturating_add(row.dll.capacity())
            .saturating_add(row.import.capacity());
        self.decode.rows.push(row);
        Ok(())
    }

    fn mapped_frame(&mut self, object: &Map<String, Value>) -> Result<(), ManifestFault> {
        exact_keys(
            object,
            &[
                "frame",
                "preferred_base",
                "actual_base",
                "relocated",
                "import_count",
            ],
        )?;
        let preferred_base = u64_field(object, "preferred_base")?;
        let actual_base = u64_field(object, "actual_base")?;
        let relocated = bool_field(object, "relocated")?;
        let import_count = u32_field(object, "import_count")?;
        if relocated != (preferred_base != actual_base) {
            return Err(ManifestFault::InconsistentMapping);
        }
        if import_count as usize > MAX_IMPORT_ROWS {
            return Err(ManifestFault::ImportLimit);
        }
        let rows = u32::try_from(self.decode.rows.len()).map_err(|_| ManifestFault::ImportLimit)?;
        if import_count != rows {
            return Err(ManifestFault::CountMismatch {
                declared: import_count,
                rows,
            });
        }
        self.decode.outcome = Some(ManifestOutcome::Mapped {
            preferred_base,
            actual_base,
            relocated,
            import_count,
        });
        Ok(())
    }

    fn refused_frame(&mut self, object: &Map<String, Value>) -> Result<(), ManifestFault> {
        exact_keys(object, &["frame", "reason"])?;
        let reason = RefusalReason::parse(string_field(object, "reason")?)
            .ok_or(ManifestFault::UnknownRefusal)?;
        self.decode.outcome = Some(ManifestOutcome::Refused { reason });
        Ok(())
    }
}

/// The frame's object must hold exactly the keys the frame defines: an unknown or missing field is a new schema, not
/// something to ignore.
fn exact_keys(object: &Map<String, Value>, keys: &[&str]) -> Result<(), ManifestFault> {
    if object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key)) {
        Ok(())
    } else {
        Err(ManifestFault::MalformedFrame)
    }
}

fn string_field<'a>(object: &'a Map<String, Value>, key: &str) -> Result<&'a str, ManifestFault> {
    object
        .get(key)
        .and_then(Value::as_str)
        .ok_or(ManifestFault::MalformedFrame)
}

fn u64_field(object: &Map<String, Value>, key: &str) -> Result<u64, ManifestFault> {
    object
        .get(key)
        .and_then(Value::as_u64)
        .ok_or(ManifestFault::MalformedFrame)
}

fn u32_field(object: &Map<String, Value>, key: &str) -> Result<u32, ManifestFault> {
    u32::try_from(u64_field(object, key)?).map_err(|_| ManifestFault::MalformedFrame)
}

fn bool_field(object: &Map<String, Value>, key: &str) -> Result<bool, ManifestFault> {
    object
        .get(key)
        .and_then(Value::as_bool)
        .ok_or(ManifestFault::MalformedFrame)
}

/// What the parent observed about the child process on its own. This is the evidence a terminal word is checked
/// against; the word alone never confirms a return or a trap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildStatus {
    /// The parent observed the process end with this code.
    Exited { code: u32 },
    /// The parent's deadline expired and it ended the child; the code is present when it could be observed.
    TimedOut { code: Option<u32> },
    /// The parent could not observe a status.
    Unobserved,
}

/// The folded v2 run report. Task 6 persists this as run schema version 2 with the title identity added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReportV2 {
    pub schema_version: u32,
    pub outcome: RunOutcome,
    /// The code the child ended with, when the parent observed one.
    pub child_exit_code: Option<u32>,
    pub timed_out: bool,
    /// The observed code looks like an NTSTATUS exception rather than an ordinary exit.
    pub exception_like_exit: bool,
    /// The manifest was a complete, bounded v2 stream.
    pub protocol_complete: bool,
    /// The one reason it was not.
    pub protocol_fault: Option<ManifestFault>,
    pub startup_frames: u32,
    pub wire_bytes: u64,
    pub retained_bytes: u64,
    pub mapped: Option<MappedImage>,
    /// Every bound import, in manifest order, with its count from the snapshot.
    pub imports: Vec<RunImportRow>,
    pub stub_total: u64,
    /// A counter sat at its maximum (or the total overflowed), so a count may be truncated.
    pub saturation_possible: bool,
    pub terminal: TerminalRecord,
    pub first_trap: Option<TrapReport>,
}

/// The one labelled outcome of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// The terminal entry-return word and the observed status agree.
    Returned { code: u32 },
    /// The terminal trap word, the declared rule and the observed status agree.
    Trapped {
        kind: TerminalKind,
        import: ImportId,
    },
    /// The manifest refused startup and the child ended with a reserved loader code.
    Refused { reason: RefusalReason },
    /// The parent's deadline expired; its observation outranks any terminal word.
    TimedOut,
    /// The child exited but no terminal word confirmed what the exit means.
    UnconfirmedExit { code: u32 },
    /// The child ended and the parent could not interpret or confirm its status: the status was not observed, or it
    /// claims a loader failure or an exception with no terminal word.
    UnknownExit,
    /// The manifest or the evidence contradicts itself.
    ProtocolDamage { reason: DamageReason },
}

/// Why the fold could not label the run as a confirmed outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DamageReason {
    /// The decoder reported a fault; the detail is in [`RunReportV2::protocol_fault`].
    ManifestFault,
    /// A complete manifest with no terminal frame.
    MissingTerminalFrame,
    /// A mapped run with no runtime snapshot.
    MissingSnapshot,
    /// The snapshot holds fewer counters than the manifest rows.
    SnapshotTooShort,
    /// A non-zero terminal word whose kind is not 1, 2 or 3.
    UnknownTerminalKind,
    /// The terminal trap names an import id past the manifest.
    TerminalOutOfRange,
    /// The terminal kind disagrees with the rule the row declared.
    TerminalRuleMismatch,
    /// The entry-return word disagrees with the observed exit code.
    ReturnStatusMismatch,
    /// The trap word disagrees with the observed exit code.
    TrapStatusMismatch,
    /// The refusal frame disagrees with the observed exit code.
    RefusalStatusMismatch,
    /// A refusal manifest also carries a claimed terminal word or a stub count, so startup got past the refusal.
    RefusalWithRuntimeEvidence,
    /// The relocated flag disagrees with the mapped bases.
    InconsistentMapping,
}

/// The mapped image as the terminal frame declared it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedImage {
    pub preferred_base: u64,
    pub actual_base: u64,
    pub relocated: bool,
    pub import_count: u32,
}

/// One manifest row and its acquired call count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunImportRow {
    pub id: ImportId,
    pub dll: String,
    pub import: String,
    pub rule: BindRule,
    pub calls: u64,
}

/// The confirmed first trap, named from the manifest row its payload indexes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrapReport {
    pub kind: TerminalKind,
    pub import: ImportId,
    pub dll: String,
    pub name: String,
}

/// Folds the decoded manifest, the runtime snapshot and the independently observed child status into one report.
///
/// The fold never infers a trap or a return from a status code alone: a return needs the entry-return word to match
/// the observed code, and a trap needs the winning word, the row's declared rule and the reserved status to agree. A
/// parent timeout outranks the terminal word, an unclaimed word leaves the exit unconfirmed, and every contradiction
/// is explicit protocol damage.
pub fn fold_outcome(
    manifest: ManifestDecode,
    snapshot: Option<RuntimeSnapshot>,
    child_status: ChildStatus,
) -> RunReportV2 {
    let protocol_complete = manifest.is_complete();
    let retained_bytes = manifest.retained_bytes();
    let ManifestDecode {
        rows,
        outcome,
        fault,
        frames,
        wire_bytes,
        ..
    } = manifest;

    let mapped = match &outcome {
        Some(ManifestOutcome::Mapped {
            preferred_base,
            actual_base,
            relocated,
            import_count,
        }) => Some(MappedImage {
            preferred_base: *preferred_base,
            actual_base: *actual_base,
            relocated: *relocated,
            import_count: *import_count,
        }),
        _ => None,
    };

    let terminal = snapshot
        .as_ref()
        .map_or(TerminalRecord::Unclaimed, RuntimeSnapshot::terminal);
    let mut saturation_possible = snapshot
        .as_ref()
        .is_some_and(RuntimeSnapshot::possibly_saturated);
    let mut stub_total = 0u64;
    let mut imports = Vec::with_capacity(rows.len());
    for (index, row) in rows.into_iter().enumerate() {
        let calls = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.counts().get(index))
            .copied()
            .unwrap_or(0);
        // A stub total covers the two stub classes the binder installs: a returning stub and a stub standing in for
        // an unavailable passthrough. A count on any other rule is kept in the row but not summed here.
        if matches!(row.rule, BindRule::Stub | BindRule::PassthroughUnavailable) {
            stub_total = stub_total.saturating_add(calls);
            if stub_total == u64::MAX {
                saturation_possible = true;
            }
        }
        imports.push(RunImportRow {
            id: row.id,
            dll: row.dll,
            import: row.import,
            rule: row.rule,
            calls,
        });
    }

    let observed = match child_status {
        ChildStatus::Exited { code } => Some(code),
        ChildStatus::TimedOut { code } => code,
        ChildStatus::Unobserved => None,
    };
    let timed_out = matches!(child_status, ChildStatus::TimedOut { .. });
    let exception_like_exit = observed.is_some_and(is_exception_like);

    let outcome = if timed_out {
        RunOutcome::TimedOut
    } else if fault.is_some() {
        RunOutcome::ProtocolDamage {
            reason: DamageReason::ManifestFault,
        }
    } else if !protocol_complete {
        RunOutcome::ProtocolDamage {
            reason: DamageReason::MissingTerminalFrame,
        }
    } else if mapped
        .as_ref()
        .is_some_and(|mapped| mapped.relocated != (mapped.preferred_base != mapped.actual_base))
    {
        RunOutcome::ProtocolDamage {
            reason: DamageReason::InconsistentMapping,
        }
    } else if matches!(&outcome, Some(ManifestOutcome::Refused { .. }))
        && snapshot.as_ref().is_some_and(has_runtime_evidence)
    {
        // A refusal happens before any title code; a claimed terminal word or a stub count means something ran.
        RunOutcome::ProtocolDamage {
            reason: DamageReason::RefusalWithRuntimeEvidence,
        }
    } else {
        decide(
            &outcome,
            snapshot.as_ref(),
            terminal,
            child_status,
            &imports,
        )
    };

    let first_trap = match &outcome {
        RunOutcome::Trapped { kind, import } => imports.get(import.index()).map(|row| TrapReport {
            kind: *kind,
            import: *import,
            dll: row.dll.clone(),
            name: row.import.clone(),
        }),
        _ => None,
    };

    RunReportV2 {
        schema_version: RUN_REPORT_SCHEMA_VERSION,
        outcome,
        child_exit_code: observed,
        timed_out,
        exception_like_exit,
        protocol_complete,
        protocol_fault: fault,
        startup_frames: frames,
        wire_bytes,
        retained_bytes,
        mapped,
        imports,
        stub_total,
        saturation_possible,
        terminal,
        first_trap,
    }
}

/// The terminal-frame decision, once the manifest is known complete and internally consistent.
fn decide(
    manifest_outcome: &Option<ManifestOutcome>,
    snapshot: Option<&RuntimeSnapshot>,
    terminal: TerminalRecord,
    child_status: ChildStatus,
    imports: &[RunImportRow],
) -> RunOutcome {
    match manifest_outcome {
        Some(ManifestOutcome::Refused { reason }) => match child_status {
            // A refusal is a pre-native failure, so its own deliberate status is the loader-failure code and no
            // other reserved code. A trap, argument or timeout code under a refusal frame is a contradiction.
            ChildStatus::Exited { code } if code == ExitCode::LoaderFailed as u32 => {
                RunOutcome::Refused { reason: *reason }
            }
            ChildStatus::Exited { .. } => RunOutcome::ProtocolDamage {
                reason: DamageReason::RefusalStatusMismatch,
            },
            ChildStatus::TimedOut { .. } | ChildStatus::Unobserved => RunOutcome::UnknownExit,
        },
        Some(ManifestOutcome::Mapped { .. }) => match snapshot {
            None => RunOutcome::ProtocolDamage {
                reason: DamageReason::MissingSnapshot,
            },
            Some(snapshot) if snapshot.counts().len() < imports.len() => {
                RunOutcome::ProtocolDamage {
                    reason: DamageReason::SnapshotTooShort,
                }
            }
            Some(_) => match child_status {
                ChildStatus::Exited { code } => decide_terminal(terminal, code, imports),
                ChildStatus::TimedOut { .. } | ChildStatus::Unobserved => RunOutcome::UnknownExit,
            },
        },
        None => RunOutcome::ProtocolDamage {
            reason: DamageReason::MissingTerminalFrame,
        },
    }
}

/// Classifies the winning terminal word against the frozen manifest and the observed status.
fn decide_terminal(terminal: TerminalRecord, code: u32, imports: &[RunImportRow]) -> RunOutcome {
    let word = match terminal {
        TerminalRecord::Unclaimed => {
            return if is_loader_code(code) || is_exception_like(code) {
                RunOutcome::UnknownExit
            } else {
                RunOutcome::UnconfirmedExit { code }
            };
        }
        TerminalRecord::Unknown { .. } => {
            return RunOutcome::ProtocolDamage {
                reason: DamageReason::UnknownTerminalKind,
            };
        }
        TerminalRecord::Claimed(word) => word,
    };
    let kind = word.kind();
    if kind == TerminalKind::EntryReturn {
        return if word.payload() == code {
            RunOutcome::Returned { code }
        } else {
            RunOutcome::ProtocolDamage {
                reason: DamageReason::ReturnStatusMismatch,
            }
        };
    }
    let Some(row) = imports.get(word.payload() as usize) else {
        return RunOutcome::ProtocolDamage {
            reason: DamageReason::TerminalOutOfRange,
        };
    };
    let rule_matches = match kind {
        TerminalKind::UnresolvedImport => row.rule == BindRule::Trap,
        // Both stub classes can panic: a returning stub and the stub the binder installs when a passthrough system
        // DLL or symbol is unavailable.
        TerminalKind::StubPanic => {
            matches!(row.rule, BindRule::Stub | BindRule::PassthroughUnavailable)
        }
        TerminalKind::EntryReturn => false,
    };
    if !rule_matches {
        return RunOutcome::ProtocolDamage {
            reason: DamageReason::TerminalRuleMismatch,
        };
    }
    let status_matches = match kind {
        TerminalKind::UnresolvedImport => code == ExitCode::UnresolvedImport as u32,
        TerminalKind::StubPanic => code == ExitCode::LoaderFailed as u32,
        TerminalKind::EntryReturn => false,
    };
    if !status_matches {
        return RunOutcome::ProtocolDamage {
            reason: DamageReason::TrapStatusMismatch,
        };
    }
    RunOutcome::Trapped {
        kind,
        import: ImportId::new(word.payload()),
    }
}

/// True when the snapshot shows that a terminal path or a stub ran, which a pre-native refusal cannot have done.
fn has_runtime_evidence(snapshot: &RuntimeSnapshot) -> bool {
    snapshot.terminal() != TerminalRecord::Unclaimed
        || snapshot.counts().iter().any(|count| *count != 0)
}

/// The child ended with a code in the host's own reserved block (`0xE0A0_xxxx`), so it is never a title's result.
fn is_loader_code(code: u32) -> bool {
    code & 0xFFFF_0000 == 0xE0A0_0000
}

/// An NTSTATUS-shaped code: the severity bits are set, so the code is a warning or an exception rather than an
/// ordinary title return. The host's own reserved block is not exception-like even though it also has the bits set.
fn is_exception_like(code: u32) -> bool {
    code & 0xC000_0000 != 0 && !is_loader_code(code)
}

#[cfg(test)]
mod tests {
    use std::io::{self, BufReader, Read};
    use std::mem::size_of;

    use emax_loader::ExitCode;
    use emax_loader::events::{
        BindRule, ImportId, MAX_DLL_BYTES, MAX_FRAME_BYTES, MAX_IMPORT_NAME_BYTES, MAX_IMPORT_ROWS,
        MAX_RETAINED_BYTES, MAX_WIRE_BYTES, ManifestFrame, RefusalReason, WIRE_VERSION,
    };
    use emax_loader::exit::{RuntimeSnapshot, TerminalKind, TerminalRecord, TerminalWord};

    use super::*;

    fn frame_line(frame: &ManifestFrame) -> String {
        frame.to_json_line().expect("a valid frame encodes")
    }

    fn stream(frames: &[ManifestFrame]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for frame in frames {
            bytes.extend_from_slice(frame_line(frame).as_bytes());
            bytes.push(b'\n');
        }
        bytes
    }

    fn session() -> ManifestFrame {
        ManifestFrame::Session {
            version: WIRE_VERSION,
        }
    }

    fn bound(id: u32, dll: &str, import: &str, rule: BindRule) -> ManifestFrame {
        ManifestFrame::Bound {
            id: ImportId::new(id),
            dll: dll.to_owned(),
            import: import.to_owned(),
            rule,
        }
    }

    fn mapped(import_count: u32) -> ManifestFrame {
        ManifestFrame::Mapped {
            preferred_base: 0x1_4000_0000,
            actual_base: 0x1_4000_0000,
            relocated: false,
            import_count,
        }
    }

    /// Session, three rows (one `hle`, one `trap`, one `stub`) and a matching `Mapped`.
    fn valid_manifest() -> Vec<u8> {
        stream(&[
            session(),
            bound(0, "kernelx.dll", "VirtualAlloc", BindRule::Hle),
            bound(1, "kernelx.dll", "ExitProcess", BindRule::Trap),
            bound(2, "xgameruntime.dll", "XTaskQueueCreate", BindRule::Stub),
            mapped(3),
        ])
    }

    fn snapshot(terminal: Option<(TerminalKind, u32)>, counts: Vec<u64>) -> RuntimeSnapshot {
        let terminal = match terminal {
            Some((kind, payload)) => TerminalRecord::Claimed(TerminalWord::new(kind, payload)),
            None => TerminalRecord::Unclaimed,
        };
        RuntimeSnapshot::new(terminal, counts).expect("the snapshot fits the manifest")
    }

    /// A reader that yields a session frame and then endless 40 KiB `bound` frames with increasing ids. Each frame is
    /// under the frame cap, so the decoder stops on the cumulative wire cap, not on a frame.
    #[derive(Default)]
    struct PaddedManifest {
        next_id: u32,
        session_sent: bool,
        buffer: Vec<u8>,
        position: usize,
    }

    impl Read for PaddedManifest {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.position == self.buffer.len() {
                self.buffer.clear();
                self.position = 0;
                if self.session_sent {
                    let padding = " ".repeat(40 * 1024);
                    let id = self.next_id;
                    self.next_id = self.next_id.saturating_add(1);
                    self.buffer.extend_from_slice(
                        format!(
                            "{padding}{{\"frame\":\"bound\",\"id\":{id},\"dll\":\"k\",\"import\":\"f\",\"rule\":\"stub\"}}\n"
                        )
                        .as_bytes(),
                    );
                } else {
                    self.session_sent = true;
                    self.buffer
                        .extend_from_slice(frame_line(&session()).as_bytes());
                    self.buffer.push(b'\n');
                }
            }
            let count = out.len().min(self.buffer.len() - self.position);
            out[..count].copy_from_slice(&self.buffer[self.position..self.position + count]);
            self.position += count;
            Ok(count)
        }
    }

    /// A reader that yields a session frame and then endless small `bound` frames with increasing ids, so the row
    /// cap is reached before the wire cap.
    #[derive(Default)]
    struct RowFlood {
        next_id: u32,
        session_sent: bool,
        buffer: Vec<u8>,
        position: usize,
    }

    impl Read for RowFlood {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.position == self.buffer.len() {
                self.buffer.clear();
                self.position = 0;
                if self.session_sent {
                    let id = self.next_id;
                    self.next_id = self.next_id.saturating_add(1);
                    self.buffer.extend_from_slice(
                        format!(
                            "{{\"frame\":\"bound\",\"id\":{id},\"dll\":\"k\",\"import\":\"f\",\"rule\":\"stub\"}}\n"
                        )
                        .as_bytes(),
                    );
                } else {
                    self.session_sent = true;
                    self.buffer
                        .extend_from_slice(frame_line(&session()).as_bytes());
                    self.buffer.push(b'\n');
                }
            }
            let count = out.len().min(self.buffer.len() - self.position);
            out[..count].copy_from_slice(&self.buffer[self.position..self.position + count]);
            self.position += count;
            Ok(count)
        }
    }

    fn short(fault: &ManifestFault) -> String {
        let text = fault.to_string();
        assert!(text.len() <= 200, "{text:?} is not a bounded diagnostic");
        text
    }

    #[test]
    fn manifest_limits_and_order_are_enforced() {
        assert_eq!(WIRE_VERSION, 2);
        assert_eq!(MAX_FRAME_BYTES, 64 * 1024);
        assert_eq!(MAX_WIRE_BYTES, 64 * 1024 * 1024);
        assert_eq!(MAX_RETAINED_BYTES, 64 * 1024 * 1024);
        assert_eq!(MAX_IMPORT_ROWS, 262_144);
        assert_eq!(MAX_DLL_BYTES, 4096);
        assert_eq!(MAX_IMPORT_NAME_BYTES, 4096);

        let bytes = valid_manifest();
        let decoded = decode_manifest(&bytes[..]);
        assert!(decoded.is_complete(), "{:?}", decoded.fault());
        assert_eq!(decoded.version(), Some(WIRE_VERSION));
        assert_eq!(decoded.frames(), 5);
        assert_eq!(decoded.rows().len(), 3);
        assert_eq!(decoded.rows()[1].id, ImportId::new(1));
        assert_eq!(decoded.rows()[1].rule, BindRule::Trap);
        assert_eq!(decoded.wire_bytes(), bytes.len() as u64);
        assert!(decoded.retained_bytes() <= MAX_RETAINED_BYTES as u64);
        assert!(decoded.retained_capacity() <= MAX_RETAINED_BYTES as u64);

        // An import id is its zero-based manifest index: a repeat leaves no place for it.
        let duplicate = stream(&[
            session(),
            bound(0, "k.dll", "a", BindRule::Stub),
            bound(0, "k.dll", "b", BindRule::Stub),
            mapped(2),
        ]);
        let decoded = decode_manifest(&duplicate[..]);
        assert_eq!(
            decoded.fault(),
            Some(&ManifestFault::DuplicateImport { id: 0 })
        );
        assert_eq!(
            decoded.rows().len(),
            1,
            "the evidence before the fault is kept"
        );

        // An id that skips ahead is not a manifest index either.
        let gap = stream(&[
            session(),
            bound(0, "k.dll", "a", BindRule::Stub),
            bound(2, "k.dll", "c", BindRule::Stub),
            mapped(3),
        ]);
        let decoded = decode_manifest(&gap[..]);
        assert_eq!(
            decoded.fault(),
            Some(&ManifestFault::OutOfOrderImport {
                expected: 1,
                found: 2
            })
        );

        // The terminal frame must count exactly the rows before it: the bind manifest is frozen.
        let mismatch = stream(&[
            session(),
            bound(0, "k.dll", "a", BindRule::Stub),
            bound(1, "k.dll", "b", BindRule::Stub),
            mapped(3),
        ]);
        let decoded = decode_manifest(&mismatch[..]);
        assert_eq!(
            decoded.fault(),
            Some(&ManifestFault::CountMismatch {
                declared: 3,
                rows: 2
            })
        );
        assert_eq!(decoded.rows().len(), 2);

        // The version comes first, once.
        let late = stream(&[bound(0, "k.dll", "a", BindRule::Stub), session()]);
        assert_eq!(
            decode_manifest(&late[..]).fault(),
            Some(&ManifestFault::FrameBeforeSession)
        );
        let twice = stream(&[session(), session()]);
        assert_eq!(
            decode_manifest(&twice[..]).fault(),
            Some(&ManifestFault::DuplicateSession)
        );

        // No frame follows the terminal one: the manifest was finished before native code.
        let after = stream(&[session(), mapped(0), bound(0, "k.dll", "a", BindRule::Stub)]);
        assert_eq!(
            decode_manifest(&after[..]).fault(),
            Some(&ManifestFault::FrameAfterTerminal)
        );

        // A clean EOF without a terminal frame is a manifest that never finished.
        let missing = stream(&[session(), bound(0, "k.dll", "a", BindRule::Stub)]);
        let decoded = decode_manifest(&missing[..]);
        assert_eq!(decoded.fault(), Some(&ManifestFault::MissingTerminal));
        assert!(decoded.outcome().is_none());

        // A terminal frame without its newline was not finished either, even though the frame itself is evidence.
        let mut no_newline = valid_manifest();
        assert_eq!(no_newline.pop(), Some(b'\n'));
        let decoded = decode_manifest(&no_newline[..]);
        assert_eq!(decoded.fault(), Some(&ManifestFault::MissingFinalNewline));
        assert!(matches!(
            decoded.outcome(),
            Some(ManifestOutcome::Mapped { .. })
        ));
        assert!(!decoded.is_complete());

        // Bytes that are not a whole frame are a truncation, not a malformed frame; the tail's bytes are charged.
        let mut truncated = stream(&[session()]);
        truncated.extend_from_slice(b"{\"frame\":\"boun");
        let decoded = decode_manifest(&truncated[..]);
        assert_eq!(decoded.fault(), Some(&ManifestFault::TruncatedFrame));
        assert_eq!(decoded.wire_bytes(), truncated.len() as u64);

        // Strings are capped per field, before they are retained.
        let long_import = format!(
            "{{\"frame\":\"bound\",\"id\":0,\"dll\":\"k.dll\",\"import\":\"{}\",\"rule\":\"stub\"}}\n",
            "a".repeat(MAX_IMPORT_NAME_BYTES + 1)
        );
        let stream = format!("{}\n{long_import}", frame_line(&session()));
        assert_eq!(
            decode_manifest(stream.as_bytes()).fault(),
            Some(&ManifestFault::StringTooLong { field: "import" })
        );
        let long_dll = format!(
            "{{\"frame\":\"bound\",\"id\":0,\"dll\":\"{}\",\"import\":\"f\",\"rule\":\"stub\"}}\n",
            "a".repeat(MAX_DLL_BYTES + 1)
        );
        let stream = format!("{}\n{long_dll}", frame_line(&session()));
        assert_eq!(
            decode_manifest(stream.as_bytes()).fault(),
            Some(&ManifestFault::StringTooLong { field: "dll" })
        );

        // An unknown schema version is refused before any frame is interpreted under it.
        let unknown = b"{\"frame\":\"session\",\"version\":3}\n";
        assert_eq!(
            decode_manifest(&unknown[..]).fault(),
            Some(&ManifestFault::UnknownVersion { version: 3 })
        );

        // A frame over 64 KiB is refused without being parsed.
        let mut oversized = vec![b' '; MAX_FRAME_BYTES + 1];
        oversized.push(b'\n');
        assert_eq!(
            decode_manifest(&oversized[..]).fault(),
            Some(&ManifestFault::OversizedFrame)
        );

        // A stream over 64 MiB is refused even when every frame is valid and small.
        let decoded = decode_manifest(PaddedManifest::default());
        assert_eq!(decoded.fault(), Some(&ManifestFault::OversizedWire));
        assert!(decoded.wire_bytes() <= MAX_WIRE_BYTES + MAX_FRAME_BYTES as u64);

        // Rows are capped at 262,144 across the manifest; retained evidence stays under its own cap.
        let decoded = decode_manifest(RowFlood::default());
        assert_eq!(decoded.fault(), Some(&ManifestFault::ImportLimit));
        assert_eq!(decoded.rows().len(), MAX_IMPORT_ROWS);
        assert!(decoded.retained_bytes() <= MAX_RETAINED_BYTES as u64);
        assert!(decoded.retained_capacity() <= MAX_RETAINED_BYTES as u64);
        assert!(decoded.wire_bytes() <= MAX_WIRE_BYTES);

        // The retained charge is the reserved capacity, so the two measurements agree.
        assert_eq!(decoded.retained_bytes(), decoded.retained_capacity());

        // Every diagnostic this decoder produces is short and carries no input text.
        for fault in [
            ManifestFault::DuplicateImport { id: u32::MAX },
            ManifestFault::OutOfOrderImport {
                expected: u32::MAX,
                found: u32::MAX,
            },
            ManifestFault::CountMismatch {
                declared: u32::MAX,
                rows: u32::MAX,
            },
            ManifestFault::UnknownVersion { version: u32::MAX },
            ManifestFault::StringTooLong { field: "import" },
            ManifestFault::ImportLimit,
            ManifestFault::OversizedFrame,
            ManifestFault::OversizedWire,
            ManifestFault::MissingFinalNewline,
            ManifestFault::MissingTerminal,
        ] {
            let _ = short(&fault);
        }
    }

    #[test]
    fn manifest_retained_budget_rejects_a_row_over_the_cap() {
        // The wire cap normally trips first, so pin the retained arithmetic at its exact boundary. The row struct's
        // reserved block is charged up front; the strings are charged as they are retained.
        let block = ROW_BLOCK * size_of::<ManifestRow>();
        let decode = ManifestDecode {
            version: Some(WIRE_VERSION),
            retained_strings: MAX_RETAINED_BYTES - block - 2,
            ..ManifestDecode::default()
        };
        let mut decoder = ManifestDecoder {
            reader: BufReader::new(io::empty()),
            decode,
        };
        let row = |id: u32| -> String {
            format!(r#"{{"frame":"bound","id":{id},"dll":"a","import":"b","rule":"stub"}}"#)
        };
        let first: serde_json::Value = serde_json::from_str(&row(0)).expect("the frame parses");
        assert_eq!(
            decoder.bound_frame(first.as_object().expect("the frame is an object")),
            Ok(())
        );
        assert_eq!(decoder.decode.retained_bytes(), MAX_RETAINED_BYTES as u64);

        let second: serde_json::Value = serde_json::from_str(&row(1)).expect("the frame parses");
        assert_eq!(
            decoder.bound_frame(second.as_object().expect("the frame is an object")),
            Err(ManifestFault::RetainedBudget)
        );
        assert_eq!(decoder.decode.rows().len(), 1);
        assert!(decoder.decode.retained_bytes() <= MAX_RETAINED_BYTES as u64);
    }

    #[test]
    fn a_wire_budget_refusal_keeps_the_rows_that_fit() {
        // What the host writes when its own wire budget stops the stream: the rows accepted so far, then one bounded
        // refusal in the terminal slot. The fold must report the refusal and keep the partial import evidence.
        let truncated = stream(&[
            session(),
            bound(0, "a.dll", "First", BindRule::Stub),
            ManifestFrame::Refused {
                reason: RefusalReason::ManifestOverBudget,
            },
        ]);

        let decoded = decode_manifest(&truncated[..]);
        assert!(decoded.is_complete(), "{:?}", decoded.fault());
        let report = fold_outcome(
            decoded,
            Some(snapshot(None, vec![0])),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );

        assert_eq!(
            report.outcome,
            RunOutcome::Refused {
                reason: RefusalReason::ManifestOverBudget
            }
        );
        assert_eq!(report.outcome.refusal(), Some("manifest_over_budget"));
        assert_eq!(report.imports.len(), 1, "the row that fit is reported");
        assert_eq!(report.imports[0].dll, "a.dll");
        assert!(report.protocol_complete);
    }

    #[test]
    fn an_overlay_mount_refusal_decodes_as_a_complete_mapped_false_refusal() {
        // The host's overlay-unavailable refusal is an ordinary `Refused` terminal frame: the normal fold decodes its
        // token without any new wire rule, and the report says startup never mapped the image.
        let refused = stream(&[
            session(),
            ManifestFrame::Refused {
                reason: RefusalReason::OverlayUnavailable,
            },
        ]);

        let report = fold_outcome(
            decode_manifest(&refused[..]),
            None,
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );

        assert_eq!(
            report.outcome,
            RunOutcome::Refused {
                reason: RefusalReason::OverlayUnavailable
            }
        );
        assert_eq!(report.outcome.refusal(), Some("overlay_unavailable"));
        assert!(report.protocol_complete, "the refusal stream is complete");
        assert!(
            report.mapped.is_none(),
            "no title image was mapped before the refusal"
        );
        assert!(report.imports.is_empty());
    }

    #[test]
    fn terminal_record_requires_matching_status_and_declared_rule() {
        // No terminal word: the process exiting is not a confirmed return.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(None, vec![0, 0, 0])),
            ChildStatus::Exited { code: 0x45 },
        );
        assert_eq!(report.outcome, RunOutcome::UnconfirmedExit { code: 0x45 });
        assert_eq!(report.child_exit_code, Some(0x45));
        assert_eq!(report.terminal, TerminalRecord::Unclaimed);

        // A loader code or an exception-like status with no terminal word is an unknown exit, not a title result.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(None, vec![0, 0, 0])),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(report.outcome, RunOutcome::UnknownExit);
        assert!(!report.exception_like_exit);
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(None, vec![0, 0, 0])),
            ChildStatus::Exited { code: 0xC000_0005 },
        );
        assert_eq!(report.outcome, RunOutcome::UnknownExit);
        assert!(report.exception_like_exit, "the exception bits are kept");

        // An unobserved status cannot confirm anything either.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(None, vec![0, 0, 0])),
            ChildStatus::Unobserved,
        );
        assert_eq!(report.outcome, RunOutcome::UnknownExit);
        assert_eq!(report.child_exit_code, None);

        // An import id past the frozen manifest is not a trap.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(
                Some((TerminalKind::UnresolvedImport, 9)),
                vec![0, 0, 0],
            )),
            ChildStatus::Exited {
                code: ExitCode::UnresolvedImport as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::TerminalOutOfRange
            }
        );

        // An unresolved import is confirmed only when the manifest declared it a trap and the status is the trap code.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(
                Some((TerminalKind::UnresolvedImport, 1)),
                vec![0, 0, 0],
            )),
            ChildStatus::Exited {
                code: ExitCode::UnresolvedImport as u32,
            },
        );
        match &report.outcome {
            RunOutcome::Trapped {
                kind: TerminalKind::UnresolvedImport,
                import,
            } => assert_eq!(*import, ImportId::new(1)),
            other => panic!("expected a confirmed unresolved import, got {other:?}"),
        }
        assert_eq!(
            report.first_trap.as_ref().map(|trap| trap.name.as_str()),
            Some("ExitProcess")
        );

        // The same word with the panic status is a conflict, not a trap.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(
                Some((TerminalKind::UnresolvedImport, 1)),
                vec![0, 0, 0],
            )),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::TrapStatusMismatch
            }
        );

        // A stub panic is confirmed by a stub rule and the loader-failure status.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(Some((TerminalKind::StubPanic, 2)), vec![0, 0, 7])),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::Trapped {
                kind: TerminalKind::StubPanic,
                import: ImportId::new(2)
            }
        );
        assert_eq!(report.imports[2].calls, 7);

        // A passthrough-unavailable import is bound as a stub, so its panic is a confirmed trap too.
        let passthrough = stream(&[
            session(),
            bound(
                0,
                "xgameruntime.dll",
                "XTaskQueueCreate",
                BindRule::PassthroughUnavailable,
            ),
            mapped(1),
        ]);
        let report = fold_outcome(
            decode_manifest(&passthrough[..]),
            Some(snapshot(Some((TerminalKind::StubPanic, 0)), vec![7])),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::Trapped {
                kind: TerminalKind::StubPanic,
                import: ImportId::new(0)
            }
        );
        assert_eq!(
            report.first_trap.as_ref().map(|trap| trap.name.as_str()),
            Some("XTaskQueueCreate")
        );

        // Only the two stub classes feed the stub total: a count on another rule stays in its row.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(Some((TerminalKind::StubPanic, 2)), vec![5, 0, 7])),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(report.imports[0].calls, 5);
        assert_eq!(
            report.stub_total, 7,
            "the hle row's count is not a stub call"
        );

        // Two stub counters that sum past u64::MAX saturate the total and are flagged as possibly truncated.
        let two_stubs = stream(&[
            session(),
            bound(0, "k.dll", "a", BindRule::Stub),
            bound(1, "k.dll", "b", BindRule::PassthroughUnavailable),
            mapped(2),
        ]);
        let report = fold_outcome(
            decode_manifest(&two_stubs[..]),
            Some(snapshot(
                Some((TerminalKind::StubPanic, 0)),
                vec![u64::MAX - 1, 5],
            )),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(report.stub_total, u64::MAX);
        assert!(report.saturation_possible);

        // Unresolved and panic are not interchangeable.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(Some((TerminalKind::StubPanic, 2)), vec![0, 0, 0])),
            ChildStatus::Exited {
                code: ExitCode::UnresolvedImport as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::TrapStatusMismatch
            }
        );

        // A declared rule that disagrees with the terminal kind is a conflict.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(
                Some((TerminalKind::UnresolvedImport, 2)),
                vec![0, 0, 0],
            )),
            ChildStatus::Exited {
                code: ExitCode::UnresolvedImport as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::TerminalRuleMismatch
            }
        );
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(Some((TerminalKind::StubPanic, 1)), vec![0, 0, 0])),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::TerminalRuleMismatch
            }
        );

        // A terminal tag outside 1..=3 is damage, never a trap.
        let bad_tag =
            RuntimeSnapshot::new(TerminalRecord::from_raw(0xDEAD_0000_0000), vec![0, 0, 0])
                .expect("the snapshot fits");
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(bad_tag),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::UnknownTerminalKind
            }
        );

        // A confirmed return, including code zero, needs the word and the status to agree.
        for code in [0, 0x45] {
            let report = fold_outcome(
                decode_manifest(&valid_manifest()[..]),
                Some(snapshot(
                    Some((TerminalKind::EntryReturn, code)),
                    vec![0, 0, 0],
                )),
                ChildStatus::Exited { code },
            );
            assert_eq!(report.outcome, RunOutcome::Returned { code });
        }
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(
                Some((TerminalKind::EntryReturn, 0)),
                vec![0, 0, 0],
            )),
            ChildStatus::Exited { code: 0x45 },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::ReturnStatusMismatch
            }
        );

        // A refusal is a refusal only when the child ended with the loader-failure code. Any other reserved code
        // means another path ran, so the two observations contradict each other.
        let refused = decode_manifest(
            &stream(&[
                session(),
                ManifestFrame::Refused {
                    reason: RefusalReason::PreferredBaseUnavailable,
                },
            ])[..],
        );
        let report = fold_outcome(
            refused,
            None,
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::Refused {
                reason: RefusalReason::PreferredBaseUnavailable
            }
        );
        for conflicting in [
            0x45,
            ExitCode::UnresolvedImport as u32,
            ExitCode::BadArguments as u32,
            0xE0A0_0004,
        ] {
            let refused = decode_manifest(
                &stream(&[
                    session(),
                    ManifestFrame::Refused {
                        reason: RefusalReason::ImageOverCap,
                    },
                ])[..],
            );
            let report = fold_outcome(refused, None, ChildStatus::Exited { code: conflicting });
            assert_eq!(
                report.outcome,
                RunOutcome::ProtocolDamage {
                    reason: DamageReason::RefusalStatusMismatch
                },
                "{conflicting:#010x}"
            );
        }

        // An unobserved status cannot confirm a refusal.
        let refused = decode_manifest(
            &stream(&[
                session(),
                ManifestFrame::Refused {
                    reason: RefusalReason::ImageOverCap,
                },
            ])[..],
        );
        let report = fold_outcome(refused, None, ChildStatus::Unobserved);
        assert_eq!(report.outcome, RunOutcome::UnknownExit);
        assert_eq!(report.child_exit_code, None);

        // A refusal that also carries a claimed terminal word or a stub count got past the refusal.
        let refused = decode_manifest(
            &stream(&[
                session(),
                ManifestFrame::Refused {
                    reason: RefusalReason::ImageOverCap,
                },
            ])[..],
        );
        let report = fold_outcome(
            refused,
            Some(snapshot(Some((TerminalKind::EntryReturn, 0)), vec![0])),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::RefusalWithRuntimeEvidence
            }
        );
        let refused = decode_manifest(
            &stream(&[
                session(),
                ManifestFrame::Refused {
                    reason: RefusalReason::ImageOverCap,
                },
            ])[..],
        );
        let report = fold_outcome(
            refused,
            Some(snapshot(None, vec![1])),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::RefusalWithRuntimeEvidence
            }
        );

        // The parent's own deadline outranks a terminal word the host wrote, and the observed code is kept.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(
                Some((TerminalKind::EntryReturn, 0)),
                vec![0, 0, 0],
            )),
            ChildStatus::TimedOut { code: None },
        );
        assert_eq!(report.outcome, RunOutcome::TimedOut);
        assert!(report.timed_out);
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(
                Some((TerminalKind::EntryReturn, 0)),
                vec![0, 0, 0],
            )),
            ChildStatus::TimedOut {
                code: Some(0xE0A0_0004),
            },
        );
        assert_eq!(report.outcome, RunOutcome::TimedOut);
        assert_eq!(report.child_exit_code, Some(0xE0A0_0004));

        // The relocation flag is the base comparison, in the decoder and in the fold.
        let inconsistent_mapping = b"{\"frame\":\"session\",\"version\":2}\n{\"frame\":\"mapped\",\"preferred_base\":4096,\"actual_base\":4096,\"relocated\":true,\"import_count\":0}\n";
        assert_eq!(
            decode_manifest(&inconsistent_mapping[..]).fault(),
            Some(&ManifestFault::InconsistentMapping)
        );
        let mut damaged = decode_manifest(&valid_manifest()[..]);
        damaged.outcome = Some(ManifestOutcome::Mapped {
            preferred_base: 4096,
            actual_base: 4096,
            relocated: true,
            import_count: 3,
        });
        let report = fold_outcome(
            damaged,
            Some(snapshot(
                Some((TerminalKind::EntryReturn, 0)),
                vec![0, 0, 0],
            )),
            ChildStatus::Exited { code: 0 },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::InconsistentMapping
            }
        );

        // A run that mapped but has no snapshot is a launcher failure, not a return, even when the status was not
        // observed either: the snapshot is checked before the status is interpreted.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            None,
            ChildStatus::Exited { code: 0 },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::MissingSnapshot
            }
        );
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            None,
            ChildStatus::Unobserved,
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::MissingSnapshot
            }
        );

        // A mapped run with an observed snapshot but no status is an unknown exit.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(None, vec![0, 0, 0])),
            ChildStatus::Unobserved,
        );
        assert_eq!(report.outcome, RunOutcome::UnknownExit);

        // A snapshot that covers fewer rows than the frozen manifest is too short to report counts.
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(snapshot(Some((TerminalKind::EntryReturn, 0)), vec![0, 0])),
            ChildStatus::Exited { code: 0 },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::SnapshotTooShort
            }
        );

        // Counts are read from the snapshot; a counter at its maximum may have been truncated.
        let saturated = snapshot(Some((TerminalKind::StubPanic, 2)), vec![0, 0, u64::MAX]);
        let report = fold_outcome(
            decode_manifest(&valid_manifest()[..]),
            Some(saturated),
            ChildStatus::Exited {
                code: ExitCode::LoaderFailed as u32,
            },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::Trapped {
                kind: TerminalKind::StubPanic,
                import: ImportId::new(2)
            }
        );
        assert!(report.saturation_possible);
        assert_eq!(report.stub_total, u64::MAX);
        assert_eq!(report.imports[2].calls, u64::MAX);
        assert_eq!(report.imports[0].calls, 0);
        assert!(report.protocol_complete);
        assert_eq!(report.startup_frames, 5);

        // Protocol damage is explicit and keeps the partial evidence.
        let incomplete =
            decode_manifest(&stream(&[session(), bound(0, "k.dll", "a", BindRule::Stub)])[..]);
        let report = fold_outcome(
            incomplete,
            Some(snapshot(None, vec![])),
            ChildStatus::Exited { code: 0x45 },
        );
        assert_eq!(
            report.outcome,
            RunOutcome::ProtocolDamage {
                reason: DamageReason::ManifestFault
            }
        );
        assert!(!report.protocol_complete);
        assert_eq!(report.imports.len(), 1);
        assert_eq!(report.imports[0].id, ImportId::new(0));
    }
}
