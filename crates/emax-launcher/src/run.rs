//! `emax-launcher run`: start `emax-host` on one title image and fold its event stream into a run report.
//!
//! The launcher never maps the title. It resolves which image to run, gives the host a scratch directory of its own,
//! starts it with a minimal explicit environment and its stdout on a pipe, then reads one JSON event per line. The
//! title's own exit code is the host's, so a loader failure is one of the reserved codes in
//! [`emax_loader::ExitCode`] — far from any code a title returns.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;

/// What one run did. The field order is the report's; `run-report.json` is this serialised.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunReport {
    /// The image's file name inside the title folder, e.g. `basic.exe`.
    pub title_exe: String,
    /// The base the image was linked for.
    pub preferred_base: u64,
    /// The base it actually ran at.
    pub actual_base: u64,
    /// True when the image was moved, so its base relocations were applied.
    pub relocated: bool,
    /// The title's exit code, or one of [`emax_loader::ExitCode`]'s values when the host failed.
    pub exit_code: u32,
    /// Every import, in binding order, with the rule that resolved it.
    pub imports: Vec<ImportRow>,
    /// Calls per stub, keyed `"dll!import"`, counted by the host.
    pub stub_calls: BTreeMap<String, u32>,
    /// Every trap the title hit, as `"dll!import (reason)"`.
    pub traps: Vec<String>,
}

/// One import and the rule that resolved it: `hle`, `system_dll`, `stub`, `passthrough_unavailable` or `trap`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportRow {
    pub dll: String,
    pub import: String,
    pub rule: String,
}

/// Why a run could not be made or its result could not be read. A title that runs and exits with any code is not an
/// error: its code is in [`RunReport::exit_code`].
#[derive(Debug)]
pub enum RunError {
    /// Listing the title folder, creating the scratch directory, naming the host or starting it failed.
    Io { path: PathBuf, source: io::Error },
    /// The folder holds no image to run: no `.exe`, several and none named, or an `--exe` that is not one.
    Image { dir: PathBuf, message: String },
    /// This process's environment lacks a variable the host is started with.
    Environment { name: &'static str },
    /// A line the host wrote is not an event this launcher understands.
    Protocol { line: String },
    /// The `exited` event names a different code from the one the process ended with.
    ExitCodeMismatch { event: u32, process: u32 },
    /// The host ended before mapping the title, so it never ran: `code` is the loader's own failure code and `message`
    /// is the one-line diagnostic the host wrote to stderr (empty when it wrote none).
    LoaderFailed { code: u32, message: String },
    /// The run's scratch directory is the title folder or lies inside it. The host writes its fixed-name TLS carrier
    /// into the scratch directory, so this would change a folder that is read-only by rule.
    ScratchInsideTitle { path: PathBuf },
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "cannot use {}: {source}", path.display()),
            Self::Image { dir, message } => write!(f, "{}: {message}", dir.display()),
            Self::Environment { name } => write!(f, "the environment has no {name}"),
            Self::Protocol { line } => {
                write!(f, "the host wrote a line this launcher cannot read: {line}")
            }
            Self::ExitCodeMismatch { event, process } => write!(
                f,
                "the host reported exit code {event:#x} but the process ended with {process:#x}"
            ),
            Self::LoaderFailed { code, message } => {
                write!(
                    f,
                    "the host could not load the title (exit code {code:#010x})"
                )?;
                if !message.is_empty() {
                    write!(f, ": {message}")?;
                }
                Ok(())
            }
            Self::ScratchInsideTitle { path } => write!(
                f,
                "refusing to use {} as the run's scratch directory: it is inside the title folder",
                path.display()
            ),
        }
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Image { .. }
            | Self::Environment { .. }
            | Self::Protocol { .. }
            | Self::ExitCodeMismatch { .. }
            | Self::LoaderFailed { .. }
            | Self::ScratchInsideTitle { .. } => None,
        }
    }
}

/// Runs the title in `title_dir` through `host` and returns what it did.
///
/// `exe` names the image to run and is required only when the folder holds more than one `.exe`. `scratch` is the
/// directory the host writes its TLS carrier into; it belongs to this run alone (the carrier's file name is fixed) and
/// is created here if it does not exist. It must not be, or lie inside, `title_dir` — that is
/// [`RunError::ScratchInsideTitle`], because the title folder is read-only by rule. `relocate` forces the image
/// somewhere other than its preferred base.
pub fn run_title(
    title_dir: &Path,
    exe: Option<&str>,
    host: &Path,
    scratch: &Path,
    relocate: bool,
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
    let image = self::absolute(image)?;

    let mut command = Command::new(host);
    command
        .arg("--image")
        .arg(&image)
        .arg("--scratch")
        .arg(&scratch);
    if relocate {
        command.arg("--relocate");
    }
    // A run gets a fixed environment and none of the launcher's own: no inherited variables, stdin on the null device,
    // and only stdout and stderr as pipes. stdout is the event stream; stderr carries the host's one-line loader
    // diagnostic, which the launcher repeats in its own error. The working directory is the scratch directory, not
    // wherever the launcher was started.
    //
    // `std` starts the child with `bInheritHandles = TRUE` (its `STARTUPINFO` then selects the three standard
    // handles), so a handle is inherited only if it is inheritable, and the launcher creates none: the two pipes `std`
    // marks inheritable for exactly this purpose are the only handles that cross. A future launcher that holds an
    // inheritable handle across a spawn would need `CreateProcessW` with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` instead.
    let system_root =
        std::env::var_os("SystemRoot").ok_or(RunError::Environment { name: "SystemRoot" })?;
    let system32 = Path::new(&system_root).join("System32");
    let output = command
        .env_clear()
        .env("SystemRoot", &system_root)
        .env("PATH", &system32)
        .env("TEMP", &scratch)
        .env("TMP", &scratch)
        .current_dir(&scratch)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|child| child.wait_with_output())
        .map_err(|source| RunError::Io {
            path: host.to_path_buf(),
            source,
        })?;

    // `ExitStatus::code` reports the DWORD the process ended with as an `i32`; casting it back recovers the host's own
    // (possibly large) value. Windows always has a code, so `None` is a code no path here can produce.
    let code = output.status.code().map_or(u32::MAX, |code| code as u32);
    fold_events(&output.stdout, &output.stderr, title_exe, code)
}

/// The image to run: `exe` when given, otherwise the folder's only `.exe`.
///
/// `exe` must be a bare file name: a path with a directory part or `..` would name a file outside the title folder,
/// which is not the title's image.
fn resolve_image(title_dir: &Path, exe: Option<&str>) -> Result<PathBuf, RunError> {
    if let Some(exe) = exe {
        let path = title_dir.join(exe);
        let is_exe = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
        if !is_bare_file_name(exe) || !is_exe || !path.is_file() {
            return Err(RunError::Image {
                dir: title_dir.to_path_buf(),
                message: format!("{exe} is not an .exe file in it"),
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
        _ => {
            let names: Vec<String> = images
                .iter()
                .filter_map(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .collect();
            Err(RunError::Image {
                dir: title_dir.to_path_buf(),
                message: format!(
                    "it holds more than one .exe ({}); name one with --exe",
                    names.join(", ")
                ),
            })
        }
    }
}

/// `path` as an absolute path, without touching the file system the way `canonicalize` would.
fn absolute(path: PathBuf) -> Result<PathBuf, RunError> {
    std::path::absolute(&path).map_err(|source| RunError::Io { path, source })
}

/// Rejects a scratch directory that is or lies inside `title_dir`, before anything is created.
///
/// The title folder is read-only by rule, and the host writes its fixed-name TLS carrier into the scratch directory,
/// so a scratch under the title folder would put a file there. Both sides are canonicalised — symlinks, `..` and
/// aliases resolved — before the prefix check. `scratch` may not exist yet, so its longest existing ancestor is
/// canonicalised and the missing components are appended. This guard belongs to the run, not the CLI: the default
/// scratch is under the system temp directory, but any future `--scratch` passes the same check.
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
fn canonicalize_allow_missing(path: &Path) -> Result<PathBuf, RunError> {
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

/// A file name with no directory part, so the path it forms can only name a file inside the folder it is joined to.
fn is_bare_file_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['\\', '/', ':']) && name != ".." && name != "."
}

/// Folds the host's event stream into a report. `exit_code` is the code the host process actually ended with;
/// `stderr` is its diagnostic output, carried into a loader failure.
fn fold_events(
    stdout: &[u8],
    stderr: &[u8],
    title_exe: String,
    exit_code: u32,
) -> Result<RunReport, RunError> {
    let mut report = RunReport {
        title_exe,
        preferred_base: 0,
        actual_base: 0,
        relocated: false,
        exit_code,
        imports: Vec::new(),
        stub_calls: BTreeMap::new(),
        traps: Vec::new(),
    };
    let mut mapped = None;
    let mut exited = None;
    for line in String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| !line.is_empty())
    {
        let event: serde_json::Value =
            serde_json::from_str(line).map_err(|_| RunError::Protocol {
                line: line.to_owned(),
            })?;
        let field = |name: &str| {
            event
                .get(name)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| RunError::Protocol {
                    line: line.to_owned(),
                })
        };
        match event.get("event").and_then(serde_json::Value::as_str) {
            Some("mapped") => {
                report.preferred_base = required_u64(&event, "preferred_base", line)?;
                report.actual_base = required_u64(&event, "actual_base", line)?;
                report.relocated = event
                    .get("relocated")
                    .and_then(serde_json::Value::as_bool)
                    .ok_or_else(|| RunError::Protocol {
                        line: line.to_owned(),
                    })?;
                mapped = Some(());
            }
            Some("bound") => report.imports.push(ImportRow {
                dll: field("dll")?.to_owned(),
                import: field("import")?.to_owned(),
                rule: field("rule")?.to_owned(),
            }),
            Some("stub_called") => {
                let key = format!("{}!{}", field("dll")?, field("import")?);
                *report.stub_calls.entry(key).or_insert(0) += 1;
            }
            Some("trap") => report.traps.push(format!(
                "{}!{} ({})",
                field("dll")?,
                field("import")?,
                field("reason")?
            )),
            Some("exited") => exited = Some(required_u32(&event, "code", line)?),
            _ => {
                // A later slice adding an event must keep old launchers working: this arm rejects one it does not know.
                return Err(RunError::Protocol {
                    line: line.to_owned(),
                });
            }
        }
    }
    if let Some(event) = exited {
        // Both values are the same DWORD: the host emits the code it passes to `ExitProcess`, and the process's own
        // exit status is that DWORD. A difference means a line was lost or foreign output reached stdout.
        if event != exit_code {
            return Err(RunError::ExitCodeMismatch {
                event,
                process: exit_code,
            });
        }
    }
    if mapped.is_none() {
        return Err(RunError::LoaderFailed {
            code: exit_code,
            message: host_message(stderr),
        });
    }
    Ok(report)
}

/// The host's stderr as one line for a loader-failure message: the first non-empty line, at most 512 characters,
/// on a character boundary, with an ellipsis when it was cut. An empty, whitespace-only or invalid-UTF-8 stderr yields
/// what it can and never panics; only the first 4 KiB is decoded, so a runaway child cannot make the launcher allocate
/// a diagnostic it will not use.
fn host_message(stderr: &[u8]) -> String {
    const SCAN: usize = 4096;
    const LIMIT: usize = 512;

    let bytes = &stderr[..stderr.len().min(SCAN)];
    let text = String::from_utf8_lossy(bytes);
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut message: String = line.chars().take(LIMIT).collect();
    if line.chars().nth(LIMIT).is_some() {
        message.push('…');
    }
    message
}

/// A required unsigned field of an event (`preferred_base`, `actual_base`).
fn required_u64(event: &serde_json::Value, name: &str, line: &str) -> Result<u64, RunError> {
    event
        .get(name)
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| RunError::Protocol {
            line: line.to_owned(),
        })
}

/// A required unsigned field of an event that fits a `u32` (`exited`'s `code`).
fn required_u32(event: &serde_json::Value, name: &str, line: &str) -> Result<u32, RunError> {
    u32::try_from(required_u64(event, name, line)?).map_err(|_| RunError::Protocol {
        line: line.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::ScratchDir;

    /// One host event line, built from `Event`'s own serialiser so the two cannot drift.
    fn line(event: &emax_loader::Event) -> String {
        event.to_json_line()
    }

    fn stream(lines: &[String]) -> Vec<u8> {
        let mut bytes = lines.join("\n").into_bytes();
        bytes.push(b'\n');
        bytes
    }

    fn mapped(relocated: bool) -> String {
        line(&emax_loader::Event::Mapped {
            preferred_base: 0x1_4000_0000,
            actual_base: if relocated {
                0x1_6000_0000
            } else {
                0x1_4000_0000
            },
            relocated,
        })
    }

    #[test]
    fn events_fold_into_the_report_fields() {
        let stdout = stream(&[
            mapped(false),
            line(&emax_loader::Event::Bound {
                dll: "xgameruntime.dll".to_owned(),
                import: "XTaskQueueCreate".to_owned(),
                rule: "stub",
            }),
            line(&emax_loader::Event::StubCalled {
                dll: "xgameruntime.dll".to_owned(),
                import: "XTaskQueueCreate".to_owned(),
            }),
            line(&emax_loader::Event::StubCalled {
                dll: "xgameruntime.dll".to_owned(),
                import: "XTaskQueueCreate".to_owned(),
            }),
            line(&emax_loader::Event::Exited { code: 0x45 }),
        ]);

        let report =
            fold_events(&stdout, b"", "basic.exe".to_owned(), 0x45).expect("the stream folds");

        assert_eq!(report.title_exe, "basic.exe");
        assert_eq!(report.preferred_base, 0x1_4000_0000);
        assert_eq!(report.actual_base, 0x1_4000_0000);
        assert!(!report.relocated);
        assert_eq!(report.exit_code, 0x45);
        assert_eq!(
            report.imports,
            [ImportRow {
                dll: "xgameruntime.dll".to_owned(),
                import: "XTaskQueueCreate".to_owned(),
                rule: "stub".to_owned(),
            }]
        );
        assert_eq!(
            report.stub_calls,
            BTreeMap::from([("xgameruntime.dll!XTaskQueueCreate".to_owned(), 2u32)])
        );
        assert!(report.traps.is_empty());
    }

    #[test]
    fn a_trap_records_its_import_and_reason() {
        let stdout = stream(&[
            mapped(false),
            line(&emax_loader::Event::Trap {
                dll: "kernelx.dll".to_owned(),
                import: "ExitProcess".to_owned(),
                reason: emax_loader::events::TRAP_UNRESOLVED,
            }),
        ]);

        let report =
            fold_events(&stdout, b"", "basic.exe".to_owned(), 0xE0A0_0002).expect("a trap folds");

        assert_eq!(
            report.traps,
            ["kernelx.dll!ExitProcess (unresolved_import)"],
            "the trap keeps its import and its reason"
        );
    }

    #[test]
    fn mapping_followed_by_a_trap_is_a_run_result_not_a_loader_failure() {
        // What `boot` must produce when a process-attach callback hits a trap: `mapped` first, then `trap`, and no
        // `exited`. The launcher folds that into a report carrying the trap and the host's reserved code; it is a run,
        // not "the host could not load the title".
        let stdout = stream(&[
            mapped(false),
            line(&emax_loader::Event::Trap {
                dll: "kernelx.dll".to_owned(),
                import: "ExitProcess".to_owned(),
                reason: emax_loader::events::TRAP_UNRESOLVED,
            }),
        ]);

        let report = fold_events(&stdout, b"", "basic.exe".to_owned(), 0xE0A0_0002)
            .expect("a trap after mapping is a run's outcome");

        assert_eq!(report.exit_code, 0xE0A0_0002);
        assert_eq!(
            report.traps,
            ["kernelx.dll!ExitProcess (unresolved_import)"]
        );
    }

    #[test]
    fn an_host_that_never_mapped_the_title_is_a_loader_failure() {
        // No `mapped` line: the host stopped before the title was in memory. It is not a title result.
        let error = fold_events(b"", b"", "basic.exe".to_owned(), 0xE0A0_0001)
            .expect_err("a run with no mapped event never started");

        assert!(
            matches!(error, RunError::LoaderFailed { code, .. } if code == 0xE0A0_0001),
            "{error:?}"
        );
    }

    #[test]
    fn a_loader_failure_carries_the_hosts_one_line_message() {
        let stderr = b"emax-host: cannot parse the image: bad NT signature\n";

        let error = fold_events(b"", stderr, "basic.exe".to_owned(), 0xE0A0_0001)
            .expect_err("a run with no mapped event never started");

        match error {
            RunError::LoaderFailed { code, message } => {
                assert_eq!(code, 0xE0A0_0001);
                assert_eq!(
                    message,
                    "emax-host: cannot parse the image: bad NT signature"
                );
            }
            other => panic!("expected a loader failure, got {other:?}"),
        }
    }

    #[test]
    fn a_loader_failure_with_no_or_huge_stderr_neither_panics_nor_floods_the_report() {
        let empty = fold_events(b"", b"", "basic.exe".to_owned(), 0xE0A0_0001)
            .expect_err("no mapped event is a loader failure");
        assert!(
            matches!(&empty, RunError::LoaderFailed { message, .. } if message.is_empty()),
            "{empty:?}"
        );
        assert!(empty.to_string().contains("0xe0a00001"), "{empty}");

        let huge = vec![b'x'; 1_000_000];
        let error = fold_events(b"", &huge, "basic.exe".to_owned(), 0xE0A0_0001)
            .expect_err("no mapped event is a loader failure");
        match error {
            RunError::LoaderFailed { message, .. } => {
                assert!(
                    message.chars().count() <= 513,
                    "{} characters is not truncated",
                    message.chars().count()
                );
            }
            other => panic!("expected a loader failure, got {other:?}"),
        }
    }

    #[test]
    fn an_exit_event_that_disagrees_with_the_process_is_an_error() {
        let stdout = stream(&[
            mapped(false),
            line(&emax_loader::Event::Exited { code: 0x45 }),
        ]);

        let error = fold_events(&stdout, b"", "basic.exe".to_owned(), 0x46)
            .expect_err("a lost line must not pass silently");

        assert!(
            matches!(
                error,
                RunError::ExitCodeMismatch {
                    event: 0x45,
                    process: 0x46
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_line_that_is_not_an_event_is_a_protocol_error() {
        let stdout = stream(&[mapped(false), "this is not json".to_owned()]);

        let error =
            fold_events(&stdout, b"", "basic.exe".to_owned(), 0).expect_err("a stray line fails");

        assert!(matches!(error, RunError::Protocol { .. }), "{error:?}");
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
                assert!(
                    message.contains("a.exe") && message.contains("b.exe"),
                    "{message}"
                );
                assert!(message.contains("--exe"), "{message}");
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
            let error = run_title(&title, None, &host, &scratch, false)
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
    fn the_report_serialises_in_the_plan_field_order() {
        let report = RunReport {
            title_exe: "basic.exe".to_owned(),
            preferred_base: 0x1_4000_0000,
            actual_base: 0x1_4000_0000,
            relocated: false,
            exit_code: 0x45,
            imports: Vec::new(),
            stub_calls: BTreeMap::new(),
            traps: Vec::new(),
        };

        let json = serde_json::to_string(&report).expect("the report serialises");

        assert_eq!(
            json,
            concat!(
                r#"{"title_exe":"basic.exe","preferred_base":5368709120,"actual_base":5368709120,"#,
                r#""relocated":false,"exit_code":69,"imports":[],"stub_calls":{},"traps":[]}"#
            )
        );
    }
}
