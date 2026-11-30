//! Launch-contract tests: the launcher's command line, bootstrap descriptor, inherited handles, stdout separation
//! and deadline, proven against the host's debug-only fixture modes, which speak the real IPC contract.
#![allow(clippy::expect_used)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use emax_launcher::boot::BootDescriptor;
use emax_launcher::run::{RunOptions, RunReport, run_title};
use emax_loader::BasePolicy;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    TerminateProcess, WaitForSingleObject,
};
use windows::core::BOOL;

/// The host binary this package builds. Launch-contract tests start it with the debug-only `--emax-fixture` marker,
/// so shipped binaries stay launcher + host and no test-only binary is packaged.
const HOST: &str = env!("CARGO_BIN_EXE_emax-host");
/// The launcher's reservation for a parent timeout.
const TIMEOUT_STATUS: u32 = 0xE0A0_0004;

/// The debug-only fixture marker the host recognizes before reading the descriptor.
const FIXTURE: &str = "--emax-fixture";

/// A scratch directory under `target/`, removed when dropped. Every run gets its own: the launcher writes its
/// bootstrap descriptor under a fixed name inside it.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/emax-run/launch-contract")
            .join(format!("{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create the scratch directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// A title folder with one image. The fixture never maps it; the launcher still resolves which image a run names.
    fn title(&self) -> PathBuf {
        let title = self.0.join("title");
        std::fs::create_dir_all(&title).expect("create the title folder");
        std::fs::write(title.join("basic.exe"), b"MZ").expect("write the title image");
        title
    }

    /// A run's own directory, distinct from the title folder.
    fn run(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

fn run(
    scratch: &Scratch,
    name: &str,
    title_args: &[OsString],
    base_policy: BasePolicy,
    timeout: Duration,
) -> RunReport {
    let mut fixture_args = Vec::with_capacity(title_args.len() + 1);
    fixture_args.push(OsString::from(FIXTURE));
    fixture_args.extend_from_slice(title_args);
    run_title(
        &scratch.title(),
        None,
        Path::new(HOST),
        &scratch.run(name),
        RunOptions {
            base_policy,
            timeout,
            title_args: &fixture_args,
        },
    )
    .expect("the fixture mode produces a report")
}

#[test]
fn title_command_line_round_trips_windows_quoting() {
    let scratch = Scratch::new("command-line");
    let received = scratch.path().join("arguments.bin");
    let payload: Vec<OsString> = vec![
        OsString::from(""),
        OsString::from(" "),
        OsString::from("a b"),
        OsString::from(r"c:\dir\"),
        OsString::from(r#"say ""hi"""#),
        OsString::from(r"trailing\\"),
        OsString::from("üñï çødé"),
        OsString::from("😀 emoji"),
        OsString::from("tab\there"),
        OsString::from(r"C:\Program Files\emax\"),
        OsString::from("-not-a-switch"),
    ];
    let mut title_args = vec![
        OsString::from("echo-args"),
        received.clone().into_os_string(),
    ];
    title_args.extend(payload.iter().cloned());

    let report = run(
        &scratch,
        "run",
        &title_args,
        BasePolicy::AllowRelocate,
        Duration::from_secs(10),
    );

    assert_eq!(report.exit_code, 0, "{report:#?}");
    let raw = std::fs::read(&received).expect("the fixture wrote the arguments it received");
    let mut expected = Vec::new();
    for arg in &payload {
        expected.extend_from_slice(arg.to_string_lossy().as_bytes());
        expected.push(0);
    }
    assert_eq!(
        raw, expected,
        "every title argument survives the Win32 command line byte for byte"
    );
}

#[test]
fn stdout_cannot_affect_the_fold() {
    let scratch = Scratch::new("stdout");
    let report = run(
        &scratch,
        "run",
        &args(&["fake-stdout"]),
        BasePolicy::AllowRelocate,
        Duration::from_secs(10),
    );

    assert_eq!(report.outcome, "returned", "{report:#?}");
    assert_eq!(report.exit_code, 0x45);
    assert_eq!(report.child_exit_code, Some(0x45));
    assert!(report.protocol_complete, "{report:#?}");
    assert!(report.mapped);
    assert!(report.imports.is_empty());
    assert_eq!(
        report.preferred_base, 0x1_4000_0000,
        "the report carries the IPC manifest, not the decoy stdout wrote"
    );
    assert_eq!(report.actual_base, 0x1_4000_0000);
    assert!(!report.relocated);
    assert!(report.incomplete.is_none());
}

#[test]
fn stdout_alone_cannot_confirm_a_run() {
    let scratch = Scratch::new("stdout-only");
    let report = run(
        &scratch,
        "run",
        &args(&["fake-stdout-only"]),
        BasePolicy::AllowRelocate,
        Duration::from_secs(10),
    );

    assert_eq!(report.outcome, "protocol_damage", "{report:#?}");
    assert_eq!(report.exit_code, 1);
    assert!(!report.protocol_complete);
    assert!(
        report.incomplete.is_some(),
        "missing confirmation is explicit"
    );
    assert_eq!(report.child_exit_code, Some(0x45));
}

#[test]
fn only_allowlisted_handles_are_inherited() {
    let scratch = Scratch::new("handles");
    let title = scratch.title();
    let result = scratch.path().join("handles.txt");
    let extras = InheritablePipes::new(4);
    // A launcher-side variable that must not reach the child through the curated environment.
    // SAFETY: this test owns its process and no other thread of it reads or writes the environment.
    unsafe { std::env::set_var("EMAX_LAUNCHER_TEST_SECRET", "must not cross") };

    let mut title_args = vec![
        OsString::from(FIXTURE),
        OsString::from("probe-handles"),
        result.clone().into_os_string(),
    ];
    title_args.extend(
        extras
            .values()
            .iter()
            .map(|value| OsString::from(value.to_string())),
    );

    let report = run_title(
        &title,
        None,
        Path::new(HOST),
        &scratch.run("run"),
        RunOptions {
            base_policy: BasePolicy::AllowRelocate,
            timeout: Duration::from_secs(10),
            title_args: &title_args,
        },
    )
    .expect("the probe fixture runs");

    // SAFETY: this test owns its process and no other thread of it reads or writes the environment.
    unsafe { std::env::remove_var("EMAX_LAUNCHER_TEST_SECRET") };

    assert_eq!(report.exit_code, 0, "{report:#?}");
    let probe = std::fs::read_to_string(&result).expect("the probe wrote its result");
    for listed in ["manifest", "snapshot", "stdin", "stdout", "stderr"] {
        assert!(
            probe.contains(&format!("{listed}=inherited")),
            "the allowlisted {listed} handle crosses: {probe}"
        );
    }
    assert!(
        probe.contains(&format!("extra=0 of {}", extras.values().len())),
        "no inheritable handle outside the allowlist crosses: {probe}"
    );
    assert!(
        probe.contains("secret=absent"),
        "the launcher's own environment does not cross: {probe}"
    );
    assert!(
        probe.contains("bootstrap=absent"),
        "the bootstrap variable is scrubbed before title code: {probe}"
    );
}

#[test]
fn leaked_writer_does_not_hold_launcher_shutdown() {
    let scratch = Scratch::new("writer");
    let holder = scratch.path().join("holder.pid");
    let proof = holder.with_extension("held");
    let title_args = vec![OsString::from("leak"), holder.clone().into_os_string()];

    let started = Instant::now();
    let report = run(
        &scratch,
        "run",
        &title_args,
        BasePolicy::AllowRelocate,
        Duration::from_secs(30),
    );
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(10),
        "a descendant holding the manifest pipe must not hold shutdown: {elapsed:?}"
    );
    assert_eq!(report.outcome, "returned", "{report:#?}");
    assert_eq!(report.exit_code, 0x45);
    assert!(report.protocol_complete);
    assert_eq!(
        read_text(&proof),
        "inherited",
        "the holder really inherited the manifest pipe; without that this test proves nothing"
    );

    terminate_holder(&holder);
}

#[test]
fn leaked_writer_that_keeps_writing_does_not_hold_shutdown() {
    let scratch = Scratch::new("writer-flood");
    let holder = scratch.path().join("holder.pid");
    let proof = holder.with_extension("held");
    let title_args = vec![
        OsString::from("leak-flood"),
        holder.clone().into_os_string(),
    ];

    let started = Instant::now();
    let report = run(
        &scratch,
        "run",
        &title_args,
        BasePolicy::AllowRelocate,
        Duration::from_secs(30),
    );
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(10),
        "a descendant that keeps writing both inherited pipes must not hold shutdown: {elapsed:?}"
    );
    assert!(!report.timed_out, "{report:#?}");
    assert_eq!(report.child_exit_code, Some(0x45));
    assert_eq!(
        report.outcome, "protocol_damage",
        "the continuous writes after the terminal frame are protocol damage, not a confirmed return"
    );
    assert_eq!(report.exit_code, 1);
    assert_eq!(
        read_text(&proof),
        "inherited",
        "the flooding holder really inherited the manifest pipe; without that this test proves nothing"
    );

    terminate_holder(&holder);
}

#[test]
fn timeout_records_partial_report_and_reaps_the_host() {
    let scratch = Scratch::new("timeout");
    let hanging = scratch.path().join("hanging.pid");
    let title_args = vec![OsString::from("hang"), hanging.clone().into_os_string()];

    let started = Instant::now();
    let report = run(
        &scratch,
        "run",
        &title_args,
        BasePolicy::AllowRelocate,
        Duration::from_millis(300),
    );
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(10),
        "the deadline is enforced: {elapsed:?}"
    );
    assert_eq!(report.outcome, "timed_out", "{report:#?}");
    assert!(report.timed_out);
    assert_eq!(report.exit_code, TIMEOUT_STATUS);
    assert_eq!(report.child_exit_code, Some(TIMEOUT_STATUS));
    assert!(!report.protocol_complete);
    assert!(
        report.incomplete.is_some(),
        "a timeout is explicitly incomplete"
    );

    let pid = read_pid(&hanging);
    assert!(
        process_has_exited(pid),
        "the timed-out host was reaped, not left running"
    );
}

#[test]
fn a_quick_exit_before_the_deadline_is_not_a_timeout() {
    let scratch = Scratch::new("deadline-race");
    let report = run(
        &scratch,
        "run",
        &args(&["fake-stdout"]),
        BasePolicy::AllowRelocate,
        Duration::from_secs(5),
    );

    assert!(!report.timed_out, "{report:#?}");
    assert_eq!(report.outcome, "returned");
    assert_eq!(report.exit_code, 0x45);
}

#[test]
fn the_deadline_around_a_delay_keeps_timed_out_and_exited_distinct() {
    let scratch = Scratch::new("deadline-delay");

    // The title returns before the deadline: the parent observes an exit, not a timeout.
    let early = run(
        &scratch,
        "early",
        &args(&["delay", "100", "69"]),
        BasePolicy::AllowRelocate,
        Duration::from_millis(400),
    );
    assert!(!early.timed_out, "{early:#?}");
    assert_eq!(early.outcome, "returned");
    assert_eq!(early.child_exit_code, Some(0x45));
    assert_eq!(early.exit_code, 0x45);

    // The same title, over the deadline: the parent wins and the raw code is the reserved timeout status.
    let late = run(
        &scratch,
        "late",
        &args(&["delay", "900", "69"]),
        BasePolicy::AllowRelocate,
        Duration::from_millis(400),
    );
    assert!(late.timed_out, "{late:#?}");
    assert_eq!(late.outcome, "timed_out");
    assert_eq!(late.exit_code, TIMEOUT_STATUS);
    assert_eq!(late.child_exit_code, Some(TIMEOUT_STATUS));
}

#[test]
fn the_final_stderr_line_survives_the_drain() {
    let scratch = Scratch::new("final-stderr");
    let report = run(
        &scratch,
        "run",
        &args(&["diagnostic", "emax-host: final line"]),
        BasePolicy::AllowRelocate,
        Duration::from_secs(10),
    );

    assert_eq!(report.outcome, "returned", "{report:#?}");
    assert_eq!(report.exit_code, 0x45);
    assert_eq!(
        report.host_diagnostic.as_deref(),
        Some("emax-host: final line"),
        "bytes already in the pipe are read before cancellation is honoured"
    );
}

#[test]
fn a_full_manifest_pipe_does_not_stall_the_launcher() {
    let scratch = Scratch::new("flood");
    let started = Instant::now();
    let report = run(
        &scratch,
        "run",
        &args(&["flood"]),
        BasePolicy::AllowRelocate,
        Duration::from_secs(30),
    );
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(3),
        "the host must not block on a full pipe until the deadline: {elapsed:?}"
    );
    assert_eq!(report.outcome, "protocol_damage", "{report:#?}");
    assert_eq!(report.exit_code, 1);
    assert!(!report.protocol_complete);
    assert_eq!(report.damage.as_deref(), Some("manifest_fault"));
    assert!(
        report
            .protocol_fault
            .as_deref()
            .is_some_and(|fault| fault.contains("follows the final frame")),
        "{:?}",
        report.protocol_fault
    );
    assert_eq!(report.child_exit_code, Some(0x45));
}

#[test]
fn forced_relocation_reaches_the_host_and_the_report() {
    let scratch = Scratch::new("relocated");
    let report = run(
        &scratch,
        "run",
        &args(&["fake-stdout"]),
        BasePolicy::ForceRelocate,
        Duration::from_secs(10),
    );

    assert!(report.mapped, "{report:#?}");
    assert!(report.relocated, "the host saw the forced policy");
    assert_ne!(report.actual_base, report.preferred_base);
    assert_eq!(report.outcome, "returned");
}

#[test]
fn a_readiness_refusal_is_a_persisted_refused_report() {
    let scratch = Scratch::new("refused");
    let report = run(
        &scratch,
        "run",
        &args(&["refused"]),
        BasePolicy::RequirePreferred,
        Duration::from_secs(10),
    );

    assert_eq!(report.outcome, "refused", "{report:#?}");
    assert_eq!(report.exit_code, 0xE0A0_0001);
    assert_eq!(report.child_exit_code, Some(0xE0A0_0001));
    assert!(report.protocol_complete);
    assert!(report.incomplete.is_none());
}

#[test]
fn bogus_direct_host_configuration_is_a_typed_bad_arguments_status() {
    // The host still accepts direct arguments for diagnostics, but a wrong combination is its own reserved status.
    let missing_image = std::process::Command::new(HOST)
        .arg("--scratch")
        .arg("somewhere")
        .env_remove("EMAX_BOOT")
        .output()
        .expect("the host starts");
    assert_eq!(
        missing_image.status.code().map(|code| code as u32),
        Some(emax_loader::ExitCode::BadArguments as u32),
        "stderr:\n{}",
        String::from_utf8_lossy(&missing_image.stderr)
    );
    assert!(
        String::from_utf8_lossy(&missing_image.stderr).contains("--image is missing"),
        "{}",
        String::from_utf8_lossy(&missing_image.stderr)
    );

    let both = std::process::Command::new(HOST)
        .arg("--image")
        .arg("x.exe")
        .arg("--scratch")
        .arg("somewhere")
        .env("EMAX_BOOT", "descriptor.json")
        .output()
        .expect("the host starts");
    assert_eq!(
        both.status.code().map(|code| code as u32),
        Some(emax_loader::ExitCode::BadArguments as u32),
        "a direct configuration cannot be combined with the bootstrap descriptor"
    );

    let missing_descriptor = std::process::Command::new(HOST)
        .env("EMAX_BOOT", "no-such-bootstrap.json")
        .output()
        .expect("the host starts");
    assert_eq!(
        missing_descriptor.status.code().map(|code| code as u32),
        Some(emax_loader::ExitCode::BadArguments as u32)
    );
}

#[test]
fn a_configured_overlay_root_reaches_the_loader_bootstrap() {
    // The temporary host rejection is gone: a descriptor that carries an overlay root now proceeds into the loader's
    // own startup chain. The fixture's fake handles stop it at the snapshot takeover, which is the next step after the
    // descriptor is read — nowhere near a title. Task 4's generated-title test exercises the mounted path end to end.
    let scratch = Scratch::new("overlay-bootstrap");
    let title = scratch.title();
    let run = scratch.path().join("run");
    std::fs::create_dir_all(&run).expect("create the run directory");
    let overlay = scratch.path().join("overlay");
    std::fs::create_dir_all(&overlay).expect("create the overlay root");
    let descriptor = BootDescriptor::new(
        &title.join("basic.exe"),
        &run,
        BasePolicy::AllowRelocate,
        0x104,
        0x108,
    )
    .with_overlay_root(&overlay);
    let descriptor_path = descriptor.write(&run).expect("the descriptor is written");

    let output = std::process::Command::new(HOST)
        .env("EMAX_BOOT", &descriptor_path)
        .output()
        .expect("the host starts");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(emax_loader::ExitCode::BadArguments as u32),
        "stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("overlay unavailable"),
        "the temporary host rejection must be gone: {stderr}"
    );
    assert!(
        stderr.contains("runtime snapshot"),
        "the host proceeded past the overlay gate into the loader's startup chain: {stderr}"
    );
    assert!(
        !stderr.contains(overlay.to_str().expect("the fixture path is Unicode")),
        "the diagnostic does not carry the operator's path: {stderr}"
    );
}

#[test]
fn a_silent_child_cannot_produce_a_confirmed_run() {
    let scratch = Scratch::new("silent");
    let report = run(
        &scratch,
        "run",
        &args(&["silent-exit", "0"]),
        BasePolicy::AllowRelocate,
        Duration::from_secs(10),
    );

    assert_eq!(report.outcome, "protocol_damage", "{report:#?}");
    assert_eq!(report.exit_code, 1);
    assert!(!report.protocol_complete);
    assert_eq!(report.child_exit_code, Some(0));
    assert!(report.incomplete.is_some());
}

/// Four inheritable anonymous pipes held open in this process. With `bInheritHandles = TRUE` and no handle allowlist
/// every one of them would cross into the child; with the launcher's allowlist none may.
struct InheritablePipes {
    handles: Vec<HANDLE>,
}

impl InheritablePipes {
    fn new(count: usize) -> Self {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: BOOL(1),
        };
        let mut handles = Vec::new();
        for _ in 0..count {
            let mut read = HANDLE::default();
            let mut write = HANDLE::default();
            // SAFETY: the attributes are a valid SECURITY_ATTRIBUTES with its size, and both slots are valid out
            // values for the two ends `CreatePipe` returns.
            let created = unsafe { CreatePipe(&mut read, &mut write, Some(&attributes), 0) };
            created.expect("an inheritable pipe");
            handles.push(read);
            handles.push(write);
        }
        Self { handles }
    }

    fn values(&self) -> Vec<u64> {
        self.handles
            .iter()
            .map(|handle| handle.0 as usize as u64)
            .collect()
    }
}

impl Drop for InheritablePipes {
    fn drop(&mut self) {
        for handle in self.handles.drain(..) {
            // SAFETY: every handle here came from `CreatePipe` and is closed exactly once.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

/// Waits for the holder to record its process id, then terminates it so the test leaves no descendant behind.
fn terminate_holder(pid_file: &Path) {
    let pid = read_pid(pid_file);
    // SAFETY: `OpenProcess` is asked for the two rights this cleanup needs; a stale pid yields a null handle, which is
    // reported as an error and not used.
    let process = unsafe {
        OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    };
    if let Ok(process) = process {
        // SAFETY: `process` is a handle this function owns; terminating the fixture's holder and closing the handle
        // once is the whole cleanup.
        unsafe {
            let _ = TerminateProcess(process, 0);
            let _ = CloseHandle(process);
        }
    }
}

fn read_pid(pid_file: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = std::fs::read_to_string(pid_file) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return pid;
            }
        }
        assert!(
            Instant::now() < deadline,
            "no pid was recorded in {pid_file:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The fixture's proof file, once the descendant has written it.
fn read_text(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if !text.is_empty() {
                return text;
            }
        }
        assert!(
            Instant::now() < deadline,
            "no proof was recorded in {path:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// True when the process object is signalled, which it is only after the process ended. A pid whose process object no
/// longer exists has ended too: the kernel releases it once every handle is closed.
fn process_has_exited(pid: u32) -> bool {
    // SAFETY: `OpenProcess` is asked only for synchronisation; a terminated process stays signalled while its pid is
    // still open, and the handle is closed once below.
    let process = unsafe {
        OpenProcess(
            PROCESS_ACCESS_RIGHTS(windows::Win32::Storage::FileSystem::SYNCHRONIZE.0),
            false,
            pid,
        )
    };
    let Ok(process) = process else {
        return true;
    };
    // SAFETY: `process` is a valid handle owned here; a zero timeout only reads its state.
    let waited = unsafe { WaitForSingleObject(process, 0) };
    // SAFETY: `process` is closed exactly once.
    unsafe {
        let _ = CloseHandle(process);
    }
    waited == WAIT_OBJECT_0
}
