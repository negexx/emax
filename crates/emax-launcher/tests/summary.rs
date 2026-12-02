//! The shareable A5 summary: fixed labels and tokens only, bounded input, and a typed rejection of anything the
//! summarizer cannot vouch for.

#![allow(clippy::expect_used)]

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use emax_launcher::cli::{CliError, RUN_REPORT_LIMIT, run_with};
use emax_launcher::run::RUN_REPORT_SCHEMA_VERSION;
use emax_launcher::summary::{
    A5Summary, ModuleBucket, SUMMARY_SCHEMA_VERSION, SchemaFault, SummaryError, SummaryOutcome,
    SummaryTrapKind, summarize,
};
use emax_loader::events::MAX_IMPORT_ROWS;
use serde_json::{Value, json};

const SECRET_IMAGE: &str = "zzsecret-image-4f1a.exe";
const SECRET_PATH: &str = r"C:\zzsecret-path-4f1a\title";
const SECRET_MODULE: &str = "zzsecret-module-4f1a";
const SECRET_RULE: &str = "zzsecret-rule-4f1a";
const SECRET_IMPORT: &str = "ZzSecretImport4f1a";
const SECRET_ORDINAL: &str = "ZzSecretOrdinal4f1a";
const SECRET_TRAP: &str = "ZzSecretTrapText4f1a";
const SECRET_FAMILY: &str = "zzsecret-4f1a";

const FORBIDDEN: [&str; 8] = [
    SECRET_IMAGE,
    SECRET_PATH,
    SECRET_MODULE,
    SECRET_RULE,
    SECRET_IMPORT,
    SECRET_ORDINAL,
    SECRET_TRAP,
    SECRET_FAMILY,
];

/// Walks a decoded JSON value and asserts that no object key or string value carries a forbidden marker. Comparing
/// the encoded text would miss a backslash-bearing path, which JSON escapes.
fn assert_no_forbidden(value: &Value, where_: &str) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                for secret in FORBIDDEN {
                    assert!(
                        !key.contains(secret),
                        "{secret} leaked as an object key in {where_}"
                    );
                }
                assert_no_forbidden(value, where_);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_forbidden(item, where_);
            }
        }
        Value::String(text) => {
            for secret in FORBIDDEN {
                assert!(
                    !text.contains(secret),
                    "{secret} leaked as a string value in {where_}"
                );
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "emax-launcher-summary-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().expect("fixture has a parent"))
            .expect("create fixture dir");
        fs::write(&path, bytes).expect("write fixture");
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn base_report() -> Value {
    json!({
        "schema_version": RUN_REPORT_SCHEMA_VERSION,
        "title_exe": "basic.exe",
        "outcome": "returned",
        "refusal": null,
        "damage": null,
        "exit_code": 69,
        "child_exit_code": 69,
        "timed_out": false,
        "exception_like_exit": false,
        "protocol_complete": true,
        "protocol_fault": null,
        "host_diagnostic": null,
        "startup_frames": 5,
        "wire_bytes": 200,
        "retained_bytes": 20,
        "mapped": true,
        "preferred_base": 0x1_4000_0000u64,
        "actual_base": 0x1_4000_0000u64,
        "relocated": false,
        "import_count": 0,
        "imports": [],
        "stub_total": 0,
        "stub_calls": {},
        "saturation_possible": false,
        "first_trap": null,
        "traps": [],
        "incomplete": null
    })
}

fn trap_report() -> Value {
    let mut report = base_report();
    report["outcome"] = json!("trapped");
    report["exit_code"] = json!(0xE0A0_0002u32);
    report["child_exit_code"] = json!(0xE0A0_0002u32);
    report["import_count"] = json!(2);
    report["imports"] = json!([
        {"id": 0, "dll": "kernelx.dll", "import": "VirtualAlloc", "rule": "hle", "calls": 0},
        {"id": 1, "dll": "kernelx.dll", "import": "ExitProcess", "rule": "trap", "calls": 0}
    ]);
    report["first_trap"] = json!({"kind": "unresolved_import", "import": 1, "dll": "kernelx.dll", "name": "ExitProcess"});
    report["traps"] = json!(["kernelx.dll!ExitProcess (unresolved_import)"]);
    report
}

fn secret_report() -> Value {
    json!({
        "schema_version": RUN_REPORT_SCHEMA_VERSION,
        "title_exe": SECRET_IMAGE,
        "outcome": "trapped",
        "refusal": null,
        "damage": null,
        "exit_code": 0xE0A0_0002u32,
        "child_exit_code": 0xE0A0_0002u32,
        "timed_out": false,
        "exception_like_exit": false,
        "protocol_complete": true,
        "protocol_fault": null,
        "host_diagnostic": format!("emax-host: cannot map {SECRET_PATH}\\{SECRET_IMAGE}"),
        "startup_frames": 7,
        "wire_bytes": 4096,
        "retained_bytes": 256,
        "mapped": true,
        "preferred_base": 0x1_4000_0000u64,
        "actual_base": 0x1_4000_1000u64,
        "relocated": true,
        "import_count": 5,
        "imports": [
            {"id": 0, "dll": "KeRnEl32.DlL", "import": SECRET_IMPORT, "rule": "hle", "calls": 0},
            {"id": 1, "dll": format!(r"{SECRET_PATH}\kernelx.dll"), "import": SECRET_IMPORT, "rule": "stub", "calls": 1},
            {"id": 2, "dll": format!("xgameruntime.dll {SECRET_MODULE}"), "import": SECRET_ORDINAL, "rule": "stub", "calls": 2},
            {"id": 3, "dll": format!("kernelx.dll.{SECRET_MODULE}"), "import": SECRET_IMPORT, "rule": SECRET_RULE, "calls": 3},
            {"id": 4, "dll": "KERNELX.DLL", "import": SECRET_IMPORT, "rule": "trap", "calls": 0}
        ],
        "stub_total": 3,
        "stub_calls": { format!("{SECRET_MODULE}!{SECRET_IMPORT}"): 3 },
        "saturation_possible": false,
        "first_trap": {"kind": "unresolved_import", "import": 4, "dll": "KERNELX.DLL", "name": SECRET_TRAP},
        "traps": [format!("{SECRET_MODULE}!{SECRET_IMPORT} ({SECRET_TRAP})")],
        "incomplete": null
    })
}

fn summarize_value(value: &Value) -> Result<A5Summary, SummaryError> {
    let bytes = serde_json::to_vec(value).expect("fixture serialises");
    summarize(bytes.as_slice())
}

fn summarize_args(input: &Path, out: Option<&Path>) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("summarize"),
        input.as_os_str().to_os_string(),
    ];
    if let Some(out) = out {
        args.push(OsString::from("--out"));
        args.push(out.as_os_str().to_os_string());
    }
    args
}

fn run_summarize(args: &[OsString]) -> Result<u32, CliError> {
    run_with(args, &mut Vec::new(), &mut Vec::new())
}

#[test]
fn summary_never_copies_title_strings() {
    let fixture = secret_report();
    let summary = summarize_value(&fixture).expect("the synthetic report summarizes");

    assert_eq!(summary.schema_version, SUMMARY_SCHEMA_VERSION);
    assert_eq!(summary.outcome, SummaryOutcome::Trapped);
    assert!(summary.verified);
    assert_eq!(summary.import_count, 5);
    // An exact platform label is canonicalised whatever its case.
    assert_eq!(summary.modules.kernel32.imports, 1);
    assert_eq!(summary.modules.kernelx.imports, 1);
    // A full path, trailing text and a lookalike all fall into `other`, and an unknown rule is a fixed token too.
    assert_eq!(summary.modules.other.imports, 3);
    assert_eq!(summary.modules.other.stub_calls, 3);
    assert_eq!(summary.rules.other, 1);
    assert_eq!(summary.first_unresolved, Some(ModuleBucket::KernelX));

    let json = serde_json::to_string(&summary).expect("the summary serialises");
    let json_value: Value = serde_json::from_str(&json).expect("the summary JSON parses");
    assert_no_forbidden(&json_value, "summary JSON");

    let dir = Scratch::new("summary-secret");
    let bytes = serde_json::to_vec(&fixture).expect("fixture serialises");
    let input = dir.write("run-report.json", &bytes);
    let out = dir.path().join("a5-summary.json");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run_with(
        &summarize_args(&input, Some(&out)),
        &mut stdout,
        &mut stderr,
    )
    .expect("the summary command succeeds");
    assert_eq!(code, 0);
    assert!(out.is_file(), "the summary is written");

    let written = fs::read_to_string(&out).expect("read the summary");
    let stdout = String::from_utf8(stdout).expect("stdout is UTF-8");
    for secret in FORBIDDEN {
        assert!(!stdout.contains(secret), "{secret} leaked into stdout");
    }
    assert!(stdout.contains("trapped"), "{stdout}");
    assert!(stdout.contains("kernelx.dll"), "{stdout}");

    let value: Value = serde_json::from_str(&written).expect("the summary is JSON");
    assert_no_forbidden(&value, "written summary");
    assert_eq!(value["modules"]["kernel32.dll"]["imports"], 1);
    assert_eq!(value["modules"]["other"]["imports"], 3);
    assert_eq!(value["first_unresolved"], "kernelx.dll");
}

#[test]
fn summary_family_buckets_classify_api_sets_and_d3d12() {
    let cases = [
        ("kernel32.dll", "kernel32.dll"),
        ("KERNELBASE.DLL", "kernelbase.dll"),
        ("kernelx.dll", "kernelx.dll"),
        ("xgameruntime.dll", "xgameruntime.dll"),
        ("d3d12_x.dll", "d3d12_x.dll"),
        ("D3D12_X.DLL", "d3d12_x.dll"),
        ("d3d12_xs.dll", "d3d12_xs.dll"),
        ("xaudio2_9.dll", "xaudio2_9.dll"),
        ("API-MS-WIN-CORE-SYNCH-L1-2-0.DLL", "api_set_core"),
        ("api-ms-win-crt-runtime-l1-1-0.dll", "api_set_crt"),
        ("api-ms-win-eventing-provider-l1-1-0.dll", "api_set_other"),
        ("ext-ms-win-foo-l1-1-0.dll", "ext_ms"),
        ("d3d12core.dll", "d3d12_other"),
        ("vcruntime140.dll", "msvc_runtime"),
        ("ucrtbase.dll", "msvc_runtime"),
        (r"C:\x\api-ms-win-core-a.dll", "other"),
        ("api-ms-win-core-a.dll.zz", "other"),
        ("api-ms-win-core-a b.dll", "other"),
        ("api-ms-win-core-a", "other"),
        ("d3d12_x.dll.zz", "other"),
        ("ucrtbase.exe", "other"),
        ("", "other"),
    ];
    for (input, expected) in cases {
        assert_eq!(
            ModuleBucket::classify(input).as_str(),
            expected,
            "classifying {input:?}"
        );
    }

    assert_eq!(
        ModuleBucket::classify("API-MS-WIN-CORE-SYNCH-L1-2-0.DLL"),
        ModuleBucket::ApiSetCore
    );
    assert_eq!(
        ModuleBucket::classify("api-ms-win-crt-runtime-l1-1-0.dll"),
        ModuleBucket::ApiSetCrt
    );
    assert_eq!(
        ModuleBucket::classify("api-ms-win-eventing-provider-l1-1-0.dll"),
        ModuleBucket::ApiSetOther
    );
    assert_eq!(
        ModuleBucket::classify("ext-ms-win-foo-l1-1-0.dll"),
        ModuleBucket::ExtMs
    );
    assert_eq!(
        ModuleBucket::classify("d3d12_xs.dll"),
        ModuleBucket::D3d12Xs
    );
    assert_eq!(
        ModuleBucket::classify("d3d12core.dll"),
        ModuleBucket::D3d12Other
    );
    assert_eq!(
        ModuleBucket::classify("vcruntime140.dll"),
        ModuleBucket::MsvcRuntime
    );
}

#[test]
fn summary_v2_reports_family_counts_without_copying_names() {
    let core_dll = format!("api-ms-win-core-{SECRET_FAMILY}.dll");
    let crt_dll = format!("api-ms-win-crt-{SECRET_FAMILY}.dll");
    let mut report = base_report();
    report["outcome"] = json!("trapped");
    report["exit_code"] = json!(0xE0A0_0002u32);
    report["child_exit_code"] = json!(0xE0A0_0002u32);
    report["import_count"] = json!(3);
    report["imports"] = json!([
        {"id": 0, "dll": core_dll, "import": SECRET_IMPORT, "rule": "trap", "calls": 0},
        {"id": 1, "dll": crt_dll, "import": SECRET_IMPORT, "rule": "hle", "calls": 0},
        {"id": 2, "dll": "d3d12_xs.dll", "import": SECRET_IMPORT, "rule": "hle", "calls": 0}
    ]);
    report["first_trap"] =
        json!({"kind": "unresolved_import", "import": 0, "dll": core_dll, "name": SECRET_TRAP});
    report["traps"] = json!([format!("{SECRET_MODULE}!{SECRET_IMPORT} ({SECRET_TRAP})")]);

    let summary = summarize_value(&report).expect("the synthetic report summarizes");
    assert_eq!(summary.schema_version, 2);
    assert!(summary.verified, "the trap row and status confirm the run");
    assert_eq!(summary.first_unresolved, Some(ModuleBucket::ApiSetCore));
    assert_eq!(summary.modules.api_set_core.imports, 1);
    assert_eq!(summary.modules.api_set_crt.imports, 1);
    assert_eq!(summary.modules.d3d12_xs.imports, 1);

    let value = serde_json::to_value(&summary).expect("the summary serialises");
    assert_eq!(value["modules"]["api_set_core"]["imports"], 1);
    assert_eq!(value["modules"]["api_set_crt"]["imports"], 1);
    assert_eq!(value["modules"]["d3d12_xs.dll"]["imports"], 1);
    assert_eq!(value["first_unresolved"], "api_set_core");
    assert_no_forbidden(&value, "summary JSON");
    assert_eq!(SUMMARY_SCHEMA_VERSION, 2);
}

#[test]
fn summary_keeps_incomplete_and_unverified_runs_separate() {
    // A raw trap-shaped child status with no terminal evidence is not a trap.
    let mut raw = base_report();
    raw["outcome"] = json!("unconfirmed_exit");
    raw["exit_code"] = json!(1);
    raw["child_exit_code"] = json!(0xE0A0_0002u32);
    raw["incomplete"] = json!({"reason": "missing_confirmation", "limit": null});
    let summary = summarize_value(&raw).expect("the synthetic report summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::UnconfirmedExit);
    assert!(!summary.verified, "a status code alone is not a trap");
    assert!(summary.incomplete);
    assert_eq!(summary.first_trap_kind, None);
    assert_eq!(summary.first_unresolved, None);

    // A trap that names an import id the report does not hold is unverified, not a confirmed trap.
    let mut bad_id = trap_report();
    bad_id["first_trap"]["import"] = json!(7);
    let summary = summarize_value(&bad_id).expect("the synthetic report summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Trapped);
    assert!(!summary.verified, "an out-of-range trap row cannot confirm");
    assert!(
        !summary.incomplete,
        "the report itself is not marked incomplete"
    );
    assert_eq!(summary.first_unresolved, None);

    // A verified stub panic is confirmed, but it is not the unresolved import D6 needs.
    let mut panic = trap_report();
    panic["first_trap"]["kind"] = json!("stub_panic");
    panic["imports"][1]["rule"] = json!("stub");
    panic["exit_code"] = json!(0xE0A0_0001u32);
    panic["child_exit_code"] = json!(0xE0A0_0001u32);
    let summary = summarize_value(&panic).expect("the synthetic report summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Trapped);
    assert!(summary.verified);
    assert!(!summary.incomplete);
    assert_eq!(summary.first_trap_kind, Some(SummaryTrapKind::StubPanic));
    assert_eq!(summary.first_unresolved, None);

    // A parent timeout outranks any terminal evidence.
    let mut timeout = base_report();
    timeout["outcome"] = json!("timed_out");
    timeout["timed_out"] = json!(true);
    timeout["exit_code"] = json!(0xE0A0_0004u32);
    timeout["child_exit_code"] = json!(0xE0A0_0004u32);
    timeout["incomplete"] = json!({"reason": "missing_confirmation", "limit": null});
    let summary = summarize_value(&timeout).expect("the synthetic report summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::TimedOut);
    assert!(!summary.verified);
    assert!(summary.incomplete);
    assert!(summary.timed_out);
    assert_eq!(summary.first_unresolved, None);

    // A complete report whose trap row, rule and child status agree is the only verified unresolved trap.
    let summary = summarize_value(&trap_report()).expect("the synthetic report summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Trapped);
    assert!(summary.verified);
    assert!(!summary.incomplete);
    assert_eq!(
        summary.first_trap_kind,
        Some(SummaryTrapKind::UnresolvedImport)
    );
    assert_eq!(summary.first_unresolved, Some(ModuleBucket::KernelX));

    // A refusal is confirmed by its reserved status even though nothing mapped.
    let mut refused = base_report();
    refused["outcome"] = json!("refused");
    refused["refusal"] = json!("preferred_base_unavailable");
    refused["mapped"] = json!(false);
    // A refusal has no mapped frame, so it declares no import count; that absence must not gate the refusal.
    refused["import_count"] = Value::Null;
    refused["exit_code"] = json!(0xE0A0_0001u32);
    refused["child_exit_code"] = json!(0xE0A0_0001u32);
    let summary = summarize_value(&refused).expect("the synthetic report summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Refused);
    assert!(summary.verified);
    assert!(!summary.mapped);
    assert_eq!(summary.first_unresolved, None);
}

#[test]
fn summary_requires_the_trap_row_rule_and_gates_the_bucket() {
    // The kind and the unresolved-import status agree, but the row the terminal word names is not a trap row.
    let mut wrong_rule = trap_report();
    wrong_rule["imports"][1]["rule"] = json!("hle");
    let summary = summarize_value(&wrong_rule).expect("the synthetic report summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Trapped);
    assert_eq!(
        summary.first_trap_kind,
        Some(SummaryTrapKind::UnresolvedImport)
    );
    assert!(
        !summary.verified,
        "an unresolved import needs its named row to be the trap rule"
    );
    assert!(!summary.incomplete);
    assert_eq!(
        summary.first_unresolved, None,
        "an unverified trap exposes no bucket"
    );

    // The same status is not enough for a panic: the named row must be a stub class.
    let mut wrong_panic = trap_report();
    wrong_panic["first_trap"]["kind"] = json!("stub_panic");
    wrong_panic["exit_code"] = json!(0xE0A0_0001u32);
    wrong_panic["child_exit_code"] = json!(0xE0A0_0001u32);
    let summary = summarize_value(&wrong_panic).expect("the synthetic report summarizes");
    assert_eq!(summary.first_trap_kind, Some(SummaryTrapKind::StubPanic));
    assert!(
        !summary.verified,
        "a panic needs its named row to be a stub class"
    );
    assert!(!summary.incomplete);
    assert_eq!(summary.first_unresolved, None);
}

#[test]
fn summary_requires_the_declared_import_count_to_verify_a_trap() {
    // The count is the report's own claim about how many rows it holds; without it the trap index has no frame.
    let mut absent = trap_report();
    absent
        .as_object_mut()
        .expect("the fixture is an object")
        .remove("import_count");
    let summary = summarize_value(&absent).expect("the partial report still summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Trapped);
    assert_eq!(
        summary.import_count, 2,
        "the rows the report holds are still counted"
    );
    assert_eq!(
        summary.first_trap_kind,
        Some(SummaryTrapKind::UnresolvedImport)
    );
    assert!(
        !summary.verified,
        "a trap cannot be confirmed without the declared row count"
    );
    assert!(!summary.incomplete);
    assert_eq!(summary.first_unresolved, None);

    // The persisted report writes `null` when no mapped frame declared a count; that is the same absence.
    let mut null_count = trap_report();
    null_count["import_count"] = Value::Null;
    let summary = summarize_value(&null_count).expect("the partial report still summarizes");
    assert!(!summary.verified);
    assert_eq!(summary.first_unresolved, None);
}

#[test]
fn summary_requires_every_row_id_to_verify_a_trap() {
    // A row without an explicit id is not row zero, even when the trap row matches its own index.
    let mut missing = trap_report();
    missing["imports"][0]
        .as_object_mut()
        .expect("the row is an object")
        .remove("id");
    let summary = summarize_value(&missing).expect("the partial report still summarizes");
    assert_eq!(
        summary.first_trap_kind,
        Some(SummaryTrapKind::UnresolvedImport)
    );
    assert!(
        !summary.verified,
        "a missing row id leaves the index frame incomplete"
    );
    assert_eq!(summary.first_unresolved, None);
}

#[test]
fn summary_requires_unique_row_ids_to_verify_a_trap() {
    // Two rows claiming id zero: the trap row itself matches index zero, but the id set is not unique.
    let mut duplicate = trap_report();
    duplicate["imports"] = json!([
        {"id": 0, "dll": "kernelx.dll", "import": "ExitProcess", "rule": "trap", "calls": 0},
        {"id": 0, "dll": "kernelx.dll", "import": "VirtualAlloc", "rule": "trap", "calls": 0}
    ]);
    duplicate["first_trap"] = json!({"kind": "unresolved_import", "import": 0, "dll": "kernelx.dll", "name": "ExitProcess"});
    let summary = summarize_value(&duplicate).expect("the partial report still summarizes");
    assert_eq!(
        summary.first_trap_kind,
        Some(SummaryTrapKind::UnresolvedImport)
    );
    assert!(!summary.verified, "duplicate row ids cannot confirm a trap");
    assert_eq!(summary.first_unresolved, None);
}

#[test]
fn summary_requires_ordered_row_ids_to_verify_a_trap() {
    // The trap row sits at its own index, but the rows before it are swapped: the ids must run in order.
    let mut out_of_order = trap_report();
    out_of_order["import_count"] = json!(3);
    out_of_order["imports"] = json!([
        {"id": 1, "dll": "kernelx.dll", "import": "a", "rule": "hle", "calls": 0},
        {"id": 0, "dll": "kernelx.dll", "import": "b", "rule": "hle", "calls": 0},
        {"id": 2, "dll": "kernelx.dll", "import": "ExitProcess", "rule": "trap", "calls": 0}
    ]);
    out_of_order["first_trap"] = json!({"kind": "unresolved_import", "import": 2, "dll": "kernelx.dll", "name": "ExitProcess"});
    let summary = summarize_value(&out_of_order).expect("the partial report still summarizes");
    assert_eq!(
        summary.first_trap_kind,
        Some(SummaryTrapKind::UnresolvedImport)
    );
    assert!(
        !summary.verified,
        "out-of-order row ids cannot confirm a trap"
    );
    assert_eq!(summary.first_unresolved, None);
}

#[test]
fn summary_requires_an_explicit_trap_id_to_verify_a_trap() {
    // The trap row sits at zero, so a defaulted missing id would otherwise pass as row zero.
    let mut report = trap_report();
    report["imports"] = json!([
        {"id": 0, "dll": "kernelx.dll", "import": "ExitProcess", "rule": "trap", "calls": 0},
        {"id": 1, "dll": "kernelx.dll", "import": "VirtualAlloc", "rule": "hle", "calls": 0}
    ]);
    report["first_trap"] =
        json!({"kind": "unresolved_import", "dll": "kernelx.dll", "name": "ExitProcess"});
    let summary = summarize_value(&report).expect("the partial report still summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Trapped);
    assert_eq!(
        summary.first_trap_kind,
        Some(SummaryTrapKind::UnresolvedImport)
    );
    assert!(
        !summary.verified,
        "a trap without an explicit id names no row"
    );
    assert!(!summary.incomplete);
    assert_eq!(summary.first_unresolved, None);
}

#[test]
fn summary_rejects_a_trap_contradicted_by_damage_refusal_or_protocol_fault() {
    // An otherwise verifiable trap cannot be confirmed when the report also declares a protocol-level failure. The
    // summary only needs the fact that each field is present; the token it carries stays in the report.
    let mut faulted = trap_report();
    faulted["protocol_fault"] = json!("manifest_fault");
    let summary = summarize_value(&faulted).expect("the contradicted report still summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Trapped);
    assert!(
        !summary.verified,
        "a protocol fault contradicts a claimed trap"
    );
    assert!(!summary.incomplete);
    assert_eq!(
        summary.first_unresolved, None,
        "a contradicted trap exposes no bucket"
    );

    let mut damaged = trap_report();
    damaged["damage"] = json!("trap_status_mismatch");
    let summary = summarize_value(&damaged).expect("the contradicted report still summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Trapped);
    assert!(
        !summary.verified,
        "a declared damage contradicts a trap claim"
    );
    assert!(!summary.incomplete);
    assert_eq!(summary.first_unresolved, None);

    let mut refused = trap_report();
    refused["refusal"] = json!("preferred_base_unavailable");
    let summary = summarize_value(&refused).expect("the contradicted report still summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Trapped);
    assert!(
        !summary.verified,
        "a declared refusal contradicts a claimed trap"
    );
    assert!(!summary.incomplete);
    assert_eq!(summary.first_unresolved, None);

    // The unchanged trap fixture is still the verified control.
    let summary = summarize_value(&trap_report()).expect("the valid report summarizes");
    assert!(summary.verified);
    assert_eq!(summary.first_unresolved, Some(ModuleBucket::KernelX));
}

#[test]
fn summary_never_buckets_a_trap_from_a_non_trapped_outcome() {
    // A returned report verifies from its mapped image and status; a stray first_trap must not contribute a bucket.
    let mut returned = base_report();
    returned["import_count"] = Value::Null;
    returned["imports"] = json!([
        {"id": 0, "dll": "kernelx.dll", "import": "ExitProcess", "rule": "trap", "calls": 0}
    ]);
    returned["first_trap"] = json!({"kind": "unresolved_import", "import": 0, "dll": "kernelx.dll", "name": "ExitProcess"});
    let summary = summarize_value(&returned).expect("the synthetic report summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Returned);
    assert!(
        summary.verified,
        "the returned outcome confirms from its own evidence"
    );
    assert_eq!(
        summary.first_trap_kind,
        Some(SummaryTrapKind::UnresolvedImport)
    );
    assert_eq!(
        summary.first_unresolved, None,
        "a non-trapped outcome exposes no trap bucket"
    );

    // A refusal likewise confirms from its reserved status, not from a claimed trap.
    let mut refused = base_report();
    refused["outcome"] = json!("refused");
    refused["mapped"] = json!(false);
    refused["import_count"] = Value::Null;
    refused["imports"] = json!([
        {"id": 0, "dll": "kernelx.dll", "import": "ExitProcess", "rule": "trap", "calls": 0}
    ]);
    refused["first_trap"] = json!({"kind": "unresolved_import", "import": 0, "dll": "kernelx.dll", "name": "ExitProcess"});
    refused["exit_code"] = json!(0xE0A0_0001u32);
    refused["child_exit_code"] = json!(0xE0A0_0001u32);
    let summary = summarize_value(&refused).expect("the synthetic report summarizes");
    assert_eq!(summary.outcome, SummaryOutcome::Refused);
    assert!(summary.verified, "the refusal status confirms on its own");
    assert_eq!(summary.first_unresolved, None);
}

#[test]
fn summary_rejects_unsupported_version_oversize_and_count_overflow() {
    let error = summarize(br#"{"schema_version":3}"#.as_slice())
        .expect_err("an unsupported schema version is refused");
    assert!(
        matches!(
            error,
            SummaryError::Schema(SchemaFault::UnsupportedVersion { version: 3 })
        ),
        "{error:?}"
    );

    let error = summarize(b"{}".as_slice()).expect_err("a report without a version is refused");
    assert!(
        matches!(error, SummaryError::Schema(SchemaFault::MissingVersion)),
        "{error:?}"
    );

    let oversized = io::repeat(b' ').take(RUN_REPORT_LIMIT + 1);
    let error = summarize(oversized).expect_err("the stored-input cap is enforced");
    assert!(
        matches!(error, SummaryError::Oversize { limit } if limit == RUN_REPORT_LIMIT),
        "{error:?}"
    );

    // Two full-width counts in one bucket leave the u64 range when they are aggregated.
    let mut overflow = base_report();
    overflow["import_count"] = json!(2);
    overflow["imports"] = json!([
        {"id": 0, "dll": "kernelx.dll", "import": "a", "rule": "stub", "calls": u64::MAX},
        {"id": 1, "dll": "kernelx.dll", "import": "b", "rule": "stub", "calls": u64::MAX}
    ]);
    overflow["stub_total"] = json!(u64::MAX);
    let error = summarize_value(&overflow).expect_err("count overflow is refused");
    assert!(matches!(error, SummaryError::Overflow), "{error:?}");

    // A declared count that disagrees with the rows is a contradictory report, not a partial one.
    let mut mismatched_count = trap_report();
    mismatched_count["import_count"] = json!(3);
    let error = summarize_value(&mismatched_count).expect_err("a mismatched count is refused");
    assert!(
        matches!(
            error,
            SummaryError::Schema(SchemaFault::ImportCountMismatch {
                declared: 3,
                rows: 2
            })
        ),
        "{error:?}"
    );

    // The recorded stub total must match the bounded rows' own stub-call sum.
    let mut mismatched = base_report();
    mismatched["import_count"] = json!(1);
    mismatched["imports"] = json!([
        {"id": 0, "dll": "kernelx.dll", "import": "a", "rule": "stub", "calls": 5}
    ]);
    mismatched["stub_total"] = json!(4);
    let error = summarize_value(&mismatched).expect_err("a stub-total mismatch is refused");
    assert!(
        matches!(
            error,
            SummaryError::Schema(SchemaFault::StubTotalMismatch {
                declared: 4,
                computed: 5
            })
        ),
        "{error:?}"
    );

    // A declared row count over the A5a cap is refused before anything is summarized.
    let mut declared = base_report();
    declared["import_count"] = json!(MAX_IMPORT_ROWS + 1);
    let error = summarize_value(&declared).expect_err("the declared row cap is enforced");
    assert!(
        matches!(error, SummaryError::Schema(SchemaFault::RowLimit { .. })),
        "{error:?}"
    );

    // The rows themselves are capped too, even when the declared count is legal.
    let mut rows = String::new();
    for id in 0..=MAX_IMPORT_ROWS {
        if id > 0 {
            rows.push(',');
        }
        rows.push_str(&format!(
            r#"{{"id":{id},"dll":"kernelx.dll","import":"i","rule":"hle","calls":0}}"#
        ));
    }
    let report = format!(
        concat!(
            r#"{{"schema_version":2,"outcome":"returned","exit_code":0,"child_exit_code":0,"#,
            r#""mapped":true,"protocol_complete":true,"import_count":{},"imports":[{}]}}"#
        ),
        MAX_IMPORT_ROWS, rows
    );
    let error = summarize(report.as_bytes()).expect_err("the row cap is enforced");
    assert!(
        matches!(
            error,
            SummaryError::Schema(SchemaFault::RowLimit { rows, limit })
                if rows == MAX_IMPORT_ROWS + 1 && limit == MAX_IMPORT_ROWS
        ),
        "{error:?}"
    );
}

#[test]
fn summarize_writes_explicit_and_default_output_paths() {
    let dir = Scratch::new("summary-paths");
    let bytes = serde_json::to_vec(&base_report()).expect("fixture serialises");
    let input = dir.write("run-report.json", &bytes);

    let explicit = dir.path().join("explicit-summary.json");
    let code = run_summarize(&summarize_args(&input, Some(&explicit))).expect("explicit output");
    assert_eq!(code, 0);
    let value: Value =
        serde_json::from_str(&fs::read_to_string(&explicit).expect("read the explicit summary"))
            .expect("the summary is JSON");
    assert_eq!(value["schema_version"], SUMMARY_SCHEMA_VERSION);
    assert_eq!(value["outcome"], "returned");
    assert_eq!(value["verified"], true);

    // The default is `a5-summary.json` beside the input, not in the working directory.
    let nested = dir.write("nested/run-report.json", &bytes);
    let default_out = dir.path().join("nested").join("a5-summary.json");
    let code = run_summarize(&summarize_args(&nested, None)).expect("default output");
    assert_eq!(code, 0);
    assert!(
        default_out.is_file(),
        "{} is written",
        default_out.display()
    );
}

#[cfg(windows)]
#[test]
#[allow(clippy::print_stderr)]
fn summarize_refuses_a_hard_linked_output_and_preserves_the_input() {
    let dir = Scratch::new("summary-hard-link");
    let bytes = serde_json::to_vec(&base_report()).expect("fixture serialises");
    let input = dir.write("run-report.json", &bytes);
    let out = dir.path().join("linked-summary.json");
    if let Err(error) = fs::hard_link(&input, &out) {
        eprintln!("skipping hard-link test: the filesystem cannot create a hard link ({error})");
        return;
    }

    let error = run_summarize(&summarize_args(&input, Some(&out)))
        .expect_err("a hard-linked output names the input's own file");
    assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    assert_eq!(error.exit_code(), 2);
    assert_eq!(
        fs::read(&input).expect("the input stays readable"),
        bytes,
        "the input report is byte-identical after the refusal"
    );
    assert_eq!(
        fs::read(&out).expect("the link stays readable"),
        bytes,
        "the hard link still names the untouched input"
    );

    // The default output beside the input is refused the same way when it is the input's hard link.
    fs::remove_file(&out).expect("remove the first link");
    let default_out = dir.path().join("a5-summary.json");
    fs::hard_link(&input, &default_out).expect("create the default-name link");
    let error = run_summarize(&summarize_args(&input, None))
        .expect_err("the default output may not be the input's hard link");
    assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    assert_eq!(
        fs::read(&input).expect("the input stays readable"),
        bytes,
        "the default output link leaves the input untouched"
    );
}

#[test]
fn summarize_writes_a_separate_output_and_leaves_the_input_untouched() {
    let dir = Scratch::new("summary-separate-output");
    let bytes = serde_json::to_vec(&base_report()).expect("fixture serialises");
    let input = dir.write("run-report.json", &bytes);
    let out = dir.path().join("a5-summary.json");
    fs::write(&out, b"stale summary").expect("write the stale destination");

    let code = run_summarize(&summarize_args(&input, Some(&out))).expect("the summary is written");
    assert_eq!(code, 0);
    assert_eq!(
        fs::read(&input).expect("the input stays readable"),
        bytes,
        "the input is untouched"
    );
    let value: Value = serde_json::from_str(&fs::read_to_string(&out).expect("read the summary"))
        .expect("the summary is JSON");
    assert_eq!(value["schema_version"], SUMMARY_SCHEMA_VERSION);
    assert_eq!(value["outcome"], "returned");

    // The summary is published through a temporary file beside the output, so none is left behind.
    let leftovers: Vec<String> = fs::read_dir(dir.path())
        .expect("read the scratch directory")
        .map(|entry| entry.expect("read one directory entry"))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
}

#[test]
fn summarize_refuses_to_overwrite_the_input() {
    let dir = Scratch::new("summary-alias");
    let bytes = serde_json::to_vec(&base_report()).expect("fixture serialises");
    let input = dir.write("run-report.json", &bytes);

    let error = run_summarize(&summarize_args(&input, Some(&input)))
        .expect_err("the input cannot also be the output");
    assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    assert_eq!(error.exit_code(), 2);
    assert_eq!(
        fs::read(&input).expect("the input stays readable"),
        bytes,
        "the input is untouched"
    );

    // With the input already named `a5-summary.json`, the default output would overwrite it.
    let default_input = dir.write("a5-summary.json", &bytes);
    let error = run_summarize(&summarize_args(&default_input, None))
        .expect_err("the default output cannot be the input");
    assert!(matches!(error, CliError::Usage(_)), "{error:?}");
    assert_eq!(
        fs::read(&default_input).expect("the input stays readable"),
        bytes,
        "the input is untouched"
    );
}
