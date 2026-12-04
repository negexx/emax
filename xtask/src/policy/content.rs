//! File-name and file-content checks for private title evidence and key material.

use std::path::Path;

use super::user_path::line_has_user_path;
use super::{
    BCPACK_SOURCE_EXTENSIONS, FORBIDDEN_EXTENSIONS, Finding, FindingKind, finding, line_of,
    newline_offsets, scan_hex_groups, scan_line, scan_literal_tables,
};

/// The inspect and run reports and the A5a boot descriptor carry private title details, and
/// `census-detail.json` carries row-level DLL and import names and is local only. `census.json` and
/// `a5-summary.json` hold only fixed labels and numbers and are shareable at the operator's discretion,
/// but every name here is still rejected so evidence stays out of the tree. Each entry is a
/// `<prefix>*<suffix>` file-name pattern, matched case-insensitively at any depth, which also covers
/// timestamped variants the launcher or an operator may write.
pub(super) const PRIVATE_ARTIFACT_PATTERNS: &[(&str, &str)] = &[
    ("report", ".json"),
    ("run-report", ""),
    ("census-detail", ""),
    ("census", ".json"),
    ("a5-summary", ""),
    ("emax-boot", ""),
    (".emax-summary-", ".tmp"),
];

pub(super) fn check_name(path: &Path) -> Vec<Finding> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    let mut findings = Vec::new();
    if let Some(extension) = extension.filter(|extension| FORBIDDEN_EXTENSIONS.contains(extension))
    {
        findings.push(finding(
            path,
            None,
            FindingKind::ForbiddenExtension(extension.to_owned()),
        ));
    }
    let is_source =
        extension.is_some_and(|extension| BCPACK_SOURCE_EXTENSIONS.contains(&extension));
    let names_bcpack = path.components().any(|component| {
        component
            .as_os_str()
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("bcpack")
    });
    if names_bcpack && !is_source {
        findings.push(finding(path, None, FindingKind::BcpackTable));
    }
    if let Some(artifact) = a5_artifact_name(path) {
        findings.push(finding(path, None, FindingKind::LocalA5Artifact(artifact)));
    }
    findings
}

pub(super) fn a5_artifact_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    PRIVATE_ARTIFACT_PATTERNS
        .iter()
        .any(|(prefix, suffix)| {
            name.len() >= prefix.len() + suffix.len()
                && name.starts_with(prefix)
                && name.ends_with(suffix)
        })
        .then_some(name)
}

pub fn check_content(path: &Path, bytes: &[u8]) -> Vec<Finding> {
    if has_executable_magic(bytes) {
        return vec![finding(path, None, FindingKind::Binary)];
    }
    let text = match std::str::from_utf8(bytes) {
        Ok(text) if !bytes.contains(&0) => text,
        _ => return vec![finding(path, None, FindingKind::Binary)],
    };
    let mut findings = Vec::new();
    let newlines = newline_offsets(text);
    let literal_spans = scan_literal_tables(path, text, &newlines, &mut findings);
    let group_spans = scan_hex_groups(path, text, &newlines, &literal_spans, &mut findings);
    let mut claimed = literal_spans;
    claimed.extend(group_spans);
    claimed.sort_by_key(|span| span.start);
    let json = is_json_data(path);
    let snap = is_snapshot(path);
    // An insta `.snap` wraps its JSON in YAML metadata, so the JSON schema keys are checked only
    // in `.json`/`.jsonl` files. Accepted limitation: a `.snap` still gets the DLL-name rule
    // below, but not the private schema-key rule.
    if json
        && text.contains("\"dll\"")
        && text.contains("\"import\"")
        && let Some(position) = text.find("\"imports\"")
    {
        findings.push(finding(
            path,
            Some(line_of(&newlines, position)),
            FindingKind::PrivateSchemaKey("imports"),
        ));
    }
    let mut offset = 0;
    for (index, line) in text.split('\n').enumerate() {
        let number = index + 1;
        scan_line(path, number, offset, line, &claimed, &mut findings);
        if line_has_user_path(line) {
            findings.push(finding(path, Some(number), FindingKind::UserPath));
        }
        if json {
            if line.contains("\"host_diagnostic\"") {
                findings.push(finding(
                    path,
                    Some(number),
                    FindingKind::PrivateSchemaKey("host_diagnostic"),
                ));
            }
            if line_has_true_key(line, "local_only") {
                findings.push(finding(
                    path,
                    Some(number),
                    FindingKind::PrivateSchemaKey("local_only"),
                ));
            }
        }
        if snap
            && let Some(dll) = line_dll_name(line)
            && !is_synthetic_title_dll(dll)
        {
            findings.push(finding(path, Some(number), FindingKind::TitleSnapshotDll));
        }
        offset += line.len() + 1;
    }
    findings
}

pub(super) fn is_snapshot(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("snap"))
}

/// The DLLs the generated test title imports. A snapshot may name only these (or a redacted
/// placeholder): anything else is evidence of a real title's import table.
pub(super) const SYNTHETIC_TITLE_DLLS: &[&str] =
    &["kernelx.dll", "xgameruntime.dll", "xaudio2_9.dll"];

pub(super) fn is_synthetic_title_dll(dll: &str) -> bool {
    let dll = dll.to_ascii_lowercase();
    dll.starts_with("emax_synthetic_")
        || dll == "[redacted]"
        || SYNTHETIC_TITLE_DLLS.contains(&dll.as_str())
}

pub(super) fn line_dll_name(line: &str) -> Option<&str> {
    let start = line.find("\"dll\"")?;
    let rest = line[start + "\"dll\"".len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}

pub(super) fn is_json_data(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("json") || extension.eq_ignore_ascii_case("jsonl")
        })
}

pub(super) fn line_has_true_key(line: &str, key: &str) -> bool {
    let needle = format!("\"{key}\"");
    let Some(start) = line.find(&needle) else {
        return false;
    };
    let rest = line[start + needle.len()..].trim_start();
    let Some(rest) = rest.strip_prefix(':') else {
        return false;
    };
    let rest = rest.trim_start();
    let Some(after) = rest.strip_prefix("true") else {
        return false;
    };
    after
        .chars()
        .next()
        .is_none_or(|ch| !ch.is_ascii_alphanumeric())
}

/// A text-valid file that starts with executable magic is a renaming of an image that lost its
/// NUL bytes, not source text.
pub(super) fn has_executable_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"MZ") || bytes.starts_with(b"\x7fELF")
}
