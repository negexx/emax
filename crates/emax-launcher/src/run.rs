//! `emax-launcher run`: start `emax-host` on one title image and fold its startup manifest and runtime snapshot into a
//! run report.
//!
//! The launcher never maps the title. It resolves which image to run, creates the run's private IPC — a dedicated
//! manifest pipe, a fixed page-file section for counters and the terminal word, and bounded stdout and stderr pipes —
//! and starts the host by absolute path with an explicit handle allowlist, a curated environment and a bootstrap
//! descriptor in the run's own scratch directory. It waits with a deadline, cancels the readers once the child is
//! confirmed terminated, and only then reads the snapshot. The title's own exit code is the host's, so a loader failure
//! is one of the reserved codes in [`emax_loader::ExitCode`] — far from any code a title returns.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use emax_loader::BasePolicy;
use emax_loader::events::ImportId;
use emax_loader::exit::TerminalKind;
use serde::Serialize;

use crate::boot::BootDescriptor;
pub use crate::protocol::RUN_REPORT_SCHEMA_VERSION;
use crate::protocol::{self, ManifestDecode, ManifestOutcome, RunReportV2};
use crate::spawn::{self, Environment, SpawnRequest};

/// The launcher's default deadline for one run.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// One run's options: where the image may go, how long the title has, and the arguments the title's own command line
/// carries after `--`.
#[derive(Debug, Clone, Copy)]
pub struct RunOptions<'a> {
    pub base_policy: BasePolicy,
    pub timeout: Duration,
    pub title_args: &'a [OsString],
}

impl Default for RunOptions<'_> {
    fn default() -> Self {
        Self {
            base_policy: BasePolicy::AllowRelocate,
            timeout: DEFAULT_TIMEOUT,
            title_args: &[],
        }
    }
}

/// What one run did. The field order is the report's; `run-report.json` is this serialised.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunReport {
    /// The persisted schema version, [`RUN_REPORT_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The image's file name inside the title folder, e.g. `basic.exe`.
    pub title_exe: String,
    /// The one labelled outcome: `returned`, `trapped`, `refused`, `timed_out`, `unconfirmed_exit`, `unknown_exit` or
    /// `protocol_damage`.
    pub outcome: String,
    /// The readiness refusal token, when the host refused startup before any title code.
    pub refusal: Option<String>,
    /// The protocol-damage token when the evidence contradicts itself (`trap_status_mismatch`, …).
    pub damage: Option<String>,
    /// The status the launcher returns for this run: the verified child status for a confirmed outcome, the reserved
    /// timeout status for a parent timeout, and `1` when nothing was confirmed.
    pub exit_code: u32,
    /// The raw code the child process ended with, when the parent observed one. Kept even when the launcher's own
    /// result is different.
    pub child_exit_code: Option<u32>,
    /// The parent's deadline expired and it ended the child.
    pub timed_out: bool,
    /// The observed code looks like an NTSTATUS exception rather than an ordinary exit.
    pub exception_like_exit: bool,
    /// The manifest was a complete, bounded v2 stream.
    pub protocol_complete: bool,
    /// The one reason it was not, as a short token-like diagnostic with no input text.
    pub protocol_fault: Option<String>,
    /// The host's one-line stderr diagnostic, when it wrote one. The launcher repeats it on its own stderr.
    pub host_diagnostic: Option<String>,
    /// Manifest frames accepted, including the session frame.
    pub startup_frames: u32,
    /// Bytes read from the manifest stream.
    pub wire_bytes: u64,
    /// Bytes the retained manifest evidence is charged against its cap.
    pub retained_bytes: u64,
    /// The manifest ended with a `Mapped` frame.
    pub mapped: bool,
    /// The base the image was linked for; zero when nothing mapped.
    pub preferred_base: u64,
    /// The base it actually ran at; zero when nothing mapped.
    pub actual_base: u64,
    /// True when the image was moved, so its base relocations were applied.
    pub relocated: bool,
    /// The frozen manifest's import count, when a `Mapped` frame declared one.
    pub import_count: Option<u32>,
    /// Every import, in manifest order, with its stable zero-based id, rule and acquired count.
    pub imports: Vec<ImportRow>,
    /// Calls summed over the two stub classes, saturating.
    pub stub_total: u64,
    /// Calls per stub import, keyed `"dll!import"` and bounded to `u32`. The per-row counts above are exact.
    pub stub_calls: BTreeMap<String, u32>,
    /// A counter sat at its maximum (or the stub total overflowed), so a count may be truncated.
    pub saturation_possible: bool,
    /// The first claimed trap, named from the manifest row its payload indexes. `outcome` and `protocol_complete`
    /// decide whether the claim was confirmed.
    pub first_trap: Option<TrapRow>,
    /// The first claimed trap as `"dll!import (kind)"`. Empty when no trap was claimed.
    pub traps: Vec<String>,
    /// Why this report is not a confirmed outcome, when it is not.
    pub incomplete: Option<ReportIncomplete>,
}

/// One import and what bound it: `hle`, `system_dll`, `stub`, `passthrough_unavailable` or `trap`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportRow {
    /// The zero-based manifest index; the same id the counter bank and the terminal word use.
    pub id: u32,
    pub dll: String,
    pub import: String,
    pub rule: String,
    /// Stub calls acquired for this row, from the fixed mapping. A count on a non-stub rule stays here but is not
    /// summed into [`RunReport::stub_total`].
    pub calls: u64,
}

/// The first claimed trap; the report's `outcome` and `protocol_complete` decide whether it was confirmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrapRow {
    /// `unresolved_import` or `stub_panic`.
    pub kind: String,
    pub import: u32,
    pub dll: String,
    pub name: String,
}

/// Why a report is explicit about not being confirmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReportIncomplete {
    /// `missing_confirmation` for a run whose outcome was not confirmed, or `report_budget` when the complete
    /// encoding crossed [`crate::cli::RUN_REPORT_LIMIT`] and this small report replaced it. The specific protocol
    /// damage, when there is one, stays in [`RunReport::damage`].
    pub reason: String,
    /// For a budget overrun, the byte cap the complete encoding would have crossed.
    pub limit: Option<u64>,
}

impl RunReport {
    /// Builds the persisted report from the pure fold, the title's identity and the host's bounded diagnostic.
    pub fn from_fold(
        fold: RunReportV2,
        title_exe: String,
        host_diagnostic: Option<String>,
    ) -> Self {
        let mapped = fold.mapped.as_ref();
        let imports: Vec<ImportRow> = fold
            .imports
            .iter()
            .map(|row| ImportRow {
                id: row.id.get(),
                dll: row.dll.clone(),
                import: row.import.clone(),
                rule: row.rule.as_str().to_owned(),
                calls: row.calls,
            })
            .collect();
        let mut stub_calls = BTreeMap::new();
        for row in &imports {
            if matches!(row.rule.as_str(), "stub" | "passthrough_unavailable") && row.calls > 0 {
                let count = u32::try_from(row.calls).unwrap_or(u32::MAX);
                let entry = stub_calls
                    .entry(format!("{}!{}", row.dll, row.import))
                    .or_insert(0u32);
                *entry = entry.saturating_add(count);
            }
        }
        // A confirmed trap names the row its terminal word indexes; an unconfirmed one still keeps the claimed word,
        // so a status mismatch is diagnosable from the report instead of losing which import trapped.
        let first_trap = match (&fold.first_trap, fold.terminal.claimed()) {
            (Some(trap), _) => Some(TrapRow {
                kind: protocol::terminal_kind_token(trap.kind).to_owned(),
                import: trap.import.get(),
                dll: trap.dll.clone(),
                name: trap.name.clone(),
            }),
            (None, Some(word)) if word.kind() != TerminalKind::EntryReturn => {
                let import = ImportId::new(word.payload());
                fold.imports.get(import.index()).map(|row| TrapRow {
                    kind: protocol::terminal_kind_token(word.kind()).to_owned(),
                    import: import.get(),
                    dll: row.dll.clone(),
                    name: row.import.clone(),
                })
            }
            (None, _) => None,
        };
        let traps = first_trap
            .iter()
            .map(|trap| format!("{}!{} ({})", trap.dll, trap.name, trap.kind))
            .collect();
        let damage = match fold.outcome {
            protocol::RunOutcome::ProtocolDamage { reason } => Some(reason.token().to_owned()),
            _ => None,
        };
        let confirmed = matches!(
            fold.outcome,
            protocol::RunOutcome::Returned { .. }
                | protocol::RunOutcome::Trapped { .. }
                | protocol::RunOutcome::Refused { .. }
        );
        Self {
            schema_version: RUN_REPORT_SCHEMA_VERSION,
            title_exe,
            outcome: fold.outcome.token().to_owned(),
            refusal: fold.outcome.refusal().map(str::to_owned),
            damage,
            exit_code: fold.outcome.launcher_status(fold.child_exit_code),
            child_exit_code: fold.child_exit_code,
            timed_out: fold.timed_out,
            exception_like_exit: fold.exception_like_exit,
            protocol_complete: fold.protocol_complete,
            protocol_fault: fold.protocol_fault.map(|fault| fault.to_string()),
            host_diagnostic,
            startup_frames: fold.startup_frames,
            wire_bytes: fold.wire_bytes,
            retained_bytes: fold.retained_bytes,
            mapped: mapped.is_some(),
            preferred_base: mapped.map_or(0, |mapped| mapped.preferred_base),
            actual_base: mapped.map_or(0, |mapped| mapped.actual_base),
            relocated: mapped.is_some_and(|mapped| mapped.relocated),
            import_count: mapped.map(|mapped| mapped.import_count),
            imports,
            stub_total: fold.stub_total,
            stub_calls,
            saturation_possible: fold.saturation_possible,
            first_trap,
            traps,
            incomplete: if confirmed {
                None
            } else {
                // A missing confirmation is one fixed reason; the specific protocol damage stays in `damage` rather
                // than replacing the incompleteness token. A budget overrun is the CLI's separate `report_budget`.
                Some(ReportIncomplete {
                    reason: "missing_confirmation".to_owned(),
                    limit: None,
                })
            },
        }
    }
}
/// Why a run could not be made. A title that runs and exits with any code is not an error: its result is a
/// [`RunReport`], even when nothing about it could be confirmed.
#[derive(Debug)]
pub enum RunError {
    /// Listing the title folder, creating the scratch directory, naming the host or starting it failed.
    Io { path: PathBuf, source: io::Error },
    /// The folder holds no image to run: no `.exe`, several and none named, or an `--exe` that is not one.
    Image { dir: PathBuf, message: String },
    /// This process's environment lacks a variable the host is started with.
    Environment { name: &'static str },
    /// The bootstrap descriptor could not be built or read.
    Boot(crate::boot::BootError),
    /// The host process could not be created or its IPC could not be set up.
    Spawn(spawn::SpawnError),
    /// The run's scratch directory is the title folder or lies inside it. The host writes its fixed-name TLS carrier
    /// into the scratch directory, so this would change a folder that is read-only by rule.
    ScratchInsideTitle { path: PathBuf },
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "cannot use {}: {source}", file_name_only(path))
            }
            Self::Image { dir, message } => write!(f, "{}: {message}", file_name_only(dir)),
            Self::Environment { name } => write!(f, "the environment has no {name}"),
            Self::Boot(error) => write!(f, "{error}"),
            Self::Spawn(error) => write!(f, "{error}"),
            Self::ScratchInsideTitle { .. } => write!(
                f,
                "refusing to use a scratch directory under TEMP as the run's scratch directory: \
                 it is inside the title folder"
            ),
        }
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Boot(error) => Some(error),
            Self::Spawn(error) => Some(error),
            Self::Image { .. } | Self::Environment { .. } | Self::ScratchInsideTitle { .. } => None,
        }
    }
}

/// Runs the title in `title_dir` through `host` and returns what it did.
///
/// `exe` names the image to run and is required only when the folder holds more than one `.exe`. `scratch` is the
/// directory the host writes its TLS carrier and its bootstrap descriptor into; it belongs to this run alone (both
/// names are fixed) and is created here if it does not exist. It must not be, or lie inside, `title_dir` — that is
/// [`RunError::ScratchInsideTitle`], because the title folder is read-only by rule. `options` names the base policy,
/// the deadline and the title's own arguments.
pub fn run_title(
    title_dir: &Path,
    exe: Option<&str>,
    host: &Path,
    scratch: &Path,
    options: RunOptions<'_>,
) -> Result<RunReport, RunError> {
    run_title_with_overlay(title_dir, exe, host, scratch, options, None)
}

/// [`run_title`] with the operator's overlay root carried in the bootstrap descriptor, which moves it to the overlay
/// schema. The root is not resolved or canonicalised here: the descriptor keeps the spelling the operator gave, so the
/// core's mount checks see every component.
pub(crate) fn run_title_with_overlay(
    title_dir: &Path,
    exe: Option<&str>,
    host: &Path,
    scratch: &Path,
    options: RunOptions<'_>,
    overlay_root: Option<&Path>,
) -> Result<RunReport, RunError> {
    let image = resolve_image(title_dir, exe)?;
    let title_exe = image
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    check_scratch(title_dir, scratch)?;
    let scratch = self::absolute(scratch.to_path_buf())?;
    std::fs::create_dir_all(&scratch).map_err(|source| RunError::Io {
        path: scratch.to_path_buf(),
        source,
    })?;
    // The host's working directory is the canonical scratch directory: never whatever directory the launcher was
    // started in, and never inside the title folder.
    let cwd = std::fs::canonicalize(&scratch).map_err(|source| RunError::Io {
        path: scratch.clone(),
        source,
    })?;
    let image = self::absolute(image)?;
    let host = std::fs::canonicalize(host).map_err(|source| RunError::Io {
        path: host.to_path_buf(),
        source,
    })?;
    let system_root =
        std::env::var_os("SystemRoot").ok_or(RunError::Environment { name: "SystemRoot" })?;

    let manifest = spawn::anonymous_pipe().map_err(spawn_io("create the manifest pipe"))?;
    let stdout = spawn::anonymous_pipe().map_err(spawn_io("create the stdout pipe"))?;
    let stderr = spawn::anonymous_pipe().map_err(spawn_io("create the stderr pipe"))?;
    let stdin = spawn::null_input().map_err(spawn_io("open the null input device"))?;
    let snapshot =
        spawn::SnapshotSection::create().map_err(spawn_io("create the snapshot section"))?;

    let descriptor = BootDescriptor::new(
        &image,
        &cwd,
        options.base_policy,
        manifest.writer.value(),
        snapshot.value(),
    );
    let descriptor = match overlay_root {
        Some(root) => descriptor.with_overlay_root(root),
        None => descriptor,
    };
    let descriptor_path = descriptor.write(&scratch).map_err(RunError::Boot)?;
    let environment = Environment::minimal(&system_root, &cwd, &descriptor_path);

    let child = spawn::spawn(SpawnRequest {
        host: &host,
        cwd: &cwd,
        title_args: options.title_args,
        environment: &environment,
        stdin,
        stdout,
        stderr,
        manifest,
        snapshot,
    })
    .map_err(RunError::Spawn)?;

    let outcome = child.wait_and_collect(options.timeout, manifest_rows);
    // The bounded first stderr line is the host's one-line diagnostic; it is kept for the report and repeated on the
    // launcher's own stderr, including when the run is unconfirmed.
    let host_diagnostic = host_diagnostic(outcome.stderr.bytes());
    let fold = protocol::fold_outcome(outcome.manifest, outcome.snapshot, outcome.status);
    Ok(RunReport::from_fold(fold, title_exe, host_diagnostic))
}

fn spawn_io(what: &'static str) -> impl FnOnce(io::Error) -> RunError {
    move |source| RunError::Spawn(spawn::SpawnError::Io { what, source })
}

/// The snapshot's row count: the frozen manifest's declared count when the terminal frame arrived, otherwise the rows
/// the evidence holds.
fn manifest_rows(manifest: &ManifestDecode) -> u32 {
    match manifest.outcome() {
        Some(ManifestOutcome::Mapped { import_count, .. }) => *import_count,
        _ => u32::try_from(manifest.rows().len()).unwrap_or(u32::MAX),
    }
}

/// The image to run: `exe` when given, otherwise the folder's only `.exe`.
///
/// `exe` must be a bare file name: a path with a directory part or `..` would name a file outside the title folder,
/// which is not the title's image.
pub(crate) fn resolve_image(title_dir: &Path, exe: Option<&str>) -> Result<PathBuf, RunError> {
    if let Some(exe) = exe {
        let path = title_dir.join(exe);
        let is_exe = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
        if !is_bare_file_name(exe) {
            return Err(RunError::Image {
                dir: title_dir.to_path_buf(),
                message: format!(
                    "an --exe must be a bare file name, not a path: {}",
                    file_name_only(Path::new(exe))
                ),
            });
        }
        if !is_exe || !path.is_file() {
            return Err(RunError::Image {
                dir: title_dir.to_path_buf(),
                message: format!(
                    "{} is not an .exe file in it",
                    file_name_only(Path::new(exe))
                ),
            });
        }
        return Ok(path);
    }
    let listing = std::fs::read_dir(title_dir).map_err(|source| RunError::Io {
        path: title_dir.to_path_buf(),
        source,
    })?;
    let mut images: Vec<PathBuf> = Vec::new();
    for entry in listing {
        let entry = entry.map_err(|source| RunError::Io {
            path: title_dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        {
            images.push(path);
        }
    }
    images.sort();
    match images.len() {
        1 => Ok(images.remove(0)),
        0 => Err(RunError::Image {
            dir: title_dir.to_path_buf(),
            message: "it holds no .exe to run".to_owned(),
        }),
        _ => Err(RunError::Image {
            dir: title_dir.to_path_buf(),
            message: format!("it holds {} .exe files; name one with --exe", images.len()),
        }),
    }
}

/// `path` as an absolute path, without touching the file system the way `canonicalize` would.
fn absolute(path: PathBuf) -> Result<PathBuf, RunError> {
    std::path::absolute(&path).map_err(|source| RunError::Io { path, source })
}

/// Rejects a scratch directory that is or lies inside `title_dir`, before anything is created.
///
/// The title folder is read-only by rule, and the host writes its fixed-name TLS carrier and bootstrap descriptor into
/// the scratch directory, so a scratch under the title folder would put files there. Both sides are canonicalised —
/// symlinks, `..` and aliases resolved — before the prefix check. `scratch` may not exist yet, so its longest existing
/// ancestor is canonicalised and the missing components are appended. This guard belongs to the run, not the CLI: the
/// default scratch is under the system temp directory, but any future `--scratch` passes the same check.
fn check_scratch(title_dir: &Path, scratch: &Path) -> Result<(), RunError> {
    let title = std::fs::canonicalize(title_dir).map_err(|source| RunError::Io {
        path: title_dir.to_path_buf(),
        source,
    })?;
    let scratch = canonicalize_allow_missing(scratch)?;
    if scratch.starts_with(&title) {
        return Err(RunError::ScratchInsideTitle { path: scratch });
    }
    Ok(())
}

/// `path` canonicalised even when it does not exist yet: the longest existing prefix is resolved (symlinks and all)
/// and the missing components are appended, `..` and `.` applied lexically.
pub(crate) fn canonicalize_allow_missing(path: &Path) -> Result<PathBuf, RunError> {
    let absolute = std::path::absolute(path).map_err(|source| RunError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let components: Vec<Component<'_>> = absolute.components().collect();
    let mut last_error = None;
    for split in (2..=components.len()).rev() {
        let prefix: PathBuf = components[..split].iter().collect();
        // A bare Windows prefix (`C:`) is drive-relative, not the root of anything; skip until the root is included.
        if !prefix.is_absolute() {
            continue;
        }
        match std::fs::canonicalize(&prefix) {
            Ok(mut canonical) => {
                for component in &components[split..] {
                    match component {
                        Component::Normal(name) => canonical.push(name),
                        Component::CurDir => {}
                        Component::ParentDir => {
                            canonical.pop();
                        }
                        // A prefix and a root only occur at the start, which `prefix` already contains.
                        Component::Prefix(_) | Component::RootDir => {}
                    }
                }
                return Ok(canonical);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(RunError::Io {
        path: path.to_path_buf(),
        source: last_error.unwrap_or_else(|| std::io::Error::other("no existing ancestor")),
    })
}

/// The last component of an operator path, for a message that must not carry its directory — the same policy as
/// `LoaderError::Read`. A path with no file name (a drive root, `..`) is shown as given, so there is no directory
/// component to hide.
pub(crate) fn file_name_only(path: &Path) -> std::path::Display<'_> {
    Path::new(path.file_name().unwrap_or(path.as_os_str())).display()
}

/// A file name with no directory part, so the path it forms can only name a file inside the folder it is joined to.
fn is_bare_file_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['\\', '/', ':']) && name != ".." && name != "."
}

/// The host's first non-empty stderr line, when it wrote one. This is the diagnostic the launcher repeats on its own
/// stderr and keeps in the report; it is bounded by [`host_message`].
fn host_diagnostic(stderr: &[u8]) -> Option<String> {
    let message = host_message(stderr);
    (!message.is_empty()).then_some(message)
}

/// The host's stderr as one line for a loader-failure message: the first non-empty line, at most 512 characters,
/// on a character boundary, with an ellipsis when it was cut. An empty, whitespace-only or invalid-UTF-8 stderr yields
/// what it can and never panics; only the first 4 KiB is decoded, so a runaway child cannot make the launcher allocate
/// a diagnostic it will not use.
pub(crate) fn host_message(stderr: &[u8]) -> String {
    const SCAN: usize = 4096;
    const LIMIT: usize = 512;

    let bytes = &stderr[..stderr.len().min(SCAN)];
    let text = String::from_utf8_lossy(bytes);
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let escaped = escape_control(&scrub_paths(line));
    let mut message: String = escaped.chars().take(LIMIT).collect();
    if escaped.chars().nth(LIMIT).is_some() {
        message.push('…');
    }
    message
}

/// `text` with every control character escaped the way the `emax_diag::ring` bounded sink escapes one: newline,
/// carriage return and tab become `\n`, `\r` and `\t`; every other control character becomes its Unicode escape.
///
/// The shipping launcher does not depend on `emax-diag`; this is a local copy of its escaping,
/// and its agreement with the original is pinned by the dev-only
/// `escape_control_agrees_with_emax_diag_on_the_control_table` test.
fn escape_control(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            _ if ch.is_control() => escaped.push_str(&ch.escape_unicode().to_string()),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// `text` with its first drive or UNC path replaced by `<path>`.
///
/// The replacement runs to the end of `text`: a Windows path may contain spaces, and stopping at the first space could
/// leave a later component — including a user-name one — behind. The host's own one-liners carry no absolute path once
/// [`crate::boot::BootError`] shows only a file name; this is the fallback for arbitrary title output and for a panic
/// hook's `panicked at <location>` line, whose registry path is absolute.
fn scrub_paths(text: &str) -> String {
    let bytes = text.as_bytes();
    let drive = |index: usize| {
        bytes[index].is_ascii_alphabetic()
            && bytes.get(index + 1) == Some(&b':')
            && matches!(bytes.get(index + 2), Some(&b'\\' | &b'/'))
    };
    let unc = |index: usize| {
        matches!(
            (bytes[index], bytes.get(index + 1)),
            (b'\\', Some(&b'\\')) | (b'/', Some(&b'/'))
        )
    };
    for index in 0..bytes.len() {
        if drive(index) || unc(index) {
            // The detected byte is ASCII, so it is a character boundary.
            let mut scrubbed = String::with_capacity(index + "<path>".len());
            scrubbed.push_str(&text[..index]);
            scrubbed.push_str("<path>");
            return scrubbed;
        }
    }
    text.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    use emax_loader::ExitCode;

    use crate::test_support::ScratchDir;

    fn fold(outcome: protocol::RunOutcome, child_exit_code: Option<u32>) -> RunReportV2 {
        RunReportV2 {
            schema_version: RUN_REPORT_SCHEMA_VERSION,
            outcome,
            child_exit_code,
            timed_out: matches!(outcome, protocol::RunOutcome::TimedOut),
            exception_like_exit: false,
            protocol_complete: true,
            protocol_fault: None,
            startup_frames: 3,
            wire_bytes: 100,
            retained_bytes: 10,
            mapped: None,
            imports: Vec::new(),
            stub_total: 0,
            saturation_possible: false,
            terminal: emax_loader::exit::TerminalRecord::Unclaimed,
            first_trap: None,
        }
    }

    #[test]
    fn a_confirmed_return_keeps_the_titles_status() {
        let report = RunReport::from_fold(
            fold(protocol::RunOutcome::Returned { code: 0x45 }, Some(0x45)),
            "basic.exe".to_owned(),
            None,
        );

        assert_eq!(report.outcome, "returned");
        assert_eq!(report.exit_code, 0x45);
        assert_eq!(report.child_exit_code, Some(0x45));
        assert!(report.incomplete.is_none());
        assert_eq!(report.schema_version, 2);
    }

    #[test]
    fn a_parent_timeout_returns_the_reserved_status_and_keeps_the_raw_code() {
        let mut folded = fold(
            protocol::RunOutcome::TimedOut,
            Some(protocol::TIMEOUT_EXIT_CODE),
        );
        folded.timed_out = true;
        let report = RunReport::from_fold(folded, "basic.exe".to_owned(), None);

        assert_eq!(report.outcome, "timed_out");
        assert_eq!(report.exit_code, protocol::TIMEOUT_EXIT_CODE);
        assert_eq!(report.child_exit_code, Some(protocol::TIMEOUT_EXIT_CODE));
        assert!(report.timed_out);
        assert_eq!(
            report
                .incomplete
                .as_ref()
                .map(|incomplete| incomplete.reason.as_str()),
            Some("missing_confirmation")
        );
    }

    #[test]
    fn missing_confirmation_is_explicit_and_returns_one() {
        for outcome in [
            protocol::RunOutcome::UnconfirmedExit { code: 0x45 },
            protocol::RunOutcome::UnknownExit,
            protocol::RunOutcome::ProtocolDamage {
                reason: protocol::DamageReason::MissingTerminalFrame,
            },
        ] {
            let report =
                RunReport::from_fold(fold(outcome, Some(0x45)), "basic.exe".to_owned(), None);
            assert_eq!(report.exit_code, 1, "{outcome:?}");
            assert!(report.incomplete.is_some(), "{outcome:?}");
            assert_eq!(report.child_exit_code, Some(0x45));
        }
    }

    #[test]
    fn a_confirmed_trap_names_its_row_and_keeps_the_host_status() {
        let import = emax_loader::events::ImportId::new(1);
        let mut folded = fold(
            protocol::RunOutcome::Trapped {
                kind: emax_loader::exit::TerminalKind::UnresolvedImport,
                import,
            },
            Some(ExitCode::UnresolvedImport as u32),
        );
        folded.first_trap = Some(protocol::TrapReport {
            kind: emax_loader::exit::TerminalKind::UnresolvedImport,
            import,
            dll: "kernelx.dll".to_owned(),
            name: "ExitProcess".to_owned(),
        });
        let report = RunReport::from_fold(folded, "basic.exe".to_owned(), None);

        assert_eq!(report.outcome, "trapped");
        assert_eq!(report.exit_code, ExitCode::UnresolvedImport as u32);
        assert_eq!(report.first_trap.as_ref().map(|trap| trap.import), Some(1));
        assert_eq!(
            report.traps,
            ["kernelx.dll!ExitProcess (unresolved_import)"]
        );
        assert!(report.incomplete.is_none());
    }

    #[test]
    fn a_refusal_is_a_confirmed_host_status_with_its_reason() {
        let report = RunReport::from_fold(
            fold(
                protocol::RunOutcome::Refused {
                    reason: emax_loader::events::RefusalReason::PreferredBaseUnavailable,
                },
                Some(ExitCode::LoaderFailed as u32),
            ),
            "basic.exe".to_owned(),
            None,
        );

        assert_eq!(report.outcome, "refused");
        assert_eq!(
            report.refusal.as_deref(),
            Some("preferred_base_unavailable")
        );
        assert_eq!(report.exit_code, ExitCode::LoaderFailed as u32);
        assert!(report.incomplete.is_none());
    }

    #[test]
    fn imports_keep_their_zero_based_ids_rules_and_counts() {
        let mut folded = fold(protocol::RunOutcome::Returned { code: 0 }, Some(0));
        folded.imports = vec![
            protocol::RunImportRow {
                id: emax_loader::events::ImportId::new(0),
                dll: "kernelx.dll".to_owned(),
                import: "VirtualAlloc".to_owned(),
                rule: emax_loader::events::BindRule::Hle,
                calls: 0,
            },
            protocol::RunImportRow {
                id: emax_loader::events::ImportId::new(1),
                dll: "xgameruntime.dll".to_owned(),
                import: "XTaskQueueCreate".to_owned(),
                rule: emax_loader::events::BindRule::Stub,
                calls: 7,
            },
        ];
        folded.stub_total = 7;
        let report = RunReport::from_fold(folded, "basic.exe".to_owned(), None);

        assert_eq!(report.imports[0].id, 0);
        assert_eq!(report.imports[1].id, 1);
        assert_eq!(report.imports[1].rule, "stub");
        assert_eq!(report.imports[1].calls, 7);
        assert_eq!(report.stub_total, 7);
        assert_eq!(
            report.stub_calls.get("xgameruntime.dll!XTaskQueueCreate"),
            Some(&7u32)
        );
        assert!(!report.stub_calls.contains_key("kernelx.dll!VirtualAlloc"));
    }

    #[test]
    fn duplicate_stub_keys_accumulate_and_saturate() {
        use emax_loader::events::{BindRule, ImportId};

        let mut folded = fold(protocol::RunOutcome::Returned { code: 0x45 }, Some(0x45));
        let row = |id, dll: &str, import: &str, calls| protocol::RunImportRow {
            id: ImportId::new(id),
            dll: dll.to_owned(),
            import: import.to_owned(),
            rule: BindRule::Stub,
            calls,
        };
        folded.imports = vec![
            row(0, "x.dll", "Sum", 10),
            row(1, "x.dll", "Sum", 3),
            row(2, "y.dll", "Sat", u32::MAX as u64),
            row(3, "y.dll", "Sat", 1),
        ];
        folded.stub_total = 10 + 3 + u32::MAX as u64 + 1;
        let report = RunReport::from_fold(folded, "basic.exe".to_owned(), None);

        assert_eq!(report.stub_calls.get("x.dll!Sum"), Some(&13u32));
        assert_eq!(report.stub_calls.get("y.dll!Sat"), Some(&u32::MAX));
        assert_eq!(report.stub_total, 10 + 3 + u32::MAX as u64 + 1);
    }

    #[test]
    fn run_options_default_to_allow_relocate_120_seconds_and_no_arguments() {
        // `RunOptions` is the only way in; the pre-A5 bool shim was removed so a call site cannot silently lose a
        // timeout or the title arguments.
        let options = RunOptions::default();
        assert_eq!(options.base_policy, BasePolicy::AllowRelocate);
        assert_eq!(options.timeout, DEFAULT_TIMEOUT);
        assert!(options.title_args.is_empty());
    }

    #[test]
    fn protocol_damage_keeps_its_reason_token() {
        let report = RunReport::from_fold(
            fold(
                protocol::RunOutcome::ProtocolDamage {
                    reason: protocol::DamageReason::TrapStatusMismatch,
                },
                Some(0x45),
            ),
            "basic.exe".to_owned(),
            None,
        );

        assert_eq!(report.outcome, "protocol_damage");
        assert_eq!(report.damage.as_deref(), Some("trap_status_mismatch"));
        assert_eq!(
            report
                .incomplete
                .as_ref()
                .map(|incomplete| incomplete.reason.as_str()),
            Some("missing_confirmation")
        );
        assert_eq!(report.exit_code, 1);
        assert_eq!(report.child_exit_code, Some(0x45));
    }

    #[test]
    fn an_unconfirmed_trap_word_still_names_its_row() {
        let mut folded = fold(
            protocol::RunOutcome::ProtocolDamage {
                reason: protocol::DamageReason::TrapStatusMismatch,
            },
            Some(ExitCode::LoaderFailed as u32),
        );
        folded.terminal =
            emax_loader::exit::TerminalRecord::Claimed(emax_loader::exit::TerminalWord::new(
                emax_loader::exit::TerminalKind::UnresolvedImport,
                1,
            ));
        folded.imports = vec![
            protocol::RunImportRow {
                id: ImportId::new(0),
                dll: "kernelx.dll".to_owned(),
                import: "VirtualAlloc".to_owned(),
                rule: emax_loader::events::BindRule::Hle,
                calls: 0,
            },
            protocol::RunImportRow {
                id: ImportId::new(1),
                dll: "kernelx.dll".to_owned(),
                import: "ExitProcess".to_owned(),
                rule: emax_loader::events::BindRule::Trap,
                calls: 0,
            },
        ];
        let report = RunReport::from_fold(folded, "basic.exe".to_owned(), None);

        assert_eq!(report.outcome, "protocol_damage");
        let trap = report
            .first_trap
            .as_ref()
            .expect("the claimed word names a row");
        assert_eq!(trap.kind, "unresolved_import");
        assert_eq!(trap.import, 1);
        assert_eq!(trap.dll, "kernelx.dll");
        assert_eq!(trap.name, "ExitProcess");
    }

    #[test]
    fn the_host_diagnostic_is_kept_in_the_report() {
        let report = RunReport::from_fold(
            fold(protocol::RunOutcome::UnknownExit, Some(0xE0A0_0001)),
            "basic.exe".to_owned(),
            Some("emax-host: cannot parse the image".to_owned()),
        );

        assert_eq!(
            report.host_diagnostic.as_deref(),
            Some("emax-host: cannot parse the image")
        );
        assert!(report.incomplete.is_some());
    }

    #[test]
    fn control_characters_in_the_host_stderr_come_out_escaped() {
        // The title owns this line; an ESC sequence must not reach the terminal that repeats the diagnostic.
        let message = host_diagnostic(b"title says \x1b[31mred\x1b[0m and \x00 nul\tend")
            .expect("the title wrote a line");
        assert!(!message.chars().any(char::is_control), "{message:?}");
        assert_eq!(
            message,
            "title says \\u{1b}[31mred\\u{1b}[0m and \\u{0} nul\\tend"
        );
    }

    #[test]
    fn a_bare_carriage_return_in_the_host_stderr_is_escaped() {
        let message = host_diagnostic(b"overwrite\rprogress").expect("the title wrote a line");
        assert!(!message.contains('\r'), "{message:?}");
        assert_eq!(message, "overwrite\\rprogress");
    }

    #[test]
    fn escape_control_agrees_with_emax_diag_on_the_control_table() {
        let mut text = String::new();
        for code in 0x00..=0x1f {
            text.push(char::from(code));
        }
        text.push('\u{7f}');
        for code in 0x80..=0x9f {
            text.push(char::from(code));
        }
        text.push('\u{2028}');
        text.push('\u{202e}');
        text.push_str("plain ASCII and UTF-8: café 中文");

        let ours = escape_control(&text);
        assert_eq!(ours, emax_diag::escape_control(&text));
        assert!(!ours.chars().any(char::is_control), "{ours:?}");
        assert_eq!(escape_control("\n\t\r"), "\\n\\t\\r");
    }

    #[test]
    fn a_host_diagnostic_carries_no_drive_or_unc_path() {
        let drive = host_diagnostic(
            br"emax-host: cannot use C:\Users\someone\AppData\Local\Temp\zzsecret-run\emax-boot.json: not found",
        )
        .expect("the host wrote a line");
        assert!(!drive.contains("zzsecret"), "{drive}");
        assert!(!drive.contains("Users"), "{drive}");
        assert!(drive.contains("<path>"), "{drive}");

        let unc = host_diagnostic(
            br"emax-host: cannot read \\server\share\zzsecret\title.exe: access denied",
        )
        .expect("the host wrote a line");
        assert!(!unc.contains("zzsecret"), "{unc}");
        assert!(unc.contains("<path>"), "{unc}");
    }

    #[test]
    fn a_panic_hook_location_is_scrubbed_from_the_diagnostic() {
        // A panic inside a registry crate prints its absolute source location, which carries the account name. The
        // default hook writes that line to the host's stderr before the attached host terminates, so it reaches the
        // launcher's first-line diagnostic.
        let stderr = br"thread 'main' (4242) panicked at C:\Users\someone\.cargo\registry\src\zzsecret-index\windows-0.62.0\src\core\mod.rs:12:5:
a registry crate panicked
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace";
        let message = host_diagnostic(stderr).expect("the hook wrote a line");
        assert!(!message.contains("zzsecret"), "{message}");
        assert!(!message.contains("registry"), "{message}");
        assert_eq!(message, "thread 'main' (4242) panicked at <path>");
    }

    #[test]
    fn a_host_with_a_bad_bootstrap_variable_names_no_directory() {
        let host = test_host_binary();
        let secret = ScratchDir::new("zzsecret-a2-host");
        let missing = secret.path().join("emax-boot.json");
        let output = std::process::Command::new(&host)
            .env("EMAX_BOOT", &missing)
            .output()
            .expect("the host binary starts");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code().map(|code| code as u32),
            Some(ExitCode::BadArguments as u32),
            "stderr:\n{stderr}"
        );
        assert!(stderr.contains("emax-boot.json"), "{stderr}");
        assert!(
            !stderr.contains("zzsecret"),
            "the host's stderr carries the operator directory:\n{stderr}"
        );

        let diagnostic = host_diagnostic(&output.stderr).expect("the host wrote a diagnostic");
        assert!(!diagnostic.contains("zzsecret"), "{diagnostic}");
        let report = RunReport::from_fold(
            fold(
                protocol::RunOutcome::UnknownExit,
                Some(ExitCode::BadArguments as u32),
            ),
            "basic.exe".to_owned(),
            Some(diagnostic),
        );
        let json = serde_json::to_string(&report).expect("the report serialises");
        assert!(
            !json.contains("zzsecret"),
            "run-report.json carries the operator directory: {json}"
        );
    }

    /// The `emax-host` binary beside the profile directory the test executables sit under.
    fn test_host_binary() -> PathBuf {
        let test_exe = std::env::current_exe().expect("the test executable has a path");
        let host = test_exe
            .parent()
            .and_then(Path::parent)
            .expect("the test executable sits in target/<profile>/deps")
            .join("emax-host.exe");
        assert!(
            host.is_file(),
            "the workspace test build puts the host at {host:?}"
        );
        host
    }

    #[test]
    fn only_one_exe_runs_and_none_or_several_are_refused() {
        let dir = ScratchDir::new("run-image");
        dir.write("title/game.exe", b"x");
        dir.write("title/notes.txt", b"x");
        dir.write("title/lib.dll", b"x");

        let image = resolve_image(&dir.path().join("title"), None).expect("the only exe runs");

        assert_eq!(image.file_name(), Some(std::ffi::OsStr::new("game.exe")));
        let explicit =
            resolve_image(&dir.path().join("title"), Some("game.exe")).expect("a named exe runs");
        assert_eq!(explicit, image);
    }

    #[test]
    fn several_exes_need_a_name_and_a_name_must_be_an_exe() {
        let dir = ScratchDir::new("run-several");
        dir.write("title/a.exe", b"x");
        dir.write("title/b.exe", b"x");
        dir.write("title/lib.dll", b"x");

        let error =
            resolve_image(&dir.path().join("title"), None).expect_err("two exes need a name");
        match error {
            RunError::Image { message, .. } => {
                assert!(message.contains('2'), "{message}");
                assert!(message.contains("--exe"), "{message}");
                assert!(
                    !message.contains("a.exe") && !message.contains("b.exe"),
                    "the refusal lists the title's image names: {message}"
                );
            }
            other => panic!("expected an image error, got {other:?}"),
        }

        for wrong in ["lib.dll", "missing.exe"] {
            let error = resolve_image(&dir.path().join("title"), Some(wrong))
                .expect_err("only an existing .exe can be named");
            assert!(
                matches!(error, RunError::Image { .. }),
                "{wrong}: {error:?}"
            );
        }

        let empty = ScratchDir::new("run-empty");
        let error = resolve_image(empty.path(), None).expect_err("an empty folder has no exe");
        assert!(matches!(error, RunError::Image { .. }), "{error:?}");
    }

    #[test]
    fn a_scratch_inside_the_title_folder_is_refused_before_anything_is_created() {
        let dir = ScratchDir::new("scratch-inside");
        dir.write("title/basic.exe", b"x");
        let title = dir.path().join("title");
        let host = PathBuf::from("emax-host.exe");

        for scratch in [
            title.clone(),
            title.join("target").join("emax-run"),
            title.join("..").join("title").join("scratch"),
        ] {
            let error = run_title(&title, None, &host, &scratch, RunOptions::default())
                .expect_err("a scratch inside the title folder must be refused");

            assert!(
                matches!(error, RunError::ScratchInsideTitle { .. }),
                "{scratch:?}: {error:?}"
            );
        }
        assert!(
            !title.join("target").exists() && !title.join("scratch").exists(),
            "nothing was created inside the title folder"
        );
    }

    #[test]
    fn a_name_with_a_directory_part_never_leaves_the_title_folder() {
        // The folder's neighbour holds an image named the same as one `--exe` could name; a path that reaches it is
        // not the title's image, and must be refused rather than run.
        let dir = ScratchDir::new("run-escape");
        dir.write("title/game.exe", b"x");
        dir.write("outside/game.exe", b"y");

        for escape in [
            "../outside/game.exe",
            r"..\outside\game.exe",
            "outside/game.exe",
            r"C:\outside\game.exe",
            "game.exe:stream",
        ] {
            let error = resolve_image(&dir.path().join("title"), Some(escape))
                .expect_err("an --exe with a directory part must be refused");
            assert!(
                matches!(error, RunError::Image { .. }),
                "{escape}: {error:?}"
            );
        }
    }

    #[test]
    fn an_exe_with_a_directory_part_reports_the_bare_file_rule() {
        // `--exe bin\game.exe` with game.exe present in the root is refused because an --exe is a bare file name,
        // not because game.exe is not an .exe: the message must state the rule that was broken.
        let dir = ScratchDir::new("run-bare-exe");
        dir.write("title/game.exe", b"x");

        let error = resolve_image(&dir.path().join("title"), Some(r"bin\game.exe"))
            .expect_err("an --exe with a directory part is refused");
        let shown = error.to_string();
        assert!(shown.contains("bare file name"), "{shown}");
        assert!(
            !shown.contains("game.exe is not an .exe"),
            "the refusal claims game.exe is missing from the root: {shown}"
        );
    }

    #[test]
    fn a_scratch_inside_the_title_names_temp_without_the_run_nonce() {
        let nonce = "4242-1700000000000000000-0";
        let error = RunError::ScratchInsideTitle {
            path: PathBuf::from("C:\\Temp").join("emax-run").join(nonce),
        };

        let shown = error.to_string();

        assert!(shown.contains("TEMP"), "{shown}");
        assert!(
            !shown.contains(nonce),
            "the message shows the run nonce: {shown}"
        );
        assert!(
            !shown.contains("emax-run"),
            "the message shows the scratch path: {shown}"
        );
    }

    #[test]
    fn the_report_serialises_in_the_plan_field_order() {
        let report = RunReport::from_fold(
            {
                let mut folded = fold(protocol::RunOutcome::Returned { code: 0x45 }, Some(0x45));
                folded.mapped = Some(protocol::MappedImage {
                    preferred_base: 0x1_4000_0000,
                    actual_base: 0x1_4000_0000,
                    relocated: false,
                    import_count: 0,
                });
                folded
            },
            "basic.exe".to_owned(),
            None,
        );

        let json = serde_json::to_string(&report).expect("the report serialises");

        assert_eq!(
            json,
            concat!(
                r#"{"schema_version":2,"title_exe":"basic.exe","outcome":"returned","refusal":null,"#,
                r#""damage":null,"exit_code":69,"child_exit_code":69,"timed_out":false,"#,
                r#""exception_like_exit":false,"protocol_complete":true,"protocol_fault":null,"#,
                r#""host_diagnostic":null,"startup_frames":3,"wire_bytes":100,"#,
                r#""retained_bytes":10,"mapped":true,"preferred_base":5368709120,"actual_base":5368709120,"#,
                r#""relocated":false,"import_count":0,"imports":[],"stub_total":0,"stub_calls":{},"#,
                r#""saturation_possible":false,"first_trap":null,"traps":[],"incomplete":null}"#
            )
        );
    }
}
