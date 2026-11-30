//! Acceptance tests for the opt-in overlay profile: generated-title launches against one read-only install.
//!
//! Every test needs `cargo xtask gen-test-title`, which also builds the `overlay-fixture` artifact under
//! `target/test-titles/overlay`, so each is `#[ignore]`d and its name carries `test_title` for the hosted CI selection
//! `--run-ignored only -E 'test(/test_title/)'`. When selected, a missing artifact or an install ACL that does not
//! deny mutation is an explicit failure: nothing here skips.
//!
//! The install and the overlay are two separate roots, and every scratch path and report is a third tree outside both.
//! The install copy is denied write, create and delete access to this account for the whole run, so an overlay that
//! routed a title call around its hook would fail instead of changing the install.
#![allow(clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use emax_loader::ExitCode;
use serde_json::Value;

/// The launcher binary this package builds. The overlay API entry point is crate-private, so the acceptance path is
/// the shipped command line.
const LAUNCHER: &str = env!("CARGO_BIN_EXE_emax-launcher");

/// The six KERNELBASE imports the overlay-enabled boot resolves to the file hooks.
const KERNELBASE_IMPORTS: [&str; 6] = [
    "CreateFileW",
    "ReadFile",
    "WriteFile",
    "CloseHandle",
    "DeleteFileW",
    "GetLastError",
];

/// The install's three data files, byte for byte as the task's workload stages them.
const INPUT_FILE: (&str, &[u8]) = ("input.dat", b"ABCD");
const UNTOUCHED_FILE: (&str, &[u8]) = ("untouched.dat", b"READ");
const RETIRE_FILE: (&str, &[u8]) = ("retire.dat", b"OLD");

/// The off-root sentinel: a file outside both roots that no run may touch.
const SENTINEL: &[u8] = b"off-root sentinel";

/// The generated overlay-enabled title's folder.
fn overlay_title_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles/overlay")
}

/// One test's disposable trees. `install` and `overlay` are the two roots the launcher must keep apart; `outside` is
/// the off-root sentinel tree; `outputs` holds every report a child writes. The ACL guard is restored in `Drop` before
/// the tree is removed, so a failing test never leaves a read-only directory behind.
struct Fixture {
    root: PathBuf,
    install: PathBuf,
    overlay: PathBuf,
    outside: PathBuf,
    outputs: PathBuf,
    acl: Option<ReadOnlyAcl>,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/emax-run/overlay-test-title")
            .join(format!("{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let fixture = Self {
            install: root.join("install"),
            overlay: root.join("overlay"),
            outside: root.join("outside"),
            outputs: root.join("outputs"),
            root,
            acl: None,
        };
        for dir in [
            &fixture.install,
            &fixture.overlay,
            &fixture.outside,
            &fixture.outputs,
        ] {
            fs::create_dir_all(dir).expect("create a fixture directory");
        }
        fs::write(fixture.outside.join("sentinel.txt"), SENTINEL)
            .expect("write the off-root sentinel");
        fixture
    }

    /// Copies the overlay-enabled title and the three data files into the install root.
    fn stage_install(&self) {
        let artifact = overlay_title_dir().join("basic.exe");
        assert!(
            artifact.is_file(),
            "{} is missing; run `cargo xtask gen-test-title` first",
            artifact.display()
        );
        let image = fs::read(&artifact).expect("read the overlay title artifact");
        fs::write(self.install.join("basic.exe"), image).expect("stage the overlay title");
        for (name, bytes) in [INPUT_FILE, UNTOUCHED_FILE, RETIRE_FILE] {
            fs::write(self.install.join(name), bytes).expect("stage an install data file");
        }
    }

    fn report_path(&self, name: &str) -> PathBuf {
        self.outputs.join(format!("{name}.json"))
    }

    /// Applies the install ACL and proves under this process's identity that it is enforced.
    fn enforce_read_only(&mut self) {
        self.acl = Some(ReadOnlyAcl::enforce(&self.install));
        assert_acl_denies_mutation(&self.install);
    }

    fn restore_read_only(&mut self) -> Result<(), String> {
        match self.acl.as_mut() {
            Some(acl) => acl.restore(),
            None => Ok(()),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(acl) = self.acl.as_mut() {
            if let Err(message) = acl.restore() {
                let _ = writeln!(io::stderr(), "{message}");
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The documented `overlay_core` ACL: an inheritable deny ACE for this account on the install root only.
///
/// The rights are named one by one rather than as the basic `(W,D)`: a basic write right also denies `SYNCHRONIZE`,
/// which makes even the read-attribute and directory handles the overlay opens fail. Denying write data, append data,
/// extended attributes, write attributes, delete and delete-child stops every mutation and leaves reads intact.
/// `(OI)(CI)` applies the ACE to every existing and future descendant. There is no `/T`: `icacls /T` rewrites the root
/// after the deny is in place and fails on the way down.
struct ReadOnlyAcl {
    path: PathBuf,
    account: String,
    active: bool,
}

impl ReadOnlyAcl {
    fn enforce(path: &Path) -> Self {
        let account = current_account();
        let spec = format!("{account}:(OI)(CI)(WD,AD,WEA,WA,DE,DC)");
        let output = Command::new("icacls")
            .arg(path)
            .args(["/deny", &spec, "/Q"])
            .output()
            .expect("`icacls` must be available: the install ACL is the independent write barrier");
        assert!(
            output.status.success(),
            "icacls /deny failed with {}: {}",
            output.status,
            command_text(&output)
        );
        Self {
            path: path.to_path_buf(),
            account,
            active: true,
        }
    }

    /// Removes this fixture's deny ACE. A successful restore marks the guard inactive, so the cleanup retry is a
    /// no-op.
    fn restore(&mut self) -> Result<(), String> {
        if !self.active {
            return Ok(());
        }
        let output = Command::new("icacls")
            .arg(&self.path)
            .args(["/remove:d", &self.account, "/Q"])
            .output()
            .map_err(|error| format!("running icacls /remove:d failed: {error}"))?;
        if output.status.success() {
            self.active = false;
            Ok(())
        } else {
            Err(format!(
                "icacls /remove:d failed with {}: {}",
                output.status,
                command_text(&output)
            ))
        }
    }
}

fn current_account() -> String {
    let output = Command::new("whoami")
        .output()
        .expect("`whoami` must be available: the ACL prereq needs the launch account");
    assert!(
        output.status.success(),
        "whoami failed with {}: {}",
        output.status,
        command_text(&output)
    );
    let account = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert!(!account.is_empty(), "whoami named no launch account");
    account
}

fn command_text(output: &std::process::Output) -> String {
    format!(
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&output.stdout).trim(),
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

/// Proves under the launch identity that the install root is read-only before any child runs: a native write open, a
/// native create and a native delete all fail with access denied.
fn assert_acl_denies_mutation(install: &Path) {
    let write_open = fs::OpenOptions::new()
        .write(true)
        .open(install.join(UNTOUCHED_FILE.0));
    assert!(
        matches!(&write_open, Err(error) if error.kind() == io::ErrorKind::PermissionDenied),
        "a native write open of the install must be denied: {write_open:?}"
    );

    let created = install.join("acl-create-probe.dat");
    let create = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&created);
    assert!(
        matches!(&create, Err(error) if error.kind() == io::ErrorKind::PermissionDenied),
        "a native create in the install must be denied: {create:?}"
    );
    assert!(!created.exists(), "a denied create publishes nothing");

    let delete = fs::remove_file(install.join(RETIRE_FILE.0));
    assert!(
        matches!(&delete, Err(error) if error.kind() == io::ErrorKind::PermissionDenied),
        "a native delete in the install must be denied: {delete:?}"
    );
    assert!(
        install.join(RETIRE_FILE.0).is_file(),
        "the denied delete left the file in place"
    );
}

/// Every entry under `root`, by forward-slash relative path: `None` for a directory, `Some(bytes)` for a file.
/// Directories are recorded so an unexpected empty one changes the manifest; the root itself is not.
fn manifest(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut entries = BTreeMap::new();
    collect_entries(root, "", &mut entries);
    entries
}

fn collect_entries(dir: &Path, prefix: &str, entries: &mut BTreeMap<String, Option<Vec<u8>>>) {
    let mut children: Vec<_> = fs::read_dir(dir)
        .expect("read a fixture directory")
        .collect::<Result<_, _>>()
        .expect("read a fixture entry");
    children.sort_by_key(fs::DirEntry::file_name);
    for entry in children {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        if entry
            .file_type()
            .expect("a fixture entry has a type")
            .is_dir()
        {
            entries.insert(relative.clone(), None);
            collect_entries(&path, &relative, entries);
        } else {
            let bytes = fs::read(&path)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
            entries.insert(relative, Some(bytes));
        }
    }
}

/// Runs one launcher command and returns the parsed report, after checking that the launcher's own process status is
/// the report's `exit_code`.
fn launch(
    fixture: &Fixture,
    name: &str,
    install: &Path,
    overlay: Option<&Path>,
    title_args: &[&str],
) -> Value {
    let out = fixture.report_path(name);
    let mut command = Command::new(LAUNCHER);
    command.arg("run").arg(install).arg("--out").arg(&out);
    if let Some(root) = overlay {
        command.arg("--overlay").arg(root);
    }
    command.arg("--");
    command.args(title_args);
    let output = command.output().expect("the launcher starts");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        out.is_file(),
        "{name}: the launcher wrote no report; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let raw = fs::read_to_string(&out).expect("read the run report");
    let report: Value = serde_json::from_str(&raw).expect("the run report is JSON");
    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(exit_code(&report, "exit_code")),
        "{name}: the launcher's own status is the run's; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    report
}

/// A numeric code the report carries; a missing or non-numeric field fails with the report attached.
fn exit_code(report: &Value, field: &str) -> u32 {
    let raw = report[field]
        .as_u64()
        .unwrap_or_else(|| panic!("{field} is not a number: {report:#?}"));
    u32::try_from(raw).expect("the report's codes are u32")
}

/// The claims both successful overlay launches make: a complete, mapped run whose title returned `0x45` after its own
/// checks, with all six KERNELBASE imports bound to the file hooks rather than the default trap.
fn assert_overlay_run(report: &Value, mode: &str) {
    assert_eq!(report["outcome"], "returned", "{mode}: {report:#?}");
    assert_eq!(report["protocol_complete"], true, "{mode}: {report:#?}");
    assert_eq!(report["mapped"], true, "{mode}: {report:#?}");
    assert_eq!(report["title_exe"], "basic.exe", "{mode}: {report:#?}");
    assert_eq!(report["refusal"], Value::Null, "{mode}: {report:#?}");
    assert_eq!(report["incomplete"], Value::Null, "{mode}: {report:#?}");
    assert_eq!(exit_code(report, "exit_code"), 0x45, "{mode}: {report:#?}");
    assert_eq!(
        exit_code(report, "child_exit_code"),
        0x45,
        "{mode}: {report:#?}"
    );
    assert!(
        report["traps"].as_array().is_some_and(Vec::is_empty),
        "{mode}: {report:#?}"
    );
    for import in KERNELBASE_IMPORTS {
        let row = kernelbase_row(report, import).unwrap_or_else(|| {
            panic!("{mode}: KERNELBASE!{import} is not in the report: {report:#?}")
        });
        assert_eq!(
            row["rule"], "hle",
            "{mode}: KERNELBASE!{import} must resolve to a file hook: {report:#?}"
        );
    }
}

/// The report row for one KERNELBASE import, matched under the binder's ASCII case convention.
fn kernelbase_row<'a>(report: &'a Value, import: &str) -> Option<&'a Value> {
    report["imports"].as_array()?.iter().find(|row| {
        row["import"].as_str() == Some(import)
            && row["dll"]
                .as_str()
                .is_some_and(|dll| dll.eq_ignore_ascii_case("KERNELBASE.dll"))
    })
}

/// An unexpected empty directory changes the manifest: a file-only record would hide it.
#[test]
fn manifest_records_an_unexpected_empty_directory() {
    let fixture = Fixture::new("manifest");
    fs::write(fixture.install.join("base.dat"), b"BASE").expect("write a base file");

    let before = manifest(&fixture.install);
    assert_eq!(
        before.len(),
        1,
        "the install starts with one file: {before:?}"
    );

    let unexpected = fixture.install.join("unexpected");
    fs::create_dir(&unexpected).expect("create an unexpected empty directory");
    let after_create = manifest(&fixture.install);
    assert_ne!(
        after_create, before,
        "an empty directory changes the manifest: {after_create:?}"
    );
    assert!(
        matches!(after_create.get("unexpected"), Some(None)),
        "the empty directory is a directory entry, not a file: {after_create:?}"
    );

    fs::remove_dir(&unexpected).expect("remove the unexpected directory");
    assert_eq!(
        manifest(&fixture.install),
        before,
        "removing the directory restores the manifest"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_overlay_persists_with_read_only_install() {
    let mut fixture = Fixture::new("persists");
    fixture.stage_install();
    fixture.enforce_read_only();

    let install_before = manifest(&fixture.install);
    let outside_before = manifest(&fixture.outside);
    assert!(
        install_before.contains_key("basic.exe"),
        "the staged install carries the overlay title: {install_before:?}"
    );
    assert!(
        manifest(&fixture.overlay).is_empty(),
        "the operator's profile starts empty"
    );

    let write = launch(
        &fixture,
        "write",
        &fixture.install,
        Some(&fixture.overlay),
        &["--emax-mode=overlay-write"],
    );
    assert_overlay_run(&write, "overlay-write");
    assert_eq!(
        manifest(&fixture.install),
        install_before,
        "the first child changed no install byte"
    );

    // The first child's writes are the overlay's, not the install's: the base still holds `ABCD` and has no `new.dat`.
    let overlay_state = manifest(&fixture.overlay);
    assert!(
        !overlay_state.is_empty(),
        "the first child published its writes in the opt-in overlay"
    );
    assert!(
        overlay_state
            .values()
            .flatten()
            .any(|bytes| bytes.as_slice() == b"XYCD"),
        "the copy-up holds the updated bytes: {overlay_state:?}"
    );
    assert!(
        overlay_state
            .values()
            .flatten()
            .any(|bytes| bytes.as_slice() == b"NEW"),
        "the created file is in the overlay: {overlay_state:?}"
    );

    let reopen = launch(
        &fixture,
        "reopen",
        &fixture.install,
        Some(&fixture.overlay),
        &["--emax-mode=overlay-reopen"],
    );
    assert_overlay_run(&reopen, "overlay-reopen");

    assert_eq!(
        manifest(&fixture.install),
        install_before,
        "both children left the install byte-identical"
    );
    assert_eq!(
        manifest(&fixture.outside),
        outside_before,
        "the off-root tree is unchanged"
    );
    assert_acl_denies_mutation(&fixture.install);
    fixture
        .restore_read_only()
        .expect("the fixture ACL is restored");
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_overlay_mount_failure_precedes_title() {
    let mut fixture = Fixture::new("mount-failure");
    fixture.stage_install();
    fixture.enforce_read_only();

    let install_before = manifest(&fixture.install);
    let outside_before = manifest(&fixture.outside);

    // An existing root that aliases the base: the core's mount refuses the overlap before the manifest is mapped or a
    // single import is bound, so no title code can run.
    let refused = launch(
        &fixture,
        "refused",
        &fixture.install,
        Some(&fixture.install),
        &["--emax-mode=overlay-write"],
    );

    assert_eq!(refused["outcome"], "refused", "{refused:#?}");
    assert_eq!(refused["refusal"], "overlay_unavailable", "{refused:#?}");
    assert_eq!(refused["protocol_complete"], true, "{refused:#?}");
    assert_eq!(refused["mapped"], false, "{refused:#?}");
    assert_eq!(refused["title_exe"], "basic.exe", "{refused:#?}");
    assert_eq!(
        exit_code(&refused, "exit_code"),
        ExitCode::LoaderFailed as u32,
        "{refused:#?}"
    );
    assert_eq!(
        exit_code(&refused, "child_exit_code"),
        ExitCode::LoaderFailed as u32,
        "the child's status is the reserved loader failure: {refused:#?}"
    );
    assert_ne!(
        exit_code(&refused, "child_exit_code"),
        0x45,
        "the title did not run: {refused:#?}"
    );
    assert_eq!(
        refused["imports"].as_array().map(Vec::len),
        Some(0),
        "no import was bound before the refusal: {refused:#?}"
    );
    assert!(refused["import_count"].is_null(), "{refused:#?}");
    assert!(refused["first_trap"].is_null(), "{refused:#?}");
    assert!(
        refused["traps"].as_array().is_some_and(Vec::is_empty),
        "{refused:#?}"
    );
    assert_eq!(
        refused["incomplete"],
        Value::Null,
        "a refusal is a complete, confirmed outcome: {refused:#?}"
    );

    assert_eq!(
        manifest(&fixture.install),
        install_before,
        "the refused child changed no install byte"
    );
    assert_eq!(
        manifest(&fixture.outside),
        outside_before,
        "the off-root tree is unchanged"
    );
    assert_acl_denies_mutation(&fixture.install);
    fixture
        .restore_read_only()
        .expect("the fixture ACL is restored");
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_overlay_withheld_option_traps_at_the_file_import() {
    // The same overlay-enabled image through the launcher's default profile: every KERNELBASE file import is the
    // binder's trap thunk, so the workload's first file call ends the process with the unresolved-import status before
    // any file is opened. A run that passed here would have routed its file calls around the hooks.
    let mut fixture = Fixture::new("withheld");
    fixture.stage_install();
    fixture.enforce_read_only();

    let install_before = manifest(&fixture.install);
    let outside_before = manifest(&fixture.outside);

    let report = launch(
        &fixture,
        "withheld",
        &fixture.install,
        None,
        &["--emax-mode=overlay-write"],
    );

    assert_eq!(report["outcome"], "trapped", "{report:#?}");
    assert_eq!(report["protocol_complete"], true, "{report:#?}");
    assert_eq!(
        report["mapped"], true,
        "the image mapped, and the unbound import trapped after it: {report:#?}"
    );
    assert_eq!(
        exit_code(&report, "exit_code"),
        ExitCode::UnresolvedImport as u32,
        "{report:#?}"
    );
    assert_eq!(
        exit_code(&report, "child_exit_code"),
        ExitCode::UnresolvedImport as u32,
        "{report:#?}"
    );
    for import in KERNELBASE_IMPORTS {
        let row = kernelbase_row(&report, import)
            .unwrap_or_else(|| panic!("KERNELBASE!{import} is not in the report: {report:#?}"));
        assert_eq!(
            row["rule"], "trap",
            "the default profile keeps the unresolved-import fallback for KERNELBASE!{import}: {report:#?}"
        );
    }
    let trap = &report["first_trap"];
    assert_eq!(trap["kind"], "unresolved_import", "{report:#?}");
    assert_eq!(trap["name"], "CreateFileW", "{report:#?}");
    assert!(
        trap["dll"]
            .as_str()
            .is_some_and(|dll| dll.eq_ignore_ascii_case("KERNELBASE.dll")),
        "{report:#?}"
    );
    let id = trap["import"]
        .as_u64()
        .expect("the trap names an import id");
    let row = report["imports"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["id"].as_u64() == Some(id))
        .expect("the trap's import id names a manifest row");
    assert_eq!(row["import"], "CreateFileW", "{report:#?}");
    assert_eq!(row["rule"], "trap", "{report:#?}");

    assert_eq!(
        manifest(&fixture.install),
        install_before,
        "no native write reached the read-only install"
    );
    assert!(
        !fixture.install.join("new.dat").exists(),
        "the trap ended the workload before its create"
    );
    assert_eq!(
        manifest(&fixture.outside),
        outside_before,
        "the off-root tree is unchanged"
    );
    assert_acl_denies_mutation(&fixture.install);
    fixture
        .restore_read_only()
        .expect("the fixture ACL is restored");
}
