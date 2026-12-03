//! `emax-launcher summarize`: fold a persisted v2 run report into the bounded, shareable A5 summary.
//!
//! A run report is local evidence: it carries the title's file name, DLL and import strings, the host's diagnostic and
//! the trap text. The summary is the only form intended to leave the machine, so it is built from a fixed vocabulary —
//! the labelled outcome, status bits, numeric counts, counts per fixed bind rule and per fixed platform module bucket.
//! An input DLL string keeps its platform name only when it is exactly one of the fixed labels, compared
//! case-insensitively. Otherwise it is lowercased and must consist only of `[a-z0-9._-]` and end in `.dll`; a name that
//! then starts with one of the fixed public family prefixes (`api-ms-win-core-`, `api-ms-win-crt-`, `api-ms-`,
//! `ext-ms-`, `d3d12`, `vcruntime`, `msvcp`, `ucrtbase` or `concrt`) joins that family bucket by its prefix alone. Every
//! path, lookalike, suffixed or otherwise unknown string is aggregated under `other` and is never written to the
//! summary or to a summary diagnostic. A rule token is parsed only against the fixed vocabulary and is never copied.
//!
//! The reader is capped at [`RUN_REPORT_LIMIT`] (the 64 MiB the CLI also caps a persisted report at) and at
//! [`MAX_IMPORT_ROWS`] import rows. The bounded input is materialized once as a `serde_json::Value` to check the
//! declared schema version and the row budget before the typed decode; the typed [`RunReportWire`] then omits every
//! text field the summary does not use, so the title image name, host diagnostic, import names, trap text and
//! stub-call keys are discarded by that decode and never reach the output. A protocol fault, damage or refusal token
//! is decoded as presence only, so it can withhold a trap's confirmation without its text being retained. Declared
//! and actual counts must agree, the recorded stub total must equal the rows' stub-call sum, and every aggregate uses
//! checked arithmetic, so a damaged report is a typed error rather than a misleading summary. A trap is confirmed
//! only from its explicit id when the declared count and the rows' contiguous zero-based ids frame the row set and
//! the report declares no fault; a partial or contradicted one leaves the summary unverified with no bucket.

use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use emax_loader::ExitCode;
use emax_loader::events::{BindRule, MAX_IMPORT_ROWS};
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cli::{CliError, RUN_REPORT_LIMIT};
use crate::protocol::RUN_REPORT_SCHEMA_VERSION;

/// The summary's own schema version.
pub const SUMMARY_SCHEMA_VERSION: u32 = 2;

/// One labelled run outcome, restricted to the run report's fixed vocabulary. An unrecognised token is `unknown`,
/// never carried through as text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryOutcome {
    Returned,
    Trapped,
    Refused,
    TimedOut,
    UnconfirmedExit,
    UnknownExit,
    ProtocolDamage,
    Unknown,
}

impl SummaryOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Returned => "returned",
            Self::Trapped => "trapped",
            Self::Refused => "refused",
            Self::TimedOut => "timed_out",
            Self::UnconfirmedExit => "unconfirmed_exit",
            Self::UnknownExit => "unknown_exit",
            Self::ProtocolDamage => "protocol_damage",
            Self::Unknown => "unknown",
        }
    }

    fn from_report(token: &str) -> Self {
        match token {
            "returned" => Self::Returned,
            "trapped" => Self::Trapped,
            "refused" => Self::Refused,
            "timed_out" => Self::TimedOut,
            "unconfirmed_exit" => Self::UnconfirmedExit,
            "unknown_exit" => Self::UnknownExit,
            "protocol_damage" => Self::ProtocolDamage,
            _ => Self::Unknown,
        }
    }
}

impl Serialize for SummaryOutcome {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// The fixed kind of the first trap the report carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryTrapKind {
    UnresolvedImport,
    StubPanic,
    Unknown,
}

impl SummaryTrapKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnresolvedImport => "unresolved_import",
            Self::StubPanic => "stub_panic",
            Self::Unknown => "unknown",
        }
    }

    fn from_token(token: &str) -> Self {
        match token {
            "unresolved_import" => Self::UnresolvedImport,
            "stub_panic" => Self::StubPanic,
            _ => Self::Unknown,
        }
    }
}

impl Serialize for SummaryTrapKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// The fixed platform module buckets, in output order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleBucket {
    Kernel32,
    KernelBase,
    KernelX,
    XGameRuntime,
    D3d12X,
    D3d12Xs,
    XAudio2_9,
    ApiSetCore,
    ApiSetCrt,
    ApiSetOther,
    ExtMs,
    D3d12Other,
    MsvcRuntime,
    Other,
}

impl ModuleBucket {
    /// Every bucket, in the summary's stable output order.
    pub const ALL: [Self; 14] = [
        Self::Kernel32,
        Self::KernelBase,
        Self::KernelX,
        Self::XGameRuntime,
        Self::D3d12X,
        Self::D3d12Xs,
        Self::XAudio2_9,
        Self::ApiSetCore,
        Self::ApiSetCrt,
        Self::ApiSetOther,
        Self::ExtMs,
        Self::D3d12Other,
        Self::MsvcRuntime,
        Self::Other,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Kernel32 => "kernel32.dll",
            Self::KernelBase => "kernelbase.dll",
            Self::KernelX => "kernelx.dll",
            Self::XGameRuntime => "xgameruntime.dll",
            Self::D3d12X => "d3d12_x.dll",
            Self::D3d12Xs => "d3d12_xs.dll",
            Self::XAudio2_9 => "xaudio2_9.dll",
            Self::ApiSetCore => "api_set_core",
            Self::ApiSetCrt => "api_set_crt",
            Self::ApiSetOther => "api_set_other",
            Self::ExtMs => "ext_ms",
            Self::D3d12Other => "d3d12_other",
            Self::MsvcRuntime => "msvc_runtime",
            Self::Other => "other",
        }
    }

    /// The bucket for one input DLL label. An exact, whole-label match (case-insensitively) keeps a platform name.
    /// Otherwise the lowercased name must be made only of `[a-z0-9._-]` and end in `.dll`; a fixed family prefix then
    /// selects its family bucket. A path, a suffix, a lookalike or any other string is `other`.
    pub fn classify(dll: &str) -> Self {
        if dll.eq_ignore_ascii_case("kernel32.dll") {
            Self::Kernel32
        } else if dll.eq_ignore_ascii_case("kernelbase.dll") {
            Self::KernelBase
        } else if dll.eq_ignore_ascii_case("kernelx.dll") {
            Self::KernelX
        } else if dll.eq_ignore_ascii_case("xgameruntime.dll") {
            Self::XGameRuntime
        } else if dll.eq_ignore_ascii_case("d3d12_x.dll") {
            Self::D3d12X
        } else if dll.eq_ignore_ascii_case("d3d12_xs.dll") {
            Self::D3d12Xs
        } else if dll.eq_ignore_ascii_case("xaudio2_9.dll") {
            Self::XAudio2_9
        } else {
            let lower = dll.to_ascii_lowercase();
            let family_name = lower.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'_' | b'-')
            });
            if !family_name || !lower.ends_with(".dll") {
                return Self::Other;
            }
            if lower.starts_with("api-ms-win-core-") {
                Self::ApiSetCore
            } else if lower.starts_with("api-ms-win-crt-") {
                Self::ApiSetCrt
            } else if lower.starts_with("api-ms-") {
                Self::ApiSetOther
            } else if lower.starts_with("ext-ms-") {
                Self::ExtMs
            } else if lower.starts_with("d3d12") {
                Self::D3d12Other
            } else if lower.starts_with("vcruntime")
                || lower.starts_with("msvcp")
                || lower.starts_with("ucrtbase")
                || lower.starts_with("concrt")
            {
                Self::MsvcRuntime
            } else {
                Self::Other
            }
        }
    }
}

impl Serialize for ModuleBucket {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Counts for one fixed bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct BucketCounts {
    /// Manifest rows whose DLL fell in this bucket.
    pub imports: u64,
    /// Calls acquired by rows in this bucket whose rule is a stub class.
    pub stub_calls: u64,
}

/// Counts per fixed module bucket, in the summary's stable order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ModuleCounts {
    #[serde(rename = "kernel32.dll")]
    pub kernel32: BucketCounts,
    #[serde(rename = "kernelbase.dll")]
    pub kernelbase: BucketCounts,
    #[serde(rename = "kernelx.dll")]
    pub kernelx: BucketCounts,
    #[serde(rename = "xgameruntime.dll")]
    pub xgameruntime: BucketCounts,
    #[serde(rename = "d3d12_x.dll")]
    pub d3d12_x: BucketCounts,
    #[serde(rename = "d3d12_xs.dll")]
    pub d3d12_xs: BucketCounts,
    #[serde(rename = "xaudio2_9.dll")]
    pub xaudio2_9: BucketCounts,
    #[serde(rename = "api_set_core")]
    pub api_set_core: BucketCounts,
    #[serde(rename = "api_set_crt")]
    pub api_set_crt: BucketCounts,
    #[serde(rename = "api_set_other")]
    pub api_set_other: BucketCounts,
    #[serde(rename = "ext_ms")]
    pub ext_ms: BucketCounts,
    #[serde(rename = "d3d12_other")]
    pub d3d12_other: BucketCounts,
    #[serde(rename = "msvc_runtime")]
    pub msvc_runtime: BucketCounts,
    #[serde(rename = "other")]
    pub other: BucketCounts,
}

impl ModuleCounts {
    pub fn get(&self, bucket: ModuleBucket) -> &BucketCounts {
        match bucket {
            ModuleBucket::Kernel32 => &self.kernel32,
            ModuleBucket::KernelBase => &self.kernelbase,
            ModuleBucket::KernelX => &self.kernelx,
            ModuleBucket::XGameRuntime => &self.xgameruntime,
            ModuleBucket::D3d12X => &self.d3d12_x,
            ModuleBucket::D3d12Xs => &self.d3d12_xs,
            ModuleBucket::XAudio2_9 => &self.xaudio2_9,
            ModuleBucket::ApiSetCore => &self.api_set_core,
            ModuleBucket::ApiSetCrt => &self.api_set_crt,
            ModuleBucket::ApiSetOther => &self.api_set_other,
            ModuleBucket::ExtMs => &self.ext_ms,
            ModuleBucket::D3d12Other => &self.d3d12_other,
            ModuleBucket::MsvcRuntime => &self.msvc_runtime,
            ModuleBucket::Other => &self.other,
        }
    }

    fn get_mut(&mut self, bucket: ModuleBucket) -> &mut BucketCounts {
        match bucket {
            ModuleBucket::Kernel32 => &mut self.kernel32,
            ModuleBucket::KernelBase => &mut self.kernelbase,
            ModuleBucket::KernelX => &mut self.kernelx,
            ModuleBucket::XGameRuntime => &mut self.xgameruntime,
            ModuleBucket::D3d12X => &mut self.d3d12_x,
            ModuleBucket::D3d12Xs => &mut self.d3d12_xs,
            ModuleBucket::XAudio2_9 => &mut self.xaudio2_9,
            ModuleBucket::ApiSetCore => &mut self.api_set_core,
            ModuleBucket::ApiSetCrt => &mut self.api_set_crt,
            ModuleBucket::ApiSetOther => &mut self.api_set_other,
            ModuleBucket::ExtMs => &mut self.ext_ms,
            ModuleBucket::D3d12Other => &mut self.d3d12_other,
            ModuleBucket::MsvcRuntime => &mut self.msvc_runtime,
            ModuleBucket::Other => &mut self.other,
        }
    }
}

/// Import counts per fixed bind rule. A rule token outside the manifest vocabulary is `other`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RuleCounts {
    pub hle: u64,
    pub system_dll: u64,
    pub stub: u64,
    pub passthrough_unavailable: u64,
    pub trap: u64,
    pub other: u64,
}

impl RuleCounts {
    fn add(&mut self, rule: Option<BindRule>) -> Result<(), SummaryError> {
        let count = match rule {
            Some(BindRule::Hle) => &mut self.hle,
            Some(BindRule::SystemDll) => &mut self.system_dll,
            Some(BindRule::Stub) => &mut self.stub,
            Some(BindRule::PassthroughUnavailable) => &mut self.passthrough_unavailable,
            Some(BindRule::Trap) => &mut self.trap,
            None => &mut self.other,
        };
        *count = count.checked_add(1).ok_or(SummaryError::Overflow)?;
        Ok(())
    }
}

/// The bounded, sanitized summary of one run report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct A5Summary {
    /// [`SUMMARY_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The run's labelled outcome, from the fixed vocabulary.
    pub outcome: SummaryOutcome,
    /// The summary itself confirmed the outcome from the report's own bounded evidence.
    pub verified: bool,
    /// The report explicitly marked itself incomplete.
    pub incomplete: bool,
    /// The status the run report says the launcher returned.
    pub exit_code: u32,
    /// The raw child status, when the parent observed one.
    pub child_exit_code: Option<u32>,
    /// The image mapped.
    pub mapped: bool,
    /// The image moved from its preferred base.
    pub relocated: bool,
    /// The startup manifest was complete and within every cap.
    pub protocol_complete: bool,
    /// The parent's deadline expired.
    pub timed_out: bool,
    /// A stub counter (or the stub total) may have saturated, so a count may be truncated.
    pub saturation_possible: bool,
    /// The observed status looked like an NTSTATUS exception.
    pub exception_like_exit: bool,
    /// Bounded manifest rows the report holds.
    pub import_count: u64,
    /// Calls across both stub classes, as the report recorded them.
    pub stub_total: u64,
    /// Trap entries the report holds.
    pub traps: u64,
    /// The fixed kind of the first trap, when the report carries one.
    pub first_trap_kind: Option<SummaryTrapKind>,
    /// The fixed module bucket of the first unresolved trap, only when the summary verified the trap.
    pub first_unresolved: Option<ModuleBucket>,
    /// Import counts per fixed bind rule.
    pub rules: RuleCounts,
    /// Import and stub-call counts per fixed module bucket.
    pub modules: ModuleCounts,
}

impl A5Summary {
    /// One short line built only from the summary's fixed tokens and numbers, for the launcher's stdout.
    pub fn line(&self) -> String {
        let mut line = format!(
            "a5-summary: {} {}, exit {:#010x}, {} imports, {} stub calls, {} traps",
            self.outcome.as_str(),
            if self.verified { "verified" } else { "partial" },
            self.exit_code,
            self.import_count,
            self.stub_total,
            self.traps,
        );
        if let Some(bucket) = self.first_unresolved {
            line.push_str(", first unresolved ");
            line.push_str(bucket.as_str());
        }
        line
    }
}

/// Why a run report could not be summarized. Every payload is a fixed token, a number or an OS error: report content is
/// never carried into a diagnostic. A JSON parse failure keeps only its fixed category and numeric position.
///
/// `Output` keeps the full destination path in its field, but neither `Display` nor `Debug` repeats its directory
/// components: a diagnostic names the file, not where the operator keeps it.
pub enum SummaryError {
    /// Reading the stored report failed.
    Read(io::Error),
    /// The stored report is not the expected JSON.
    Parse(ParseFault),
    /// The report names a schema the summarizer cannot read.
    Schema(SchemaFault),
    /// The stored input crossed [`RUN_REPORT_LIMIT`].
    Oversize { limit: u64 },
    /// Aggregating a count left the `u64` range.
    Overflow,
    /// Writing the summary failed.
    Output { path: PathBuf, source: io::Error },
}

impl fmt::Debug for SummaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(source) => f.debug_tuple("Read").field(source).finish(),
            Self::Parse(fault) => f.debug_tuple("Parse").field(fault).finish(),
            Self::Schema(fault) => f.debug_tuple("Schema").field(fault).finish(),
            Self::Oversize { limit } => f.debug_struct("Oversize").field("limit", limit).finish(),
            Self::Overflow => f.write_str("Overflow"),
            Self::Output { path, source } => f
                .debug_struct("Output")
                .field(
                    "path",
                    &Path::new(path.file_name().unwrap_or(path.as_os_str())),
                )
                .field("source", source)
                .finish(),
        }
    }
}

/// A JSON parse failure reduced to a fixed category and numeric position, so serde's message cannot echo input text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseFault {
    pub kind: ParseKind,
    pub line: usize,
    pub column: usize,
}

/// The fixed category of a JSON parse failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseKind {
    Syntax,
    Data,
    Eof,
    Io,
}

impl ParseKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Syntax => "syntax",
            Self::Data => "data",
            Self::Eof => "eof",
            Self::Io => "io",
        }
    }

    fn from_error(error: &serde_json::Error) -> Self {
        match error.classify() {
            serde_json::error::Category::Io => Self::Io,
            serde_json::error::Category::Syntax => Self::Syntax,
            serde_json::error::Category::Data => Self::Data,
            serde_json::error::Category::Eof => Self::Eof,
        }
    }
}

/// Reduces a serde failure to the fixed category and position the summary may report.
fn parse_fault(error: serde_json::Error) -> SummaryError {
    SummaryError::Parse(ParseFault {
        kind: ParseKind::from_error(&error),
        line: error.line(),
        column: error.column(),
    })
}

/// The fixed reasons a report does not match the supported schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaFault {
    /// No numeric `schema_version` field.
    MissingVersion,
    /// The declared version is not [`RUN_REPORT_SCHEMA_VERSION`].
    UnsupportedVersion { version: u64 },
    /// The report declares or holds more import rows than the A5a cap.
    RowLimit { rows: usize, limit: usize },
    /// The terminal frame's declared import count disagrees with the rows.
    ImportCountMismatch { declared: u32, rows: u64 },
    /// The recorded stub total disagrees with the sum of the stub rows' counts.
    StubTotalMismatch { declared: u64, computed: u64 },
}

impl fmt::Display for SchemaFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingVersion => f.write_str("the run report has no numeric schema_version"),
            Self::UnsupportedVersion { version } => {
                write!(f, "the run report schema version {version} is unsupported")
            }
            Self::RowLimit { rows, limit } => {
                write!(
                    f,
                    "the run report has {rows} import rows, over the {limit} cap"
                )
            }
            Self::ImportCountMismatch { declared, rows } => write!(
                f,
                "the run report declares {declared} imports but holds {rows} rows"
            ),
            Self::StubTotalMismatch { declared, computed } => write!(
                f,
                "the run report records {declared} stub calls but its rows sum to {computed}"
            ),
        }
    }
}

impl fmt::Display for SummaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(source) => write!(f, "cannot read the run report: {source}"),
            Self::Parse(fault) => write!(
                f,
                "the run report is not the expected JSON ({} at line {} column {})",
                fault.kind.as_str(),
                fault.line,
                fault.column
            ),
            Self::Schema(fault) => write!(f, "{fault}"),
            Self::Oversize { limit } => {
                write!(
                    f,
                    "the run report is over its {limit} byte stored-input cap"
                )
            }
            Self::Overflow => f.write_str("a summary count left the u64 range"),
            Self::Output { path, source } => {
                let named = path.file_name().unwrap_or(path.as_os_str());
                write!(f, "cannot write {}: {source}", Path::new(named).display())
            }
        }
    }
}

impl std::error::Error for SummaryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(source) | Self::Output { source, .. } => Some(source),
            Self::Parse(_) | Self::Schema(_) | Self::Oversize { .. } | Self::Overflow => None,
        }
    }
}

/// Reads a persisted run report and returns its bounded, sanitized summary.
pub fn summarize<R: Read>(reader: R) -> Result<A5Summary, SummaryError> {
    let stored = read_bounded(reader)?;
    let value: Value = serde_json::from_slice(&stored).map_err(parse_fault)?;
    drop(stored);
    check_schema(&value)?;
    let report: RunReportWire = serde_json::from_value(value).map_err(parse_fault)?;
    build(report)
}

/// Serialises `summary` through the launcher's replacing output helper, which never opens the destination in place.
pub fn write_summary(out: &Path, summary: &A5Summary) -> Result<(), SummaryError> {
    crate::cli::write_json_replacing(out, summary).map_err(|error| match error {
        CliError::Write { path, source } => SummaryError::Output { path, source },
        other => SummaryError::Output {
            path: out.to_path_buf(),
            source: io::Error::other(other.to_string()),
        },
    })
}

/// Reads at most [`RUN_REPORT_LIMIT`] bytes, refusing the input as soon as one more byte arrives.
fn read_bounded<R: Read>(reader: R) -> Result<Vec<u8>, SummaryError> {
    let mut stored = Vec::new();
    reader
        .take(RUN_REPORT_LIMIT + 1)
        .read_to_end(&mut stored)
        .map_err(SummaryError::Read)?;
    if stored.len() as u64 > RUN_REPORT_LIMIT {
        return Err(SummaryError::Oversize {
            limit: RUN_REPORT_LIMIT,
        });
    }
    Ok(stored)
}

/// Checks the version and the row budget before the typed decode, so an unsupported report is rejected on its own
/// terms and a row flood never reaches the aggregator.
fn check_schema(value: &Value) -> Result<(), SummaryError> {
    let version = value
        .get("schema_version")
        .and_then(Value::as_u64)
        .ok_or(SummaryError::Schema(SchemaFault::MissingVersion))?;
    if version != u64::from(RUN_REPORT_SCHEMA_VERSION) {
        return Err(SummaryError::Schema(SchemaFault::UnsupportedVersion {
            version,
        }));
    }
    let rows = value
        .get("imports")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if rows > MAX_IMPORT_ROWS {
        return Err(SummaryError::Schema(SchemaFault::RowLimit {
            rows,
            limit: MAX_IMPORT_ROWS,
        }));
    }
    if let Some(declared) = value.get("import_count").and_then(Value::as_u64)
        && declared > MAX_IMPORT_ROWS as u64
    {
        return Err(SummaryError::Schema(SchemaFault::RowLimit {
            rows: usize::try_from(declared).unwrap_or(usize::MAX),
            limit: MAX_IMPORT_ROWS,
        }));
    }
    Ok(())
}

fn build(report: RunReportWire) -> Result<A5Summary, SummaryError> {
    let rows = u64::try_from(report.imports.len()).map_err(|_| SummaryError::Overflow)?;
    if let Some(declared) = report.import_count
        && u64::from(declared) != rows
    {
        return Err(SummaryError::Schema(SchemaFault::ImportCountMismatch {
            declared,
            rows,
        }));
    }

    let outcome = SummaryOutcome::from_report(&report.outcome);
    let first_trap_kind = report
        .first_trap
        .as_ref()
        .map(|trap| SummaryTrapKind::from_token(&trap.kind));
    let import_evidence = import_evidence_complete(&report);
    let trap_row = resolve_trap_row(&report);
    let verified = verified(&report, outcome, first_trap_kind, trap_row, import_evidence);
    // A claimed, unverified trap must not yield a bucket that reads like a confirmed unresolved event: the bucket is
    // reported only for a verified trapped outcome, never from the trap token alone.
    let first_unresolved = match (verified, outcome, first_trap_kind) {
        (true, SummaryOutcome::Trapped, Some(SummaryTrapKind::UnresolvedImport)) => {
            trap_row.map(|row| ModuleBucket::classify(&row.dll))
        }
        _ => None,
    };

    let mut rules = RuleCounts::default();
    let mut modules = ModuleCounts::default();
    let mut stub_total = 0u64;
    for row in &report.imports {
        let bucket = ModuleBucket::classify(&row.dll);
        let counts = modules.get_mut(bucket);
        counts.imports = counts
            .imports
            .checked_add(1)
            .ok_or(SummaryError::Overflow)?;
        let rule = BindRule::parse(&row.rule);
        rules.add(rule)?;
        if matches!(
            rule,
            Some(BindRule::Stub | BindRule::PassthroughUnavailable)
        ) {
            counts.stub_calls = counts
                .stub_calls
                .checked_add(row.calls)
                .ok_or(SummaryError::Overflow)?;
            stub_total = stub_total
                .checked_add(row.calls)
                .ok_or(SummaryError::Overflow)?;
        }
    }
    if report.stub_total != stub_total {
        return Err(SummaryError::Schema(SchemaFault::StubTotalMismatch {
            declared: report.stub_total,
            computed: stub_total,
        }));
    }

    Ok(A5Summary {
        schema_version: SUMMARY_SCHEMA_VERSION,
        outcome,
        verified,
        incomplete: report.incomplete.is_some(),
        exit_code: report.exit_code,
        child_exit_code: report.child_exit_code,
        mapped: report.mapped,
        relocated: report.relocated,
        protocol_complete: report.protocol_complete,
        timed_out: report.timed_out,
        saturation_possible: report.saturation_possible,
        exception_like_exit: report.exception_like_exit,
        import_count: rows,
        stub_total,
        traps: u64::try_from(report.traps.len()).map_err(|_| SummaryError::Overflow)?,
        first_trap_kind,
        first_unresolved,
        rules,
        modules,
    })
}

/// Re-derives whether the report's own evidence confirms its outcome. The report's `outcome` token is not trusted on
/// its own: a trap needs the row its terminal word indexes, the row's rule, the matching child status, a complete
/// import index frame, and no declared protocol fault, damage or refusal.
fn verified(
    report: &RunReportWire,
    outcome: SummaryOutcome,
    trap_kind: Option<SummaryTrapKind>,
    trap_row: Option<&ImportWire>,
    import_evidence: bool,
) -> bool {
    if !report.protocol_complete
        || report.timed_out
        || report.exception_like_exit
        || report.incomplete.is_some()
    {
        return false;
    }
    let status_agrees = report.child_exit_code == Some(report.exit_code);
    match outcome {
        SummaryOutcome::Returned => report.mapped && status_agrees,
        SummaryOutcome::Refused => {
            !report.mapped && status_agrees && report.exit_code == ExitCode::LoaderFailed as u32
        }
        SummaryOutcome::Trapped => {
            if !import_evidence || !report.mapped || !status_agrees || report.declares_a_failure() {
                return false;
            }
            let Some(row) = trap_row else {
                return false;
            };
            match trap_kind {
                Some(SummaryTrapKind::UnresolvedImport) => {
                    row.rule == "trap" && report.exit_code == ExitCode::UnresolvedImport as u32
                }
                Some(SummaryTrapKind::StubPanic) => {
                    matches!(row.rule.as_str(), "stub" | "passthrough_unavailable")
                        && report.exit_code == ExitCode::LoaderFailed as u32
                }
                Some(SummaryTrapKind::Unknown) | None => false,
            }
        }
        SummaryOutcome::TimedOut
        | SummaryOutcome::UnconfirmedExit
        | SummaryOutcome::UnknownExit
        | SummaryOutcome::ProtocolDamage
        | SummaryOutcome::Unknown => false,
    }
}

/// Whether the report's import evidence is complete: it declares the count of rows it holds, and every row carries its
/// own zero-based position as an explicit id, in order, without a gap or a repeat.
fn import_evidence_complete(report: &RunReportWire) -> bool {
    let rows = report.imports.len();
    if report
        .import_count
        .and_then(|declared| usize::try_from(declared).ok())
        != Some(rows)
    {
        return false;
    }
    report
        .imports
        .iter()
        .enumerate()
        .all(|(index, row)| row.id.and_then(|id| usize::try_from(id).ok()) == Some(index))
}

/// The row a trap names, resolved only through a checked index whose own explicit id agrees with that index.
fn resolve_trap_row(report: &RunReportWire) -> Option<&ImportWire> {
    let import = report.first_trap.as_ref()?.import?;
    let index = usize::try_from(import).ok()?;
    let row = report.imports.get(index)?;
    (row.id.and_then(|id| usize::try_from(id).ok()) == Some(index)).then_some(row)
}

/// The run report's fields the summary needs. The input was materialized once for the schema check; this typed decode
/// then omits every text field the summary does not use — the title image name, host diagnostic, import names,
/// stub-call keys and the trap text are discarded rather than retained. The refusal, damage and protocol-fault tokens
/// are decoded as presence only: their text is never read, but a claimed trap beside one cannot be confirmed.
#[derive(Debug, Deserialize)]
struct RunReportWire {
    #[allow(dead_code)]
    schema_version: u32,
    #[serde(default)]
    outcome: String,
    #[serde(default)]
    exit_code: u32,
    #[serde(default)]
    child_exit_code: Option<u32>,
    #[serde(default)]
    timed_out: bool,
    #[serde(default)]
    exception_like_exit: bool,
    #[serde(default)]
    protocol_complete: bool,
    #[serde(default)]
    mapped: bool,
    #[serde(default)]
    relocated: bool,
    #[serde(default)]
    import_count: Option<u32>,
    #[serde(default)]
    imports: Vec<ImportWire>,
    #[serde(default)]
    stub_total: u64,
    #[serde(default)]
    saturation_possible: bool,
    #[serde(default)]
    first_trap: Option<TrapWire>,
    #[serde(default)]
    traps: Vec<IgnoredAny>,
    #[serde(default)]
    incomplete: Option<IgnoredAny>,
    #[serde(default)]
    protocol_fault: Option<IgnoredAny>,
    #[serde(default)]
    damage: Option<IgnoredAny>,
    #[serde(default)]
    refusal: Option<IgnoredAny>,
}

impl RunReportWire {
    /// Whether the report declares a failure beside its outcome: a protocol fault, a damage token or a refusal token.
    /// Only presence is decoded, so this answers without the token's text ever being retained.
    fn declares_a_failure(&self) -> bool {
        self.protocol_fault.is_some() || self.damage.is_some() || self.refusal.is_some()
    }
}

#[derive(Debug, Deserialize)]
struct ImportWire {
    #[serde(default)]
    id: Option<u32>,
    #[serde(default)]
    dll: String,
    #[serde(default)]
    rule: String,
    #[serde(default)]
    calls: u64,
}

#[derive(Debug, Deserialize)]
struct TrapWire {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    import: Option<u32>,
}
