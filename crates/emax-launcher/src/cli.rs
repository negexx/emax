//! Command-line front end: `emax-launcher inspect <title-dir> [--out <path>]` and
//! `emax-launcher run <title-dir> [--exe <file>] [--out <path>] [--relocate]`.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::inspect::{self, InspectError};
use crate::run::{self, RunError};

const USAGE: &str = "usage: emax-launcher inspect <title-dir> [--out <path>]\n       \
emax-launcher run <title-dir> [--exe <file>] [--out <path>] [--relocate]";
const DEFAULT_INSPECT_OUT: &str = "report.json";
const DEFAULT_RUN_OUT: &str = "run-report.json";

#[derive(Debug)]
pub enum CliError {
    Usage(String),
    Inspect(InspectError),
    Run(RunError),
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
    /// `2` is a usage error and `1` is a launcher-side failure (I/O, protocol, exit-code mismatch). A loader failure
    /// is different: the host already ended with one of `emax_loader::ExitCode`'s reserved values, and the spec makes
    /// the launcher pass that code through, so `RunError::LoaderFailed`'s code is the launcher's too. A run that
    /// produced a report is not an error at all: its code is [`run`]'s `Ok` value.
    pub fn exit_code(&self) -> u32 {
        match self {
            Self::Usage(_) => 2,
            Self::Run(RunError::LoaderFailed { code, .. }) => *code,
            Self::Inspect(_)
            | Self::Run(_)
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
            Self::Write { path, source } => write!(f, "cannot write {}: {source}", path.display()),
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
            Self::Write { source, .. } | Self::Stdout(source) => Some(source),
            Self::Serialize(err) => Some(err),
        }
    }
}

/// Runs the launcher's command line and returns the code the process must end with.
///
/// `inspect` and `help` return `0`; a run returns the report's own `exit_code`, so a title's `0x46` or a trap's
/// `0xE0A0_0002` is the launcher's code too. Errors carry theirs through [`CliError::exit_code`].
pub fn run<W: Write>(args: &[OsString], stdout: &mut W) -> Result<u32, CliError> {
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
            relocate,
        }) => run_title(&title_dir, exe.as_deref(), &out, relocate, stdout),
    }
}

fn inspect_title<W: Write>(title_dir: &Path, out: &Path, stdout: &mut W) -> Result<(), CliError> {
    if !title_dir.is_dir() {
        return Err(CliError::Usage(format!(
            "not a title folder: {}",
            title_dir.display()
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

fn run_title<W: Write>(
    title_dir: &Path,
    exe: Option<&str>,
    out: &Path,
    relocate: bool,
    stdout: &mut W,
) -> Result<u32, CliError> {
    if !title_dir.is_dir() {
        return Err(CliError::Usage(format!(
            "not a title folder: {}",
            title_dir.display()
        )));
    }
    check_out(title_dir, out)?;
    let scratch = scratch_dir();
    let host = host_path()?;
    let report =
        run::run_title(title_dir, exe, &host, &scratch, relocate).map_err(CliError::Run)?;
    finish_run(report, out, stdout)
}

/// Writes `report` and its summary, then returns the code the launcher ends with: the run's own.
///
/// A produced report is not an error: whatever the title returned (or the host's reserved code when the title
/// trapped) is the launcher's process exit code, so a caller can read the run's result from the exit status alone.
fn finish_run<W: Write>(
    report: run::RunReport,
    out: &Path,
    stdout: &mut W,
) -> Result<u32, CliError> {
    write_json(out, &report)?;
    writeln!(
        stdout,
        "{}: exit {:#04x}, {} imports, {} stub imports called, {} traps",
        report.title_exe,
        report.exit_code,
        report.imports.len(),
        report.stub_calls.len(),
        report.traps.len()
    )
    .map_err(CliError::Stdout)?;
    for trap in &report.traps {
        writeln!(stdout, "trap: {trap}").map_err(CliError::Stdout)?;
    }
    Ok(report.exit_code)
}

/// Writes `value` as pretty JSON with a trailing newline, so the file ends where a reader expects.
fn write_json<T: serde::Serialize>(out: &Path, value: &T) -> Result<(), CliError> {
    let mut json = serde_json::to_string_pretty(value).map_err(CliError::Serialize)?;
    json.push('\n');
    fs::write(out, json).map_err(|source| CliError::Write {
        path: out.to_path_buf(),
        source,
    })
}

/// The scratch directory one run owns: `<system temp>/emax-run/<launcher pid>/`.
///
/// Never relative to the working directory: the launcher may be started from inside the title folder, whose tree must
/// stay byte-identical, and a relative scratch would put the host's TLS carrier there. `run::run_title` also refuses
/// any scratch that resolves inside the title folder, so a `TEMP` pointing there fails the run instead of writing.
/// Per process, because the host writes its TLS carrier under a fixed name into it: two runs sharing one directory
/// could load each other's carrier.
fn scratch_dir() -> PathBuf {
    std::env::temp_dir()
        .join("emax-run")
        .join(std::process::id().to_string())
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
}

#[derive(Debug)]
struct InspectArgs {
    title_dir: PathBuf,
    out: PathBuf,
}

#[derive(Debug)]
struct RunArgs {
    title_dir: PathBuf,
    exe: Option<String>,
    out: PathBuf,
    relocate: bool,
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

fn parse_run(args: &[OsString]) -> Result<Command, CliError> {
    let usage = || CliError::Usage(USAGE.to_string());
    let mut title_dir = None;
    let mut exe = None;
    let mut out = None;
    let mut relocate = false;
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
            if arg == "--relocate" {
                relocate = true;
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
    Ok(Command::Run(RunArgs {
        title_dir: title_dir.ok_or_else(usage)?,
        exe,
        out: out.unwrap_or_else(|| PathBuf::from(DEFAULT_RUN_OUT)),
        relocate,
    }))
}

fn check_out(title_dir: &Path, out: &Path) -> Result<(), CliError> {
    if fs::symlink_metadata(out).is_ok_and(|meta| is_link_or_reparse(&meta)) {
        return Err(CliError::Usage(format!(
            "refusing to write through a symbolic link or reparse point: {}",
            out.display()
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
            out.display()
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
    use crate::test_support::{ScratchDir, pe32plus_with_export_dir};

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
        assert!(args.relocate);
    }

    #[test]
    fn run_defaults_to_run_report_json_without_relocation() {
        let Command::Run(args) = parse(&["run", "some/title"]).expect("a bare run parses") else {
            panic!("expected a run command");
        };

        assert_eq!(args.exe, None);
        assert_eq!(args.out, PathBuf::from(DEFAULT_RUN_OUT));
        assert!(!args.relocate);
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
    fn the_scratch_directory_is_absolute_and_this_process_own() {
        let scratch = scratch_dir();

        assert!(scratch.is_absolute(), "{scratch:?}");
        assert!(
            scratch.starts_with(std::env::temp_dir()),
            "{scratch:?} is not under the system temp directory"
        );
        assert_eq!(
            scratch.parent().and_then(Path::file_name),
            Some(OsStr::new("emax-run"))
        );
        assert_eq!(
            scratch.file_name(),
            Some(OsStr::new(&std::process::id().to_string()))
        );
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
            "\"image_base\": ",
            "\"entry_rva\": ",
            "\"subsystem\": ",
            "\"sections\": ",
            "\"imports\": ",
            "\"delay_imports\": ",
            "\"exports\": ",
            "\"tls\": ",
            "\"relocations\": ",
            "\"exception_functions\": ",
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
    fn run_usage_error_names_the_run_command() {
        assert!(USAGE.contains("emax-launcher run <title-dir>"), "{USAGE}");
        assert!(USAGE.contains("--exe <file>"), "{USAGE}");
        assert!(USAGE.contains("--relocate"), "{USAGE}");
    }

    #[test]
    fn exit_codes_pass_a_loader_failure_through_and_keep_launcher_failures_at_one() {
        let loader = CliError::Run(RunError::LoaderFailed {
            code: 0xE0A0_0002,
            message: "emax-host: the title called an unresolved import".to_owned(),
        });
        assert_eq!(
            loader.exit_code(),
            emax_loader::ExitCode::UnresolvedImport as u32,
            "the launcher ends with the host's own reserved code"
        );

        for launcher in [
            CliError::Run(RunError::Protocol {
                line: "not an event".to_owned(),
            }),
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
            let report = run::RunReport {
                title_exe: "basic.exe".to_owned(),
                preferred_base: 0x1_4000_0000,
                actual_base: 0x1_4000_0000,
                relocated: false,
                exit_code: code,
                imports: Vec::new(),
                stub_calls: BTreeMap::new(),
                traps: Vec::new(),
            };

            let returned = finish_run(report, &out, &mut stdout)
                .expect("the report is written and its code returned");

            assert_eq!(returned, code, "the launcher returns the report's own code");
            assert!(out.exists(), "the report is still written");
            let summary = String::from_utf8(stdout).expect("the summary is UTF-8");
            assert!(summary.contains(&format!("exit {code:#04x}")), "{summary}");
        }
    }
}
