//! Runs the generated test title through `emax-host` and checks what the title did.
//!
//! Every test here needs `cargo xtask gen-test-title` first, so each is `#[ignore]`d and its name carries
//! `run_test_title` for the hosted CI selection `--run-ignored only -E 'test(/run_test_title/)'`.
#![allow(clippy::expect_used)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use emax_launcher::run::{RunOptions, RunReport, run_title};

/// The host binary this package builds for the tests.
const HOST: &str = env!("CARGO_BIN_EXE_emax-host");

/// The generated title's folder.
fn title_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles/basic")
}

/// The generated graphics fixture's folder.
fn graphics_title_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles/graphics")
}

/// The generated startup fixture's folder: the same image with the two runtime-contract imports.
fn startup_title_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles/startup")
}

/// The generated runtime fixture's folder: the same image with the three argv imports.
fn runtime_title_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles/runtime")
}

/// The accepted inactive-guard artifact's folder.
fn guarded_title_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles/guarded")
}

/// The active-guard artifact's folder, which the host must refuse before entry.
fn guarded_active_title_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles/guarded-active")
}

/// The verified zero-table guard artifact's folder.
fn guarded_zero_table_title_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles/guarded-zero-table")
}

/// A scratch directory under `target/`, removed when dropped. Never shared: a run writes a fixed carrier file name
/// into the scratch directory, so two runs must not use one.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/emax-run/tests")
            .join(format!("{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create the scratch directory");
        Self(path)
    }

    /// A scratch directory whose path contains a space, so the launcher must quote the `--emax-cwd=` title argument
    /// and the fixture must undo that quoting.
    fn with_space(tag: &str) -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/emax-run/tests with space")
            .join(format!("{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create the scratch directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The generated title's whole import list: 6 kernelx names, 2 XGameRuntime, 1 XAudio2.9, 4 synthetic ordinals and
/// the synthetic delay-load import.
const IMPORT_COUNT: usize = 14;

/// The delay stub's manifest row. The detach-probe modes make the title's `DLL_PROCESS_DETACH` callback call it, so its
/// count is the end-to-end proof of whether the loader ran process detach.
const DETACH_PROBE_ROW: &str = "emax_synthetic_delay.dll!DelayProbe";

/// The graphics fixture's two manifest rows: the Series entry this task binds, and the test-only name that has no rule.
const GRAPHICS_KNOWN_ROW: &str = "d3d12_xs.dll!D3D12XboxCreateDevice";
const GRAPHICS_UNKNOWN_ROW: &str = "d3d12_xs.dll!EmaxSyntheticUnknownGraphicsImport";

/// The title's own arguments for a full happy-path run: the fixture checks its working directory against the
/// canonical scratch path the launcher sets and passes as `--emax-cwd=`.
fn happy_arguments(scratch: &Scratch) -> Vec<OsString> {
    let cwd =
        std::fs::canonicalize(scratch.path()).expect("the scratch directory is canonicalizable");
    vec![
        OsString::from("--emax-mode=happy"),
        OsString::from(format!("--emax-cwd={}", cwd.display())),
    ]
}

/// Runs one generated title with the launcher's own defaults, the given base policy and title arguments.
fn run_from(
    title: &Path,
    scratch: &Scratch,
    base_policy: emax_loader::BasePolicy,
    timeout: Duration,
    title_args: &[OsString],
) -> RunReport {
    run_title(
        title,
        None,
        Path::new(HOST),
        scratch.path(),
        RunOptions {
            base_policy,
            timeout,
            title_args,
        },
    )
    .expect("the generated title runs")
}

/// Runs the baseline generated title with the launcher's own defaults, the given base policy and title arguments.
fn run_with(
    scratch: &Scratch,
    base_policy: emax_loader::BasePolicy,
    timeout: Duration,
    title_args: &[OsString],
) -> RunReport {
    run_from(&title_dir(), scratch, base_policy, timeout, title_args)
}

/// The rule the report recorded for one import.
fn rule_of<'a>(report: &'a emax_launcher::run::RunReport, dll: &str, import: &str) -> &'a str {
    report
        .imports
        .iter()
        .find(|row| row.dll.eq_ignore_ascii_case(dll) && row.import == import)
        .unwrap_or_else(|| panic!("{dll}!{import} is not in the report: {:#?}", report.imports))
        .rule
        .as_str()
}

/// The calls the report acquired for one import.
fn calls_of(report: &emax_launcher::run::RunReport, dll: &str, import: &str) -> u64 {
    report
        .imports
        .iter()
        .find(|row| row.dll.eq_ignore_ascii_case(dll) && row.import == import)
        .unwrap_or_else(|| panic!("{dll}!{import} is not in the report: {:#?}", report.imports))
        .calls
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_exits_0x45() {
    let scratch = Scratch::new("preferred");

    let report = run_with(
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(30),
        &happy_arguments(&scratch),
    );

    assert_eq!(
        report.exit_code, 0x45,
        "the title's command line and working directory matched: {report:#?}"
    );
    assert_eq!(report.title_exe, "basic.exe");
    assert_eq!(report.preferred_base, 0x1_4000_0000);
    assert!(!report.relocated, "the preferred base was free");
    assert_eq!(report.actual_base, report.preferred_base);
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_title_bindings(&report);
}

/// The generated title's imports and their binding rules, and the stub calls a happy path produced.
///
/// Both base tests use this: a relocated run that still exits `0x45` but dropped its bindings must not pass. The
/// happy path calls every returning stub once, including the delay-load import, and never calls the deliberate traps.
fn assert_title_bindings(report: &emax_launcher::run::RunReport) {
    assert_eq!(report.imports.len(), IMPORT_COUNT, "{:#?}", report.imports);
    for import in [
        "VirtualAlloc",
        "CreateThread",
        "WaitForSingleObject",
        "GetCommandLineW",
        "GetCurrentDirectoryW",
        "Sleep",
    ] {
        assert_eq!(rule_of(report, "kernelx.dll", import), "hle", "{import}");
    }
    for import in ["XGameRuntimeInitialize", "XTaskQueueCreate"] {
        assert_eq!(
            rule_of(report, "xgameruntime.dll", import),
            "stub",
            "{import}"
        );
    }
    for ordinal in ["#1", "#7"] {
        assert_eq!(
            rule_of(report, "emax_synthetic_ordinals.dll", ordinal),
            "stub",
            "{ordinal}"
        );
    }
    for ordinal in ["#2", "#3"] {
        assert_eq!(
            rule_of(report, "emax_synthetic_ordinals.dll", ordinal),
            "trap",
            "{ordinal}"
        );
    }
    assert_eq!(
        rule_of(report, "emax_synthetic_delay.dll", "DelayProbe"),
        "stub",
        "the delay-load import"
    );
    let xaudio = rule_of(report, "xaudio2_9.dll", "XAudio2Create");
    assert!(
        matches!(xaudio, "system_dll" | "passthrough_unavailable"),
        "{xaudio}"
    );

    let mut expected: BTreeMap<String, u32> = BTreeMap::from([
        ("xgameruntime.dll!XGameRuntimeInitialize".to_owned(), 1u32),
        ("xgameruntime.dll!XTaskQueueCreate".to_owned(), 1),
        ("emax_synthetic_ordinals.dll!#1".to_owned(), 1),
        ("emax_synthetic_ordinals.dll!#7".to_owned(), 1),
        ("emax_synthetic_delay.dll!DelayProbe".to_owned(), 1),
    ]);
    if xaudio == "passthrough_unavailable" {
        // The missing DLL's stub is called exactly as often as the title calls the import.
        expected.insert("xaudio2_9.dll!XAudio2Create".to_owned(), 1);
    }
    assert_eq!(report.stub_calls, expected);
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_relocated_exits_0x45() {
    let scratch = Scratch::new("relocated");

    let report = run_with(
        &scratch,
        emax_loader::BasePolicy::ForceRelocate,
        Duration::from_secs(30),
        &happy_arguments(&scratch),
    );

    assert_eq!(report.exit_code, 0x45, "{report:#?}");
    assert!(report.relocated, "the image was forced elsewhere");
    assert_ne!(report.actual_base, report.preferred_base);
    assert_eq!(
        report.actual_base % 0x1_0000,
        0,
        "an allocation granularity"
    );
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_title_bindings(&report);
}

/// Runs one of the guard artifacts through the real host. `title` is the artifact's folder; its single `basic.exe` is
/// resolved by the launcher.
fn run_in(
    title: &Path,
    scratch: &Scratch,
    base_policy: emax_loader::BasePolicy,
    title_args: &[OsString],
) -> RunReport {
    run_title(
        title,
        None,
        Path::new(HOST),
        scratch.path(),
        RunOptions {
            base_policy,
            timeout: Duration::from_secs(30),
            title_args,
        },
    )
    .expect("the generated title runs")
}

/// Asserts the generated guard artifact really carries a nonzero load config directory, so a probe that silently
/// skips a missing directory cannot pass a guarded boot test.
fn assert_guarded_artifact_carries_a_load_config(title: &Path) {
    let bytes = std::fs::read(title.join("basic.exe")).expect("read the guarded artifact");
    let image = emax_pe::PeImage::parse(&bytes).expect("the guarded artifact parses");
    let config = image
        .load_config()
        .expect("the guarded artifact's load config parses")
        .expect("the guarded artifact carries a load config");
    assert_ne!(config.rva.0, 0, "the load config directory is nonzero");
    assert_eq!(config.size, 0x140, "the generated load config size");
}

/// Asserts the generated zero-table artifact really carries the shape the tests claim: a nonzero load config, zero
/// guard flags, the backed CFG check/dispatch pair and no CF table or count.
fn assert_zero_table_artifact_carries_no_cf_table(title: &Path) {
    let bytes = std::fs::read(title.join("basic.exe")).expect("read the zero-table artifact");
    let image = emax_pe::PeImage::parse(&bytes).expect("the zero-table artifact parses");
    let config = image
        .load_config()
        .expect("the zero-table artifact's load config parses")
        .expect("the zero-table artifact carries a load config");
    assert_ne!(config.rva.0, 0, "the load config directory is nonzero");
    assert_eq!(config.size, 0x140, "the generated load config size");
    assert_eq!(config.guard_flags, Some(0), "GuardFlags is zero");
    assert_eq!(
        config.guard_cf_function_table, None,
        "the CF table field is absent"
    );
    assert_eq!(
        config.guard_cf_function_count,
        Some(0),
        "the CF table count is zero"
    );
    assert!(config.guard_cf_check_function_pointer.is_some());
    assert!(config.guard_cf_dispatch_function_pointer.is_some());
    assert!(config.guard_xfg_check_function_pointer.is_some());
    assert!(config.cast_guard_os_determined_failure_mode.is_some());
}

/// Copies the accepted guard artifact into `scratch`, pointing its CFG check field at the dispatch slot instead of
/// the check slot. The classifier still accepts the backed field; the fixture's probe must reject the wrong value.
fn guard_artifact_with_a_wrong_cf_check_field(scratch: &Scratch) -> PathBuf {
    let source = guarded_title_dir().join("basic.exe");
    let mut bytes = std::fs::read(&source).expect("read the guarded artifact");
    let image = emax_pe::PeImage::parse(&bytes).expect("the guarded artifact parses");
    let config = image
        .load_config()
        .expect("the guarded artifact's load config parses")
        .expect("the guarded artifact carries a load config");
    let check = config
        .guard_cf_check_function_pointer
        .expect("the CF check field is present");
    let dispatch = config
        .guard_cf_dispatch_function_pointer
        .expect("the CF dispatch field is present");
    assert_ne!(
        check.get(),
        dispatch.get(),
        "the check and dispatch slots differ"
    );
    let config_at = image
        .rva_to_offset(config.rva, config.size)
        .expect("the load config is file-backed");
    bytes[config_at + 0x70..config_at + 0x78].copy_from_slice(&dispatch.get().to_le_bytes());
    let title = scratch.path().join("title");
    std::fs::create_dir_all(&title).expect("create the broken title folder");
    std::fs::write(title.join("basic.exe"), bytes).expect("write the broken title");
    title
}

/// Copies the generated guard artifact `source` into `scratch`, zeroing the CFG check slot's content at
/// `load_config_rva + 0x140`. The classifier never reads slot contents, so the image is accepted; the fixture's probe
/// must compare the zeroed slot and reject it.
fn guard_artifact_with_a_zero_cf_check_slot(source: &Path, scratch: &Scratch) -> PathBuf {
    let mut bytes = std::fs::read(source).expect("read the guard artifact");
    let image = emax_pe::PeImage::parse(&bytes).expect("the guard artifact parses");
    let config = image
        .load_config()
        .expect("the guard artifact's load config parses")
        .expect("the guard artifact carries a load config");
    let slot_rva = config
        .rva
        .0
        .checked_add(0x140)
        .expect("the CF check slot RVA fits");
    assert_eq!(
        config.guard_cf_check_function_pointer.map(|va| va.get()),
        Some(
            image
                .headers()
                .preferred_base
                .get()
                .wrapping_add(u64::from(slot_rva))
        ),
        "the CF check field names the slot this test zeroes"
    );
    let slot_at = image
        .rva_to_offset(emax_pe::Rva(slot_rva), 8)
        .expect("the CF check slot is file-backed");
    bytes[slot_at..slot_at + 8].fill(0);
    let title = scratch.path().join("title");
    std::fs::create_dir_all(&title).expect("create the broken title folder");
    std::fs::write(title.join("basic.exe"), bytes).expect("write the broken title");
    title
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_guarded_metadata_boots_at_preferred_base() {
    // The accepted `GuardFlags == 0` profile: the title's own guard probe checks its rebased load config and slot
    // contents before the happy path, so `0x45` is only returned when every guard check passed.
    let scratch = Scratch::new("guarded-preferred");
    let title = guarded_title_dir();
    assert_guarded_artifact_carries_a_load_config(&title);
    let before = tree_digest(&title);
    assert!(
        before.contains_key("basic.exe"),
        "the guarded artifact is there: {before:?}"
    );

    let report = run_in(
        &title,
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        &happy_arguments(&scratch),
    );

    assert_eq!(
        report.exit_code, 0x45,
        "the guard probe and the happy path passed at the preferred base: {report:#?}"
    );
    assert_eq!(report.title_exe, "basic.exe");
    assert_eq!(report.preferred_base, 0x1_4000_0000);
    assert!(!report.relocated, "the preferred base was free");
    assert_eq!(report.actual_base, report.preferred_base);
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_title_bindings(&report);
    assert_eq!(
        before,
        tree_digest(&title),
        "the title folder is byte-identical after a run"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_guarded_metadata_boots_when_relocated() {
    // The guard probe compares each field and nonzero slot content with `actual base + expected RVA`, so passing here
    // proves the ordinary relocation pass rebased them; no guard initialization is performed or expected.
    let scratch = Scratch::new("guarded-relocated");
    let title = guarded_title_dir();
    assert_guarded_artifact_carries_a_load_config(&title);
    let before = tree_digest(&title);

    let report = run_in(
        &title,
        &scratch,
        emax_loader::BasePolicy::ForceRelocate,
        &happy_arguments(&scratch),
    );

    assert_eq!(
        report.exit_code, 0x45,
        "the guard fields and slot contents were rebased to the actual base: {report:#?}"
    );
    assert!(report.relocated, "the image was forced elsewhere");
    assert_ne!(report.actual_base, report.preferred_base);
    assert_eq!(
        report.actual_base % 0x1_0000,
        0,
        "an allocation granularity"
    );
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_title_bindings(&report);
    assert_eq!(
        before,
        tree_digest(&title),
        "the title folder is byte-identical after a run"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_guarded_zero_table_boots_at_preferred_base() {
    // The verified zero-table profile: the backed CFG check/dispatch pair with the table absent and the count zero.
    // The title's own probe checks the zero shape after ordinary relocation, so `0x45` means every guard check
    // passed.
    let scratch = Scratch::new("guarded-zero-table-preferred");
    let title = guarded_zero_table_title_dir();
    assert_zero_table_artifact_carries_no_cf_table(&title);
    let before = tree_digest(&title);
    assert!(
        before.contains_key("basic.exe"),
        "the zero-table artifact is there: {before:?}"
    );

    let report = run_in(
        &title,
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        &happy_arguments(&scratch),
    );

    assert_eq!(
        report.exit_code, 0x45,
        "the zero-table probe and the happy path passed at the preferred base: {report:#?}"
    );
    assert_eq!(report.title_exe, "basic.exe");
    assert_eq!(report.preferred_base, 0x1_4000_0000);
    assert!(!report.relocated, "the preferred base was free");
    assert_eq!(report.actual_base, report.preferred_base);
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_title_bindings(&report);
    assert_eq!(
        before,
        tree_digest(&title),
        "the title folder is byte-identical after a run"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_guarded_zero_table_boots_when_relocated() {
    // The probe compares each nonzero field and slot with `actual base + expected RVA`, and the table field and count
    // with zero. Passing here proves the ordinary relocation pass rebased the check/dispatch/XFG/CastGuard metadata
    // and left the absent table field at zero; no guard initialization is performed or expected.
    let scratch = Scratch::new("guarded-zero-table-relocated");
    let title = guarded_zero_table_title_dir();
    assert_zero_table_artifact_carries_no_cf_table(&title);
    let before = tree_digest(&title);

    let report = run_in(
        &title,
        &scratch,
        emax_loader::BasePolicy::ForceRelocate,
        &happy_arguments(&scratch),
    );

    assert_eq!(
        report.exit_code, 0x45,
        "the zero-table fields and slot contents were rebased to the actual base: {report:#?}"
    );
    assert!(report.relocated, "the image was forced elsewhere");
    assert_ne!(report.actual_base, report.preferred_base);
    assert_eq!(
        report.actual_base % 0x1_0000,
        0,
        "an allocation granularity"
    );
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_title_bindings(&report);
    assert_eq!(
        before,
        tree_digest(&title),
        "the title folder is byte-identical after a run"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_guarded_zero_table_probe_reports_a_zeroed_cf_check_slot() {
    // The zero-table probe arm's negative control: the classifier accepts the image because it never reads slot
    // contents, so only the probe's mapped slot comparison can turn the zeroed check slot into `0x57`. The same arm
    // checks the table field and count are both zero, so an arm that skipped the slot checks and returned early would
    // finish at `0x45`.
    let scratch = Scratch::new("guarded-zero-table-zero-slot");
    let title = guard_artifact_with_a_zero_cf_check_slot(
        &guarded_zero_table_title_dir().join("basic.exe"),
        &scratch,
    );
    let before = tree_digest(&title);

    let report = run_in(
        &title,
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        &[],
    );

    assert_eq!(
        report.exit_code, 0x57,
        "the zero-table probe compared the mapped CF check slot's content: {report:#?}"
    );
    assert_eq!(report.outcome, "returned", "{report:#?}");
    assert_eq!(report.child_exit_code, Some(0x57), "{report:#?}");
    assert!(
        report.mapped,
        "the modified image was mapped and entered, so the code came from the title: {report:#?}"
    );
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_eq!(
        before,
        tree_digest(&title),
        "the title folder is byte-identical after a run"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_guarded_active_refuses_before_entry() {
    // The title argument arms a delay-stub call in the process-attach callback. The host must refuse the active
    // metadata before mapping, so the report carries no binding, no stub call and no title code.
    let scratch = Scratch::new("guarded-active");
    let title = guarded_active_title_dir();
    assert_guarded_artifact_carries_a_load_config(&title);
    let before = tree_digest(&title);
    let title_args = [OsString::from("--emax-mode=guard-marker")];

    let report = run_in(
        &title,
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        &title_args,
    );

    assert_eq!(report.outcome, "refused", "{report:#?}");
    assert_eq!(
        report.refusal.as_deref(),
        Some("unsupported_load_config"),
        "{report:#?}"
    );
    assert_eq!(
        report.exit_code,
        emax_loader::ExitCode::LoaderFailed as u32,
        "{report:#?}"
    );
    assert_eq!(
        report.child_exit_code,
        Some(emax_loader::ExitCode::LoaderFailed as u32),
        "{report:#?}"
    );
    assert!(
        !report.mapped,
        "the load config is refused before the reservation is committed: {report:#?}"
    );
    assert!(report.protocol_complete, "{report:#?}");
    assert!(report.incomplete.is_none(), "{report:#?}");
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert!(
        report.imports.is_empty(),
        "nothing was bound before the refusal: {:#?}",
        report.imports
    );
    assert!(
        report.stub_calls.is_empty(),
        "the callback marker was never called: {:?}",
        report.stub_calls
    );
    assert!(
        report
            .host_diagnostic
            .as_deref()
            .is_some_and(|message| message.contains("guard flags 0x100")),
        "{:?}",
        report.host_diagnostic
    );
    assert_eq!(
        before,
        tree_digest(&title),
        "the title folder is byte-identical after a run"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_guarded_marker_counts_the_tls_callback() {
    // The positive control for the active-refusal test's empty count: the same marker argument on the accepted
    // artifact makes the process-attach callback call the delay stub once, and the happy path calls it once more.
    let scratch = Scratch::new("guarded-marker");
    let title = guarded_title_dir();
    assert_guarded_artifact_carries_a_load_config(&title);
    let mut title_args = happy_arguments(&scratch);
    title_args.push(OsString::from("--emax-mode=guard-marker"));

    let report = run_in(
        &title,
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        &title_args,
    );

    assert_eq!(report.exit_code, 0x45, "{report:#?}");
    assert_eq!(report.outcome, "returned", "{report:#?}");
    assert_eq!(
        calls_of(&report, "emax_synthetic_delay.dll", "DelayProbe"),
        2,
        "the process-attach callback's marker call plus the happy path's own call: {report:#?}"
    );
    assert_eq!(
        report.stub_calls.get(DETACH_PROBE_ROW),
        Some(&2),
        "the fixed mapping counted both delay calls: {report:#?}"
    );
    assert!(report.traps.is_empty(), "{:?}", report.traps);
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_guarded_probe_reports_a_wrong_cf_check_field() {
    // A real-launcher negative control for the probe itself: the copied artifact keeps a structurally valid,
    // backed CF check field, but it names the dispatch slot instead of the check slot. Only the probe's mapped-image
    // comparison can turn that into `0x53`; a probe that returned `None` unconditionally would return `0x45`.
    let scratch = Scratch::new("guarded-wrong-check");
    let title = guard_artifact_with_a_wrong_cf_check_field(&scratch);
    let before = tree_digest(&title);

    let report = run_in(
        &title,
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        &[],
    );

    assert_eq!(
        report.exit_code, 0x53,
        "the probe read the mapped CF check field and named it: {report:#?}"
    );
    assert_eq!(report.outcome, "returned", "{report:#?}");
    assert_eq!(report.child_exit_code, Some(0x53), "{report:#?}");
    assert!(
        report.mapped,
        "the modified image was mapped and entered, so the code came from the title: {report:#?}"
    );
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_eq!(
        before,
        tree_digest(&title),
        "the title folder is byte-identical after a run"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_guarded_probe_reports_a_zeroed_cf_check_slot() {
    // The slot-path negative control: the classifier accepts the image because it never reads slot contents, so only
    // the probe's mapped slot comparison can turn the zeroed check slot into `0x57`. A `slot()` that always returned
    // `None` would let this run finish at `0x45`.
    let scratch = Scratch::new("guarded-zero-slot");
    let title =
        guard_artifact_with_a_zero_cf_check_slot(&guarded_title_dir().join("basic.exe"), &scratch);
    let before = tree_digest(&title);

    let report = run_in(
        &title,
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        &[],
    );

    assert_eq!(
        report.exit_code, 0x57,
        "the probe compared the mapped CF check slot's content: {report:#?}"
    );
    assert_eq!(report.outcome, "returned", "{report:#?}");
    assert_eq!(report.child_exit_code, Some(0x57), "{report:#?}");
    assert!(
        report.mapped,
        "the modified image was mapped and entered, so the code came from the title: {report:#?}"
    );
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_eq!(
        before,
        tree_digest(&title),
        "the title folder is byte-identical after a run"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_command_line_and_cwd_are_the_titles() {
    // The fixture reads its own command line and working directory through its imports. The positive run passes the
    // canonical scratch path the launcher makes the process's directory; the negative control passes a different
    // path, so a lost title argument or a directory the launcher did not set turns the fixture's own code non-zero.
    let scratch = Scratch::new("command-line");

    let report = run_with(
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(30),
        &happy_arguments(&scratch),
    );
    assert_eq!(
        report.exit_code, 0x45,
        "the title's command line and working directory matched: {report:#?}"
    );

    let cwd =
        std::fs::canonicalize(scratch.path()).expect("the scratch directory is canonicalizable");
    let wrong = cwd.join("not-the-working-directory");
    let title_args = [
        OsString::from("--emax-mode=happy"),
        OsString::from(format!("--emax-cwd={}", wrong.display())),
    ];
    let wrong_scratch = Scratch::new("command-line-wrong");
    let report = run_with(
        &wrong_scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(30),
        &title_args,
    );
    assert_eq!(
        report.exit_code, 0x4B,
        "the fixture compared the passed path with its actual directory, so the argument really crossed: {report:#?}"
    );
    assert_eq!(report.outcome, "returned", "{report:#?}");
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_working_directory_with_spaces() {
    // The scratch path contains a space, so the launcher quotes `--emax-cwd=<path>` on the title's command line. The
    // fixture must undo that quoting: a parser that stopped at the first space would compare a truncated path and
    // return 0x4B instead of 0x45.
    let scratch = Scratch::with_space("cwd-space");

    let report = run_with(
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(30),
        &happy_arguments(&scratch),
    );

    assert_eq!(
        report.exit_code, 0x45,
        "the title's quoted working directory matched: {report:#?}"
    );
    assert_eq!(report.outcome, "returned", "{report:#?}");
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_delay_import_is_called() {
    let scratch = Scratch::new("delay-import");

    let report = run_with(
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(30),
        &happy_arguments(&scratch),
    );

    assert_eq!(
        report.exit_code, 0x45,
        "the fixture's call returned the delay stub's value: {report:#?}"
    );
    assert_eq!(
        rule_of(&report, "emax_synthetic_delay.dll", "DelayProbe"),
        "stub"
    );
    assert_eq!(
        report
            .imports
            .iter()
            .find(|row| row.dll == "emax_synthetic_delay.dll" && row.import == "DelayProbe")
            .map(|row| row.calls),
        Some(1),
        "the delay IAT slot was bound and called once: {report:#?}"
    );
    assert_eq!(
        report.stub_calls.get("emax_synthetic_delay.dll!DelayProbe"),
        Some(&1),
        "the fixed counter mapping saw the delay stub call: {report:#?}"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_graphics_entry_returns_a_counted_refusal() {
    // The fixture calls the named Series import once, requires the stub's `E_NOTIMPL` and an untouched output slot, and
    // returns 0x55. The same image must hold at both the preferred base and a forced relocation.
    for (tag, base_policy, relocated) in [
        (
            "graphics-entry",
            emax_loader::BasePolicy::AllowRelocate,
            false,
        ),
        (
            "graphics-entry-relocated",
            emax_loader::BasePolicy::ForceRelocate,
            true,
        ),
    ] {
        let scratch = Scratch::new(tag);
        let title_args = [OsString::from("--emax-mode=graphics-entry")];
        let report = run_from(
            &graphics_title_dir(),
            &scratch,
            base_policy,
            Duration::from_secs(30),
            &title_args,
        );

        assert!(report.mapped, "{report:#?}");
        assert!(report.protocol_complete, "{report:#?}");
        assert!(report.incomplete.is_none(), "{report:#?}");
        assert_eq!(report.outcome, "returned", "{report:#?}");
        assert_eq!(report.exit_code, 0x55, "{report:#?}");
        assert_eq!(report.child_exit_code, Some(0x55), "{report:#?}");
        assert_eq!(report.relocated, relocated, "{report:#?}");
        assert!(report.traps.is_empty(), "{:?}", report.traps);
        assert!(report.first_trap.is_none(), "{report:#?}");
        assert_graphics_bindings(&report, 1, 0);
        assert_eq!(
            report.stub_calls.get(GRAPHICS_KNOWN_ROW),
            Some(&1),
            "{report:#?}"
        );
        assert!(
            !report.stub_calls.contains_key(GRAPHICS_UNKNOWN_ROW),
            "{report:#?}"
        );
    }
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_graphics_unknown_import_traps() {
    // The unknown mode calls only the test-only name, which has no production rule, so the loader's unresolved-import
    // trap ends the child. The known entry stays bound but uncalled: a row in the manifest is not an executed call.
    let scratch = Scratch::new("graphics-unknown");
    let title_args = [OsString::from("--emax-mode=graphics-unknown")];
    let report = run_from(
        &graphics_title_dir(),
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(30),
        &title_args,
    );

    assert!(report.mapped, "{report:#?}");
    assert!(report.protocol_complete, "{report:#?}");
    assert!(report.incomplete.is_none(), "{report:#?}");
    assert_eq!(report.outcome, "trapped", "{report:#?}");
    assert_eq!(
        report.exit_code,
        emax_loader::ExitCode::UnresolvedImport as u32,
        "{report:#?}"
    );
    assert_eq!(
        report.child_exit_code,
        Some(emax_loader::ExitCode::UnresolvedImport as u32),
        "{report:#?}"
    );
    let trap = report
        .first_trap
        .as_ref()
        .expect("a confirmed trap names it");
    assert_eq!(trap.kind, "unresolved_import", "{report:#?}");
    let row = report
        .imports
        .get(trap.import as usize)
        .expect("the trap id names a manifest row");
    assert_eq!(row.dll, "d3d12_xs.dll", "{report:#?}");
    assert_eq!(
        row.import, "EmaxSyntheticUnknownGraphicsImport",
        "{report:#?}"
    );
    assert_eq!(row.rule, "trap", "{report:#?}");
    assert_eq!(trap.dll, row.dll, "{report:#?}");
    assert_eq!(trap.name, row.import, "{report:#?}");
    assert_eq!(
        report.traps,
        [format!("{GRAPHICS_UNKNOWN_ROW} (unresolved_import)")],
        "{report:#?}"
    );
    // The trap is what proves execution; only acquired stub calls increment a row's count, so both stay zero.
    assert_graphics_bindings(&report, 0, 0);
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_graphics_mode_requires_an_exact_argument() {
    // An extended mode spelling and the mode marker embedded in another argument both take the fixture's ordinary
    // entry path: a mode parser that matched prefixes or scanned inside arguments would call a graphics import and
    // fail here with a nonzero graphics call count.
    for (index, argument) in [
        "--emax-mode=graphics-entry-extra",
        "--note=--emax-mode=graphics-unknown",
    ]
    .into_iter()
    .enumerate()
    {
        let scratch = Scratch::new(&format!("graphics-mode-{index}"));
        let title_args = [OsString::from(argument)];
        let report = run_from(
            &graphics_title_dir(),
            &scratch,
            emax_loader::BasePolicy::AllowRelocate,
            Duration::from_secs(30),
            &title_args,
        );

        assert!(report.mapped, "{argument}: {report:#?}");
        assert!(report.protocol_complete, "{argument}: {report:#?}");
        assert!(report.incomplete.is_none(), "{argument}: {report:#?}");
        assert_eq!(report.outcome, "returned", "{argument}: {report:#?}");
        assert_eq!(report.exit_code, 0x45, "{argument}: {report:#?}");
        assert!(report.traps.is_empty(), "{argument}: {:?}", report.traps);
        assert!(report.first_trap.is_none(), "{argument}: {report:#?}");
        assert_graphics_bindings(&report, 0, 0);
    }
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_startup_imports_cross_the_mapped_iat() {
    // The fixture walks its own one-entry initializer table through the bound `_initterm_e` and registers one callback
    // through the counted `_crt_atexit` stub, then returns 0x45. The same image must hold at the preferred base and
    // under a forced relocation, so the startup rows are not an accident of one mapping.
    const RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
    for (tag, base_policy, relocated) in [
        (
            "startup-entry",
            emax_loader::BasePolicy::AllowRelocate,
            false,
        ),
        (
            "startup-entry-relocated",
            emax_loader::BasePolicy::ForceRelocate,
            true,
        ),
    ] {
        let scratch = Scratch::new(tag);
        let title_args = [OsString::from("--emax-mode=startup-entry")];
        let report = run_from(
            &startup_title_dir(),
            &scratch,
            base_policy,
            Duration::from_secs(30),
            &title_args,
        );

        assert!(report.mapped, "{report:#?}");
        assert!(report.protocol_complete, "{report:#?}");
        assert!(report.incomplete.is_none(), "{report:#?}");
        assert_eq!(report.outcome, "returned", "{report:#?}");
        assert_eq!(
            report.exit_code, 0x45,
            "the initializer ran and the registration stub returned zero: {report:#?}"
        );
        assert_eq!(report.child_exit_code, Some(0x45), "{report:#?}");
        assert_eq!(report.relocated, relocated, "{report:#?}");
        assert!(report.traps.is_empty(), "{:?}", report.traps);
        assert!(report.first_trap.is_none(), "{report:#?}");
        assert_eq!(
            rule_of(&report, RUNTIME, "_initterm_e"),
            "system_dll",
            "{report:#?}"
        );
        assert_eq!(
            rule_of(&report, RUNTIME, "_crt_atexit"),
            "stub",
            "{report:#?}"
        );
        assert_eq!(
            calls_of(&report, RUNTIME, "_crt_atexit"),
            1,
            "the fixture registered exactly one callback: {report:#?}"
        );
        assert_eq!(
            report
                .stub_calls
                .get("api-ms-win-crt-runtime-l1-1-0.dll!_crt_atexit"),
            Some(&1),
            "{report:#?}"
        );
        assert_eq!(
            report.imports.len(),
            IMPORT_COUNT + 2,
            "the startup manifest is the baseline plus exactly the two contract rows: {report:#?}"
        );
        assert_eq!(
            report
                .imports
                .iter()
                .filter(|row| row.dll.eq_ignore_ascii_case(RUNTIME))
                .count(),
            2,
            "the startup module carries exactly the two contract rows: {report:#?}"
        );
        assert_eq!(
            rule_of(&report, "emax_synthetic_delay.dll", "DelayProbe"),
            "stub",
            "the baseline delay-load row survives: {report:#?}"
        );
        assert_eq!(
            calls_of(&report, "emax_synthetic_delay.dll", "DelayProbe"),
            0,
            "the startup mode never calls the delay probe: {report:#?}"
        );
    }
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_argv_is_title_owned() {
    // The mode token is itself a title argument, so a broken argv shows up as the fixture's own code rather than a
    // host failure: `argc == 2` and `argv[1] == "--emax-mode=argv"` can only hold when the title's arguments, not the
    // host's, reached the CRT accessors. `argv[0]` must be the title image's path, not the host executable's.
    const RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
    let scratch = Scratch::new("argv");
    let title_args = [OsString::from("--emax-mode=argv")];
    let report = run_from(
        &runtime_title_dir(),
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(30),
        &title_args,
    );

    assert!(report.mapped, "{report:#?}");
    assert!(report.protocol_complete, "{report:#?}");
    assert!(report.incomplete.is_none(), "{report:#?}");
    assert_eq!(report.outcome, "returned", "{report:#?}");
    assert_eq!(
        report.exit_code, 0x45,
        "the fixture's argv checks all passed: {report:#?}"
    );
    assert_eq!(report.child_exit_code, Some(0x45), "{report:#?}");
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert!(report.first_trap.is_none(), "{report:#?}");
    assert_eq!(
        report.imports.len(),
        IMPORT_COUNT + 3,
        "the runtime manifest is the baseline plus exactly the three argv rows: {report:#?}"
    );
    for import in ["_configure_narrow_argv", "__p___argc", "__p___argv"] {
        assert_eq!(
            rule_of(&report, RUNTIME, import),
            "hle",
            "{import}: {report:#?}"
        );
    }
}

/// The two graphics manifest rows: exactly one known `stub`, one unknown `trap`, and the calls each acquired.
fn assert_graphics_bindings(report: &RunReport, known_calls: u64, unknown_calls: u64) {
    let rows: Vec<_> = report
        .imports
        .iter()
        .filter(|row| row.dll.eq_ignore_ascii_case("d3d12_xs.dll"))
        .collect();
    assert_eq!(
        rows.len(),
        2,
        "the graphics module carries exactly two rows: {report:#?}"
    );
    assert_eq!(
        rule_of(report, "d3d12_xs.dll", "D3D12XboxCreateDevice"),
        "stub",
        "{report:#?}"
    );
    assert_eq!(
        calls_of(report, "d3d12_xs.dll", "D3D12XboxCreateDevice"),
        known_calls,
        "{report:#?}"
    );
    assert_eq!(
        rule_of(report, "d3d12_xs.dll", "EmaxSyntheticUnknownGraphicsImport"),
        "trap",
        "{report:#?}"
    );
    assert_eq!(
        calls_of(report, "d3d12_xs.dll", "EmaxSyntheticUnknownGraphicsImport"),
        unknown_calls,
        "{report:#?}"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_traps_from_entry() {
    let scratch = Scratch::new("trap-entry");
    let title_args = [OsString::from("--emax-mode=trap-entry")];

    let report = run_with(
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(30),
        &title_args,
    );

    assert_trap(&report, "#2");
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_traps_from_a_forwarded_thread_attach() {
    // The title's TLS callback calls a deliberately unbound import on `DLL_THREAD_ATTACH`, which only the host's own
    // TLS registration forwards; a missing forward leaves the worker to return and the fixture reports `0x4F`. The
    // same callback calls the delay stub on `DLL_PROCESS_DETACH`, so the zero below proves the fatal path skipped it.
    let scratch = Scratch::new("trap-attach");
    let title_args = [OsString::from("--emax-mode=trap-attach")];

    let report = run_with(
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(30),
        &title_args,
    );

    assert_trap(&report, "#3");
    assert_eq!(
        calls_of(&report, "emax_synthetic_delay.dll", "DelayProbe"),
        0,
        "the winning fatal trap ends the host with TerminateProcess, so the title's DLL_PROCESS_DETACH callback never \
         ran and its delay-stub call is not counted: {report:#?}"
    );
    assert!(
        !report.stub_calls.contains_key(DETACH_PROBE_ROW),
        "the detach stub is not in the per-stub counts either: {report:#?}"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_entry_return_runs_the_titles_process_detach() {
    // The positive control for the trap-attach zero: the same `DLL_PROCESS_DETACH` call is armed, but the entry
    // returns, so the loader's normal exit runs the detach notification and the delay stub counts one extra call.
    let scratch = Scratch::new("detach-probe");
    let title_args = [OsString::from("--emax-mode=detach-probe")];

    let report = run_with(
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(30),
        &title_args,
    );

    assert_eq!(report.exit_code, 0x45, "{report:#?}");
    assert_eq!(report.outcome, "returned", "{report:#?}");
    assert_eq!(
        calls_of(&report, "emax_synthetic_delay.dll", "DelayProbe"),
        2,
        "the entry point's own call plus the process-detach callback's call: {report:#?}"
    );
    assert_eq!(
        report.stub_calls.get(DETACH_PROBE_ROW),
        Some(&2),
        "the detach call is counted in the fixed mapping before the host exits: {report:#?}"
    );
}

/// The one trapped outcome two trap modes share: the terminal word, the row it names and the reserved status agree.
fn assert_trap(report: &RunReport, ordinal: &str) {
    assert_eq!(report.outcome, "trapped", "{report:#?}");
    assert_eq!(
        report.exit_code,
        emax_loader::ExitCode::UnresolvedImport as u32,
        "{report:#?}"
    );
    assert_eq!(
        report.child_exit_code,
        Some(emax_loader::ExitCode::UnresolvedImport as u32),
        "the title's process status is the trap's reserved code: {report:#?}"
    );
    assert!(report.protocol_complete, "{report:#?}");
    assert!(report.incomplete.is_none(), "{report:#?}");
    let trap = report
        .first_trap
        .as_ref()
        .expect("a confirmed trap names it");
    assert_eq!(trap.kind, "unresolved_import");
    assert_eq!(trap.dll, "emax_synthetic_ordinals.dll");
    assert_eq!(trap.name, ordinal);
    assert_eq!(
        report.imports[trap.import as usize].import, ordinal,
        "the terminal word's import id names the manifest row that trapped"
    );
    assert_eq!(
        report.traps,
        [format!(
            "emax_synthetic_ordinals.dll!{ordinal} (unresolved_import)"
        )]
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_bounded_hang_times_out_with_a_partial_report() {
    let scratch = Scratch::new("hang");
    let title_args = [OsString::from("--emax-mode=hang")];

    let started = Instant::now();
    let report = run_with(
        &scratch,
        emax_loader::BasePolicy::AllowRelocate,
        // Long enough that a loaded machine cannot race the startup manifest; far below the fixture's 60 s bound.
        Duration::from_millis(1500),
        &title_args,
    );
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(10),
        "the launcher's deadline ends the hang: {elapsed:?}"
    );
    assert_eq!(report.outcome, "timed_out", "{report:#?}");
    assert!(report.timed_out);
    assert_eq!(report.exit_code, emax_launcher::protocol::TIMEOUT_EXIT_CODE);
    assert_eq!(
        report.child_exit_code,
        Some(emax_launcher::protocol::TIMEOUT_EXIT_CODE)
    );
    // The manifest is finished before the title's entry, so the partial report still carries the mapped image and
    // every binding even though the title never returned.
    assert!(report.protocol_complete, "{report:#?}");
    assert!(report.mapped, "{report:#?}");
    assert_eq!(report.imports.len(), IMPORT_COUNT, "{report:#?}");
    assert!(report.startup_frames > 0);
    assert!(report.wire_bytes > 0);
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_eq!(
        report
            .incomplete
            .as_ref()
            .map(|incomplete| incomplete.reason.as_str()),
        Some("missing_confirmation")
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_tls_checks_detect_a_poisoned_block() {
    // Each mode corrupts one byte of its own thread's block before the check runs, so a check that silently did
    // nothing would return 0x45 and fail here. The four codes are the fixture's documented TLS failures.
    let cases = [
        ("--emax-mode=tls-loading-template", 0x47),
        ("--emax-mode=tls-loading-zero", 0x48),
        ("--emax-mode=tls-worker-template", 0x46),
        ("--emax-mode=tls-worker-zero", 0x49),
    ];
    for (index, (mode, expected)) in cases.into_iter().enumerate() {
        let scratch = Scratch::new(&format!("tls-poison-{index}"));
        let title_args = [OsString::from(mode)];
        let report = run_with(
            &scratch,
            emax_loader::BasePolicy::AllowRelocate,
            Duration::from_secs(30),
            &title_args,
        );

        assert_eq!(report.exit_code, expected, "{mode}: {report:#?}");
        assert_eq!(report.outcome, "returned", "{mode}: {report:#?}");
        assert!(report.traps.is_empty(), "{mode}: {report:#?}");
    }
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_stub_traffic_is_constant() {
    // The same image, the same manifest, two stub workloads: 1 call and 100,000 calls. Only the per-row count moves;
    // every startup byte and the retained capacity the decoder held are identical, and neither counter saturates.
    const HOT_ROW: &str = "emax_synthetic_delay.dll!DelayProbe";
    let one_scratch = Scratch::new("stub-one");
    let many_scratch = Scratch::new("stub-100k");
    let one_args = [OsString::from("--emax-mode=stub1")];
    let many_args = [OsString::from("--emax-mode=stub100k")];

    let one = run_with(
        &one_scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(60),
        &one_args,
    );
    let many = run_with(
        &many_scratch,
        emax_loader::BasePolicy::AllowRelocate,
        Duration::from_secs(60),
        &many_args,
    );

    assert_eq!(one.exit_code, 0x45, "{one:#?}");
    assert_eq!(many.exit_code, 0x45, "{many:#?}");
    assert!(
        !one.relocated && !many.relocated,
        "both runs must stay at the preferred base, or identical wire bytes could still hide a base difference: \
         {one:#?} {many:#?}"
    );
    assert_eq!(one.stub_calls.get(HOT_ROW), Some(&1), "{one:#?}");
    assert_eq!(many.stub_calls.get(HOT_ROW), Some(&100_000), "{many:#?}");
    assert_eq!(
        many.stub_total,
        one.stub_total + 99_999,
        "the only traffic difference is the hot row's workload"
    );
    assert!(!one.saturation_possible, "{one:#?}");
    assert!(!many.saturation_possible, "{many:#?}");
    assert_eq!(
        many.imports
            .iter()
            .find(|row| format!("{}!{}", row.dll, row.import) == HOT_ROW)
            .map(|row| row.calls),
        Some(100_000),
        "the exact per-row count, not a truncated one: {many:#?}"
    );

    // The manifest is frozen and closed before the entry point, so a stub call cannot add a frame; the fixed-count
    // thunk test (`a_hundred_thousand_calls_bump_exactly_that_many`) is what proves the call path emits no event or
    // frame. Here, identical frame counts and wire bytes across the two workloads are that property's end-to-end
    // consequence.
    assert_eq!(one.startup_frames, many.startup_frames, "identical frames");
    assert_eq!(one.wire_bytes, many.wire_bytes, "identical wire bytes");
    assert_eq!(
        one.retained_bytes, many.retained_bytes,
        "identical retained protocol capacity"
    );
    assert!(one.retained_bytes > 0);
    assert!(
        one.retained_bytes <= emax_loader::events::MAX_RETAINED_BYTES as u64,
        "the decoder stayed under its budget"
    );
    let manifest = |report: &RunReport| -> Vec<(u32, String, String, String)> {
        report
            .imports
            .iter()
            .map(|row| {
                (
                    row.id,
                    row.dll.clone(),
                    row.import.clone(),
                    row.rule.clone(),
                )
            })
            .collect()
    };
    assert_eq!(
        manifest(&one),
        manifest(&many),
        "manifest rows, ids and rules are identical across the two workloads"
    );
    assert_eq!(
        one.imports
            .iter()
            .find(|row| format!("{}!{}", row.dll, row.import) == HOT_ROW)
            .map(|row| row.id),
        many.imports
            .iter()
            .find(|row| format!("{}!{}", row.dll, row.import) == HOT_ROW)
            .map(|row| row.id),
        "the hot stub keeps one stable manifest id"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_leaves_the_title_folder_unchanged() {
    let scratch = Scratch::new("unchanged");
    let before = tree_digest(&title_dir());
    assert!(
        before.contains_key("basic.exe"),
        "the generated title is there: {before:?}"
    );

    let report = run_title(
        &title_dir(),
        None,
        Path::new(HOST),
        scratch.path(),
        RunOptions::default(),
    )
    .expect("the test title runs");

    assert_eq!(report.exit_code, 0x45, "{report:#?}");
    assert_eq!(
        before,
        tree_digest(&title_dir()),
        "the title folder is byte-identical after a run"
    );
}

#[test]
fn run_refuses_an_image_the_host_cannot_parse() {
    // A title image that is not a PE: the host reads it, fails to parse it, and exits with the reserved loader code
    // before mapping or running anything. The fold persists an unconfirmed report (the manifest holds only its session
    // frame) instead of failing the launcher outright, and keeps the raw reserved code.
    let scratch = Scratch::new("not-a-pe");
    let title = scratch.path().join("title");
    std::fs::create_dir_all(&title).expect("create the title folder");
    std::fs::write(title.join("basic.exe"), b"not a PE image").expect("write a bad image");

    let report = run_title(
        &title,
        None,
        Path::new(HOST),
        &scratch.path().join("run"),
        RunOptions::default(),
    )
    .expect("an unparseable image is an unconfirmed run, not a launcher failure");

    assert_eq!(report.outcome, "protocol_damage", "{report:#?}");
    assert_eq!(report.damage.as_deref(), Some("manifest_fault"));
    assert_eq!(report.exit_code, 1);
    assert_eq!(
        report.child_exit_code,
        Some(emax_loader::ExitCode::LoaderFailed as u32)
    );
    assert!(!report.protocol_complete);
    assert!(
        report.incomplete.is_some(),
        "missing confirmation is explicit"
    );
    assert_eq!(
        report
            .incomplete
            .as_ref()
            .map(|incomplete| incomplete.reason.as_str()),
        Some("missing_confirmation")
    );
    assert!(
        report
            .host_diagnostic
            .as_deref()
            .is_some_and(|message| message.contains("cannot parse the image")),
        "{:?}",
        report.host_diagnostic
    );
}

#[test]
fn cli_run_persists_the_unconfirmed_report_and_repeats_the_hosts_message() {
    // The host's one-line `emax-host: {error}` goes to stderr; the launcher repeats it and persists the partial
    // report, returning 1 because nothing about the run was confirmed.
    let scratch = Scratch::new("cli-unconfirmed");
    let title = scratch.path().join("title");
    std::fs::create_dir_all(&title).expect("create the title folder");
    std::fs::write(title.join("basic.exe"), b"not a PE image").expect("write a bad image");
    let out = scratch.path().join("run-report.json");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_emax-launcher"))
        .arg("run")
        .arg(&title)
        .arg("--out")
        .arg(&out)
        .output()
        .expect("the launcher starts");

    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(1),
        "an unconfirmed run is a launcher-side failure; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("emax-host: cannot parse the image"),
        "the host's own line is repeated: {stderr}"
    );
    let raw = std::fs::read_to_string(&out).expect("the partial report is persisted");
    let report: serde_json::Value = serde_json::from_str(&raw).expect("the report is JSON");
    assert_eq!(report["outcome"], "protocol_damage");
    assert_eq!(report["exit_code"], 1);
    assert_eq!(
        report["child_exit_code"],
        emax_loader::ExitCode::LoaderFailed as u32
    );
    assert_eq!(report["damage"], "manifest_fault");
    assert_eq!(report["incomplete"]["reason"], "missing_confirmation");
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_from_inside_its_folder_writes_nothing_into_it() {
    // The reported reproduction: start the launcher with its working directory inside the title folder. Its scratch
    // directory (where the host writes the TLS carrier) must still be outside, and the run must still succeed.
    let scratch = Scratch::new("cli-inside");
    let title = title_dir();
    let before = tree_digest(&title);
    assert!(
        before.contains_key("basic.exe"),
        "the generated title is there: {before:?}"
    );
    let out = scratch.path().join("run-report.json");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_emax-launcher"))
        .current_dir(&title)
        .arg("run")
        .arg(".")
        .arg("--out")
        .arg(&out)
        .output()
        .expect("the launcher starts");

    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(0x45),
        "the launcher's own exit code is the run's; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        before,
        tree_digest(&title),
        "the title folder is byte-identical after a run started inside it"
    );
    assert!(out.exists(), "the report still goes where --out says");
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn cli_run_test_title_exits_with_the_titles_own_code() {
    // The launcher's process exit code is the run's: the title's own 0x45, not 0, once the report is written.
    let scratch = Scratch::new("cli-exit-code");
    let out = scratch.path().join("run-report.json");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_emax-launcher"))
        .arg("run")
        .arg(title_dir())
        .arg("--out")
        .arg(&out)
        .output()
        .expect("the launcher starts");

    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(0x45),
        "the launcher's own exit code is the run's; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        out.exists(),
        "the report is written before the launcher exits"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn cli_run_relocated_test_title_exits_with_the_titles_own_code() {
    // The same contract when the image is forced to relocate: still the title's 0x45.
    let scratch = Scratch::new("cli-exit-code-relocated");
    let out = scratch.path().join("run-report.json");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_emax-launcher"))
        .arg("run")
        .arg(title_dir())
        .arg("--out")
        .arg(&out)
        .arg("--relocate")
        .output()
        .expect("the launcher starts");

    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(0x45),
        "the launcher's own exit code is the run's; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        out.exists(),
        "the report is written before the launcher exits"
    );
}

#[test]
fn the_host_refuses_a_missing_argument_with_its_reserved_code() {
    // No `--image`: the host's own command line is wrong, which is a code of its own, not a loader failure.
    let output = std::process::Command::new(HOST)
        .arg("--scratch")
        .arg("somewhere")
        .output()
        .expect("the host starts");

    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(emax_loader::ExitCode::BadArguments as u32)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--image is missing"), "{stderr}");
    assert!(stderr.contains("usage: emax-host"), "{stderr}");
}

/// Every file under `root`, by forward-slash relative path, with its SHA-256 in hex.
fn tree_digest(root: &Path) -> BTreeMap<String, String> {
    let mut files = Vec::new();
    collect_files(root, "", &mut files);
    files
        .into_iter()
        .map(|(relative, path)| {
            let bytes = std::fs::read(&path).expect("read a title file");
            (relative, sha256::hex(&sha256::digest(&bytes)))
        })
        .collect()
}

fn collect_files(dir: &Path, prefix: &str, files: &mut Vec<(String, PathBuf)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read the title folder")
        .collect::<Result<_, _>>()
        .expect("read a title entry");
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        if entry
            .file_type()
            .expect("a title entry has a type")
            .is_dir()
        {
            collect_files(&path, &relative, files);
        } else {
            files.push((relative, path));
        }
    }
}

/// SHA-256 (FIPS 180-4), std only: a reviewed copy of `xtask/src/sha256.rs` for this test's own use (no new dependency,
/// no public API). Constants are derived from the first primes rather than typed in, exactly as there.
mod sha256 {
    use std::sync::OnceLock;

    const BLOCK: usize = 64;
    const FIRST_PRIMES: [u64; 64] = first_primes();

    const fn first_primes() -> [u64; 64] {
        let mut primes = [0u64; 64];
        let mut found = 0;
        let mut candidate = 2;
        while found < 64 {
            let mut divisor = 2;
            let mut prime = true;
            while divisor * divisor <= candidate {
                if candidate % divisor == 0 {
                    prime = false;
                    break;
                }
                divisor += 1;
            }
            if prime {
                primes[found] = candidate;
                found += 1;
            }
            candidate += 1;
        }
        primes
    }

    fn integer_root(value: u128, power: u32) -> u128 {
        let (mut low, mut high) = (0u128, 1u128 << 40);
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            if mid.checked_pow(power).is_some_and(|raised| raised <= value) {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        low
    }

    fn constants() -> &'static ([u32; 8], [u32; 64]) {
        static TABLES: OnceLock<([u32; 8], [u32; 64])> = OnceLock::new();
        TABLES.get_or_init(|| {
            let mut state = [0u32; 8];
            for (slot, prime) in state.iter_mut().zip(FIRST_PRIMES) {
                *slot = integer_root(u128::from(prime) << 64, 2) as u32;
            }
            let mut rounds = [0u32; 64];
            for (slot, prime) in rounds.iter_mut().zip(FIRST_PRIMES) {
                *slot = integer_root(u128::from(prime) << 96, 3) as u32;
            }
            (state, rounds)
        })
    }

    pub fn digest(bytes: &[u8]) -> [u8; 32] {
        let (mut state, rounds) = *constants();
        let bit_length = (bytes.len() as u64).wrapping_mul(8);
        let mut message = bytes.to_vec();
        message.push(0x80);
        while message.len() % BLOCK != BLOCK - 8 {
            message.push(0);
        }
        message.extend_from_slice(&bit_length.to_be_bytes());
        for block in message.as_chunks::<BLOCK>().0 {
            compress(&mut state, &rounds, block);
        }
        let mut out = [0u8; 32];
        for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(state: &mut [u32; 8], rounds: &[u32; 64], block: &[u8]) {
        let mut schedule = [0u32; 64];
        for (word, chunk) in schedule.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for index in 16..64 {
            let w15 = schedule[index - 15];
            let w2 = schedule[index - 2];
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for index in 0..64 {
            let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(sum1)
                .wrapping_add(choose)
                .wrapping_add(rounds[index])
                .wrapping_add(schedule[index]);
            let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = sum0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    pub fn hex(digest: &[u8; 32]) -> String {
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// FIPS 180-4's `abc` example, as decimal bytes so the file carries no long hex run.
    const ABC_DIGEST: [u8; 32] = [
        186, 120, 22, 191, 143, 1, 207, 234, 65, 65, 64, 222, 93, 174, 34, 35, 176, 3, 97, 163,
        150, 23, 122, 156, 180, 16, 255, 97, 242, 0, 21, 173,
    ];

    #[test]
    fn the_copy_matches_a_published_vector_and_changes_with_its_input() {
        assert_eq!(digest(b"abc"), ABC_DIGEST);
        assert_ne!(digest(b""), digest(b"a"));
        assert_ne!(digest(b"a"), digest(b"b"));
    }
}
