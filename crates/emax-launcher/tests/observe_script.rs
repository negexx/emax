//! Checks the tracked A5 observation tool against the invariants the runbook and the launcher's public schema constants
//! depend on. The script text is read as data; no PowerShell process is started.
#![allow(clippy::expect_used)]

use emax_launcher::census::CENSUS_SCHEMA_VERSION;
use emax_launcher::protocol::RUN_REPORT_SCHEMA_VERSION;
use emax_launcher::report::SCHEMA_VERSION as INSPECT_SCHEMA_VERSION;
use emax_launcher::summary::SUMMARY_SCHEMA_VERSION;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/a5-observe.ps1");

fn script() -> String {
    std::fs::read_to_string(SCRIPT).expect("read the tracked observation tool")
}

#[test]
fn observe_script_has_no_user_paths_or_accounts() {
    let text = script().to_ascii_lowercase();
    for forbidden in [
        r"\users\",
        "/users/",
        "downloads",
        "$account = '",
        "emax-runner",
    ] {
        assert!(
            !text.contains(forbidden),
            "the observation tool must not name a user path or account: {forbidden}"
        );
    }
}

#[test]
fn observe_script_never_resolves_or_enters_granted_folders() {
    let text = script();
    assert!(
        !text.to_ascii_lowercase().contains("resolve-path"),
        "the observation tool must not resolve paths; the launch account cannot browse the parents"
    );
    for line in text.lines() {
        if line.to_ascii_lowercase().contains("set-location") {
            assert!(
                line.contains("$evidenceDir"),
                "a directory change must target the evidence folder: {line}"
            );
        }
    }
}

#[test]
fn observe_script_schema_checks_match_the_launcher() {
    let text = script();
    for (name, version) in [
        ("inspect", INSPECT_SCHEMA_VERSION),
        ("run", RUN_REPORT_SCHEMA_VERSION),
        ("summary", SUMMARY_SCHEMA_VERSION),
        ("census", CENSUS_SCHEMA_VERSION),
    ] {
        let expected = format!("schema_version -ne {version}");
        assert!(
            text.contains(&expected),
            "the {name} check must be the literal `{expected}`"
        );
    }
}

#[test]
fn observe_script_requires_title_parameters() {
    let text = script();
    let start = text
        .find("param(")
        .expect("the observation tool has a param block");
    let rest = &text[start..];
    let end = rest
        .find("\n)")
        .expect("the param block closes on its own line")
        + 2;
    let block = &rest[..end];
    for parameter in ["$TitleDir", "$TitleExe"] {
        let mandatory = block.lines().any(|line| {
            let Some(position) = line.find(parameter) else {
                return false;
            };
            line.find("[Parameter(Mandatory)]")
                .is_some_and(|attribute| attribute < position)
        });
        assert!(
            mandatory,
            "{parameter} must carry [Parameter(Mandatory)] in the param block"
        );
    }
}

#[test]
fn observe_script_labels_cross_check_mismatches_as_tooling_findings() {
    let text = script();
    for label in [
        "summary disagrees with the raw report; record a tooling finding",
        "census disagrees with the raw report; record a tooling finding",
    ] {
        assert!(
            text.contains(label),
            "a cross-check mismatch must be labelled a tooling finding: {label}"
        );
    }
}
