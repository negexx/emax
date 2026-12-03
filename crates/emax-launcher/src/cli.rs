//! Command-line front end: `emax-launcher inspect <title-dir> [--out <path>]`,
//! `emax-launcher run <title-dir> [--exe <file>] [--out <path>] [--require-preferred] [--timeout <seconds>]
//! [--relocate] [--overlay <absolute-dir>] [-- <title args...>]`,
//! `emax-launcher census <title-dir> [--exe <file>] [--out <path>] [--detail <path>]`
//! and `emax-launcher summarize <run-report.json> [--out <path>]`.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use emax_loader::BasePolicy;
use serde::Serialize;

use crate::census::{
    self, CENSUS_DETAIL_FILE_NAME, CENSUS_SCHEMA_VERSION, CensusDetail, CensusError,
};
use crate::inspect::{self, InspectError};
use crate::run::{self, DEFAULT_TIMEOUT, RunError, RunReport, file_name_only};
use crate::summary::{self, ModuleBucket, SummaryError};

const USAGE: &str = "usage: emax-launcher inspect <title-dir> [--out <path>]\n       \
emax-launcher run <title-dir> [--exe <file>] [--out <path>] [--require-preferred] [--timeout <seconds>] [--relocate] [--overlay <absolute-dir>] [-- <title args...>]\n       \
emax-launcher summarize <run-report.json> [--out <path>]\n       \
emax-launcher census <title-dir> [--exe <file>] [--out <path>] [--detail <path>]";
const DEFAULT_INSPECT_OUT: &str = "report.json";
const DEFAULT_RUN_OUT: &str = "run-report.json";
const DEFAULT_SUMMARY_OUT: &str = "a5-summary.json";
const DEFAULT_CENSUS_OUT: &str = "census.json";
/// The cap on a persisted run report: the same 64 MiB the summarizer reads.
pub const RUN_REPORT_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Debug)]
pub enum CliError {
    Usage(String),
    Inspect(InspectError),
    Run(RunError),
    Census(CensusError),
    Summarize(SummaryError),
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    Stdout(std::io::Error),
    Serialize(serde_json::Error),
}

impl CliError {
    /// The launcher's own process exit code for a failed command.
    ///
    /// `2` is a usage error and `1` is a launcher-side failure (I/O, spawn, descriptor). A run that produced a report
    /// is not an error at all: its code is [`run`]'s `Ok` value, and every unconfirmed run is a report with code `1`.
    pub fn exit_code(&self) -> u32 {
        match self {
            Self::Usage(_) => 2,
            Self::Inspect(_)
            | Self::Run(_)
            | Self::Census(_)
            | Self::Summarize(_)
            | Self::Write { .. }
            | Self::Stdout(_)
            | Self::Serialize(_) => 1,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) => f.write_str(message),
            Self::Inspect(err) => write!(f, "{err}"),
            Self::Run(err) => write!(f, "{err}"),
            Self::Census(err) => write!(f, "{err}"),
            Self::Summarize(err) => write!(f, "{err}"),
            Self::Write { path, source } => {
                write!(f, "cannot write {}: {source}", file_name_only(path))
            }
            Self::Stdout(source) => write!(f, "cannot write output: {source}"),
            Self::Serialize(err) => write!(f, "cannot serialise report: {err}"),
        }
    }
}

impl std::error::Error for CliError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Usage(_) => None,
            Self::Inspect(err) => Some(err),
            Self::Run(err) => Some(err),
            Self::Census(err) => Some(err),
            Self::Summarize(err) => Some(err),
            Self::Write { source, .. } | Self::Stdout(source) => Some(source),
            Self::Serialize(err) => Some(err),
        }
    }
}

/// Runs the launcher's command line and returns the code the process must end with.
///
/// `inspect` and `help` return `0`; a run returns the report's own `exit_code`, so a title's `0x46`, a trap's
/// `0xE0A0_0002`, a parent timeout's `0xE0A0_0004` or an unconfirmed run's `1` is the launcher's code too. Errors
/// carry theirs through [`CliError::exit_code`].
pub fn run<W: Write>(args: &[OsString], stdout: &mut W) -> Result<u32, CliError> {
    let mut stderr = std::io::stderr();
    run_with(args, stdout, &mut stderr)
}

/// [`run`] with both output streams injected, so the host diagnostic a run repeats can be asserted without touching
/// the test process's stderr.
pub fn run_with<W: Write, E: Write>(
    args: &[OsString],
    stdout: &mut W,
    stderr: &mut E,
) -> Result<u32, CliError> {
    match parse_args(args)? {
        Command::Help => {
            writeln!(stdout, "{USAGE}").map_err(CliError::Stdout)?;
            Ok(0)
        }
        Command::Inspect(InspectArgs { title_dir, out }) => {
            inspect_title(&title_dir, &out, stdout).map(|()| 0)
        }
        Command::Run(RunArgs {
            title_dir,
            exe,
            out,
            base_policy,
            timeout,
            title_args,
            overlay,
        }) => run_title(
            &title_dir,
            exe.as_deref(),
            &out,
            run::RunOptions {
                base_policy,
                timeout,
                title_args: &title_args,
            },
            overlay.as_deref(),
            stdout,
            stderr,
        ),
        Command::Summarize(SummarizeArgs { input, out }) => {
            summarize_report(&input, out.as_deref(), stdout).map(|()| 0)
        }
        Command::Census(CensusArgs {
            title_dir,
            exe,
            out,
            detail,
        }) => census_title(&title_dir, exe.as_deref(), &out, detail.as_deref(), stdout).map(|()| 0),
    }
}

/// Reads one persisted run report and writes its bounded, sanitized summary.
fn summarize_report<W: Write>(
    input: &Path,
    out: Option<&Path>,
    stdout: &mut W,
) -> Result<(), CliError> {
    let out = out.map_or_else(|| default_summary_out(input), Path::to_path_buf);
    // The alias check runs before the report is read or anything is written, so a summary can never replace the
    // evidence it summarizes.
    check_summary_alias(input, &out)?;
    let file =
        fs::File::open(input).map_err(|source| CliError::Summarize(SummaryError::Read(source)))?;
    let summary = summary::summarize(file).map_err(CliError::Summarize)?;
    summary::write_summary(&out, &summary).map_err(CliError::Summarize)?;
    writeln!(stdout, "{}", summary.line()).map_err(CliError::Stdout)?;
    Ok(())
}

/// The default summary path: `a5-summary.json` beside the input report, never in the working directory.
fn default_summary_out(input: &Path) -> PathBuf {
    let parent = match input.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    parent.join(DEFAULT_SUMMARY_OUT)
}

/// Refuses an output path that is the input report. Both sides are canonicalised — symlinks and `..` resolved — and
/// the comparison is case-insensitive on Windows, where the file system is. When the output already exists its file
/// identity is compared too: an NTFS hard link has its own canonical path but names the input's very file, so the
/// path check alone would let the write truncate the report it is meant to summarise.
fn check_summary_alias(input: &Path, out: &Path) -> Result<(), CliError> {
    let input_path = fs::canonicalize(input)
        .map_err(|source| CliError::Summarize(SummaryError::Read(source)))?;
    let out_path = canonical_allow_missing(out).map_err(|source| {
        CliError::Summarize(SummaryError::Output {
            path: out.to_path_buf(),
            source,
        })
    })?;
    if same_path(&input_path, &out_path) {
        return Err(summary_alias_error(out));
    }
    #[cfg(windows)]
    {
        let input_identity = file_identity(input)
            .map_err(|source| CliError::Summarize(SummaryError::Read(source)))?;
        match file_identity(&out_path) {
            Ok(out_identity) if out_identity == input_identity => {
                return Err(summary_alias_error(out));
            }
            // A destination that does not exist yet cannot alias the input.
            Ok(_) => {}
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(CliError::Summarize(SummaryError::Output {
                    path: out.to_path_buf(),
                    source,
                }));
            }
        }
    }
    Ok(())
}

fn summary_alias_error(out: &Path) -> CliError {
    CliError::Usage(format!(
        "refusing to overwrite the input report: {}",
        file_name_only(out)
    ))
}

/// The identity Windows gives one file: the volume serial and the 64-bit file index. Two names for the same file —
/// a hard link, or a second path to it — share both even when their canonical paths differ.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    volume_serial: u32,
    file_index: u64,
}

/// The identity of the file `path` currently names, read from an opened handle rather than the path's spelling.
#[cfg(windows)]
fn file_identity(path: &Path) -> std::io::Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let file = fs::File::open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle stays open for as long as `file` lives, and `info` is a live writable structure of the
    // exact type GetFileInformationByHandle writes.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|error| std::io::Error::from_raw_os_error(win32_code(&error)))?;
    Ok(FileIdentity {
        volume_serial: info.dwVolumeSerialNumber,
        file_index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    })
}

/// The Win32 error inside a `windows` error, which wraps Win32 codes as `HRESULT_FROM_WIN32`.
#[cfg(windows)]
fn win32_code(error: &windows::core::Error) -> i32 {
    let hresult = error.code().0 as u32;
    if hresult & 0xFFFF_0000 == 0x8007_0000 {
        (hresult & 0xFFFF) as i32
    } else {
        hresult as i32
    }
}

/// `path` canonicalised even when it does not exist yet: the parent is resolved and the missing final name appended.
fn canonical_allow_missing(path: &Path) -> std::io::Result<PathBuf> {
    if let Ok(canonical) = fs::canonicalize(path) {
        return Ok(canonical);
    }
    let absolute = std::path::absolute(path)?;
    let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name()) else {
        return Ok(absolute);
    };
    Ok(fs::canonicalize(parent)?.join(name))
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn inspect_title<W: Write>(title_dir: &Path, out: &Path, stdout: &mut W) -> Result<(), CliError> {
    if !title_dir.is_dir() {
        return Err(CliError::Usage(format!(
            "not a title folder: {}",
            file_name_only(title_dir)
        )));
    }
    check_out(title_dir, out)?;
    let report = inspect::inspect_dir(title_dir).map_err(CliError::Inspect)?;
    write_json(out, &report)?;
    for image in &report.images {
        writeln!(stdout, "{}", image.summary()).map_err(CliError::Stdout)?;
    }
    Ok(())
}

/// Censuses one root image and writes the fixed-label summary and, when asked for, the local detail listing.
///
/// Every guard runs before the image is read and before either file is written: a detail listing under any basename
/// but the fixed local-only name, a destination inside the title folder, a detail destination that resolves to the
/// summary's own file, and an image that is a symbolic link or reparse point are all refused. Stdout carries only the
/// fixed-label line [`census::Census::line`] builds.
fn census_title<W: Write>(
    title_dir: &Path,
    exe: Option<&str>,
    out: &Path,
    detail: Option<&Path>,
    stdout: &mut W,
) -> Result<(), CliError> {
    if !title_dir.is_dir() {
        return Err(CliError::Usage(format!(
            "not a title folder: {}",
            file_name_only(title_dir)
        )));
    }
    check_out(title_dir, out)?;
    if let Some(detail) = detail {
        check_detail_name(detail)?;
        check_out(title_dir, detail)?;
        check_census_alias(out, detail)?;
    }
    let image = run::resolve_image(title_dir, exe).map_err(CliError::Run)?;
    let metadata = fs::symlink_metadata(&image)
        .map_err(|source| CliError::Census(CensusError::Read(source)))?;
    if is_link_or_reparse(&metadata) {
        return Err(CliError::Usage(format!(
            "refusing to census a symbolic link or reparse point image: {}",
            file_name_only(&image)
        )));
    }
    let census = census::census_image(&image).map_err(CliError::Census)?;
    let summary = census.summary().map_err(CliError::Census)?;
    let listing = CensusDetail {
        schema_version: CENSUS_SCHEMA_VERSION,
        local_only: true,
        rows: census.rows(),
    };
    // The detail listing is written first: a failed detail write must leave no summary that looks like success.
    if let Some(detail) = detail {
        write_json_replacing(detail, &listing)?;
    }
    write_json_replacing(out, &summary)?;
    writeln!(stdout, "{}", census.line()).map_err(CliError::Stdout)?;
    Ok(())
}

/// Refuses a detail listing under any basename but the one fixed local-only name, case-insensitively on Windows.
fn check_detail_name(detail: &Path) -> Result<(), CliError> {
    let named = detail
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case(CENSUS_DETAIL_FILE_NAME));
    if named {
        Ok(())
    } else {
        Err(CliError::Usage(format!(
            "the detail listing must be named {CENSUS_DETAIL_FILE_NAME}"
        )))
    }
}

/// Refuses a detail destination that resolves to the summary's own file. Both sides are canonicalised even when they
/// do not exist yet, and the comparison is case-insensitive on Windows, where the file system is.
fn check_census_alias(out: &Path, detail: &Path) -> Result<(), CliError> {
    let out_path = canonical_allow_missing(out).map_err(|source| CliError::Write {
        path: out.to_path_buf(),
        source,
    })?;
    let detail_path = canonical_allow_missing(detail).map_err(|source| CliError::Write {
        path: detail.to_path_buf(),
        source,
    })?;
    if !same_path(&out_path, &detail_path) {
        return Ok(());
    }
    Err(CliError::Usage(format!(
        "refusing to write the census summary and the detail listing to the same file: {}",
        file_name_only(detail)
    )))
}

fn run_title<W: Write, E: Write>(
    title_dir: &Path,
    exe: Option<&str>,
    out: &Path,
    options: run::RunOptions<'_>,
    overlay: Option<&Path>,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<u32, CliError> {
    if !title_dir.is_dir() {
        return Err(CliError::Usage(format!(
            "not a title folder: {}",
            file_name_only(title_dir)
        )));
    }
    check_out(title_dir, out)?;
    let overlay = overlay.map(resolve_overlay_root).transpose()?;
    let scratch = scratch_dir();
    if let Some(root) = &overlay {
        check_overlay_paths(out, root, &scratch)?;
    }
    let host = host_path()?;
    let report =
        run::run_title_with_overlay(title_dir, exe, &host, &scratch, options, overlay.as_deref())
            .map_err(CliError::Run)?;
    finish_run(report, out, stdout, stderr)
}

/// The operator's overlay root exactly as given: absolute and an existing directory, never canonicalised, so the
/// core's mount checks see every component of the spelling that was typed.
fn resolve_overlay_root(root: &Path) -> Result<PathBuf, CliError> {
    if !root.is_absolute() {
        return Err(CliError::Usage(format!(
            "--overlay must be absolute: {}",
            file_name_only(root)
        )));
    }
    if !root.is_dir() {
        return Err(CliError::Usage(format!(
            "--overlay is not an existing directory: {}",
            file_name_only(root)
        )));
    }
    Ok(root.to_path_buf())
}

/// Refuses a run whose report or scratch directory would land inside the overlay, or whose overlay would land inside
/// the run's scratch directory. Every side is the resolved spelling the launcher and the host actually use, and the
/// prefix comparison is case-insensitive on Windows, where two spellings one case apart name the same directory.
fn check_overlay_paths(out: &Path, overlay: &Path, scratch: &Path) -> Result<(), CliError> {
    let root = fs::canonicalize(overlay).map_err(|source| {
        CliError::Run(RunError::Io {
            path: overlay.to_path_buf(),
            source,
        })
    })?;
    let out_path = canonical_allow_missing(out).map_err(|source| CliError::Write {
        path: out.to_path_buf(),
        source,
    })?;
    if path_is_within(&out_path, &root) {
        return Err(CliError::Usage(format!(
            "refusing to write the run report {} inside the overlay {}",
            file_name_only(out),
            file_name_only(overlay)
        )));
    }
    let scratch_path = run::canonicalize_allow_missing(scratch).map_err(CliError::Run)?;
    if path_is_within(&scratch_path, &root) {
        return Err(CliError::Usage(format!(
            "refusing to use the run scratch directory {} inside the overlay {}",
            file_name_only(scratch),
            file_name_only(overlay)
        )));
    }
    if path_is_within(&root, &scratch_path) {
        return Err(CliError::Usage(format!(
            "refusing to use the overlay {} inside the run scratch directory {}",
            file_name_only(overlay),
            file_name_only(scratch)
        )));
    }
    Ok(())
}

/// True when `inner` is `outer` or lies inside it, comparing components case-insensitively on Windows, where the file
/// system is.
fn path_is_within(inner: &Path, outer: &Path) -> bool {
    #[cfg(windows)]
    {
        let inner: Vec<Component<'_>> = inner.components().collect();
        let outer: Vec<Component<'_>> = outer.components().collect();
        inner.len() >= outer.len()
            && inner.iter().zip(&outer).all(|(a, b)| {
                a.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
            })
    }
    #[cfg(not(windows))]
    {
        inner.starts_with(outer)
    }
}

/// Writes `report` and its summary, then returns the code the launcher ends with: the run's own, unless the complete
/// encoding would cross the report budget, which is a launcher-side failure.
///
/// A produced report is not an error: whatever the title returned (or the host's reserved code when the title
/// trapped) is the launcher's process exit code, so a caller can read the run's result from the exit status alone.
/// When the budget overruns, the summary describes the small report that was actually written and this returns `1`.
fn finish_run<W: Write, E: Write>(
    report: RunReport,
    out: &Path,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<u32, CliError> {
    finish_run_with_budget(report, out, stdout, stderr, RUN_REPORT_LIMIT)
}

/// [`finish_run`] with the report budget injected, so the overrun summary is testable without a 64 MiB report.
fn finish_run_with_budget<W: Write, E: Write>(
    report: RunReport,
    out: &Path,
    stdout: &mut W,
    stderr: &mut E,
    budget: u64,
) -> Result<u32, CliError> {
    let persisted = write_run_report_with_budget(out, &report, budget)?;
    // The title's identity, its import names and the trap text stay in `run-report.json`; the terminal line carries
    // only fixed tokens, counts and the fixed module bucket, like the census line. Audit A-3, decision D3(a).
    if let Some(limit) = persisted.over_budget {
        writeln!(
            stdout,
            "run: {} exit {:#04x}, report over its {limit} byte budget; wrote the incomplete report",
            report.outcome, persisted.code,
        )
        .map_err(CliError::Stdout)?;
    } else {
        writeln!(
            stdout,
            "run: {} exit {:#04x}, {} imports, {} stub imports called, {} traps",
            report.outcome,
            persisted.code,
            report.imports.len(),
            report.stub_calls.len(),
            report.traps.len()
        )
        .map_err(CliError::Stdout)?;
    }
    if let Some(trap) = &report.first_trap {
        writeln!(
            stdout,
            "trap: {} in {}",
            trap.kind,
            ModuleBucket::classify(&trap.dll).as_str()
        )
        .map_err(CliError::Stdout)?;
    }
    // The host's one-line diagnostic is repeated on the launcher's stderr, including for a run that was not
    // confirmed; the report keeps the same bounded line.
    if let Some(message) = &report.host_diagnostic {
        writeln!(stderr, "{message}").map_err(CliError::Stdout)?;
    }
    Ok(persisted.code)
}

/// Writes `value` as pretty JSON with a trailing newline, so the file ends where a reader expects.
pub(crate) fn write_json<T: serde::Serialize>(out: &Path, value: &T) -> Result<(), CliError> {
    let mut json = serde_json::to_string_pretty(value).map_err(CliError::Serialize)?;
    json.push('\n');
    fs::write(out, json).map_err(|source| CliError::Write {
        path: out.to_path_buf(),
        source,
    })
}

/// Writes `value` as pretty JSON with a trailing newline, publishing it through a temporary file in `out`'s parent
/// directory that is renamed over `out` once it is complete.
///
/// The destination is never opened for writing, so an output that still aliases the input — a link a check missed,
/// or one created after it — cannot truncate the input in place: replacing the destination's name installs the new
/// file under that name and leaves every other name of the original file untouched.
pub(crate) fn write_json_replacing<T: serde::Serialize + ?Sized>(
    out: &Path,
    value: &T,
) -> Result<(), CliError> {
    let mut json = serde_json::to_string_pretty(value).map_err(CliError::Serialize)?;
    json.push('\n');
    write_replacing(out, json.as_bytes()).map_err(|source| CliError::Write {
        path: out.to_path_buf(),
        source,
    })
}

fn write_replacing(out: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let (temp_path, mut file) = create_temp_beside(out)?;
    let temp = TempOutput(temp_path);
    file.write_all(bytes)?;
    file.flush()?;
    drop(file);
    fs::rename(&temp.0, out)
}

/// Removes the temporary path when the write that created it does not reach its rename. A successful rename leaves
/// nothing at the temporary path, so the removal after it is a harmless no-op.
struct TempOutput(PathBuf);

impl Drop for TempOutput {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Creates a fresh, empty temporary file in `out`'s parent directory, so the replacing rename stays on one volume.
fn create_temp_beside(out: &Path) -> std::io::Result<(PathBuf, fs::File)> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = match out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    for _ in 0..64 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".emax-summary-{}-{nonce}-{counter}.tmp",
            std::process::id()
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "cannot create a unique temporary file",
    ))
}

/// The code the launcher returns and whether the persisted report is the small budget fallback.
struct Persisted {
    code: u32,
    /// The cap the complete encoding crossed, when it did.
    over_budget: Option<u64>,
}

/// Persists a run report under [`RUN_REPORT_LIMIT`]. A complete encoding that would cross the cap is replaced by a
/// small explicit incomplete report that keeps the outcome and the budget reason.
///
/// The code and the budget outcome are returned together so the summary never reports a different status from the
/// file that was written.
fn write_run_report_with_budget(
    out: &Path,
    report: &RunReport,
    budget: u64,
) -> Result<Persisted, CliError> {
    match write_bounded(out, report, budget) {
        Ok(()) => Ok(Persisted {
            code: report.exit_code,
            over_budget: None,
        }),
        Err(BoundedWrite::OverBudget) => {
            let small = IncompleteReport::new(report, budget);
            write_bounded(out, &small, budget)
                .map_err(|failure| failure.into_error(out.to_path_buf()))?;
            Ok(Persisted {
                code: 1,
                over_budget: Some(budget),
            })
        }
        Err(failure) => Err(failure.into_error(out.to_path_buf())),
    }
}

/// The small report written when the complete one does not fit the budget. It keeps the fields a reader needs to know
/// what happened and deliberately omits the import rows that caused the overrun.
#[derive(Serialize)]
struct IncompleteReport<'a> {
    schema_version: u32,
    title_exe: &'a str,
    outcome: &'a str,
    refusal: &'a Option<String>,
    damage: &'a Option<String>,
    exit_code: u32,
    child_exit_code: Option<u32>,
    timed_out: bool,
    exception_like_exit: bool,
    protocol_complete: bool,
    host_diagnostic: &'a Option<String>,
    incomplete: IncompleteMarker,
}

#[derive(Serialize)]
struct IncompleteMarker {
    reason: &'static str,
    limit: Option<u64>,
}

impl<'a> IncompleteReport<'a> {
    fn new(report: &'a RunReport, budget: u64) -> Self {
        Self {
            schema_version: crate::protocol::RUN_REPORT_SCHEMA_VERSION,
            title_exe: &report.title_exe,
            outcome: &report.outcome,
            refusal: &report.refusal,
            damage: &report.damage,
            exit_code: 1,
            child_exit_code: report.child_exit_code,
            timed_out: report.timed_out,
            exception_like_exit: report.exception_like_exit,
            protocol_complete: report.protocol_complete,
            host_diagnostic: &report.host_diagnostic,
            incomplete: IncompleteMarker {
                reason: "report_budget",
                limit: Some(budget),
            },
        }
    }
}

/// The two ways one bounded write can fail.
enum BoundedWrite {
    OverBudget,
    Io(std::io::Error),
}

impl BoundedWrite {
    fn into_error(self, path: PathBuf) -> CliError {
        match self {
            Self::OverBudget => CliError::Write {
                path,
                source: std::io::Error::new(
                    std::io::ErrorKind::FileTooLarge,
                    "the report is over its budget",
                ),
            },
            Self::Io(source) => CliError::Write { path, source },
        }
    }
}

/// Serialises `value` as pretty JSON with a trailing newline, refusing to write more than `budget` bytes, and
/// publishes it through a temporary file in `out`'s parent directory that is renamed over `out` once it is complete.
///
/// The destination is never opened for writing, so an `out` that is a hard link into the overlay cannot truncate the
/// file it names: the rename replaces only the link's directory entry and leaves the overlay's copy untouched. A
/// refusal, a serialization or I/O failure, or an over-budget encoding removes the temporary file and leaves the
/// destination as it was.
fn write_bounded<T: serde::Serialize + ?Sized>(
    out: &Path,
    value: &T,
    budget: u64,
) -> Result<(), BoundedWrite> {
    let (temp_path, file) = create_temp_beside(out).map_err(BoundedWrite::Io)?;
    let temp = TempOutput(temp_path);
    let mut writer = BudgetWriter {
        file,
        written: 0,
        budget,
    };
    match serde_json::to_writer_pretty(&mut writer, value) {
        Ok(()) => {}
        Err(error) if error.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) => {
            return Err(BoundedWrite::OverBudget);
        }
        Err(error) => {
            return Err(BoundedWrite::Io(std::io::Error::other(error)));
        }
    }
    writer
        .write_all(b"\n")
        .and_then(|()| writer.flush())
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::FileTooLarge {
                BoundedWrite::OverBudget
            } else {
                BoundedWrite::Io(error)
            }
        })?;
    // The handle must be closed before the rename replaces the destination's name.
    drop(writer);
    fs::rename(&temp.0, out).map_err(BoundedWrite::Io)
}

/// A file writer that fails with `FileTooLarge` at the budget, before it writes the byte that would cross it.
struct BudgetWriter {
    file: fs::File,
    written: u64,
    budget: u64,
}

impl Write for BudgetWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if self.written.saturating_add(buffer.len() as u64) > self.budget {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "the report is over its budget",
            ));
        }
        self.file.write_all(buffer)?;
        self.written = self.written.saturating_add(buffer.len() as u64);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// The scratch directory one run owns: `<system temp>/emax-run/<launcher pid>-<nonce>-<counter>/`.
///
/// Never relative to the working directory: the launcher may be started from inside the title folder, whose tree must
/// stay byte-identical, and a relative scratch would put the host's TLS carrier there. `run::run_title` also refuses
/// any scratch that resolves inside the title folder, so a `TEMP` pointing there fails the run instead of writing.
///
/// The nonce is this invocation's start time in nanoseconds and the counter is process-local, so two invocations in
/// one process or with a reused pid never share a directory. A pid alone is not unique over time: a stale directory
/// from a crashed launcher whose pid was reused would hold an `emax-boot.json` the next run refuses to replace.
fn scratch_dir() -> PathBuf {
    static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let counter = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir()
        .join("emax-run")
        .join(format!("{}-{nonce}-{counter}", std::process::id()))
}

/// `emax-host.exe`, beside this executable.
fn host_path() -> Result<PathBuf, CliError> {
    let current = std::env::current_exe()
        .map_err(|source| CliError::Write {
            path: PathBuf::from("emax-host.exe"),
            source,
        })?
        .with_file_name("emax-host.exe");
    Ok(current)
}

#[derive(Debug)]
enum Command {
    Help,
    Inspect(InspectArgs),
    Run(RunArgs),
    Census(CensusArgs),
    Summarize(SummarizeArgs),
}

#[derive(Debug)]
struct InspectArgs {
    title_dir: PathBuf,
    out: PathBuf,
}

#[derive(Debug)]
struct CensusArgs {
    title_dir: PathBuf,
    exe: Option<String>,
    out: PathBuf,
    detail: Option<PathBuf>,
}

#[derive(Debug)]
struct RunArgs {
    title_dir: PathBuf,
    exe: Option<String>,
    out: PathBuf,
    base_policy: BasePolicy,
    timeout: Duration,
    title_args: Vec<OsString>,
    overlay: Option<PathBuf>,
}

#[derive(Debug)]
struct SummarizeArgs {
    input: PathBuf,
    out: Option<PathBuf>,
}

fn parse_args(args: &[OsString]) -> Result<Command, CliError> {
    let usage = || CliError::Usage(USAGE.to_string());
    let first = args.first().map(OsString::as_os_str);
    if first == Some(OsStr::new("-h")) || first == Some(OsStr::new("--help")) {
        return Ok(Command::Help);
    }
    match first {
        Some(command) if command == OsStr::new("inspect") => parse_inspect(&args[1..]),
        Some(command) if command == OsStr::new("run") => parse_run(&args[1..]),
        Some(command) if command == OsStr::new("summarize") => parse_summarize(&args[1..]),
        Some(command) if command == OsStr::new("census") => parse_census(&args[1..]),
        _ => Err(usage()),
    }
}

fn parse_inspect(args: &[OsString]) -> Result<Command, CliError> {
    let usage = || CliError::Usage(USAGE.to_string());
    let mut title_dir = None;
    let mut out = None;
    let mut positional_only = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if !positional_only {
            if arg == "--" {
                positional_only = true;
                continue;
            }
            if arg == "-h" || arg == "--help" {
                return Ok(Command::Help);
            }
            if arg == "--out" {
                let value = rest.next().ok_or_else(usage)?;
                if out.replace(PathBuf::from(value)).is_some() {
                    return Err(usage());
                }
                continue;
            }
            if arg.to_string_lossy().starts_with('-') {
                return Err(usage());
            }
        }
        if title_dir.replace(PathBuf::from(arg)).is_some() {
            return Err(usage());
        }
    }
    Ok(Command::Inspect(InspectArgs {
        title_dir: title_dir.ok_or_else(usage)?,
        out: out.unwrap_or_else(|| PathBuf::from(DEFAULT_INSPECT_OUT)),
    }))
}

fn parse_census(args: &[OsString]) -> Result<Command, CliError> {
    let usage = || CliError::Usage(USAGE.to_string());
    let mut title_dir = None;
    let mut exe = None;
    let mut out = None;
    let mut detail = None;
    let mut positional_only = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if !positional_only {
            if arg == "--" {
                positional_only = true;
                continue;
            }
            if arg == "-h" || arg == "--help" {
                return Ok(Command::Help);
            }
            if arg == "--exe" {
                let value = rest.next().ok_or_else(usage)?;
                let name = value.to_str().ok_or_else(usage)?;
                if exe.replace(name.to_owned()).is_some() {
                    return Err(usage());
                }
                continue;
            }
            if arg == "--out" {
                let value = rest.next().ok_or_else(usage)?;
                if out.replace(PathBuf::from(value)).is_some() {
                    return Err(usage());
                }
                continue;
            }
            if arg == "--detail" {
                let value = rest.next().ok_or_else(usage)?;
                if detail.replace(PathBuf::from(value)).is_some() {
                    return Err(usage());
                }
                continue;
            }
            if arg.to_string_lossy().starts_with('-') {
                return Err(usage());
            }
        }
        if title_dir.replace(PathBuf::from(arg)).is_some() {
            return Err(usage());
        }
    }
    Ok(Command::Census(CensusArgs {
        title_dir: title_dir.ok_or_else(usage)?,
        exe,
        out: out.unwrap_or_else(|| PathBuf::from(DEFAULT_CENSUS_OUT)),
        detail,
    }))
}

fn parse_run(args: &[OsString]) -> Result<Command, CliError> {
    let usage = || CliError::Usage(USAGE.to_string());
    let mut title_dir = None;
    let mut exe = None;
    let mut out = None;
    let mut overlay = None;
    let mut require_preferred = false;
    let mut relocate = false;
    let mut timeout = DEFAULT_TIMEOUT;
    let mut title_args: Vec<OsString> = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg == "--" {
            // Everything after `--` belongs to the title's own command line, never to the launcher.
            title_args.extend(rest.by_ref().cloned());
            break;
        }
        if arg == "-h" || arg == "--help" {
            return Ok(Command::Help);
        }
        if arg == "--exe" {
            let value = rest.next().ok_or_else(usage)?;
            let name = value.to_str().ok_or_else(usage)?;
            if exe.replace(name.to_owned()).is_some() {
                return Err(usage());
            }
            continue;
        }
        if arg == "--out" {
            let value = rest.next().ok_or_else(usage)?;
            if out.replace(PathBuf::from(value)).is_some() {
                return Err(usage());
            }
            continue;
        }
        if arg == "--overlay" {
            let value = rest.next().ok_or_else(usage)?;
            if overlay.replace(PathBuf::from(value)).is_some() {
                return Err(usage());
            }
            continue;
        }
        if arg == "--require-preferred" {
            require_preferred = true;
            continue;
        }
        if arg == "--relocate" {
            relocate = true;
            continue;
        }
        if arg == "--timeout" {
            let value = rest.next().ok_or_else(usage)?;
            let seconds: u64 = value
                .to_str()
                .and_then(|value| value.parse().ok())
                .ok_or_else(usage)?;
            let millis = seconds.checked_mul(1000).ok_or_else(usage)?;
            if seconds == 0 || u32::try_from(millis).is_err() {
                return Err(usage());
            }
            timeout = Duration::from_secs(seconds);
            continue;
        }
        if arg.to_string_lossy().starts_with('-') {
            return Err(usage());
        }
        if title_dir.replace(PathBuf::from(arg)).is_some() {
            return Err(usage());
        }
    }
    if require_preferred && relocate {
        return Err(usage());
    }
    let base_policy = if require_preferred {
        BasePolicy::RequirePreferred
    } else if relocate {
        BasePolicy::ForceRelocate
    } else {
        BasePolicy::AllowRelocate
    };
    Ok(Command::Run(RunArgs {
        title_dir: title_dir.ok_or_else(usage)?,
        exe,
        out: out.unwrap_or_else(|| PathBuf::from(DEFAULT_RUN_OUT)),
        base_policy,
        timeout,
        title_args,
        overlay,
    }))
}

fn parse_summarize(args: &[OsString]) -> Result<Command, CliError> {
    let usage = || CliError::Usage(USAGE.to_string());
    let mut input = None;
    let mut out = None;
    let mut positional_only = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if !positional_only {
            if arg == "--" {
                positional_only = true;
                continue;
            }
            if arg == "-h" || arg == "--help" {
                return Ok(Command::Help);
            }
            if arg == "--out" {
                let value = rest.next().ok_or_else(usage)?;
                if out.replace(PathBuf::from(value)).is_some() {
                    return Err(usage());
                }
                continue;
            }
            if arg.to_string_lossy().starts_with('-') {
                return Err(usage());
            }
        }
        if input.replace(PathBuf::from(arg)).is_some() {
            return Err(usage());
        }
    }
    Ok(Command::Summarize(SummarizeArgs {
        input: input.ok_or_else(usage)?,
        out,
    }))
}

fn check_out(title_dir: &Path, out: &Path) -> Result<(), CliError> {
    if fs::symlink_metadata(out).is_ok_and(|meta| is_link_or_reparse(&meta)) {
        return Err(CliError::Usage(format!(
            "refusing to write through a symbolic link or reparse point: {}",
            file_name_only(out)
        )));
    }
    let root = fs::canonicalize(title_dir).map_err(|source| {
        CliError::Inspect(InspectError::Io {
            path: title_dir.to_path_buf(),
            source,
        })
    })?;
    let parent = match out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent = fs::canonicalize(parent).map_err(|source| CliError::Write {
        path: out.to_path_buf(),
        source,
    })?;
    let existing = fs::canonicalize(out).ok();
    if parent.starts_with(&root) || existing.is_some_and(|target| target.starts_with(&root)) {
        return Err(CliError::Usage(format!(
            "refusing to write {} inside the title folder",
            file_name_only(out)
        )));
    }
    Ok(())
}

fn is_link_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT: set for symbolic links and junctions.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::test_support::{ScratchDir, a5_prerequisite_image, pe32plus_with_export_dir};

    fn run_args(items: &[&OsStr]) -> Result<u32, CliError> {
        let owned: Vec<OsString> = items.iter().map(|item| item.to_os_string()).collect();
        run(&owned, &mut Vec::new())
    }

    fn parse(items: &[&str]) -> Result<Command, CliError> {
        let owned: Vec<OsString> = items.iter().map(OsString::from).collect();
        parse_args(&owned)
    }

    #[test]
    fn out_inside_title_dir_is_refused() {
        let dir = ScratchDir::new("out-inside");
        dir.write("sub/keep.txt", b"x");
        let out_top = dir.path().join("report.json");
        let out_nested = dir.path().join("sub").join("report.json");

        for out in [&out_top, &out_nested] {
            let err = run_args(&[
                OsStr::new("inspect"),
                dir.path().as_os_str(),
                OsStr::new("--out"),
                out.as_os_str(),
            ])
            .expect_err("an --out inside the title folder must be refused");

            assert!(matches!(err, CliError::Usage(_)));
            assert_eq!(err.exit_code(), 2);
            assert!(!out.exists());
        }
    }

    #[test]
    fn run_out_inside_title_dir_is_refused() {
        let dir = ScratchDir::new("run-out-inside");
        dir.write("title/basic.exe", b"x");
        let out = dir.path().join("title").join("run-report.json");

        let err = run_args(&[
            OsStr::new("run"),
            dir.path().join("title").as_os_str(),
            OsStr::new("--out"),
            out.as_os_str(),
        ])
        .expect_err("a run report inside the title folder must be refused");

        assert!(matches!(err, CliError::Usage(_)));
        assert!(!out.exists());
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::print_stderr)]
    fn out_that_is_a_dangling_symlink_is_refused() {
        use std::os::windows::fs::symlink_file;

        let dir = ScratchDir::new("dangling-out");
        let target = dir.path().join("written.json");
        let out = dir.path().join("link.json");
        if let Err(err) = symlink_file(&target, &out) {
            eprintln!("skipping dangling-symlink test: cannot create symlinks ({err})");
            return;
        }

        let err = run_args(&[
            OsStr::new("inspect"),
            dir.path().as_os_str(),
            OsStr::new("--out"),
            out.as_os_str(),
        ])
        .expect_err("an --out that is a symlink must be refused");

        assert!(matches!(err, CliError::Usage(_)));
        assert_eq!(err.exit_code(), 2);
        assert!(!target.exists());
    }

    #[test]
    fn out_through_dotdot_into_title_dir_is_refused() {
        let dir = ScratchDir::new("dotdot-out");
        let title = dir.path().join("title");
        dir.write("title/keep.txt", b"x");
        let out = title.join("..").join("title").join("x.json");

        let err = run_args(&[
            OsStr::new("inspect"),
            title.as_os_str(),
            OsStr::new("--out"),
            out.as_os_str(),
        ])
        .expect_err("a ../ path back into the title folder must be refused");

        assert!(matches!(err, CliError::Usage(_)));
        assert!(!title.join("x.json").exists());
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::print_stderr)]
    fn out_through_symlinked_parent_into_title_dir_is_refused() {
        use std::os::windows::fs::symlink_dir;

        let dir = ScratchDir::new("linked-parent");
        let title = dir.path().join("title");
        dir.write("title/keep.txt", b"x");
        let link = dir.path().join("link");
        if let Err(err) = symlink_dir(&title, &link) {
            eprintln!("skipping symlinked-parent test: cannot create symlinks ({err})");
            return;
        }
        let out = link.join("x.json");

        let err = run_args(&[
            OsStr::new("inspect"),
            title.as_os_str(),
            OsStr::new("--out"),
            out.as_os_str(),
        ])
        .expect_err("an --out whose parent links into the title folder must be refused");

        assert!(matches!(err, CliError::Usage(_)));
        assert!(!title.join("x.json").exists());
    }

    /// Overwrites the first `from` marker in `bytes` with `to`, which must be at least as long and fit the slot the
    /// fixture reserved for it. The replacement carries its own NUL, so the parser sees the new name.
    fn overwrite_in_place(bytes: &mut [u8], from: &[u8], to: &[u8]) {
        assert!(to.len() >= from.len(), "the replacement must fit its slot");
        let at = bytes
            .windows(from.len())
            .position(|window| window == from)
            .expect("the fixture holds the marker to replace");
        bytes[at..at + to.len()].copy_from_slice(to);
    }

    #[test]
    fn census_command_writes_fixed_label_counts() {
        let dir = ScratchDir::new("census-counts");
        let title = dir.path().join("title");
        dir.write("title/probe.exe", &a5_prerequisite_image());
        let out = dir.path().join("census.json");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = run_with(
            &[
                OsString::from("census"),
                title.into_os_string(),
                OsString::from("--out"),
                out.clone().into_os_string(),
            ],
            &mut stdout,
            &mut stderr,
        )
        .expect("the census command succeeds");

        assert_eq!(code, 0);
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&out).expect("census.json is written"))
                .expect("census.json is JSON");
        assert_eq!(
            value["schema_version"],
            crate::census::CENSUS_SCHEMA_VERSION
        );
        assert_eq!(value["import_count"], 3);
        assert_eq!(value["delay_import_count"], 1);
        assert_eq!(value["families"]["kernelx.dll"]["hle"], 2);
        assert_eq!(value["families"]["xaudio2_9.dll"]["imports"], 1);
        let audio = &value["families"]["xaudio2_9.dll"];
        assert!(
            audio["system_dll"] == 1 || audio["passthrough_unavailable"] == 1,
            "the delay row did not land in a host-DLL rule: {audio}"
        );
        assert!(
            !dir.path().join("census-detail.json").exists(),
            "no detail listing was asked for"
        );
        let line = String::from_utf8(stdout).expect("stdout is UTF-8");
        assert!(line.starts_with("census: 3 imports (1 delay): "), "{line}");
        assert!(
            stderr.is_empty(),
            "the command writes no diagnostics on stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
    }

    #[test]
    fn census_command_keeps_names_out_of_shareable_output() {
        let dir = ScratchDir::new("census-markers");
        let title = dir.path().join("title");
        let mut image = a5_prerequisite_image();
        overwrite_in_place(&mut image, b"xaudio2_9.dll\0", b"zzsecret-4f1a.dll\0");
        overwrite_in_place(&mut image, b"XAudio2Create\0", b"ZzSecretImp4f1a\0");
        dir.write("title/probe.exe", &image);
        let out = dir.path().join("census.json");
        let detail = dir.path().join("census-detail.json");
        let mut stdout = Vec::new();

        let code = run_with(
            &[
                OsString::from("census"),
                title.into_os_string(),
                OsString::from("--out"),
                out.clone().into_os_string(),
                OsString::from("--detail"),
                detail.clone().into_os_string(),
            ],
            &mut stdout,
            &mut Vec::new(),
        )
        .expect("the census succeeds on the marker image");

        assert_eq!(code, 0);
        let shareable = std::fs::read_to_string(&out).expect("census.json is written");
        let printed = String::from_utf8(stdout).expect("stdout is UTF-8");
        for marker in ["zzsecret-4f1a.dll", "ZzSecretImp4f1a"] {
            assert!(
                !shareable.contains(marker),
                "{marker} leaked into census.json"
            );
            assert!(!printed.contains(marker), "{marker} leaked into stdout");
        }
        let local = std::fs::read_to_string(&detail).expect("the detail listing is written");
        let decoded: serde_json::Value =
            serde_json::from_str(&local).expect("the detail listing is JSON");
        assert_eq!(decoded["local_only"], true);
        assert_eq!(
            decoded["schema_version"],
            crate::census::CENSUS_SCHEMA_VERSION
        );
        for marker in ["zzsecret-4f1a.dll", "ZzSecretImp4f1a"] {
            assert!(
                local.contains(marker),
                "the detail listing lost {marker}, so the markers were not in the input"
            );
        }
    }

    #[test]
    fn census_command_writes_no_summary_when_the_detail_write_fails() {
        let dir = ScratchDir::new("census-detail-fails");
        let title = dir.path().join("title");
        dir.write("title/probe.exe", &a5_prerequisite_image());
        let out = dir.path().join("census.json");
        let detail = dir.path().join("census-detail.json");
        std::fs::create_dir(&detail).expect("a directory at the detail path fails its write");

        let error = run_with(
            &[
                OsString::from("census"),
                title.into_os_string(),
                OsString::from("--exe"),
                OsString::from("probe.exe"),
                OsString::from("--out"),
                out.clone().into_os_string(),
                OsString::from("--detail"),
                detail.clone().into_os_string(),
            ],
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect_err("a detail listing that cannot be written must fail the command");

        assert!(matches!(error, CliError::Write { .. }), "{error:?}");
        assert_ne!(error.exit_code(), 0, "the command must exit non-zero");
        assert!(
            !out.exists(),
            "a failed detail write must leave no summary that looks like success"
        );
    }

    #[test]
    fn census_command_refuses_a_misnamed_or_aliased_detail() {
        let dir = ScratchDir::new("census-detail-guard");
        let title = dir.path().join("title");
        dir.write("title/probe.exe", &a5_prerequisite_image());
        let out = dir.path().join("census.json");
        let same = dir.path().join("census-detail.json");

        // A detail listing under any other basename is refused.
        let misnamed = dir.path().join("rows.json");
        let error = run_with(
            &[
                OsString::from("census"),
                title.clone().into_os_string(),
                OsString::from("--out"),
                out.clone().into_os_string(),
                OsString::from("--detail"),
                misnamed.clone().into_os_string(),
            ],
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect_err("a misnamed detail listing must be refused");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
        assert_eq!(error.exit_code(), 2);
        assert!(!out.exists(), "nothing is written before the refusal");
        assert!(!misnamed.exists(), "nothing is written before the refusal");

        // The summary and the detail listing may not name the same file.
        let error = run_with(
            &[
                OsString::from("census"),
                title.clone().into_os_string(),
                OsString::from("--out"),
                same.clone().into_os_string(),
                OsString::from("--detail"),
                same.clone().into_os_string(),
            ],
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect_err("one path for both outputs must be refused");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
        assert_eq!(error.exit_code(), 2);
        assert!(!same.exists(), "nothing is written before the refusal");

        // Windows spelling is case-insensitive: one missing file spelled two ways is one file.
        #[cfg(windows)]
        {
            let alias = dir.path().join("CENSUS-DETAIL.JSON");
            let error = run_with(
                &[
                    OsString::from("census"),
                    title.clone().into_os_string(),
                    OsString::from("--out"),
                    same.clone().into_os_string(),
                    OsString::from("--detail"),
                    alias.clone().into_os_string(),
                ],
                &mut Vec::new(),
                &mut Vec::new(),
            )
            .expect_err("a case alias of the summary output must be refused");
            assert!(matches!(error, CliError::Usage(_)), "{error:?}");
            assert_eq!(error.exit_code(), 2);
            assert!(!same.exists(), "nothing is written before the refusal");
            assert!(!alias.exists(), "nothing is written before the refusal");
        }

        // A selected image that is a reparse point is refused before it is read.
        #[cfg(windows)]
        {
            use std::os::windows::fs::symlink_file;

            let linked = ScratchDir::new("census-linked-image");
            let target = linked.path().join("target.exe");
            std::fs::write(&target, a5_prerequisite_image()).expect("write the link target");
            let linked_title = linked.path().join("title");
            std::fs::create_dir_all(&linked_title).expect("create the linked title folder");
            let image = linked_title.join("probe.exe");
            if let Err(err) = symlink_file(&target, &image) {
                eprintln!("skipping the linked-image refusal: cannot create symlinks ({err})");
            } else {
                let linked_out = linked.path().join("census.json");
                let error = run_with(
                    &[
                        OsString::from("census"),
                        linked_title.into_os_string(),
                        OsString::from("--out"),
                        linked_out.clone().into_os_string(),
                    ],
                    &mut Vec::new(),
                    &mut Vec::new(),
                )
                .expect_err("a linked image must be refused");
                assert!(matches!(error, CliError::Usage(_)), "{error:?}");
                assert_eq!(error.exit_code(), 2);
                assert!(
                    !linked_out.exists(),
                    "nothing is written before the refusal"
                );
            }
        }
    }

    #[test]
    fn census_command_refuses_output_inside_the_title_folder() {
        let dir = ScratchDir::new("census-out-inside");
        let title = dir.path().join("title");
        dir.write("title/probe.exe", &a5_prerequisite_image());
        dir.write("title/sub/keep.txt", b"x");
        let outside = dir.path().join("census.json");

        let cases: [(PathBuf, Option<PathBuf>); 4] = [
            (title.join("census.json"), None),
            (title.join("sub").join("census.json"), None),
            (outside.clone(), Some(title.join("census-detail.json"))),
            (
                outside.clone(),
                Some(title.join("sub").join("census-detail.json")),
            ),
        ];

        for (out, detail) in cases {
            let mut args = vec![
                OsString::from("census"),
                title.clone().into_os_string(),
                OsString::from("--out"),
                out.clone().into_os_string(),
            ];
            if let Some(detail) = &detail {
                args.push(OsString::from("--detail"));
                args.push(detail.clone().into_os_string());
            }

            let error = run_with(&args, &mut Vec::new(), &mut Vec::new())
                .expect_err("an output inside the title folder must be refused");

            assert!(matches!(error, CliError::Usage(_)), "{error:?}");
            assert_eq!(error.exit_code(), 2);
            assert!(!out.exists(), "no summary is written: {out:?}");
            if let Some(detail) = detail {
                assert!(!detail.exists(), "no detail is written: {detail:?}");
            }
        }
    }

    #[test]
    fn help_prints_usage_and_succeeds() {
        for args in [
            vec!["-h"],
            vec!["--help"],
            vec!["inspect", "--help"],
            vec!["run", "--help"],
        ] {
            let owned: Vec<OsString> = args.into_iter().map(OsString::from).collect();
            let mut stdout = Vec::new();

            let code = run(&owned, &mut stdout).expect("help is not an error");

            assert_eq!(code, 0, "help succeeds");
            assert!(String::from_utf8_lossy(&stdout).starts_with("usage: emax-launcher inspect"));
        }
    }

    #[test]
    fn end_of_options_treats_dash_args_as_positional() {
        for positional in ["-nope", "--out"] {
            let err = run_args(&[
                OsStr::new("inspect"),
                OsStr::new("--"),
                OsStr::new(positional),
            ])
            .expect_err("a missing folder must fail");

            match err {
                CliError::Usage(message) => {
                    assert_eq!(message, format!("not a title folder: {positional}"));
                }
                other => panic!("expected a usage error, got {other:?}"),
            }
        }
    }

    #[test]
    fn run_parses_its_own_switches() {
        let Command::Run(args) = parse(&[
            "run",
            "some/title",
            "--exe",
            "game.exe",
            "--out",
            "r.json",
            "--relocate",
        ])
        .expect("a complete run command parses") else {
            panic!("expected a run command");
        };

        assert_eq!(args.title_dir, PathBuf::from("some/title"));
        assert_eq!(args.exe.as_deref(), Some("game.exe"));
        assert_eq!(args.out, PathBuf::from("r.json"));
        assert_eq!(args.base_policy, BasePolicy::ForceRelocate);
    }

    #[test]
    fn run_defaults_to_run_report_json_without_relocation() {
        let Command::Run(args) = parse(&["run", "some/title"]).expect("a bare run parses") else {
            panic!("expected a run command");
        };

        assert_eq!(args.exe, None);
        assert_eq!(args.out, PathBuf::from(DEFAULT_RUN_OUT));
        assert_eq!(args.base_policy, BasePolicy::AllowRelocate);
        assert_eq!(args.timeout, DEFAULT_TIMEOUT);
        assert!(args.title_args.is_empty());
    }

    #[test]
    fn run_parses_the_preferred_mode_timeout_and_title_arguments() {
        let Command::Run(args) = parse(&[
            "run",
            "some/title",
            "--require-preferred",
            "--timeout",
            "7",
            "--",
            "",
            "a b",
            "--not-a-launcher-switch",
        ])
        .expect("the run command parses") else {
            panic!("expected a run command");
        };

        assert_eq!(args.base_policy, BasePolicy::RequirePreferred);
        assert_eq!(args.timeout, Duration::from_secs(7));
        assert_eq!(
            args.title_args,
            vec![
                OsString::from(""),
                OsString::from("a b"),
                OsString::from("--not-a-launcher-switch"),
            ]
        );
    }

    #[test]
    fn conflicting_relocation_modes_and_bad_timeouts_are_usage_errors() {
        for args in [
            vec!["run", "some/title", "--require-preferred", "--relocate"],
            vec!["run", "some/title", "--timeout", "0"],
            vec!["run", "some/title", "--timeout", "-1"],
            vec!["run", "some/title", "--timeout", "nope"],
            vec!["run", "some/title", "--timeout", "4294968"],
            vec!["run", "some/title", "--timeout"],
        ] {
            let error = parse(&args).expect_err("a bad run command is a usage error");
            assert!(matches!(error, CliError::Usage(_)), "{args:?}");
            assert_eq!(error.exit_code(), 2, "{args:?}");
        }

        // The largest timeout whose millisecond form still fits the wait API is accepted.
        assert!(
            parse(&["run", "some/title", "--timeout", "4294967"]).is_ok(),
            "u32::MAX milliseconds is a legal timeout"
        );
    }

    #[test]
    fn unknown_commands_and_switches_are_usage_errors() {
        for args in [
            vec!["boot", "some/title"],
            vec!["run", "some/title", "--fast"],
            vec!["run"],
            vec!["run", "a", "b"],
        ] {
            let err = parse(&args).expect_err("a bad command line is a usage error");

            assert!(matches!(err, CliError::Usage(_)), "{args:?}");
            assert_eq!(err.exit_code(), 2);
        }
    }

    #[test]
    fn the_scratch_directory_is_absolute_and_unique_per_run() {
        let scratch = scratch_dir();
        let other = scratch_dir();

        assert!(scratch.is_absolute(), "{scratch:?}");
        assert!(
            scratch.starts_with(std::env::temp_dir()),
            "{scratch:?} is not under the system temp directory"
        );
        assert_eq!(
            scratch.parent().and_then(Path::file_name),
            Some(OsStr::new("emax-run"))
        );
        let name = scratch
            .file_name()
            .and_then(OsStr::to_str)
            .expect("the scratch name is text");
        assert!(
            name.starts_with(&format!("{}-", std::process::id())),
            "{name} does not start with this process's id"
        );
        assert_ne!(
            scratch, other,
            "two invocations must not share a descriptor and carrier directory"
        );
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..100 {
            assert!(
                seen.insert(scratch_dir()),
                "a hundred invocations must not repeat a directory"
            );
        }
    }

    #[test]
    fn the_host_sits_beside_this_executable() {
        let host = host_path().expect("the test binary has a path");

        assert_eq!(host.file_name(), Some(OsStr::new("emax-host.exe")));
        assert_eq!(
            host.parent(),
            std::env::current_exe()
                .ok()
                .as_deref()
                .and_then(Path::parent)
        );
    }

    #[test]
    fn cli_run_writes_report_in_schema_field_order() {
        let dir = ScratchDir::new("field-order");
        dir.write("title/packed.dll", &pe32plus_with_export_dir(0x5000, 0x40));
        let title = dir.path().join("title");
        let out = dir.path().join("report.json");
        let args = [
            OsString::from("inspect"),
            title.into_os_string(),
            OsString::from("--out"),
            out.clone().into_os_string(),
        ];
        let mut stdout = Vec::new();

        let code = run(&args, &mut stdout).expect("inspect succeeds");

        assert_eq!(
            code, 0,
            "inspect succeeds even when an image fails to parse"
        );
        let raw = fs::read_to_string(&out).expect("report.json is written");
        assert!(
            raw.ends_with("}\n"),
            "report must end with a brace and a newline"
        );
        let at = |key: &str| {
            raw.find(key)
                .unwrap_or_else(|| panic!("{key} is missing from the report"))
        };
        assert!(at("\"schema_version\": ") < at("\"images\": "));
        let image_keys = [
            "\"result\": ",
            "\"path\": ",
            "\"machine\": ",
            "\"characteristics\": ",
            "\"dll_characteristics\": ",
            "\"image_base\": ",
            "\"entry_rva\": ",
            "\"subsystem\": ",
            "\"layout\": ",
            "\"sections\": ",
            "\"imports\": ",
            "\"delay_imports\": ",
            "\"exports\": ",
            "\"tls\": ",
            "\"relocations\": ",
            "\"exception_table\": ",
            "\"load_config\": ",
            "\"loader_readiness\": ",
        ];
        let positions: Vec<usize> = image_keys.iter().map(|key| at(key)).collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "image keys out of schema order: {positions:?}"
        );

        let summary = String::from_utf8(stdout).expect("summary is UTF-8");
        assert_eq!(
            summary,
            "packed.dll: ok, 1 sections, 0 import modules, failed: exports\n"
        );
    }

    #[test]
    fn missing_title_dir_is_usage_error() {
        let dir = ScratchDir::new("missing");
        let missing = dir.path().join("no-such-title");

        let err = run_args(&[OsStr::new("inspect"), missing.as_os_str()])
            .expect_err("a missing title folder must fail");

        assert!(matches!(err, CliError::Usage(_)));
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn summarize_help_and_usage_name_the_summarize_command() {
        assert!(
            USAGE.contains("emax-launcher summarize <run-report.json> [--out <path>]"),
            "{USAGE}"
        );
        let owned = [OsString::from("summarize"), OsString::from("--help")];
        let mut stdout = Vec::new();

        let code = run(&owned, &mut stdout).expect("summarize help succeeds");

        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&stdout).starts_with("usage: emax-launcher inspect"));
    }

    #[test]
    fn run_usage_error_names_the_run_command() {
        assert!(USAGE.contains("emax-launcher run <title-dir>"), "{USAGE}");
        assert!(
            USAGE.contains("emax-launcher census <title-dir>"),
            "{USAGE}"
        );
        assert!(USAGE.contains("--exe <file>"), "{USAGE}");
        assert!(USAGE.contains("--relocate"), "{USAGE}");
        assert!(USAGE.contains("--require-preferred"), "{USAGE}");
        assert!(USAGE.contains("--timeout <seconds>"), "{USAGE}");
        assert!(USAGE.contains("[-- <title args...>]"), "{USAGE}");
    }

    #[test]
    fn overlay_option_is_launcher_only() {
        for args in [
            vec!["run", "some/title", "--overlay"],
            vec!["run", "some/title", "--overlay", "a", "--overlay", "b"],
            vec!["inspect", "some/title", "--overlay", "a"],
            vec!["summarize", "report.json", "--overlay", "a"],
        ] {
            let error = parse(&args).expect_err("--overlay is one option of the run command");
            assert!(matches!(error, CliError::Usage(_)), "{args:?}");
            assert_eq!(error.exit_code(), 2, "{args:?}");
        }

        // Everything after `--` belongs to the title, including the same spelling.
        let Command::Run(args) =
            parse(&["run", "some/title", "--", "--overlay", "a"]).expect("the run command parses")
        else {
            panic!("expected a run command");
        };
        assert_eq!(args.overlay, None);
        assert_eq!(
            args.title_args,
            vec![OsString::from("--overlay"), OsString::from("a")]
        );

        assert!(USAGE.contains("--overlay <absolute-dir>"), "{USAGE}");

        // A root that is not an absolute existing directory is a usage error.
        let dir = ScratchDir::new("overlay-option");
        for root in [PathBuf::from("relative"), dir.path().join("missing")] {
            let error = resolve_overlay_root(&root).expect_err("an unusable root is refused");
            assert!(matches!(error, CliError::Usage(_)), "{root:?}: {error:?}");
            assert_eq!(error.exit_code(), 2, "{root:?}");
        }

        // An absolute existing root is accepted in the spelling it was given, which is what the descriptor carries.
        let root = dir.path().join("Overlay Root");
        std::fs::create_dir_all(&root).expect("create the overlay root");
        let spelling = root
            .parent()
            .expect("the root has a parent")
            .join(".")
            .join("Overlay Root");
        let accepted =
            resolve_overlay_root(&spelling).expect("an absolute existing directory is accepted");
        assert_eq!(
            accepted.to_str(),
            spelling.to_str(),
            "the root is not canonicalised"
        );

        let image = dir.write("title/basic.exe", b"MZ");
        let scratch = dir.path().join("run");
        std::fs::create_dir_all(&scratch).expect("create the run scratch");
        let descriptor = crate::boot::BootDescriptor::new(
            &image,
            &scratch,
            BasePolicy::AllowRelocate,
            0x104,
            0x108,
        )
        .with_overlay_root(&accepted);
        let path = descriptor
            .write(&scratch)
            .expect("the descriptor is written");
        let transported = crate::boot::BootDescriptor::read(&path)
            .expect("the descriptor round-trips")
            .overlay_root
            .expect("the descriptor carries the overlay root");
        assert_eq!(
            transported.to_str(),
            spelling.to_str(),
            "transport keeps the operator's spelling"
        );
    }

    #[test]
    fn overlay_paths_cannot_overlap_run_outputs() {
        let dir = ScratchDir::new("overlay-overlap");
        dir.write("title/basic.exe", b"MZ");
        let title = dir.path().join("title");
        let root = dir.path().join("Overlay Root");
        std::fs::create_dir_all(&root).expect("create the overlay root");
        let title_text = title.to_str().expect("the fixture path is Unicode");
        let root_text = root.to_str().expect("the fixture path is Unicode");

        // A report path under the overlay is refused before the report is written.
        let out = root.join("run-report.json");
        let error = run_args(&[
            OsStr::new("run"),
            OsStr::new(title_text),
            OsStr::new("--out"),
            out.as_os_str(),
            OsStr::new("--overlay"),
            OsStr::new(root_text),
        ])
        .expect_err("a report inside the overlay is refused");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
        assert_eq!(error.exit_code(), 2);
        assert!(!out.exists(), "no report is written");

        // A scratch directory inside the overlay is refused, and the check creates nothing.
        let inside_scratch = root.join("run").join("one");
        let error = check_overlay_paths(&dir.path().join("report.json"), &root, &inside_scratch)
            .expect_err("a scratch inside the overlay is refused");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
        assert!(!inside_scratch.exists(), "the check writes nothing");

        // The overlay may not be inside the run's scratch directory either.
        let scratch = dir.path().join("scratch");
        std::fs::create_dir_all(&scratch).expect("create the scratch directory");
        let nested_root = scratch.join("Overlay Root");
        std::fs::create_dir_all(&nested_root).expect("create the nested overlay root");
        let error = check_overlay_paths(&dir.path().join("report.json"), &nested_root, &scratch)
            .expect_err("an overlay inside the scratch is refused");
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");

        // A root beside the run's scratch and report is accepted.
        check_overlay_paths(
            &dir.path().join("report.json"),
            &root,
            &dir.path().join("run"),
        )
        .expect("a disjoint root is accepted");

        // A Windows case alias names the same directory.
        #[cfg(windows)]
        {
            let alias_out = dir.path().join("OVERLAY ROOT").join("run-report.json");
            let error = check_overlay_paths(&alias_out, &root, &dir.path().join("run"))
                .expect_err("a case alias of the overlay is refused");
            assert!(matches!(error, CliError::Usage(_)), "{error:?}");
            assert!(
                !alias_out.exists(),
                "no report is written through the alias"
            );
        }
    }

    #[test]
    fn launcher_failures_exit_one_and_usage_errors_exit_two() {
        for launcher in [
            CliError::Run(RunError::Boot(crate::boot::BootError::Invalid {
                what: "x",
            })),
            CliError::Run(RunError::Io {
                path: PathBuf::from("emax-host.exe"),
                source: std::io::Error::other("not found"),
            }),
            CliError::Inspect(InspectError::TooDeep {
                rel: "x".to_owned(),
            }),
        ] {
            assert_eq!(launcher.exit_code(), 1, "{launcher:?}");
        }
        assert_eq!(CliError::Usage(USAGE.to_owned()).exit_code(), 2);
    }

    #[test]
    fn cli_run_returns_the_run_reports_exit_code() {
        // The tail of `cli::run`'s run path, after the host has been folded into a report: the report and its summary
        // are written as before, and the code returned to `main` is the run's own. 0x46 is the test title's "TLS
        // broken" code and 0xE0A0_0002 the trap's reserved code, so neither may be flattened to 0.
        let dir = ScratchDir::new("run-exit-code");
        for code in [0x46, 0xE0A0_0002] {
            let out = dir.path().join(format!("run-report-{code:08x}.json"));
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut report = sample_report();
            report.exit_code = code;

            let returned = finish_run(report, &out, &mut stdout, &mut stderr)
                .expect("the report is written and its code returned");

            assert_eq!(returned, code, "the launcher returns the report's own code");
            assert!(out.exists(), "the report is still written");
            let summary = String::from_utf8(stdout).expect("the summary is UTF-8");
            assert!(summary.contains(&format!("exit {code:#04x}")), "{summary}");
        }
    }

    /// A confirmed-return report for the persistence tests.
    fn sample_report() -> run::RunReport {
        run::RunReport {
            schema_version: run::RUN_REPORT_SCHEMA_VERSION,
            title_exe: "basic.exe".to_owned(),
            outcome: "returned".to_owned(),
            refusal: None,
            damage: None,
            exit_code: 0x45,
            child_exit_code: Some(0x45),
            timed_out: false,
            exception_like_exit: false,
            protocol_complete: true,
            protocol_fault: None,
            host_diagnostic: None,
            startup_frames: 3,
            wire_bytes: 100,
            retained_bytes: 10,
            mapped: true,
            preferred_base: 0x1_4000_0000,
            actual_base: 0x1_4000_0000,
            relocated: false,
            import_count: Some(0),
            imports: Vec::new(),
            stub_total: 0,
            stub_calls: BTreeMap::new(),
            saturation_possible: false,
            first_trap: None,
            traps: Vec::new(),
            incomplete: None,
        }
    }

    #[test]
    fn oversized_persisted_report_is_explicitly_incomplete() {
        let dir = ScratchDir::new("oversized-report");
        let out = dir.path().join("run-report.json");
        let mut report = sample_report();
        report.imports = (0..1024)
            .map(|index| run::ImportRow {
                id: index,
                dll: "d".repeat(256),
                import: "i".repeat(256),
                rule: "stub".to_owned(),
                calls: 1,
            })
            .collect();

        let persisted = write_run_report_with_budget(&out, &report, 4096)
            .expect("an over-budget report is replaced by a small one");

        assert_eq!(
            persisted.code, 1,
            "a launcher-side budget failure is its own status"
        );
        assert_eq!(persisted.over_budget, Some(4096));
        let raw = std::fs::read_to_string(&out).expect("the incomplete report is written");
        assert!(raw.len() <= 4096, "{} bytes is over the budget", raw.len());
        let value: serde_json::Value =
            serde_json::from_str(&raw).expect("the incomplete report is JSON");
        assert_eq!(value["incomplete"]["reason"], "report_budget");
        assert_eq!(value["outcome"], "returned");
        assert_eq!(value["exit_code"], 1);
        assert_eq!(value["schema_version"], 2);
        assert!(
            value.get("imports").is_none(),
            "the incomplete report does not carry the over-budget rows"
        );

        // A report inside the budget is written whole and keeps the run's own status.
        let small_out = dir.path().join("small.json");
        let persisted = write_run_report_with_budget(&small_out, &sample_report(), 64 * 1024)
            .expect("a small report is written");
        assert_eq!(persisted.code, 0x45);
        assert_eq!(persisted.over_budget, None);
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&small_out).expect("read the report"))
                .expect("the small report is JSON");
        assert_eq!(value["outcome"], "returned");
        assert!(value.get("incomplete").is_none() || value["incomplete"].is_null());
    }

    /// The `.emax-*.tmp` families the replacing writers create beside their destination.
    fn temp_files(parent: &Path) -> Vec<String> {
        std::fs::read_dir(parent)
            .expect("read the destination's directory")
            .map(|entry| {
                entry
                    .expect("read one directory entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| name.starts_with(".emax-") && name.ends_with(".tmp"))
            .collect()
    }

    /// A mount-refusal report: what the launcher persists when the host cannot open the overlay, so no image mapped
    /// and the child ended with the reserved loader-failure status.
    fn refusal_report() -> run::RunReport {
        let mut report = sample_report();
        report.outcome = "refused".to_owned();
        report.refusal = Some("overlay_unavailable".to_owned());
        report.exit_code = emax_loader::ExitCode::LoaderFailed as u32;
        report.child_exit_code = Some(emax_loader::ExitCode::LoaderFailed as u32);
        report.protocol_complete = true;
        report.mapped = false;
        report.preferred_base = 0;
        report.actual_base = 0;
        report.relocated = false;
        report.import_count = None;
        report.imports.clear();
        report.stub_total = 0;
        report.stub_calls.clear();
        report.incomplete = None;
        report
    }

    #[cfg(windows)]
    #[test]
    fn bounded_report_replacing_a_hard_link_keeps_the_overlay_file_intact() {
        let dir = ScratchDir::new("bounded-report-hard-link");
        let overlay_bytes = b"overlay profile bytes that a report must never replace";
        let overlay = dir.write("overlay/profile.bin", overlay_bytes);
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).expect("create the off-tree directory");
        let link = outside.join("run-report.json");
        if let Err(error) = std::fs::hard_link(&overlay, &link) {
            panic!(
                "this test requires a hard-link-capable Windows filesystem (NTFS) and must not \
                 skip: std::fs::hard_link({}, {}) failed: {error}",
                overlay.display(),
                link.display()
            );
        }
        let report = refusal_report();

        let persisted = write_run_report_with_budget(&link, &report, RUN_REPORT_LIMIT)
            .expect("the refusal report is published under the link's name");

        assert_eq!(persisted.code, emax_loader::ExitCode::LoaderFailed as u32);
        assert_eq!(persisted.over_budget, None);
        assert_eq!(
            std::fs::read(&overlay).expect("the overlay file stays readable"),
            overlay_bytes,
            "publishing the report must not truncate the file the --out link names"
        );
        let value: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&link).expect("read the report at the link path"),
        )
        .expect("the link path holds the report");
        assert_eq!(
            value["schema_version"],
            crate::protocol::RUN_REPORT_SCHEMA_VERSION
        );
        assert_eq!(value["outcome"], "refused");
        assert_eq!(value["refusal"], "overlay_unavailable");
        assert_eq!(value["mapped"], false);
        assert_eq!(
            value["exit_code"],
            emax_loader::ExitCode::LoaderFailed as u32
        );
        assert_eq!(
            value["child_exit_code"],
            emax_loader::ExitCode::LoaderFailed as u32
        );
        let leftovers = temp_files(&outside);
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    }

    #[test]
    fn bounded_report_over_budget_preserves_the_destination_and_leaves_no_temp() {
        let dir = ScratchDir::new("bounded-report-over-budget");
        let out = dir.path().join("run-report.json");
        std::fs::write(&out, b"previous report").expect("write the previous report");
        let mut report = sample_report();
        report.imports = (0..1024)
            .map(|index| run::ImportRow {
                id: index,
                dll: "d".repeat(256),
                import: "i".repeat(256),
                rule: "stub".to_owned(),
                calls: 1,
            })
            .collect();

        let failure = write_bounded(&out, &report, 4096);

        assert!(
            matches!(failure, Err(BoundedWrite::OverBudget)),
            "an over-budget report is refused, not partially written"
        );
        assert_eq!(
            std::fs::read(&out).expect("the destination stays readable"),
            b"previous report",
            "an over-budget write must leave the destination untouched"
        );
        let leftovers = temp_files(dir.path());
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    }

    /// A rename that fails after the complete report reached the temporary file: the destination is an existing empty
    /// directory, which Windows cannot replace with a file, so the only cleanup is `TempOutput` removing the temporary.
    #[test]
    fn bounded_report_rename_failure_removes_the_complete_temporary() {
        let dir = ScratchDir::new("bounded-report-rename-failure");
        let out = dir.path().join("run-report-dir");
        std::fs::create_dir(&out).expect("create the destination directory");

        let (path, source) =
            match write_run_report_with_budget(&out, &sample_report(), RUN_REPORT_LIMIT) {
                Ok(_) => panic!("a rename over an existing directory must fail"),
                Err(CliError::Write { path, source }) => (path, source),
                Err(other) => panic!("the failed rename is reported as a write error: {other}"),
            };

        assert_eq!(path, out, "the write error names the destination");
        assert_ne!(
            source.kind(),
            std::io::ErrorKind::FileTooLarge,
            "a rename failure is an I/O error, not a budget refusal: {source}"
        );
        assert!(
            out.is_dir(),
            "the failed rename must leave the destination directory in place"
        );
        assert_eq!(
            std::fs::read_dir(&out)
                .expect("read the destination directory")
                .count(),
            0,
            "the failed rename must not write into the destination directory"
        );
        let leftovers = temp_files(dir.path());
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    }

    #[test]
    fn the_overrun_summary_reports_the_persisted_code_and_budget() {
        let dir = ScratchDir::new("overrun-summary");
        let out = dir.path().join("run-report.json");
        let mut report = sample_report();
        report.imports = (0..1024)
            .map(|index| run::ImportRow {
                id: index,
                dll: "d".repeat(256),
                import: "i".repeat(256),
                rule: "stub".to_owned(),
                calls: 1,
            })
            .collect();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let returned = finish_run_with_budget(report, &out, &mut stdout, &mut stderr, 4096)
            .expect("the small report is written");

        assert_eq!(returned, 1, "the summary and the file agree on the status");
        let summary = String::from_utf8(stdout).expect("the summary is UTF-8");
        assert!(summary.contains("exit 0x01"), "{summary}");
        assert!(summary.contains("4096 byte budget"), "{summary}");
        assert!(summary.contains("wrote the incomplete report"), "{summary}");
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&out).expect("read the report"))
                .expect("the small report is JSON");
        assert_eq!(value["exit_code"], 1);
        assert_eq!(value["incomplete"]["reason"], "report_budget");
    }

    #[test]
    fn the_hosts_diagnostic_is_repeated_on_the_launcher_stderr() {
        let dir = ScratchDir::new("host-diagnostic");
        let out = dir.path().join("run-report.json");
        let mut report = sample_report();
        report.outcome = "protocol_damage".to_owned();
        report.damage = Some("manifest_fault".to_owned());
        report.exit_code = 1;
        report.incomplete = Some(run::ReportIncomplete {
            reason: "manifest_fault".to_owned(),
            limit: None,
        });
        report.host_diagnostic = Some("emax-host: cannot parse the image".to_owned());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let returned =
            finish_run(report, &out, &mut stdout, &mut stderr).expect("the report is written");

        assert_eq!(returned, 1);
        assert_eq!(
            String::from_utf8(stderr).expect("stderr is UTF-8"),
            "emax-host: cannot parse the image\n"
        );
    }

    /// Walks an error and every source, asserting none of their rendered messages carries `marker`.
    fn assert_chain_without(error: &dyn std::error::Error, marker: &str, what: &str) {
        let mut current = Some(error);
        while let Some(error) = current {
            let shown = error.to_string();
            assert!(!shown.contains(marker), "{what} leaked the marker: {shown}");
            current = error.source();
        }
    }

    #[test]
    fn launcher_errors_show_operator_paths_by_file_name_only() {
        use crate::boot::BootError;
        use crate::inspect::InspectError;

        const MARKER: &str = "zzsecret";
        let dir = ScratchDir::new("zzsecret-paths");
        let title = dir.path().join("title");
        dir.write("title/a.exe", b"MZ");
        dir.write("title/b.exe", b"MZ");
        dir.write("single/only.exe", b"MZ");
        let missing = dir.path().join("missing");
        let secret_file = dir.path().join("reports").join("run-report.json");
        let not_found = || std::io::Error::from(std::io::ErrorKind::NotFound);

        let variants: Vec<(&str, CliError)> = vec![
            (
                "write",
                CliError::Write {
                    path: secret_file.clone(),
                    source: not_found(),
                },
            ),
            (
                "run io",
                CliError::Run(RunError::Io {
                    path: secret_file.clone(),
                    source: not_found(),
                }),
            ),
            (
                "scratch inside title",
                CliError::Run(RunError::ScratchInsideTitle {
                    path: title.join("scratch"),
                }),
            ),
            (
                "image",
                CliError::Run(RunError::Image {
                    dir: title.clone(),
                    message: "it holds no .exe to run".to_owned(),
                }),
            ),
            (
                "inspect io",
                CliError::Inspect(InspectError::Io {
                    path: secret_file.clone(),
                    source: not_found(),
                }),
            ),
            (
                "boot io",
                CliError::Run(RunError::Boot(BootError::Io {
                    path: secret_file.clone(),
                    source: not_found(),
                })),
            ),
            (
                "boot relative",
                CliError::Run(RunError::Boot(BootError::Relative {
                    what: "image",
                    path: secret_file.clone(),
                })),
            ),
        ];
        for (what, error) in &variants {
            assert_chain_without(error, MARKER, what);
        }

        let overlay = dir.path().join("overlay");
        std::fs::create_dir_all(&overlay).expect("create the overlay root");
        let mut generated: Vec<(&str, Box<dyn std::error::Error>)> = vec![
            (
                "inspect title",
                Box::new(
                    inspect_title(&missing, Path::new("report.json"), &mut Vec::new())
                        .expect_err("a missing title folder is refused"),
                ),
            ),
            (
                "census title",
                Box::new(
                    census_title(
                        &missing,
                        None,
                        Path::new("census.json"),
                        None,
                        &mut Vec::new(),
                    )
                    .expect_err("a missing title folder is refused"),
                ),
            ),
            (
                "overlay root",
                Box::new(
                    resolve_overlay_root(&missing).expect_err("a missing overlay root is refused"),
                ),
            ),
            (
                "out inside title",
                Box::new(
                    check_out(&title, &title.join("report.json"))
                        .expect_err("an --out inside the title folder is refused"),
                ),
            ),
            (
                "out inside overlay",
                Box::new(
                    check_overlay_paths(
                        &overlay.join("report.json"),
                        &overlay,
                        &dir.path().join("run"),
                    )
                    .expect_err("a report inside the overlay is refused"),
                ),
            ),
            (
                "census alias",
                Box::new(
                    check_census_alias(
                        &dir.path().join("census-detail.json"),
                        &dir.path().join("census-detail.json"),
                    )
                    .expect_err("one path for both outputs is refused"),
                ),
            ),
            ("summary alias", Box::new(summary_alias_error(&secret_file))),
            (
                "run title",
                Box::new(
                    run_title(
                        &missing,
                        None,
                        Path::new("run-report.json"),
                        run::RunOptions::default(),
                        None,
                        &mut Vec::new(),
                        &mut Vec::new(),
                    )
                    .expect_err("a missing title folder is refused"),
                ),
            ),
            ("run at the site", {
                let error = run::run_title(
                    &dir.path().join("single"),
                    None,
                    Path::new("emax-host.exe"),
                    &dir.path().join("single").join("scratch"),
                    run::RunOptions::default(),
                )
                .expect_err("a scratch inside the title folder is refused");
                assert!(
                    matches!(error, RunError::ScratchInsideTitle { .. }),
                    "the case must exercise the scratch guard: {error:?}"
                );
                Box::new(error)
            }),
            (
                "inspect io at the site",
                Box::new(
                    crate::inspect::inspect_dir(&missing).expect_err("a missing root is fatal"),
                ),
            ),
        ];
        let named = run::resolve_image(&title, Some("zzsecret\\outside\\a.exe"))
            .expect_err("an --exe with a directory part is refused");
        let named_shown = named.to_string();
        generated.push(("named image", Box::new(named)));
        for (what, error) in &generated {
            assert_chain_without(&**error, MARKER, what);
        }
        assert!(
            named_shown.contains("bare file name"),
            "the refusal must state the rule: {named_shown}"
        );

        // The several-exe refusal names the count, not every image in the title folder.
        let several = run::resolve_image(&title, None).expect_err("two exes need a name");
        assert_chain_without(&several, MARKER, "several exes");
        let shown = several.to_string();
        assert!(shown.contains("2"), "{shown}");
        assert!(
            !shown.contains("a.exe") && !shown.contains("b.exe"),
            "the refusal lists the title's image names: {shown}"
        );
    }

    #[test]
    fn inspect_stdout_lists_relative_image_names_only() {
        // Inspect is the diagnostic command that describes the title folder; its per-image line and report keep the
        // folder's relative names and never an absolute path. This locks that shape down (audit table entry).
        let dir = ScratchDir::new("zzsecret-inspect-stdout");
        let title = dir.path().join("title");
        dir.write(
            "title/sub/packed.dll",
            &pe32plus_with_export_dir(0x5000, 0x40),
        );
        let out = dir.path().join("report.json");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let code = run_with(
            &[
                OsString::from("inspect"),
                title.into_os_string(),
                OsString::from("--out"),
                out.clone().into_os_string(),
            ],
            &mut stdout,
            &mut stderr,
        )
        .expect("inspect succeeds");

        assert_eq!(code, 0);
        assert!(stderr.is_empty(), "{}", String::from_utf8_lossy(&stderr));
        let printed = String::from_utf8(stdout).expect("stdout is UTF-8");
        assert_eq!(
            printed,
            "sub/packed.dll: ok, 1 sections, 0 import modules, failed: exports\n"
        );
        assert!(!printed.contains("zzsecret"), "{printed}");
        assert!(!printed.contains('\\'), "{printed}");
        let persisted = std::fs::read_to_string(&out).expect("report.json is written");
        assert!(!persisted.contains("zzsecret"), "{persisted}");
        assert!(
            persisted.contains("\"path\": \"sub/packed.dll\""),
            "{persisted}"
        );
    }

    #[test]
    fn run_stdout_keeps_title_names_out_of_the_terminal() {
        let dir = ScratchDir::new("run-names");
        let out = dir.path().join("run-report.json");
        let mut report = sample_report();
        report.title_exe = "zzsecret-title.exe".to_owned();
        report.imports = vec![run::ImportRow {
            id: 0,
            dll: "kernelx.dll".to_owned(),
            import: "ZzSecretImp".to_owned(),
            rule: "trap".to_owned(),
            calls: 0,
        }];
        report.first_trap = Some(run::TrapRow {
            kind: "unresolved_import".to_owned(),
            import: 0,
            dll: "kernelx.dll".to_owned(),
            name: "ZzSecretImp".to_owned(),
        });
        report.traps = vec!["kernelx.dll!ZzSecretImp (unresolved_import)".to_owned()];
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        finish_run(report, &out, &mut stdout, &mut stderr).expect("the report is written");

        let printed = String::from_utf8(stdout).expect("stdout is UTF-8");
        for marker in ["zzsecret", "ZzSecretImp"] {
            assert!(
                !printed.contains(marker),
                "{marker} leaked into stdout: {printed}"
            );
        }
        assert!(printed.contains("run: returned exit 0x45"), "{printed}");
        assert!(printed.contains("1 imports"), "{printed}");
        assert!(printed.contains("1 traps"), "{printed}");
        assert!(
            printed.contains("trap: unresolved_import in kernelx.dll"),
            "{printed}"
        );
        let persisted = std::fs::read_to_string(&out).expect("the report is written");
        assert!(
            persisted.contains("zzsecret-title.exe"),
            "the report keeps the title's identity"
        );
        assert!(
            persisted.contains("ZzSecretImp"),
            "the report keeps the import names"
        );
    }

    #[test]
    fn a_scrubbed_host_diagnostic_stays_out_of_run_report_json_and_stderr() {
        let dir = ScratchDir::new("zzsecret-a2-report");
        let out = dir.path().join("run-report.json");
        let raw = br"emax-host: cannot use C:\Users\someone\AppData\Local\Temp\zzsecret-run\emax-boot.json: not found
usage: emax-host --image <abs path> --scratch <abs dir> [--relocate]";
        let mut report = sample_report();
        report.host_diagnostic = Some(run::host_message(raw));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        finish_run(report, &out, &mut stdout, &mut stderr).expect("the report is written");

        let printed = String::from_utf8(stderr).expect("stderr is UTF-8");
        assert!(!printed.contains("zzsecret"), "{printed}");
        assert!(printed.contains("<path>"), "{printed}");
        let persisted = std::fs::read_to_string(&out).expect("the report is written");
        assert!(!persisted.contains("zzsecret"), "{persisted}");
        assert!(persisted.contains("<path>"), "{persisted}");
    }
}
