//! Interrupted-publication recovery tests for the overlay core.
//!
//! The parent test spawns this same test executable with one named child test and a private fixture, so a host stop at
//! a publication boundary is a real process termination instead of a simulated error. Every child is waited for with a
//! bound and reaped; the parent then reopens the session and checks the visible merged state, that the session lock was
//! released and that staging is never listed.

use std::env;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::overlay::error::OverlayError;
use crate::overlay::path::OverlayPath;
use crate::overlay::store::{Overlay, scan_probe};
use crate::overlay::test_support::TempTree;
use crate::overlay::write::{WriteAccess, WriteDisposition, copy_up_stats, reset_copy_up_stats};
use crate::overlay::{DirectoryEntry, EntryKind, OverlayFile};

const CHILD_TEST: &str = "overlay::recovery_tests::crash_child";
const PHASE_ENV: &str = "EMAX_TEST_A3_CRASH_PHASE";
const BASE_ENV: &str = "EMAX_TEST_A3_CRASH_BASE";
const OVERLAY_ENV: &str = "EMAX_TEST_A3_CRASH_OVERLAY";
const ABORT_MARKER: &str = "EMAX_A3_CRASH_POINT";
const CHILD_BOUND: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(10);

const STAGED_FILE: &str = "staged.bin";
const DELETE_FILE: &str = "base-delete.bin";
const SHADOW_FILE: &str = "shadowed.bin";

/// Copy-up work a successful first writable open performs for the known-size synthetic base file.
const COPY_PAYLOAD_BYTES: usize = 96 * 1024;

#[test]
fn overlay_core_survives_interrupted_publication() {
    record_copy_workload();
    survive_a_staged_partial_copy();
    survive_before_a_base_whiteout();
    survive_after_a_base_whiteout();
    survive_after_a_shadowing_whiteout();
}

/// The child half of every recovery fixture: it runs one operation and aborts where the test seam tells it to.
///
/// Without [`PHASE_ENV`] this is an ordinary passing test, so the normal suite runs it and returns immediately.
#[test]
fn crash_child() {
    let Some(phase) = env::var_os(PHASE_ENV) else {
        return;
    };
    let phase = match phase.into_string() {
        Ok(phase) => phase,
        Err(_) => panic!("the crash phase is not valid text"),
    };
    let base = fixture_path(BASE_ENV);
    let overlay_dir = fixture_path(OVERLAY_ENV);
    let overlay = open_overlay(&base, &overlay_dir);
    match phase.as_str() {
        "staged_copy" => {
            let file = write_handle(
                &overlay,
                STAGED_FILE,
                WriteDisposition::OpenExisting,
                WriteAccess::ReadWrite,
            );
            drop(file);
        }
        "before_whiteout" | "after_whiteout" => match overlay.delete_file(&parse(DELETE_FILE)) {
            Ok(()) => {}
            Err(error) => panic!("the {phase} deletion failed before its crash point: {error}"),
        },
        "after_shadow_whiteout" => match overlay.delete_file(&parse(SHADOW_FILE)) {
            Ok(()) => {}
            Err(error) => panic!("the {phase} deletion failed before its crash point: {error}"),
        },
        other => panic!("unknown crash phase {other:?}"),
    }
    panic!("the {phase} operation returned without reaching its crash point");
}

/// Records the deterministic copy-up counts and source bytes for the workload the spec gates on.
fn record_copy_workload() {
    let tree = TempTree::new("recovery-copy-stats");
    let base = tree.dir("base");
    let payload = rows(COPY_PAYLOAD_BYTES);
    tree.file("base/count.bin", &payload);
    tree.file("base/truncate.bin", &rows(32 * 1024));
    let overlay_dir = tree.dir("overlay");
    let base_before = tree.manifest("base");
    let overlay = open_overlay(&base, &overlay_dir);

    reset_copy_up_stats();
    let mut read = read_handle(&overlay, "count.bin");
    assert_eq!(
        read_to_end(&mut read),
        payload,
        "the initial read returns the base bytes"
    );
    drop(read);
    assert_eq!(
        copy_up_stats(),
        (0, 0),
        "an initial read copies no source bytes"
    );

    reset_copy_up_stats();
    let mut copied = write_handle(
        &overlay,
        "count.bin",
        WriteDisposition::OpenExisting,
        WriteAccess::ReadWrite,
    );
    assert_eq!(
        copy_up_stats(),
        (1, COPY_PAYLOAD_BYTES as u64),
        "the first content-preserving writable open copies the base exactly once"
    );
    assert_eq!(
        read_to_end(&mut copied),
        payload,
        "the writable handle starts with the complete base contents"
    );
    write_bytes(&mut copied, b" tail");
    drop(copied);

    reset_copy_up_stats();
    let mut repeated = write_handle(
        &overlay,
        "count.bin",
        WriteDisposition::OpenExisting,
        WriteAccess::ReadWrite,
    );
    assert_eq!(
        copy_up_stats(),
        (0, 0),
        "a repeated writable open of the materialized file copies nothing"
    );
    let mut preserved = payload.clone();
    preserved.extend_from_slice(b" tail");
    assert_eq!(
        read_to_end(&mut repeated),
        preserved,
        "the repeated open reads the published overlay contents"
    );
    drop(repeated);

    drop(overlay);
    reset_copy_up_stats();
    let overlay = reopen_without_tree_scans(&base, &overlay_dir, "copy workload reopen");
    let mut after_reopen = write_handle(
        &overlay,
        "count.bin",
        WriteDisposition::OpenExisting,
        WriteAccess::ReadWrite,
    );
    assert_eq!(
        copy_up_stats(),
        (0, 0),
        "reopening the session copies no source bytes"
    );
    assert_eq!(
        read_to_end(&mut after_reopen),
        preserved,
        "the reopened session reads the persisted copy"
    );
    drop(after_reopen);

    reset_copy_up_stats();
    let mut truncated = write_handle(
        &overlay,
        "truncate.bin",
        WriteDisposition::Truncate,
        WriteAccess::ReadWrite,
    );
    assert_eq!(
        copy_up_stats(),
        (0, 0),
        "truncating a base file copies zero base bytes"
    );
    assert!(
        read_to_end(&mut truncated).is_empty(),
        "a truncating open starts empty"
    );
    drop(truncated);
    drop(overlay);

    assert_eq!(
        tree.manifest("base"),
        base_before,
        "the copy workload leaves every base path and byte identical"
    );
}

fn survive_a_staged_partial_copy() {
    let tree = TempTree::new("recovery-staged-copy");
    let base = tree.dir("base");
    let payload = rows(1024 * 1024);
    tree.file("base/staged.bin", &payload);
    let overlay_dir = tree.dir("overlay");
    drop(open_overlay(&base, &overlay_dir));
    let base_before = tree.manifest("base");

    let (status, output) = run_crash_child(&base, &overlay_dir, "staged_copy");
    assert_aborted(status, &output, "staged_copy");

    let staged = tree.manifest("overlay/staging");
    assert_eq!(
        staged.len(),
        1,
        "the interrupted copy left exactly one staged file"
    );
    let staged_bytes = staged.first().and_then(|(_, bytes)| bytes.as_deref());
    let staged_bytes = match staged_bytes {
        Some(bytes) => bytes,
        None => panic!("the staged work file should hold the partial copy"),
    };
    assert!(
        !staged_bytes.is_empty() && staged_bytes.len() < payload.len(),
        "the staged copy holds some but not all base bytes, got {}",
        staged_bytes.len()
    );
    assert!(
        payload.starts_with(staged_bytes),
        "the staged copy is a prefix of the base file"
    );

    let overlay = reopen_without_tree_scans(&base, &overlay_dir, "staged_copy first reopen");
    assert_eq!(
        file_bytes(&overlay, "staged.bin"),
        payload,
        "the base file is unchanged after an interrupted copy"
    );
    assert!(
        !tree.join("overlay/data/staged.bin").exists(),
        "an interrupted copy publishes no partial data"
    );
    assert!(
        tree.manifest("overlay/staging").is_empty(),
        "reopen discards the staged partial copy"
    );
    assert_internal_names_hidden(&overlay);
    assert_listed_file(&overlay, "staged.bin");
    drop(overlay);

    let overlay = reopen_without_tree_scans(&base, &overlay_dir, "staged_copy second reopen");
    assert_eq!(
        file_bytes(&overlay, "staged.bin"),
        payload,
        "the base file stays visible after a second reopen"
    );
    drop(overlay);

    assert_eq!(
        tree.manifest("base"),
        base_before,
        "an interrupted copy leaves every base path and byte identical"
    );
}

fn survive_before_a_base_whiteout() {
    let tree = TempTree::new("recovery-before-whiteout");
    let base = tree.dir("base");
    let payload: &[u8] = b"base delete target";
    tree.file("base/base-delete.bin", payload);
    let overlay_dir = tree.dir("overlay");
    drop(open_overlay(&base, &overlay_dir));
    let base_before = tree.manifest("base");

    let (status, output) = run_crash_child(&base, &overlay_dir, "before_whiteout");
    assert_aborted(status, &output, "before_whiteout");

    assert!(
        tree.manifest("overlay/whiteouts").is_empty(),
        "the aborted deletion published no marker before its rename"
    );
    let staged = tree.manifest("overlay/staging");
    assert_eq!(
        staged.len(),
        1,
        "the interrupted deletion left its staged marker"
    );
    assert_eq!(
        staged.first().and_then(|(_, bytes)| bytes.as_deref()),
        Some(&[][..]),
        "the staged marker is empty"
    );

    let overlay = reopen_without_tree_scans(&base, &overlay_dir, "before_whiteout first reopen");
    assert_eq!(
        file_bytes(&overlay, "base-delete.bin"),
        payload,
        "an aborted deletion leaves the base file visible"
    );
    assert!(
        !tree.join("overlay/whiteouts/base-delete.bin").exists(),
        "no marker was published"
    );
    assert!(
        tree.manifest("overlay/staging").is_empty(),
        "reopen discards the staged marker"
    );
    assert_internal_names_hidden(&overlay);
    assert_listed_file(&overlay, "base-delete.bin");
    drop(overlay);

    let overlay = reopen_without_tree_scans(&base, &overlay_dir, "before_whiteout second reopen");
    assert_eq!(
        file_bytes(&overlay, "base-delete.bin"),
        payload,
        "the base file stays visible after a second reopen"
    );
    drop(overlay);

    assert_eq!(
        tree.manifest("base"),
        base_before,
        "an aborted deletion leaves every base path and byte identical"
    );
}

fn survive_after_a_base_whiteout() {
    let tree = TempTree::new("recovery-after-whiteout");
    let base = tree.dir("base");
    tree.file("base/base-delete.bin", b"base delete target");
    let overlay_dir = tree.dir("overlay");
    drop(open_overlay(&base, &overlay_dir));
    let base_before = tree.manifest("base");

    let (status, output) = run_crash_child(&base, &overlay_dir, "after_whiteout");
    assert_aborted(status, &output, "after_whiteout");

    assert_eq!(
        tree.read("overlay/whiteouts/base-delete.bin"),
        Vec::<u8>::new(),
        "the marker was published before the abort"
    );
    assert!(
        tree.manifest("overlay/staging").is_empty(),
        "a published marker releases its staging file"
    );

    let overlay = reopen_without_tree_scans(&base, &overlay_dir, "after_whiteout first reopen");
    assert_absent(&overlay, "base-delete.bin");
    assert_internal_names_hidden(&overlay);
    assert!(
        !listed_names(&overlay, "")
            .iter()
            .any(|name| name == "base-delete.bin"),
        "a published marker hides the base file from the merged listing"
    );
    drop(overlay);

    let overlay = reopen_without_tree_scans(&base, &overlay_dir, "after_whiteout second reopen");
    assert_absent(&overlay, "base-delete.bin");
    drop(overlay);

    assert_eq!(
        tree.manifest("base"),
        base_before,
        "the published marker leaves every base path and byte identical"
    );
}

fn survive_after_a_shadowing_whiteout() {
    let tree = TempTree::new("recovery-after-shadow-whiteout");
    let base = tree.dir("base");
    tree.file("base/shadowed.bin", b"base shadowed");
    let overlay_dir = tree.dir("overlay");
    let prior: &[u8] = b"overlay prior content";
    {
        let overlay = open_overlay(&base, &overlay_dir);
        let mut file = write_handle(
            &overlay,
            SHADOW_FILE,
            WriteDisposition::Truncate,
            WriteAccess::ReadWrite,
        );
        write_bytes(&mut file, prior);
        drop(file);
    }
    let base_before = tree.manifest("base");

    let (status, output) = run_crash_child(&base, &overlay_dir, "after_shadow_whiteout");
    assert_aborted(status, &output, "after_shadow_whiteout");

    assert_eq!(
        tree.read("overlay/whiteouts/shadowed.bin"),
        Vec::<u8>::new(),
        "the base whiteout was published before the abort"
    );
    assert_eq!(
        tree.read("overlay/data/shadowed.bin"),
        prior,
        "the shadowing overlay file survives the interrupted removal"
    );

    let overlay =
        reopen_without_tree_scans(&base, &overlay_dir, "after_shadow_whiteout first reopen");
    assert_eq!(
        file_bytes(&overlay, SHADOW_FILE),
        prior,
        "the prior overlay entry stays visible over the published marker"
    );
    assert!(
        tree.manifest("overlay/staging").is_empty(),
        "reopen discards the staged marker work"
    );
    assert_internal_names_hidden(&overlay);
    assert_listed_file(&overlay, SHADOW_FILE);
    if let Err(error) = overlay.delete_file(&parse(SHADOW_FILE)) {
        panic!("the later deletion should complete the interrupted one: {error}");
    }
    assert_absent(&overlay, SHADOW_FILE);
    assert!(
        !tree.join("overlay/data/shadowed.bin").exists(),
        "the later deletion removes the overlay file"
    );
    assert!(
        tree.join("overlay/whiteouts/shadowed.bin").is_file(),
        "the marker is retained so the base stays hidden"
    );
    assert!(
        tree.manifest("overlay/staging").is_empty(),
        "the completed deletion releases its staged marker"
    );
    drop(overlay);

    let overlay =
        reopen_without_tree_scans(&base, &overlay_dir, "after_shadow_whiteout second reopen");
    assert_absent(&overlay, SHADOW_FILE);
    drop(overlay);

    assert_eq!(
        tree.manifest("base"),
        base_before,
        "the interrupted shadow removal leaves every base path and byte identical"
    );
}

fn run_crash_child(base: &Path, overlay: &Path, phase: &str) -> (ExitStatus, String) {
    let executable = match env::current_exe() {
        Ok(executable) => executable,
        Err(error) => panic!("locating the current test executable failed: {error}"),
    };
    let mut child = match Command::new(executable)
        .arg("--exact")
        .arg(CHILD_TEST)
        .arg("--nocapture")
        .env(PHASE_ENV, phase)
        .env(BASE_ENV, base)
        .env(OVERLAY_ENV, overlay)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => panic!("spawning the crash child failed: {error}"),
    };
    let status = wait_bounded(&mut child);
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(error) => panic!("collecting the crash child's output failed: {error}"),
    };
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (status, text)
}

/// Waits for the child with a fixed bound; a hung child is killed and reaped instead of blocking the runner.
fn wait_bounded(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + CHILD_BOUND;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let status = match child.wait() {
                    Ok(status) => status,
                    Err(error) => panic!("reaping the killed crash child failed: {error}"),
                };
                panic!("the crash child exceeded {CHILD_BOUND:?} and was killed with {status}");
            }
            Ok(None) => thread::sleep(POLL),
            Err(error) => panic!("waiting for the crash child failed: {error}"),
        }
    }
}

fn assert_aborted(status: ExitStatus, output: &str, phase: &str) {
    assert!(
        output.contains(&format!("{ABORT_MARKER}={phase}")),
        "the child never reached the {phase} crash point; status {status}, output:\n{output}"
    );
    assert!(
        !status.success(),
        "the crash child must not exit successfully at {phase}; output:\n{output}"
    );
    assert_ne!(
        status.code(),
        Some(101),
        "the crash child failed its test instead of aborting at {phase}; output:\n{output}"
    );
}

fn fixture_path(name: &str) -> PathBuf {
    match env::var_os(name) {
        Some(value) => PathBuf::from(value),
        None => panic!("the crash child needs {name}"),
    }
}

fn parse(input: &str) -> OverlayPath {
    match OverlayPath::parse(Path::new(input)) {
        Ok(path) => path,
        Err(error) => panic!("{input:?} should be a valid title path: {error}"),
    }
}

fn open_overlay(base: &Path, overlay: &Path) -> Overlay {
    match Overlay::open(base, overlay) {
        Ok(overlay) => overlay,
        Err(error) => panic!(
            "opening overlay {} over base {} failed: {error}",
            overlay.display(),
            base.display()
        ),
    }
}

/// Reopens the session with the test-only scan probe armed.
///
/// A reopen must inspect its fixed root metadata and the leftover staging area and never enumerate the published
/// data or whiteout trees or the base install. The probe also proves it observed those two legitimate scans, so a set
/// of zero counts cannot pass because the instrumentation was never reached.
fn reopen_without_tree_scans(base: &Path, overlay_dir: &Path, what: &str) -> Overlay {
    scan_probe::reset();
    let overlay = open_overlay(base, overlay_dir);
    let scans = scan_probe::counts();
    assert_eq!(
        scans.data, 0,
        "{what}: a reopen must not scan the published data tree"
    );
    assert_eq!(
        scans.whiteouts, 0,
        "{what}: a reopen must not scan the whiteout tree"
    );
    assert_eq!(
        scans.base, 0,
        "{what}: a reopen must not scan the base install"
    );
    assert_eq!(
        scans.root, 1,
        "{what}: a reopen inspects the fixed overlay root once"
    );
    assert_eq!(
        scans.staging, 1,
        "{what}: a reopen inspects the leftover staging area once"
    );
    overlay
}

fn read_handle(overlay: &Overlay, input: &str) -> OverlayFile {
    match overlay.open_read(&parse(input)) {
        Ok(file) => file,
        Err(error) => panic!("{input:?} should be readable: {error}"),
    }
}

fn write_handle(
    overlay: &Overlay,
    input: &str,
    disposition: WriteDisposition,
    access: WriteAccess,
) -> OverlayFile {
    match overlay.open_write(&parse(input), disposition, access) {
        Ok(file) => file,
        Err(error) => panic!("a writable open of {input:?} with {disposition:?} failed: {error}"),
    }
}

fn file_bytes(overlay: &Overlay, input: &str) -> Vec<u8> {
    let mut file = read_handle(overlay, input);
    read_to_end(&mut file)
}

fn read_to_end(file: &mut OverlayFile) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Err(error) = file.read_to_end(&mut bytes) {
        panic!("reading an overlay handle failed: {error}");
    }
    bytes
}

fn write_bytes(file: &mut OverlayFile, bytes: &[u8]) {
    if let Err(error) = file.write_all(bytes) {
        panic!("writing an overlay handle failed: {error}");
    }
    if let Err(error) = file.flush() {
        panic!("flushing an overlay handle failed: {error}");
    }
}

fn assert_absent(overlay: &Overlay, input: &str) {
    match overlay.open_read(&parse(input)) {
        Err(OverlayError::NotFound { .. }) => {}
        Ok(_) => panic!("{input:?} must be absent from the merged view"),
        Err(error) => panic!("{input:?} must be absent, got {error}"),
    }
}

fn listed_names(overlay: &Overlay, input: &str) -> Vec<String> {
    entries(overlay, input)
        .into_iter()
        .map(|entry| entry.name)
        .collect()
}

fn entries(overlay: &Overlay, input: &str) -> Vec<DirectoryEntry> {
    let path = if input.is_empty() {
        OverlayPath::root()
    } else {
        parse(input)
    };
    match overlay.list_dir(&path) {
        Ok(entries) => entries,
        Err(error) => panic!("listing {input:?} failed: {error}"),
    }
}

fn assert_listed_file(overlay: &Overlay, input: &str) {
    assert!(
        entries(overlay, "")
            .iter()
            .any(|entry| entry.name == input && entry.kind == EntryKind::File),
        "the merged root listing shows {input:?} as a file"
    );
}

fn assert_internal_names_hidden(overlay: &Overlay) {
    for name in listed_names(overlay, "") {
        assert!(
            !matches!(
                name.as_str(),
                "staging" | "data" | "whiteouts" | ".lock" | ".record"
            ),
            "the merged root listing exposes the internal name {name:?}"
        );
        assert!(
            !name.starts_with("copy-") && !name.starts_with("whiteout-"),
            "the merged root listing exposes staged work {name:?}"
        );
    }
}

fn rows(count: usize) -> Vec<u8> {
    (0..count).map(|index| (index % 251) as u8).collect()
}
