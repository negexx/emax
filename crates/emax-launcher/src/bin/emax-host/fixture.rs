//! Debug-build fixture modes for the launch-contract tests.
//!
//! This module is compiled only with `debug_assertions`, so a release host is exactly the production launcher-facing
//! binary. A test launcher starts the host with `-- --emax-fixture <mode> ...`; the mode then speaks the real IPC
//! contract — it reads the same descriptor, writes real manifest frames on the inherited pipe, claims the terminal
//! word in the fixed mapping and exits with the winning status — while controlling stdout, stderr and its lifetime.
//!
//! Modes:
//!
//! - `echo-args <path>`: write the remaining arguments to `path`, one NUL-terminated UTF-8 value each.
//! - `probe-handles <path> <value>...`: write whether the listed handles crossed and whether the extra values did not.
//! - `fake-stdout`: write a decoy manifest to stdout and a different, real one over IPC; exit `0x45`.
//! - `fake-stdout-only`: write a complete decoy manifest to stdout and nothing over IPC; exit `0x45`.
//! - `silent-exit <code>`: write no manifest at all and exit `code`.
//! - `refused`: write a readiness refusal and exit with the loader-failure status.
//! - `diagnostic <text>`: write one stderr line, then a real manifest, and exit `0x45`.
//! - `delay <millis> <code>`: write a real manifest, then sleep before exiting `code`.
//! - `flood`: write a complete manifest followed by 2,000 rows, which is far past a pipe's capacity; exit `0x45`.
//! - `hang <pid-file>`: write the bootstrap session, record the process id, then sleep until terminated.
//! - `leak <pid-file>`: write a complete manifest, leave a descendant holding the manifest pipe, exit `0x45`.

#![allow(clippy::expect_used)]

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use emax_launcher::boot::BootDescriptor;
use emax_launcher::spawn::{BOOTSTRAP_VARIABLE, PipeManifest, map_snapshot, scrub_bootstrap};
use emax_loader::events::{BindRule, ImportId, ManifestFrame, RefusalReason, WIRE_VERSION};
use emax_loader::exit::{ExitCode, RuntimeCounters, TerminalKind};
use emax_loader::run::ManifestSink;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HANDLE_FLAG_INHERIT};
use windows::Win32::Storage::FileSystem::WriteFile;
use windows::Win32::System::Threading::{
    CreateProcessW, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::core::{PCWSTR, PWSTR};

/// Runs one fixture mode against the launcher's descriptor and never returns.
pub(super) fn run(descriptor: BootDescriptor, args: &[OsString]) -> ! {
    // SAFETY: the host's startup thread is the only thread in this process here; the fixture has not created any
    // reader thread or native title code yet.
    unsafe { scrub_bootstrap() };
    let manifest = match unsafe { PipeManifest::new(descriptor.manifest_handle) } {
        // SAFETY: the descriptor names this process's inherited manifest write end; the leaked value is its only
        // owner and closes it at process exit.
        Ok(manifest) => manifest,
        Err(error) => super::fail(&format!("cannot open the startup manifest: {error}")),
    };
    let manifest: &'static dyn ManifestSink = Box::leak(Box::new(manifest));
    let counters = counters(&descriptor);
    let status = match args.first().and_then(|mode| mode.to_str()) {
        Some("echo-args") => echo_args(&args[1..], &descriptor, manifest, counters),
        Some("probe-handles") => probe_handles(&args[1..], &descriptor, manifest, counters),
        Some("fake-stdout") => {
            fake_stdout();
            mapped(manifest, &descriptor);
            counters.claim(TerminalKind::EntryReturn, 0x45);
            0x45
        }
        Some("fake-stdout-only") => {
            fake_stdout();
            counters.claim(TerminalKind::EntryReturn, 0x45);
            0x45
        }
        Some("silent-exit") => {
            let code = args.get(1).map_or(0, |value| parse_handle(value) as u32);
            counters.claim(TerminalKind::EntryReturn, code);
            code
        }
        Some("refused") => {
            manifest
                .frame(&ManifestFrame::Session {
                    version: WIRE_VERSION,
                })
                .expect("the fixture manifest fits the wire budget");
            manifest
                .frame(&ManifestFrame::Refused {
                    reason: RefusalReason::PreferredBaseUnavailable,
                })
                .expect("the fixture manifest fits the wire budget");
            manifest.finish();
            ExitCode::LoaderFailed as u32
        }
        Some("diagnostic") => {
            let line = args
                .get(1)
                .map_or_else(String::new, |value| value.to_string_lossy().into_owned());
            let _ = writeln!(std::io::stderr(), "{line}");
            mapped(manifest, &descriptor);
            counters.claim(TerminalKind::EntryReturn, 0x45);
            0x45
        }
        Some("delay") => {
            let millis = args.get(1).map_or(0, parse_handle);
            let code = args.get(2).map_or(0, |value| parse_handle(value) as u32);
            mapped(manifest, &descriptor);
            counters.claim(TerminalKind::EntryReturn, code);
            std::thread::sleep(Duration::from_millis(millis));
            code
        }
        Some("flood") => {
            // A complete manifest followed by rows the decoder must reject: it stops at the first row after the
            // terminal frame while this writer keeps going, so the parent must keep draining or this blocks on a full
            // pipe until its deadline.
            manifest
                .frame(&ManifestFrame::Session {
                    version: WIRE_VERSION,
                })
                .expect("the fixture manifest fits the wire budget");
            manifest
                .frame(&ManifestFrame::Mapped {
                    preferred_base: PREFERRED,
                    actual_base: PREFERRED,
                    relocated: false,
                    import_count: 0,
                })
                .expect("the fixture manifest fits the wire budget");
            for id in 0..2000u32 {
                manifest
                    .frame(&ManifestFrame::Bound {
                        id: ImportId::new(id),
                        dll: "flood.dll".to_owned(),
                        import: "row".to_owned(),
                        rule: BindRule::Stub,
                    })
                    .expect("the fixture manifest fits the wire budget");
            }
            counters.claim(TerminalKind::EntryReturn, 0x45);
            0x45
        }
        Some("hang") => {
            let pid_file = Path::new(args.get(1).expect("hang needs a pid file"));
            std::fs::write(pid_file, std::process::id().to_string())
                .expect("record the hanging process id");
            manifest
                .frame(&ManifestFrame::Session {
                    version: WIRE_VERSION,
                })
                .expect("the fixture manifest fits the wire budget");
            std::thread::sleep(Duration::from_secs(30));
            0
        }
        Some("leak") => {
            let pid_file = Path::new(args.get(1).expect("leak needs a pid file"));
            // Write the complete manifest but keep the handle open: the holder below inherits it, so the launcher
            // never sees an end of stream until it cancels the reader itself.
            frames(manifest, &descriptor);
            spawn_holder(
                descriptor.manifest_handle,
                pid_file,
                &pid_file.with_extension("held"),
            );
            counters.claim(TerminalKind::EntryReturn, 0x45);
            0x45
        }
        Some("leak-flood") => {
            let pid_file = Path::new(args.get(1).expect("leak-flood needs a pid file"));
            // The same leak, but the descendant keeps writing both inherited pipes after the terminal frame. The
            // launcher must bound its post-cancel drain or this join never finishes.
            frames(manifest, &descriptor);
            let first_write = pid_file.with_extension("first");
            spawn_flooding_holder(
                descriptor.manifest_handle,
                pid_file,
                &pid_file.with_extension("held"),
                &first_write,
            );
            // Wait deterministically for the holder's first write on both inherited pipes: from that point trailing
            // bytes are in flight, so the protocol damage below is not a timing race.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !first_write.exists() {
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            counters.claim(TerminalKind::EntryReturn, 0x45);
            0x45
        }
        other => {
            writeln!(
                std::io::stderr(),
                "emax-host: unknown fixture mode {:?}",
                other.unwrap_or_default()
            )
            .ok();
            ExitCode::BadArguments as u32
        }
    };
    std::process::exit(status as i32);
}

/// The `--emax-hold` dispatch: the descendant the `leak` mode starts. It records its pid and whether the manifest
/// pipe crossed into it, then sleeps until the test terminates it.
pub(super) fn hold(args: &[OsString]) -> ! {
    let pid_file = Path::new(args.first().expect("hold needs a pid file"));
    let millis = args.get(1).map_or(60_000, parse_handle);
    let inherited = args
        .get(2)
        .is_some_and(|value| handle_is_inherited(parse_handle(value)));
    std::fs::write(pid_file, std::process::id().to_string())
        .expect("record the holder's process id");
    if let Some(proof) = args.get(3) {
        std::fs::write(
            Path::new(proof),
            if inherited { "inherited" } else { "absent" },
        )
        .expect("record whether the manifest pipe crossed");
    }
    std::thread::sleep(Duration::from_millis(millis));
    std::process::exit(0);
}

/// The `--emax-hold-flood` dispatch: the same descendant, but one dedicated writer thread per inherited pipe keeps
/// each pipe continuously full until the launcher closes the read end or the holder's lifetime expires. It writes a
/// first-write marker once both pipes have accepted a write.
pub(super) fn hold_flood(args: &[OsString]) -> ! {
    let pid_file = Path::new(args.first().expect("hold-flood needs a pid file"));
    let millis = args.get(1).map_or(60_000, parse_handle);
    let manifest = args.get(2).map_or(0, parse_handle);
    let inherited = handle_is_inherited(manifest);
    std::fs::write(pid_file, std::process::id().to_string())
        .expect("record the holder's process id");
    if let Some(proof) = args.get(3) {
        std::fs::write(
            Path::new(proof),
            if inherited { "inherited" } else { "absent" },
        )
        .expect("record whether the manifest pipe crossed");
    }
    let marker = args.get(4).map(PathBuf::from);
    if !inherited {
        std::thread::sleep(Duration::from_millis(millis));
        std::process::exit(0);
    }
    let manifest = HANDLE(manifest as usize as *mut std::ffi::c_void);
    let manifest_raw = manifest.0 as usize;
    // SAFETY: `GetStdHandle` only reads this process's standard-output slot.
    let stdout = unsafe {
        windows::Win32::System::Console::GetStdHandle(
            windows::Win32::System::Console::STD_OUTPUT_HANDLE,
        )
    }
    .ok()
    .filter(|handle| !handle.is_invalid())
    .map(|handle| handle.0 as usize);

    // One writer per pipe: a single writer would block on one full pipe and leave the other empty, which is exactly
    // the gap the idle-reader cancellation check uses. Separate threads keep both pipes continuously non-empty.
    let wrote_manifest = Arc::new(AtomicBool::new(false));
    let wrote_stdout = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicUsize::new(0));
    std::thread::spawn({
        let wrote = Arc::clone(&wrote_manifest);
        let stop = Arc::clone(&stop);
        let finished = Arc::clone(&finished);
        move || flood_pipe(manifest_raw, wrote, stop, finished)
    });
    let stdout_pipe = stdout.map(|stdout| {
        std::thread::spawn({
            let wrote = Arc::clone(&wrote_stdout);
            let stop = Arc::clone(&stop);
            let finished = Arc::clone(&finished);
            move || flood_pipe(stdout, wrote, stop, finished)
        })
    });
    let writers = 1 + usize::from(stdout_pipe.is_some());

    // The deterministic first-write marker: the host waits for this before it exits, so the launcher always has
    // trailing bytes to drain rather than depending on a sleep.
    if let Some(marker) = marker {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !(wrote_manifest.load(Ordering::Acquire)
            && (stdout_pipe.is_none() || wrote_stdout.load(Ordering::Acquire)))
        {
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = std::fs::write(marker, b"written");
    }

    let deadline = std::time::Instant::now() + Duration::from_millis(millis);
    while std::time::Instant::now() < deadline && finished.load(Ordering::Acquire) < writers {
        std::thread::sleep(Duration::from_millis(1));
    }
    stop.store(true, Ordering::Release);
    std::process::exit(0);
}

/// Writes the same 4 KiB block to one inherited pipe until a write fails (the launcher closed the read end), the
/// holder is asked to stop, or the process exits.
fn flood_pipe(
    raw: usize,
    wrote: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicUsize>,
) {
    let handle = HANDLE(raw as *mut std::ffi::c_void);
    let block = [b'x'; 4096];
    loop {
        if stop.load(Ordering::Acquire) {
            finished.fetch_add(1, Ordering::AcqRel);
            return;
        }
        // SAFETY: the handle is this process's inherited pipe write end and `block` is a valid slice.
        match unsafe { WriteFile(handle, Some(&block), None, None) } {
            Ok(()) => {
                wrote.store(true, Ordering::Release);
            }
            Err(_) => {
                finished.fetch_add(1, Ordering::AcqRel);
                return;
            }
        }
    }
}

fn echo_args(
    rest: &[OsString],
    descriptor: &BootDescriptor,
    manifest: &'static dyn ManifestSink,
    counters: RuntimeCounters<'static>,
) -> u32 {
    let path = Path::new(rest.first().expect("echo-args needs a path"));
    let mut out = Vec::new();
    for arg in rest.get(1..).unwrap_or_default() {
        out.extend_from_slice(arg.to_string_lossy().as_bytes());
        out.push(0);
    }
    std::fs::write(path, out).expect("write the received arguments");
    mapped(manifest, descriptor);
    counters.claim(TerminalKind::EntryReturn, 0);
    0
}

fn probe_handles(
    rest: &[OsString],
    descriptor: &BootDescriptor,
    manifest: &'static dyn ManifestSink,
    counters: RuntimeCounters<'static>,
) -> u32 {
    let path = Path::new(rest.first().expect("probe-handles needs a path"));
    let mut report = String::new();
    for (name, value) in [
        ("manifest", descriptor.manifest_handle),
        ("snapshot", descriptor.snapshot_handle),
        (
            "stdin",
            standard_handle(windows::Win32::System::Console::STD_INPUT_HANDLE),
        ),
        (
            "stdout",
            standard_handle(windows::Win32::System::Console::STD_OUTPUT_HANDLE),
        ),
        (
            "stderr",
            standard_handle(windows::Win32::System::Console::STD_ERROR_HANDLE),
        ),
    ] {
        report.push_str(name);
        report.push('=');
        report.push_str(if handle_is_inherited(value) {
            "inherited"
        } else {
            "absent"
        });
        report.push_str(&format!(" value={value}\n"));
    }
    let extras = rest.get(1..).unwrap_or_default();
    let crossed = extras
        .iter()
        .filter(|value| handle_is_inherited(parse_handle(value)))
        .count();
    report.push_str(&format!("extra={crossed} of {}\n", extras.len()));
    for value in extras {
        let handle = parse_handle(value);
        if let Some(flags) = handle_flags(handle) {
            if flags & HANDLE_FLAG_INHERIT.0 != 0 {
                report.push_str(&format!("crossed={handle} flags={flags}\n"));
            }
        }
    }
    // The launcher's own variables must not have crossed, and the bootstrap variable must already be gone: the scrub
    // happens before this mode runs.
    for (name, value) in [
        ("secret", "EMAX_LAUNCHER_TEST_SECRET"),
        ("bootstrap", BOOTSTRAP_VARIABLE),
    ] {
        report.push_str(name);
        report.push('=');
        report.push_str(if std::env::var_os(value).is_some() {
            "present"
        } else {
            "absent"
        });
        report.push('\n');
    }
    std::fs::write(path, report).expect("write the handle probe");
    mapped(manifest, descriptor);
    counters.claim(TerminalKind::EntryReturn, 0);
    0
}

fn counters(descriptor: &BootDescriptor) -> RuntimeCounters<'static> {
    let words = map_snapshot(descriptor.snapshot_handle, descriptor.snapshot_bytes)
        .expect("the inherited snapshot mapping is usable");
    let words: &'static [AtomicU64] = words;
    RuntimeCounters::new(words).expect("the mapping is the fixed snapshot")
}

const PREFERRED: u64 = 0x1_4000_0000;

/// The real startup manifest for a fixture mode whose bases follow the descriptor's policy. Finished and closed.
fn mapped(manifest: &'static dyn ManifestSink, descriptor: &BootDescriptor) {
    frames(manifest, descriptor);
    manifest.finish();
}

/// The same complete manifest, left open. A caller that wants to keep the pipe alive across its own exit uses this.
fn frames(manifest: &'static dyn ManifestSink, descriptor: &BootDescriptor) {
    let actual = match descriptor.base_policy {
        emax_loader::BasePolicy::ForceRelocate => PREFERRED + 0x1_0000,
        emax_loader::BasePolicy::AllowRelocate | emax_loader::BasePolicy::RequirePreferred => {
            PREFERRED
        }
    };
    manifest
        .frame(&ManifestFrame::Session {
            version: WIRE_VERSION,
        })
        .expect("the fixture manifest fits the wire budget");
    manifest
        .frame(&ManifestFrame::Mapped {
            preferred_base: PREFERRED,
            actual_base: actual,
            relocated: actual != PREFERRED,
            import_count: 0,
        })
        .expect("the fixture manifest fits the wire budget");
}

/// A decoy that would confirm a relocated run if anything folded stdout.
fn fake_stdout() {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, r#"{{"frame":"session","version":2}}"#);
    let _ = writeln!(
        stdout,
        r#"{{"frame":"mapped","preferred_base":1,"actual_base":2,"relocated":true,"import_count":0}}"#
    );
    let _ = writeln!(stdout, r#"{{"event":"exited","code":0}}"#);
    let _ = stdout.flush();
}

/// Starts the idle holder with this process's inheritable handles, the manifest pipe among them, and without a handle
/// allowlist. It is the leaked writer a launcher shutdown must not wait for.
fn spawn_holder(manifest: u64, pid_file: &Path, proof_file: &Path) {
    start_holder(&format!(
        "--emax-hold \"{}\" 60000 {manifest} \"{}\"",
        pid_file.display(),
        proof_file.display()
    ));
}

/// Starts the continuous-writing holder: the same leak, except one writer thread per inherited pipe keeps each pipe
/// full until the launcher closes its read end. It signals a first-write marker so the host can exit deterministically.
fn spawn_flooding_holder(manifest: u64, pid_file: &Path, proof_file: &Path, first_write: &Path) {
    start_holder(&format!(
        "--emax-hold-flood \"{}\" 60000 {manifest} \"{}\" \"{}\"",
        pid_file.display(),
        proof_file.display(),
        first_write.display()
    ));
}

/// Starts `--emax-<holder>` with this process's inheritable handles and without a handle allowlist: the point of
/// these modes is that a descendant really inherits the pipes the host was given.
fn start_holder(arguments: &str) {
    use std::os::windows::ffi::OsStrExt;
    let exe = std::env::current_exe().expect("the host has a path");
    let mut command: Vec<u16> = format!("\"{}\" {arguments}", exe.display())
        .encode_utf16()
        .collect();
    command.push(0);
    let mut application: Vec<u16> = exe.as_os_str().encode_wide().collect();
    application.push(0);
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: both strings are NUL-terminated buffers alive across the call, the startup information has its size,
    // the process-information slot is a valid out value, and inheriting every inheritable handle is exactly what this
    // mode is for: the holder must keep the manifest pipe's write end open.
    let created = unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            true,
            PROCESS_CREATION_FLAGS(0),
            None,
            PCWSTR::null(),
            &startup,
            &mut process,
        )
    };
    if created.is_ok() {
        // SAFETY: these are the two handles `CreateProcessW` just wrote into `process`; this process does not use
        // them and closes each exactly once.
        unsafe {
            let _ = CloseHandle(process.hThread);
            let _ = CloseHandle(process.hProcess);
        }
    }
}

fn standard_handle(kind: windows::Win32::System::Console::STD_HANDLE) -> u64 {
    // SAFETY: `GetStdHandle` only reads this process's standard-handle slot for the documented constants.
    let handle = unsafe { windows::Win32::System::Console::GetStdHandle(kind) };
    handle.map_or(0, |handle| handle.0 as usize as u64)
}

fn handle_flags(value: u64) -> Option<u32> {
    let raw = value as usize;
    if raw == 0 || raw == usize::MAX {
        return None;
    }
    let mut flags = 0u32;
    // SAFETY: `GetHandleInformation` only reads the flags of the handle value in this process; a value that is not an
    // open handle is a documented error, which is the answer this probe wants.
    unsafe {
        windows::Win32::Foundation::GetHandleInformation(
            HANDLE(raw as *mut std::ffi::c_void),
            &mut flags,
        )
    }
    .ok()
    .map(|()| flags)
}

/// True when the value names an open handle whose inherit flag is set. A host-created handle is open but not
/// inheritable, so this is what separates an inherited copy from a value the process happened to reuse.
fn handle_is_inherited(value: u64) -> bool {
    handle_flags(value).is_some_and(|flags| flags & HANDLE_FLAG_INHERIT.0 != 0)
}

fn parse_handle(value: &OsString) -> u64 {
    value.to_string_lossy().parse().unwrap_or(0)
}
