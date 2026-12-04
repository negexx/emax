//! Policy checks that keep game data, keys and BCPack tables out of the tree.

mod content;
mod shell;
mod user_path;
mod workflow;

use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::allow::Allowlist;
use crate::files;

use self::content::check_name;
use self::workflow::{check_game_data_test_names, check_run_ignored, check_self_hosted_workflow};

pub use self::content::check_content;

const FORBIDDEN_EXTENSIONS: &[&str] = &[
    "xvd", "xvc", "xex", "xbe", "xcp", "msixvc", "pak", "rpf", "bk2", "dds", "dxbc", "dxil", "cso",
    "bin", "tbl", "dmp", "etl", "tracy", "exe", "dll", "sys", "pdb",
];
const BCPACK_SOURCE_EXTENSIONS: &[&str] = &["rs", "md", "toml", "snap"];
const HEX_RUN_MIN: usize = 32;
const HEX_BYTES_MIN: usize = 16;
const HEX_TABLE_MIN: usize = 32;
const HEX_GROUPS_MIN_DIGITS: usize = 32;
const GUID_GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
const BASE64_RUN_MIN: usize = 64;
const MAX_READ_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub path: PathBuf,
    pub line: Option<usize>,
    pub kind: FindingKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindingKind {
    Binary,
    ForbiddenExtension(String),
    BcpackTable,
    HexRun { len: usize },
    HexBytes { count: usize },
    HexTable { digits: usize },
    Base64Run { len: usize },
    LargeFile { bytes: u64 },
    Symlink,
    ProbeShadersEnabled,
    ShaderOracleOutsideItsCrate,
    ShaderOracleInDefaultFeatures,
    DependsOnShaderTests,
    ShaderTestsPublishEnabled,
    UnfilteredRunIgnored,
    LocalA5Artifact(String),
    PrivateSchemaKey(&'static str),
    TitleSnapshotDll,
    UserPath,
    SelfHostedGuardrail(String),
    GameDataTestNamed,
}

/// A hex literal that may sit in a table: `0x`/`0X` with 1-16 digits, `\x` with 2,
/// or a bare 2-, 4- or 8-digit group.
#[derive(Debug, Clone, Copy)]
struct Literal {
    start: usize,
    end: usize,
    digits: usize,
    prefixed: bool,
    has_letter: bool,
}

pub fn check_file(path: &Path, bytes: &[u8]) -> Vec<Finding> {
    let mut findings = check_name(path);
    findings.extend(check_content(path, bytes));
    findings.extend(check_probe_gate(path, bytes));
    findings.extend(check_shader_oracle(path, bytes));
    findings.extend(check_run_ignored(path, bytes));
    findings.extend(check_self_hosted_workflow(path, bytes));
    findings.extend(check_game_data_test_names(path, bytes));
    findings
}

const PROBE_FEATURE: &str = "probe-shaders";
const PROBE_OWNER: &str = "crates/emax-gpu/Cargo.toml";

/// The DXC and AGS probes may be enabled only by `cargo xtask probe`'s build
/// (`--features probe-shaders`), so no other manifest names the feature, and `emax-gpu` never turns it on by default.
fn check_probe_gate(path: &Path, bytes: &[u8]) -> Vec<Finding> {
    let is_manifest = path.file_name().is_some_and(|name| name == "Cargo.toml");
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    if !is_manifest {
        return Vec::new();
    }
    let flagged = if display_path(path) == PROBE_OWNER {
        default_features_enable(text, PROBE_FEATURE)
    } else {
        text.contains(PROBE_FEATURE)
    };
    if flagged {
        vec![finding(path, None, FindingKind::ProbeShadersEnabled)]
    } else {
        Vec::new()
    }
}

const SHADER_ORACLE_FEATURE: &str = "shader-oracle";
const SHADER_TESTS_CRATE: &str = "emax-shader-tests";
const SHADER_TESTS_OWNER: &str = "crates/emax-shader-tests/Cargo.toml";

/// ADR 0005: the pinned DXC and `dxil.dll` live only in the test-only crate behind
/// `shader-oracle`. So no other manifest names the feature or the crate, the feature is never a
/// default, and the crate itself never publishes.
fn check_shader_oracle(path: &Path, bytes: &[u8]) -> Vec<Finding> {
    let is_manifest = path.file_name().is_some_and(|name| name == "Cargo.toml");
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    if !is_manifest {
        return Vec::new();
    }
    if display_path(path) == SHADER_TESTS_OWNER {
        let mut findings = Vec::new();
        if default_features_enable(text, SHADER_ORACLE_FEATURE) {
            findings.push(finding(
                path,
                None,
                FindingKind::ShaderOracleInDefaultFeatures,
            ));
        }
        if !manifest_is_unpublished(text) {
            findings.push(finding(path, None, FindingKind::ShaderTestsPublishEnabled));
        }
        return findings;
    }
    let mut findings = Vec::new();
    if text.contains(SHADER_ORACLE_FEATURE) {
        findings.push(finding(
            path,
            None,
            FindingKind::ShaderOracleOutsideItsCrate,
        ));
    }
    if text.contains(SHADER_TESTS_CRATE) {
        findings.push(finding(path, None, FindingKind::DependsOnShaderTests));
    }
    findings
}

/// True when the manifest sets `publish = false` (not `publish.workspace`, which only inherits
/// today's value).
fn manifest_is_unpublished(text: &str) -> bool {
    text.lines().any(|line| {
        let Some(rest) = line.trim().strip_prefix("publish") else {
            return false;
        };
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            return false;
        };
        value
            .split('#')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("false")
    })
}

/// True when the `default = [...]` list of a manifest names the given feature.
fn default_features_enable(text: &str, feature: &str) -> bool {
    let mut list = String::new();
    let mut collecting = false;
    for line in text.lines() {
        let body = if collecting {
            line
        } else {
            match line.trim_start().strip_prefix("default") {
                Some(rest) if rest.trim_start().starts_with('=') => {
                    collecting = true;
                    rest
                }
                _ => continue,
            }
        };
        list.push_str(body);
        list.push('\n');
        if body.contains(']') {
            break;
        }
    }
    list.contains(&format!("\"{feature}\""))
}

pub fn scan(root: &Path) -> io::Result<Vec<Finding>> {
    let allowlist = Allowlist::load(root)?;
    let mut findings = Vec::new();
    for relative in files::tracked_files(root)? {
        findings.extend(scan_entry(root, &relative)?);
    }
    findings.retain(|finding| !allowlist.allows(finding));
    for unused in allowlist.unused() {
        eprintln!("policy: allowlist entry matched nothing: {unused}");
    }
    findings.sort_by_key(|finding| (display_path(&finding.path), finding.line));
    Ok(findings)
}

fn scan_entry(root: &Path, relative: &Path) -> io::Result<Vec<Finding>> {
    let absolute = root.join(relative);
    let metadata = match fs::symlink_metadata(&absolute) {
        Ok(metadata) => metadata,
        // Listed by git but gone from the working tree: a staged deletion.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(with_path(relative, error)),
    };
    let file_type = metadata.file_type();
    // A gitlink checked out as a directory: git stores only its commit id.
    if file_type.is_dir() {
        return Ok(Vec::new());
    }
    let mut findings = check_name(relative);
    if file_type.is_symlink() {
        findings.push(finding(relative, None, FindingKind::Symlink));
        return Ok(findings);
    }
    // Name rules decide without reading, so a forbidden game file is never loaded.
    if !findings.is_empty() {
        return Ok(findings);
    }
    if metadata.len() > MAX_READ_BYTES {
        return Ok(vec![finding(
            relative,
            None,
            FindingKind::LargeFile {
                bytes: metadata.len(),
            },
        )]);
    }
    let bytes = read_capped(&absolute).map_err(|error| with_path(relative, error))?;
    if bytes.len() as u64 > MAX_READ_BYTES {
        return Ok(vec![finding(
            relative,
            None,
            FindingKind::LargeFile {
                bytes: bytes.len() as u64,
            },
        )]);
    }
    Ok(check_file(relative, &bytes))
}

fn read_capped(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_READ_BYTES + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub fn with_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", display_path(path)))
}

fn finding(path: &Path, line: Option<usize>, kind: FindingKind) -> Finding {
    Finding {
        path: path.to_path_buf(),
        line,
        kind,
    }
}

/// Hex runs are scanned per line; `claimed` holds spans already reported as tables or chains.
fn scan_line(
    path: &Path,
    number: usize,
    offset: usize,
    line: &str,
    claimed: &[Range<usize>],
    findings: &mut Vec<Finding>,
) {
    for range in hex_runs(line) {
        let digits = digit_count(&line[range.clone()]);
        let absolute = offset + range.start..offset + range.end;
        if digits >= HEX_RUN_MIN
            && !overlaps_any(claimed, &absolute)
            && !is_exempt_hex_run(path, line, range)
        {
            findings.push(finding(
                path,
                Some(number),
                FindingKind::HexRun { len: digits },
            ));
        }
    }
    for range in runs(line, is_base64_byte) {
        let run = &line[range.clone()];
        let absolute = offset + range.start..offset + range.end;
        if run.len() >= BASE64_RUN_MIN
            && !is_all_hex(run)
            && has_upper_lower_and_digit(run)
            && !overlaps_any(claimed, &absolute)
        {
            findings.push(finding(
                path,
                Some(number),
                FindingKind::Base64Run { len: run.len() },
            ));
        }
    }
}

fn is_exempt_hex_run(path: &Path, line: &str, range: Range<usize>) -> bool {
    let run = &line[range.clone()];
    if run.contains('_') {
        return false;
    }
    let display = display_path(path);
    let is_cargo_lock = display == "Cargo.lock";
    let is_cargo_lock_checksum = is_cargo_lock
        && run.len() == 64
        && line
            .trim()
            .strip_prefix("checksum = \"")
            .and_then(|rest| rest.strip_suffix('"'))
            == Some(run);
    let is_git_source_revision = is_cargo_lock
        && run.len() == 40
        && line[..range.start].ends_with('#')
        && line.trim_start().starts_with("source = \"git+");
    let is_pinned_action =
        run.len() == 40 && is_actions_yaml(&display) && is_pinned_uses(line, &range);
    is_cargo_lock_checksum || is_git_source_revision || is_pinned_action
}

fn is_actions_yaml(display: &str) -> bool {
    if let Some(rest) = display.strip_prefix(".github/workflows/") {
        return !rest.contains('/') && (rest.ends_with(".yml") || rest.ends_with(".yaml"));
    }
    display.starts_with(".github/actions/")
        && (display.ends_with("/action.yml") || display.ends_with("/action.yaml"))
}

/// Matches `^\s*(-\s+)?uses:\s*[\w./-]+@<sha>\s*(#.*)?$` where `<sha>` is the given run.
fn is_pinned_uses(line: &str, sha: &Range<usize>) -> bool {
    let Some(head) = line[..sha.start].strip_suffix('@') else {
        return false;
    };
    let tail = line[sha.end..].trim_start();
    if !(tail.is_empty() || tail.starts_with('#')) {
        return false;
    }
    let head = head.trim_start();
    let head = match head.strip_prefix('-') {
        Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
        Some(_) => return false,
        None => head,
    };
    let Some(target) = head.strip_prefix("uses:").map(str::trim_start) else {
        return false;
    };
    !target.is_empty()
        && target
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'/' | b'-'))
}

/// Chains of literals (`0x`, `\x`, bare 2/4/8-digit groups) that form a table.
/// Returns the spans it reported, in ascending order.
fn scan_literal_tables(
    path: &Path,
    text: &str,
    newlines: &[usize],
    findings: &mut Vec<Finding>,
) -> Vec<Range<usize>> {
    let literals = literal_tokens(text);
    let mut spans = Vec::new();
    for chain in chains(&literals, |previous, next| {
        joins_literals(text, previous, next)
    }) {
        if chain.len() < 2 {
            continue;
        }
        let span = chain[0].start..chain[chain.len() - 1].end;
        let prefixed = chain.iter().any(|literal| literal.prefixed);
        let has_letter = chain.iter().any(|literal| literal.has_letter);
        // Unprefixed runs of decimal digits are ordinary numbers, not key material.
        if !prefixed && !has_letter {
            continue;
        }
        let byte_count = chain.iter().filter(|literal| literal.digits == 2).count();
        let digits: usize = chain.iter().map(table_digits).sum();
        // Groups joined only by `-`, `:` or `_` are hex runs split by separators, which
        // the group and run rules report.
        let is_group_chain = chain
            .windows(2)
            .all(|pair| matches!(&text[pair[0].end..pair[1].start], "-" | ":" | "_"));
        let kind = if byte_count >= HEX_BYTES_MIN {
            FindingKind::HexBytes { count: byte_count }
        } else if digits >= HEX_TABLE_MIN && !is_group_chain {
            FindingKind::HexTable { digits }
        } else {
            continue;
        };
        spans.push(span.clone());
        findings.push(finding(path, Some(line_of(newlines, span.start)), kind));
    }
    spans
}

/// Only widths that are whole machine words or bytes count toward a table: 0x literals of
/// other widths are addresses and ranges.
fn table_digits(literal: &Literal) -> usize {
    if literal.prefixed && !matches!(literal.digits, 2 | 4 | 8 | 16 | 32) {
        0
    } else {
        literal.digits
    }
}

/// Groups of hex digits (underscore-joined allowed) separated by `-` or `:`.
/// Returns the spans it reported, in ascending order.
fn scan_hex_groups(
    path: &Path,
    text: &str,
    newlines: &[usize],
    literal_spans: &[Range<usize>],
    findings: &mut Vec<Finding>,
) -> Vec<Range<usize>> {
    let groups = hex_runs(text);
    let mut spans = Vec::new();
    for chain in chains(&groups, |previous, next| {
        is_group_separator(&text[previous.end..next.start])
    }) {
        if chain.len() < 2 {
            continue;
        }
        let span = chain[0].start..chain[chain.len() - 1].end;
        let lengths: Vec<usize> = chain
            .iter()
            .map(|group| digit_count(&text[group.clone()]))
            .collect();
        let digits: usize = lengths.iter().sum();
        if digits < HEX_GROUPS_MIN_DIGITS
            || lengths == GUID_GROUPS
            || !is_bounded(text, &span)
            || overlaps_any(literal_spans, &span)
        {
            continue;
        }
        spans.push(span.clone());
        findings.push(finding(
            path,
            Some(line_of(newlines, span.start)),
            FindingKind::HexRun { len: digits },
        ));
    }
    spans
}

fn chains<T: Clone>(items: &[T], joins: impl Fn(&T, &T) -> bool) -> Vec<Vec<T>> {
    let mut groups: Vec<Vec<T>> = Vec::new();
    for item in items {
        let joined = groups
            .last()
            .and_then(|group| group.last())
            .is_some_and(|previous| joins(previous, item));
        match groups.last_mut() {
            Some(group) if joined => group.push(item.clone()),
            _ => groups.push(vec![item.clone()]),
        }
    }
    groups
}

fn joins_literals(text: &str, previous: &Literal, next: &Literal) -> bool {
    let gap = &text[previous.end..next.start];
    if gap.is_empty() {
        next.prefixed
    } else {
        is_separator(gap)
    }
}

/// Whitespace, at most one of `, : _ . -`, and an optional `//` comment to end of line.
fn is_separator(gap: &str) -> bool {
    let mut rest = gap.trim_start();
    let mut joined = false;
    if let Some(after) = rest.strip_prefix([',', ':', '_', '.', '-']) {
        rest = after.trim_start();
        joined = true;
    }
    if let Some(after) = rest.strip_prefix("//") {
        let Some((_, after_line)) = after.split_once('\n') else {
            return false;
        };
        rest = after_line.trim_start();
        joined = true;
    }
    rest.is_empty() && (joined || !gap.is_empty())
}

fn is_group_separator(gap: &str) -> bool {
    gap == "-" || gap == ":"
}

fn literal_tokens(text: &str) -> Vec<Literal> {
    let bytes = text.as_bytes();
    let mut literals: Vec<Literal> = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let glued = literals.last().is_some_and(|last| last.end == index);
        match literal_at(bytes, index, glued) {
            Some(literal) => {
                index = literal.end;
                literals.push(literal);
            }
            None => index += 1,
        }
    }
    literals
}

fn literal_at(bytes: &[u8], start: usize, glued: bool) -> Option<Literal> {
    if let Some(prefix) = prefix_at(bytes, start) {
        if !glued && start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
            return None;
        }
        let run = hex_run_length(bytes, prefix.digits_at);
        // A literal ends at its width, at an integer suffix (`u32`, `_u8`), or where the next
        // prefix begins (glued `0x000x11`). The longest width that does so is taken.
        let (width, end) = (1..=run.min(prefix.max_width)).rev().find_map(|width| {
            let after = prefix.digits_at + width;
            let suffix = if prefix.suffixes {
                suffix_len(bytes, after)
            } else {
                None
            };
            if let Some(len) = suffix {
                return Some((width, after + len));
            }
            let ends_here = after == bytes.len()
                || !bytes[after].is_ascii_alphanumeric()
                || prefix_at(bytes, after).is_some();
            ends_here.then_some((width, after))
        })?;
        let digits = &bytes[prefix.digits_at..prefix.digits_at + width];
        return Some(literal(start, end, digits, true));
    }
    if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
        return None;
    }
    let run = hex_run_length(bytes, start);
    if !matches!(run, 2 | 4 | 8) {
        return None;
    }
    let end = start + run;
    if bytes.get(end).is_some_and(u8::is_ascii_alphanumeric) {
        return None;
    }
    Some(literal(start, end, &bytes[start..end], false))
}

#[derive(Clone, Copy)]
struct Prefix {
    digits_at: usize,
    max_width: usize,
    suffixes: bool,
}

fn prefix_at(bytes: &[u8], at: usize) -> Option<Prefix> {
    match bytes.get(at..at + 2)? {
        b"0x" | b"0X" => Some(Prefix {
            digits_at: at + 2,
            max_width: 32,
            suffixes: true,
        }),
        b"\\x" => Some(Prefix {
            digits_at: at + 2,
            max_width: 2,
            suffixes: false,
        }),
        _ => None,
    }
}

const INTEGER_WIDTHS: &[&str] = &["8", "16", "32", "64", "128", "size"];

/// Length of an integer-literal suffix (`[iu](8|16|32|64|128|size)`, optionally after `_`)
/// that starts at `at` and ends at a word boundary.
fn suffix_len(bytes: &[u8], at: usize) -> Option<usize> {
    let body = if bytes.get(at) == Some(&b'_') {
        at + 1
    } else {
        at
    };
    if !bytes
        .get(body)
        .is_some_and(|&byte| byte == b'i' || byte == b'u')
    {
        return None;
    }
    let rest = &bytes[body + 1..];
    let width = INTEGER_WIDTHS
        .iter()
        .find(|width| rest.starts_with(width.as_bytes()))?;
    let end = body + 1 + width.len();
    if bytes.get(end).is_some_and(u8::is_ascii_alphanumeric) {
        return None;
    }
    Some(end - at)
}

fn literal(start: usize, end: usize, digits: &[u8], prefixed: bool) -> Literal {
    Literal {
        start,
        end,
        digits: digits.len(),
        prefixed,
        has_letter: digits
            .iter()
            .any(|&byte| matches!(byte, b'a'..=b'f' | b'A'..=b'F')),
    }
}

fn hex_run_length(bytes: &[u8], from: usize) -> usize {
    bytes[from..]
        .iter()
        .take_while(|byte| byte.is_ascii_hexdigit())
        .count()
}

/// Maximal runs of hex digits in which a single `_` may sit between two digits.
fn hex_runs(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_hexdigit() {
            index += 1;
            continue;
        }
        let start = index;
        index += 1;
        loop {
            if index < bytes.len() && bytes[index].is_ascii_hexdigit() {
                index += 1;
            } else if index + 1 < bytes.len()
                && bytes[index] == b'_'
                && bytes[index + 1].is_ascii_hexdigit()
            {
                index += 2;
            } else {
                break;
            }
        }
        found.push(start..index);
    }
    found
}

fn digit_count(run: &str) -> usize {
    run.bytes().filter(u8::is_ascii_hexdigit).count()
}

/// `sorted` holds disjoint spans in ascending order, so only the first span ending after
/// `span` can overlap it.
fn overlaps_any(sorted: &[Range<usize>], span: &Range<usize>) -> bool {
    let next = sorted.partition_point(|other| other.end <= span.start);
    sorted.get(next).is_some_and(|other| other.start < span.end)
}

fn is_bounded(text: &str, span: &Range<usize>) -> bool {
    let bytes = text.as_bytes();
    let before_ok = span.start == 0 || !bytes[span.start - 1].is_ascii_alphanumeric();
    let after_ok = bytes
        .get(span.end)
        .is_none_or(|byte| !byte.is_ascii_alphanumeric());
    before_ok && after_ok
}

fn newline_offsets(text: &str) -> Vec<usize> {
    text.bytes()
        .enumerate()
        .filter(|&(_, byte)| byte == b'\n')
        .map(|(index, _)| index)
        .collect()
}

fn line_of(newlines: &[usize], offset: usize) -> usize {
    newlines.partition_point(|&newline| newline < offset) + 1
}

fn runs(text: &str, keep: impl Fn(u8) -> bool) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut start = None;
    for (index, byte) in text.bytes().enumerate() {
        match (keep(byte), start) {
            (true, None) => start = Some(index),
            (false, Some(begin)) => {
                found.push(begin..index);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(begin) = start {
        found.push(begin..text.len());
    }
    found
}

fn is_base64_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/'
}

fn is_all_hex(run: &str) -> bool {
    run.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn has_upper_lower_and_digit(run: &str) -> bool {
    let bytes = run.as_bytes();
    bytes.iter().any(u8::is_ascii_uppercase)
        && bytes.iter().any(u8::is_ascii_lowercase)
        && bytes.iter().any(u8::is_ascii_digit)
}

pub fn display_path(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = display_path(&self.path);
        match self.line {
            Some(line) => write!(f, "{path}:{line}: {}", self.kind),
            None => write!(f, "{path}: {}", self.kind),
        }
    }
}

impl fmt::Display for FindingKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Binary => write!(
                f,
                "binary content (NUL byte, not UTF-8, or executable magic)"
            ),
            Self::ForbiddenExtension(extension) => {
                write!(f, "game or console file extension .{extension}")
            }
            Self::BcpackTable => write!(f, "BCPack table name (tables are supplied by the user)"),
            Self::HexRun { len } => {
                write!(f, "{len} consecutive hex digits (possible key or hash)")
            }
            Self::HexBytes { count } => {
                write!(f, "{count} byte-sized hex tokens in a row (possible key)")
            }
            Self::HexTable { digits } => {
                write!(
                    f,
                    "{digits} hex digits in a table of literals (possible key)"
                )
            }
            Self::Base64Run { len } => {
                write!(
                    f,
                    "{len} consecutive base64 characters (possible key material)"
                )
            }
            Self::LargeFile { bytes } => {
                write!(f, "{bytes} bytes, over the 2 MiB read limit (not read)")
            }
            Self::Symlink => write!(
                f,
                "symbolic link (git stores the link text; never legitimate here)"
            ),
            Self::ProbeShadersEnabled => write!(
                f,
                "probe-shaders enabled outside crates/emax-gpu's feature table, or in its default features"
            ),
            Self::ShaderOracleOutsideItsCrate => write!(
                f,
                "shader-oracle named outside crates/emax-shader-tests, where the test-only oracle lives"
            ),
            Self::ShaderOracleInDefaultFeatures => write!(
                f,
                "shader-oracle in the default features of crates/emax-shader-tests"
            ),
            Self::DependsOnShaderTests => write!(
                f,
                "depends on emax-shader-tests (test-only: no workspace crate may, ADR 0005)"
            ),
            Self::ShaderTestsPublishEnabled => write!(
                f,
                "emax-shader-tests must carry `publish = false` (test-only crate, ADR 0005)"
            ),
            Self::UnfilteredRunIgnored => write!(
                f,
                "ignored-test run whose filters do not all select only test_title or game_data_ (ignored tests leak commit or need game data)"
            ),
            Self::LocalA5Artifact(name) => write!(
                f,
                "local A5 evidence artifact {name} (reports and the boot descriptor stay outside the repository)"
            ),
            Self::UserPath => write!(
                f,
                "absolute user path (a real account name; use a placeholder or <checkout>)"
            ),
            Self::PrivateSchemaKey(key) => write!(
                f,
                "launcher-private JSON schema key {key} (title details stay in local reports)"
            ),
            Self::TitleSnapshotDll => write!(
                f,
                "snapshot names a DLL outside the synthetic test title (never snapshot a real title's imports)"
            ),
            Self::SelfHostedGuardrail(reason) => write!(
                f,
                "self-hosted workflow {reason} (the runner holds a copy of the game)"
            ),
            Self::GameDataTestNamed => write!(
                f,
                "game_data_ test also carries test_title (the hosted test_title filter would select it)"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::shell::{
        RunBlock, ScalarStyle, block_scalar_indent, run_block, shell_commands, strip_shell_comment,
        workflow_lines,
    };
    use super::workflow::{
        ALLOWED_IGNORED_COMMANDS, is_hosted_runner_label, run_ignored_finding_line,
        runs_on_key_values, workflow_may_be_self_hosted,
    };
    use super::*;
    use crate::testdir::TempDir;
    use std::fs;
    use std::process::Command;

    /// The two exact commands the repository's workflows run with an ignored-test flag.
    const TITLE_CMD: &str = ALLOWED_IGNORED_COMMANDS[0];
    const GAME_CMD: &str = ALLOWED_IGNORED_COMMANDS[1];
    use std::time::{Duration, Instant};

    fn kinds(path: &str, bytes: &[u8]) -> Vec<FindingKind> {
        check_file(Path::new(path), bytes)
            .into_iter()
            .map(|finding| finding.kind)
            .collect()
    }

    fn byte_list(count: usize, separator: &str, prefix: &str) -> String {
        (0..count)
            .map(|index| format!("{prefix}{:02X}", index * 17))
            .collect::<Vec<_>>()
            .join(separator)
    }

    fn word_literals(count: u32, separator: &str) -> String {
        (0..count)
            .map(|index| format!("0x{:08x}", index.wrapping_mul(0x9e37_79b1)))
            .collect::<Vec<_>>()
            .join(separator)
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn flags_nul_byte_as_binary() {
        assert_eq!(
            kinds("notes/blob.txt", b"header\0payload"),
            vec![FindingKind::Binary]
        );
    }

    #[test]
    fn flags_nul_after_first_8_kib_as_binary() {
        let mut bytes = vec![b' '; 9 * 1024];
        bytes.push(0);
        assert_eq!(kinds("notes/blob.txt", &bytes), vec![FindingKind::Binary]);
    }

    #[test]
    fn flags_invalid_utf8_as_binary() {
        assert_eq!(
            kinds("notes/blob.txt", &[b'o', b'k', 0xff, 0xfe]),
            vec![FindingKind::Binary]
        );
    }

    #[test]
    fn flags_utf16_with_bom_as_binary() {
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "hello".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(kinds("notes/utf16.txt", &bytes), vec![FindingKind::Binary]);
    }

    #[test]
    fn flags_game_extension() {
        assert_eq!(
            kinds("foo.xvd", b"x"),
            vec![FindingKind::ForbiddenExtension("xvd".to_owned())]
        );
        assert_eq!(
            kinds("a/b.DLL", b"x"),
            vec![FindingKind::ForbiddenExtension("dll".to_owned())]
        );
    }

    #[test]
    fn flags_bcpack_named_data_file() {
        assert_eq!(
            kinds("data/bcpack_v2.dat", b"x"),
            vec![FindingKind::BcpackTable]
        );
    }

    #[test]
    fn flags_bcpack_in_directory_component() {
        assert_eq!(
            kinds("data/BCPack/tables.dat", b"x"),
            vec![FindingKind::BcpackTable]
        );
    }

    #[test]
    fn allows_bcpack_in_source_file() {
        assert!(kinds("crates/emax-formats/src/bcpack.rs", b"// decoder\n").is_empty());
    }

    #[test]
    fn allows_bcpack_in_snapshot_file() {
        assert!(kinds("crates/f/snapshots/f__bcpack__hdr.snap", b"---\nx\n").is_empty());
    }

    #[test]
    fn flags_32_hex_run_with_line_number_on_crlf_file() {
        let key = "deadbeef".repeat(4);
        let text = format!("fn a() {{}}\r\nlet b = 1;\r\nconst KEY: &str = \"{key}\";\r\n");
        assert_eq!(
            check_file(Path::new("src/keys.rs"), text.as_bytes()),
            vec![Finding {
                path: PathBuf::from("src/keys.rs"),
                line: Some(3),
                kind: FindingKind::HexRun { len: 32 },
            }]
        );
    }

    #[test]
    fn flags_uppercase_hex_run() {
        let key = "DEADBEEF".repeat(4);
        let text = format!("const KEY: &str = \"{key}\";\n");
        assert_eq!(
            kinds("src/keys.rs", text.as_bytes()),
            vec![FindingKind::HexRun { len: 32 }]
        );
    }

    #[test]
    fn flags_hex_run_on_final_line_without_newline() {
        let text = format!("first line\n{}", "deadbeef".repeat(4));
        assert_eq!(
            check_file(Path::new("src/keys.rs"), text.as_bytes()),
            vec![Finding {
                path: PathBuf::from("src/keys.rs"),
                line: Some(2),
                kind: FindingKind::HexRun { len: 32 },
            }]
        );
    }

    #[test]
    fn allows_31_hex_run() {
        let run = "deadbeef".repeat(4);
        let text = format!("const KEY: &str = \"{}\";\n", &run[..31]);
        assert!(kinds("src/keys.rs", text.as_bytes()).is_empty());
    }

    #[test]
    fn flags_underscore_grouped_literal_as_hex_run() {
        let key = ["00112233", "44556677", "8899aabb", "ccddeeff"].join("_");
        assert_eq!(
            kinds(
                "src/keys.rs",
                format!("const K: u128 = 0x{key};\n").as_bytes()
            ),
            vec![FindingKind::HexRun { len: 32 }]
        );
    }

    #[test]
    fn flags_hex_bytes_in_rust_array() {
        let text = format!("let key = [{}];\n", byte_list(16, ", ", "0x"));
        assert_eq!(
            check_file(Path::new("src/keys.rs"), text.as_bytes()),
            vec![Finding {
                path: PathBuf::from("src/keys.rs"),
                line: Some(1),
                kind: FindingKind::HexBytes { count: 16 },
            }]
        );
    }

    #[test]
    fn flags_hex_bytes_spanning_lines() {
        let rows: Vec<String> = (0..16u8)
            .map(|index| format!("    0x{:02X},", index * 17))
            .collect();
        let text = format!("const TABLE = [\n{}\n];\n", rows.join("\n"));
        assert_eq!(
            check_file(Path::new("src/table.rs"), text.as_bytes()),
            vec![Finding {
                path: PathBuf::from("src/table.rs"),
                line: Some(2),
                kind: FindingKind::HexBytes { count: 16 },
            }]
        );
    }

    #[test]
    fn flags_colon_separated_bytes() {
        let text = format!("mac = {}\n", byte_list(16, ":", ""));
        assert_eq!(
            kinds("src/mac.rs", text.as_bytes()),
            vec![FindingKind::HexBytes { count: 16 }]
        );
    }

    #[test]
    fn flags_dash_separated_bytes() {
        let text = format!("{}\n", byte_list(16, "-", ""));
        assert_eq!(
            kinds("src/key.txt", text.as_bytes()),
            vec![FindingKind::HexBytes { count: 16 }]
        );
    }

    #[test]
    fn flags_space_separated_bytes() {
        let text = format!("{}\n", byte_list(16, " ", ""));
        assert_eq!(
            kinds("src/key.txt", text.as_bytes()),
            vec![FindingKind::HexBytes { count: 16 }]
        );
    }

    #[test]
    fn flags_dot_separated_bytes() {
        let text = format!("{}\n", byte_list(16, ".", ""));
        assert_eq!(
            kinds("src/key.txt", text.as_bytes()),
            vec![FindingKind::HexBytes { count: 16 }]
        );
    }

    #[test]
    fn flags_whitespace_before_comma() {
        let text = format!("[{}]\n", byte_list(16, " , ", "0x"));
        assert_eq!(
            kinds("src/table.rs", text.as_bytes()),
            vec![FindingKind::HexBytes { count: 16 }]
        );
    }

    #[test]
    fn flags_array_rows_ending_in_line_comments() {
        let values: Vec<String> = (0..16u8)
            .map(|index| format!("0x{:02X}", index * 17))
            .collect();
        let text = values
            .chunks(4)
            .map(|row| format!("{}, // row", row.join(", ")))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            kinds("src/table.rs", text.as_bytes()),
            vec![FindingKind::HexBytes { count: 16 }]
        );
    }

    #[test]
    fn flags_escaped_byte_string() {
        let escapes: String = (0u8..16)
            .map(|index| format!("\\x{:02x}", index * 17))
            .collect();
        assert_eq!(
            kinds("src/keys.rs", format!("b\"{escapes}\";\n").as_bytes()),
            vec![FindingKind::HexBytes { count: 16 }]
        );
    }

    #[test]
    fn flags_glued_0x_literals() {
        let text = format!("{}\n", byte_list(16, "", "0x"));
        assert_eq!(
            kinds("src/table.rs", text.as_bytes()),
            vec![FindingKind::HexBytes { count: 16 }]
        );
    }

    #[test]
    fn flags_xxd_plain_four_digit_groups_as_table() {
        let groups: Vec<String> = (0..16u16)
            .map(|index| format!("{:04x}", index * 0x1111))
            .collect();
        let text = format!(
            "{}\n",
            groups
                .chunks(4)
                .map(|row| row.join(" "))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert_eq!(
            kinds("src/dump.txt", text.as_bytes()),
            vec![FindingKind::HexTable { digits: 64 }]
        );
    }

    #[test]
    fn flags_unprefixed_eight_digit_groups_as_table() {
        let text = format!("{}\n", ["deadbeef"; 8].join(" "));
        assert_eq!(
            kinds("src/dump.txt", text.as_bytes()),
            vec![FindingKind::HexTable { digits: 64 }]
        );
    }

    #[test]
    fn flags_word_literal_table() {
        let text = format!("[{}]\n", word_literals(16, ", "));
        assert_eq!(
            kinds("src/table.rs", text.as_bytes()),
            vec![FindingKind::HexTable { digits: 128 }]
        );
    }

    #[test]
    fn flags_64_word_literals_as_hex_table() {
        let text = format!("[{}]\n", word_literals(64, ", "));
        assert_eq!(
            kinds("src/table.rs", text.as_bytes()),
            vec![FindingKind::HexTable { digits: 512 }]
        );
    }

    #[test]
    fn decimal_list_is_not_flagged() {
        let items: Vec<String> = (10..30).map(|n| n.to_string()).collect();
        let text = format!("{}\n", items.join(", "));
        assert!(kinds("docs/list.md", text.as_bytes()).is_empty());
    }

    #[test]
    fn decimal_list_with_one_hex_word_is_flagged() {
        let mut items: Vec<String> = (10..30).map(|n| n.to_string()).collect();
        items[5] = "ab".to_owned();
        let text = format!("{}\n", items.join(", "));
        assert_eq!(
            kinds("docs/list.md", text.as_bytes()),
            vec![FindingKind::HexBytes { count: 20 }]
        );
    }

    #[test]
    fn decimal_debug_dump_is_not_flagged() {
        let rows: String = (10..30).map(|n| format!("    {n},\n")).collect();
        let text = format!("[\n{rows}]\n");
        assert!(kinds("src/dump.snap", text.as_bytes()).is_empty());
    }

    #[test]
    fn prefixed_decimal_literals_are_still_flagged() {
        let values: Vec<String> = (0..16).map(|n| format!("0x1{n:X}")).collect();
        let text = format!("[{}]\n", values.join(", "));
        assert_eq!(
            kinds("src/table.rs", text.as_bytes()),
            vec![FindingKind::HexBytes { count: 16 }]
        );
    }

    #[test]
    fn allows_guid_shape() {
        let guid = ["12345678", "1234", "1234", "1234", "123456789abc"].join("-");
        let text = format!("id = {guid}\n");
        assert!(kinds("src/ids.rs", text.as_bytes()).is_empty());
    }

    #[test]
    fn flags_hex_groups_that_are_not_guid_shaped() {
        let groups = ["12345678", "1234", "1234", "1234", "1234567890abcd"].join("-");
        let text = format!("id = {groups}\n");
        assert_eq!(
            kinds("src/ids.rs", text.as_bytes()),
            vec![FindingKind::HexRun { len: 34 }]
        );
    }

    #[test]
    fn flags_32_hex_split_into_groups_of_eight() {
        let key = ["deadbeef"; 4].join("-");
        let text = format!("key = {key}\n");
        assert_eq!(
            kinds("src/key.txt", text.as_bytes()),
            vec![FindingKind::HexRun { len: 32 }]
        );
    }

    #[test]
    fn chain_with_long_group_is_reported_once() {
        let text = format!("key = {}-cafebabe\n", "deadbeef".repeat(5));
        assert_eq!(
            kinds("src/key.txt", text.as_bytes()),
            vec![FindingKind::HexRun { len: 48 }]
        );
    }

    #[test]
    fn allows_cargo_lock_checksum() {
        let sum = "0123456789abcdef".repeat(4);
        let text = format!("[[package]]\nname = \"windows\"\nchecksum = \"{sum}\"\n");
        assert!(kinds("Cargo.lock", text.as_bytes()).is_empty());
    }

    #[test]
    fn flags_checksum_line_outside_cargo_lock() {
        let sum = "0123456789abcdef".repeat(4);
        let text = format!("checksum = \"{sum}\"\n");
        assert_eq!(
            kinds("src/lib.rs", text.as_bytes()),
            vec![FindingKind::HexRun { len: 64 }]
        );
    }

    #[test]
    fn flags_checksum_line_in_nested_cargo_lock() {
        let sum = "0123456789abcdef".repeat(4);
        let text = format!("checksum = \"{sum}\"\n");
        assert_eq!(
            kinds("vendor/Cargo.lock", text.as_bytes()),
            vec![FindingKind::HexRun { len: 64 }]
        );
    }

    #[test]
    fn allows_git_source_revision_in_cargo_lock() {
        let sha = "deadbeef".repeat(5);
        let text = format!("source = \"git+https://example.com/tool.git#{sha}\"\n");
        assert!(kinds("Cargo.lock", text.as_bytes()).is_empty());
    }

    #[test]
    fn allows_pinned_action_sha() {
        let sha = "deadbeef".repeat(5);
        let text = format!("    steps:\n      - uses: actions/checkout@{sha} # v5.0.0\n");
        assert!(kinds(".github/workflows/ci.yml", text.as_bytes()).is_empty());
    }

    #[test]
    fn allows_pinned_action_in_composite_action() {
        let sha = "deadbeef".repeat(5);
        let text = format!("runs:\n  steps:\n    - uses: actions/checkout@{sha}\n");
        assert!(kinds(".github/actions/setup/action.yml", text.as_bytes()).is_empty());
    }

    #[test]
    fn flags_commented_uses_line() {
        let sha = "deadbeef".repeat(5);
        let text = format!("# uses: actions/checkout@{sha}\n");
        assert_eq!(
            kinds(".github/workflows/ci.yml", text.as_bytes()),
            vec![FindingKind::HexRun { len: 40 }]
        );
    }

    #[test]
    fn flags_chained_pinned_sha() {
        let sha = "deadbeef".repeat(5);
        let text = format!("      - uses: actions/checkout@{sha}@{sha}\n");
        assert_eq!(
            kinds(".github/workflows/ci.yml", text.as_bytes()),
            vec![
                FindingKind::HexRun { len: 40 },
                FindingKind::HexRun { len: 40 }
            ]
        );
    }

    #[test]
    fn flags_pinned_sha_outside_workflows() {
        let sha = "deadbeef".repeat(5);
        let text = format!("      - uses: actions/checkout@{sha}\n");
        assert_eq!(
            kinds("docs/notes.md", text.as_bytes()),
            vec![FindingKind::HexRun { len: 40 }]
        );
    }

    #[test]
    fn flags_64_char_base64_run() {
        let blob = "Kq7x".repeat(16);
        let text = format!("const BLOB: &str = \"{blob}\";\n");
        assert_eq!(
            check_file(Path::new("src/blob.rs"), text.as_bytes()),
            vec![Finding {
                path: PathBuf::from("src/blob.rs"),
                line: Some(1),
                kind: FindingKind::Base64Run { len: 64 },
            }]
        );
    }

    #[test]
    fn allows_long_lowercase_identifier() {
        let ident = "zyxw".repeat(16);
        let text = format!("let {ident} = 1;\n");
        assert!(kinds("src/names.rs", text.as_bytes()).is_empty());
    }

    #[test]
    fn handles_bom_prefixed_utf8() {
        let key = "deadbeef".repeat(4);
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(format!("{key}\n").as_bytes());
        assert_eq!(
            check_file(Path::new("src/keys.rs"), &bytes),
            vec![Finding {
                path: PathBuf::from("src/keys.rs"),
                line: Some(1),
                kind: FindingKind::HexRun { len: 32 },
            }]
        );
    }

    #[test]
    fn finding_display_format() {
        let hex = Finding {
            path: PathBuf::from("src").join("keys.rs"),
            line: Some(3),
            kind: FindingKind::HexRun { len: 32 },
        };
        assert_eq!(
            hex.to_string(),
            "src/keys.rs:3: 32 consecutive hex digits (possible key or hash)"
        );
        let whole_file = Finding {
            path: PathBuf::from("a").join("b.xvd"),
            line: None,
            kind: FindingKind::ForbiddenExtension("xvd".to_owned()),
        };
        assert_eq!(
            whole_file.to_string(),
            "a/b.xvd: game or console file extension .xvd"
        );
    }

    #[test]
    fn scan_skips_staged_deletion_and_gitlink() {
        let dir = TempDir::new("scan-deletion-gitlink");
        git(&dir, &["init", "-q"]);
        fs::write(dir.join("keep.txt"), "fine\n").expect("write keep.txt");
        fs::write(dir.join("gone.txt"), "soon deleted\n").expect("write gone.txt");
        git(&dir, &["add", "keep.txt", "gone.txt"]);
        fs::remove_file(dir.join("gone.txt")).expect("delete gone.txt");
        let sha = format!("{}01234567", "0123456789abcdef".repeat(2));
        let spec = format!("160000,{sha},vendor/sub");
        git(
            &dir,
            &["update-index", "--add", "--cacheinfo", spec.as_str()],
        );
        assert_eq!(scan(&dir).expect("scan"), Vec::new());
    }

    #[test]
    fn scan_reports_nested_game_file_and_unicode_name_in_sorted_order() {
        let dir = TempDir::new("scan-nested-unicode");
        git(&dir, &["init", "-q"]);
        fs::create_dir_all(dir.join("a").join("b")).expect("create nested directories");
        fs::write(dir.join("a").join("b").join("c.xvd"), b"").expect("write c.xvd");
        let key = "deadbeef".repeat(4);
        let name = "notes with spaces → arrow.txt";
        fs::write(dir.join(name), format!("key = {key}\n")).expect("write unicode name");
        git(&dir, &["add", name]);
        let shown: Vec<String> = scan(&dir)
            .expect("scan")
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            shown,
            vec![
                "a/b/c.xvd: game or console file extension .xvd".to_owned(),
                "notes with spaces → arrow.txt:1: 32 consecutive hex digits (possible key or hash)"
                    .to_owned(),
            ]
        );
    }

    #[test]
    fn scan_reports_file_over_2_mib_without_reading_it() {
        let dir = TempDir::new("scan-large");
        git(&dir, &["init", "-q"]);
        let bytes = 2 * 1024 * 1024 + 1;
        fs::write(dir.join("data.dat"), vec![0u8; bytes]).expect("write data.dat");
        assert_eq!(
            scan(&dir).expect("scan"),
            vec![Finding {
                path: PathBuf::from("data.dat"),
                line: None,
                kind: FindingKind::LargeFile {
                    bytes: bytes as u64
                },
            }]
        );
    }

    #[cfg(windows)]
    #[test]
    fn scan_reports_symlink_without_following_it() {
        let dir = TempDir::new("scan-symlink");
        git(&dir, &["init", "-q"]);
        fs::write(dir.join("real.txt"), "fine\n").expect("write real.txt");
        std::os::windows::fs::symlink_file("real.txt", dir.join("link.txt"))
            .expect("create symlink");
        assert_eq!(
            scan(&dir).expect("scan"),
            vec![Finding {
                path: PathBuf::from("link.txt"),
                line: None,
                kind: FindingKind::Symlink,
            }]
        );
    }

    #[test]
    fn scan_applies_reviewed_allowlist_entries() {
        let dir = TempDir::new("scan-allow");
        git(&dir, &["init", "-q"]);
        fs::create_dir_all(dir.join("src")).expect("create src");
        fs::create_dir_all(dir.join("xtask")).expect("create xtask");
        let key = "deadbeef".repeat(4);
        fs::write(
            dir.join("src").join("keys.rs"),
            format!("const K: &str = \"{key}\";\n"),
        )
        .expect("write keys.rs");
        fs::write(
            dir.join("xtask").join("policy-allow.txt"),
            "src/keys.rs\thex-run\treviewed test fixture\n",
        )
        .expect("write allowlist");
        assert_eq!(scan(&dir).expect("scan"), Vec::new());
    }

    #[test]
    fn local_a5_artifact_names_are_rejected_at_any_depth() {
        let artifacts = [
            "report.json",
            "report-2026-11-28.json",
            "run-report.json",
            "run-report-2026-11-28.txt",
            "a5-summary.json",
            "a5-summary-2026-11-28.md",
            "emax-boot.json",
            "emax-boot-2026-11-28.log",
            "census.json",
            "census-2026-11-28.json",
            "census-detail.json",
            "census-detail-2026-11-28.jsonl",
        ];
        for name in artifacts {
            assert_eq!(
                kinds(name, b"{}"),
                vec![FindingKind::LocalA5Artifact(name.to_owned())],
                "{name} at the repository root is a local A5 evidence artifact"
            );
            let nested = format!("evidence/2026-11-28/{name}");
            assert_eq!(
                kinds(&nested, b"{}"),
                vec![FindingKind::LocalA5Artifact(name.to_owned())],
                "{nested} is a local A5 evidence artifact"
            );
        }
        assert_eq!(
            kinds("Evidence/Nested/REPORT.JSON", b"{}"),
            vec![FindingKind::LocalA5Artifact("report.json".to_owned())],
            "file names match case-insensitively on Windows"
        );
        for benign in [
            "my-report.json",
            "report.json.bak",
            "summary.json",
            "notes/report.json.md",
            "census.json.md",
            "my-census.json",
            "reports.md",
        ] {
            assert!(
                kinds(benign, b"{}").is_empty(),
                "{benign} is not an A5 evidence artifact name"
            );
        }

        let dir = TempDir::new("a5-artifacts");
        git(&dir, &["init", "-q"]);
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        fs::copy(root.join(".gitignore"), dir.join(".gitignore")).expect("copy .gitignore");
        let forced = [
            "evidence/.emax-summary-2026-11-28.tmp",
            "evidence/2026-11-28/report.json",
            "evidence/report-2026-11-28.json",
            "evidence/run-report.json",
            "evidence/run-report-2026-11-28.txt",
            "evidence/a5-summary-2026-11-28.md",
            "evidence/census-2026-11-28.json",
            "evidence/Nested/EMAX-BOOT.JSON",
        ];
        for path in forced {
            let absolute = dir.join(path);
            fs::create_dir_all(absolute.parent().expect("artifact parent"))
                .expect("create evidence directory");
            fs::write(&absolute, b"{}").expect("write artifact");
            git(&dir, &["add", "-f", path]);
        }
        fs::create_dir_all(dir.join("evidence").join("ignored")).expect("create ignored directory");
        for name in [
            "run-report.json",
            "report-2026-11-28.json",
            "census-detail-2026-11-28.jsonl",
            "emax-boot-2026.log",
            ".emax-summary-9999.tmp",
        ] {
            fs::write(dir.join("evidence").join("ignored").join(name), b"{}")
                .expect("write ignored artifact");
        }
        fs::create_dir_all(dir.join("target").join("a5")).expect("create target directory");
        fs::write(dir.join("target").join("a5").join("a5-summary.json"), b"{}")
            .expect("write synthetic artifact under target");

        let listed = files::tracked_files(&dir).expect("list policy candidates");
        assert!(
            listed.contains(&PathBuf::from("evidence/2026-11-28/report.json")),
            "a force-added artifact stays visible to the policy listing"
        );
        for name in [
            "run-report.json",
            "report-2026-11-28.json",
            "census-detail-2026-11-28.jsonl",
            "emax-boot-2026.log",
            ".emax-summary-9999.tmp",
        ] {
            assert!(
                !listed.contains(&PathBuf::from("evidence").join("ignored").join(name)),
                "the any-depth ignore rules keep untracked {name} out of the listing"
            );
        }
        assert!(
            !listed.contains(&PathBuf::from("target/a5/a5-summary.json")),
            "the target exclusion covers synthetic artifacts"
        );

        let findings = scan(&dir).expect("scan the synthetic repository");
        let flagged: Vec<(PathBuf, FindingKind)> = findings
            .iter()
            .map(|finding| (finding.path.clone(), finding.kind.clone()))
            .collect();
        assert_eq!(
            flagged,
            vec![
                (
                    PathBuf::from("evidence/.emax-summary-2026-11-28.tmp"),
                    FindingKind::LocalA5Artifact(".emax-summary-2026-11-28.tmp".to_owned()),
                ),
                (
                    PathBuf::from("evidence/2026-11-28/report.json"),
                    FindingKind::LocalA5Artifact("report.json".to_owned()),
                ),
                (
                    PathBuf::from("evidence/Nested/EMAX-BOOT.JSON"),
                    FindingKind::LocalA5Artifact("emax-boot.json".to_owned()),
                ),
                (
                    PathBuf::from("evidence/a5-summary-2026-11-28.md"),
                    FindingKind::LocalA5Artifact("a5-summary-2026-11-28.md".to_owned()),
                ),
                (
                    PathBuf::from("evidence/census-2026-11-28.json"),
                    FindingKind::LocalA5Artifact("census-2026-11-28.json".to_owned()),
                ),
                (
                    PathBuf::from("evidence/report-2026-11-28.json"),
                    FindingKind::LocalA5Artifact("report-2026-11-28.json".to_owned()),
                ),
                (
                    PathBuf::from("evidence/run-report-2026-11-28.txt"),
                    FindingKind::LocalA5Artifact("run-report-2026-11-28.txt".to_owned()),
                ),
                (
                    PathBuf::from("evidence/run-report.json"),
                    FindingKind::LocalA5Artifact("run-report.json".to_owned()),
                ),
            ]
        );
    }

    #[test]
    fn flags_a_snapshot_with_a_non_synthetic_dll_name() {
        let text = concat!(
            "---\nsource: crates/emax-launcher/tests/inspect.rs\n---\n",
            "{\n  \"imports\": [\n    {\n      \"dll\": \"orion.dll\",\n",
            "      \"entries\": []\n    }\n  ]\n}\n"
        );
        assert_eq!(
            check_file(
                Path::new("crates/emax-launcher/tests/snapshots/a.snap"),
                text.as_bytes()
            ),
            vec![Finding {
                path: PathBuf::from("crates/emax-launcher/tests/snapshots/a.snap"),
                line: Some(7),
                kind: FindingKind::TitleSnapshotDll,
            }]
        );
    }

    #[test]
    fn allows_snapshots_of_the_synthetic_title_dlls() {
        for dll in [
            "kernelx.dll",
            "xgameruntime.dll",
            "xaudio2_9.dll",
            "emax_synthetic_delay.dll",
            "emax_synthetic_ordinals.dll",
            "KERNELX.DLL",
            "[redacted]",
        ] {
            let text = format!("  \"dll\": \"{dll}\",\n");
            assert!(
                kinds("crates/x/tests/snapshots/a.snap", text.as_bytes()).is_empty(),
                "{dll} is a synthetic test title name"
            );
        }
    }

    #[test]
    fn title_snapshot_rule_reads_only_snap_files() {
        let text = "  \"dll\": \"orion.dll\",\n";
        assert!(kinds("crates/x/tests/inspect.rs", text.as_bytes()).is_empty());
    }

    #[test]
    fn flags_a_utf8_pe_or_elf_image_without_nul_bytes() {
        for bytes in [
            &b"MZ this file is valid UTF-8 and has no NUL bytes"[..],
            &b"\x7fELF this file is valid UTF-8 and has no NUL bytes"[..],
        ] {
            assert_eq!(
                kinds("notes/blob.dat", bytes),
                vec![FindingKind::Binary],
                "{:?} carries executable magic",
                &bytes[..4]
            );
        }
        for text in [&b"an MZ mention in prose\n"[..], &b"ELF is a format\n"[..]] {
            assert_eq!(
                kinds("notes/blob.dat", text),
                Vec::<FindingKind>::new(),
                "{text:?} is text"
            );
        }
    }

    #[test]
    fn flags_interrupted_summary_temp_files() {
        for name in [
            ".emax-summary-1234.tmp",
            "evidence/.emax-summary-run.tmp",
            ".EMAX-SUMMARY-X.TMP",
            ".emax-summary-.tmp",
        ] {
            let expected = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
            assert_eq!(
                kinds(name, b"{}"),
                vec![FindingKind::LocalA5Artifact(expected)],
                "{name} is an interrupted local summary write"
            );
        }
        for benign in [
            ".emax-summary.tmp",
            ".emax-summary-1234.txt",
            "emax-summary.tmp",
        ] {
            assert!(
                kinds(benign, b"{}").is_empty(),
                "{benign} is not an interrupted summary write"
            );
        }
    }

    #[test]
    fn flags_private_launcher_schema_keys_in_json() {
        for (text, key) in [
            ("{\"local_only\": true}\n", "local_only"),
            (
                "{\n  \"local_only\": true,\n  \"schema_version\": 1\n}\n",
                "local_only",
            ),
            (
                "{\"host_diagnostic\": \"emax-host: failed\"}\n",
                "host_diagnostic",
            ),
            (
                "{\"imports\": [{\"dll\": \"title.dll\", \"import\": \"XStart\"}]}\n",
                "imports",
            ),
            (
                "{\n  \"imports\": [\n    {\n      \"dll\": \"title.dll\",\n      \"import\": \"XStart\"\n    }\n  ]\n}\n",
                "imports",
            ),
        ] {
            assert_eq!(
                kinds("evidence/notes.json", text.as_bytes()),
                vec![FindingKind::PrivateSchemaKey(key)],
                "{text:?} carries the private {key} key"
            );
        }
    }

    #[test]
    fn private_schema_keys_are_reported_in_json_with_a_benign_name() {
        assert_eq!(
            kinds("evidence/census-data.jsonl", b"{\"local_only\": true}\n"),
            vec![FindingKind::PrivateSchemaKey("local_only")]
        );
        assert_eq!(
            kinds(
                "evidence/data.json",
                b"{\"imports\": [{\"dll\": \"a.dll\", \"import\": \"B\"}]}\n"
            ),
            vec![FindingKind::PrivateSchemaKey("imports")]
        );
    }

    #[test]
    fn allows_json_without_private_schema_keys() {
        for text in [
            "{\"local_only\": false}\n",
            "{\"imports_count\": 3, \"dll\": \"not-a-row\"}\n",
            "{\"host_diagnostic_notes\": \"none\"}\n",
        ] {
            assert!(
                kinds("evidence/notes.json", text.as_bytes())
                    .into_iter()
                    .all(|kind| !matches!(kind, FindingKind::PrivateSchemaKey(_))),
                "{text:?} is not a private schema key"
            );
        }
    }

    #[test]
    fn flags_four_word_u128_literal_table() {
        let words = ["00112233", "44556677", "8899aabb", "ccddeeff"]
            .iter()
            .map(|word| format!("0x{word}"))
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(
            kinds(
                "src/keys.rs",
                format!("const K: [u32; 4] = [{words}];\n").as_bytes()
            ),
            vec![FindingKind::HexTable { digits: 32 }]
        );
    }

    #[test]
    fn flags_xxd_line_with_offset_column() {
        let groups = [
            "0011", "2233", "4455", "6677", "8899", "aabb", "ccdd", "eeff",
        ]
        .join(" ");
        let text = format!("00000000: {groups}  ..\"3DUfw........\n");
        assert_eq!(
            kinds("src/dump.txt", text.as_bytes()),
            vec![FindingKind::HexTable { digits: 40 }]
        );
    }

    #[test]
    fn short_three_word_table_is_not_flagged() {
        let words = ["00112233", "44556677", "8899aabb"]
            .iter()
            .map(|word| format!("0x{word}"))
            .collect::<Vec<_>>()
            .join(", ");
        assert!(
            kinds(
                "src/keys.rs",
                format!("const K: [u32; 3] = [{words}];\n").as_bytes()
            )
            .is_empty()
        );
    }

    #[test]
    fn three_12_digit_addresses_are_not_flagged() {
        let addresses = ["7FF612340000", "7FF612350000", "7FF612360000"]
            .iter()
            .map(|address| format!("0x{address}"))
            .collect::<Vec<_>>()
            .join(", ");
        assert!(kinds("src/addresses.rs", format!("[{addresses}]\n").as_bytes()).is_empty());
    }

    #[test]
    fn address_ranges_are_not_flagged() {
        let ends = [
            "7FF612340000",
            "7FF612350000",
            "7FF612360000",
            "7FF612370000",
        ]
        .iter()
        .map(|address| format!("0x{address}"))
        .collect::<Vec<_>>()
        .join(" - ");
        assert!(kinds("src/ranges.rs", format!("ranges = [{ends}]\n").as_bytes()).is_empty());
    }

    #[test]
    fn flags_u32_suffixed_literal_table() {
        let words = ["00112233", "44556677", "8899aabb", "ccddeeff"]
            .iter()
            .map(|word| format!("0x{word}u32"))
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(
            kinds(
                "src/keys.rs",
                format!("const K: [u32; 4] = [{words}];\n").as_bytes()
            ),
            vec![FindingKind::HexTable { digits: 32 }]
        );
    }

    #[test]
    fn flags_u8_underscore_suffixed_byte_table() {
        let bytes: Vec<String> = (0u8..16)
            .map(|index| format!("0x{:02X}_u8", index * 17))
            .collect();
        assert_eq!(
            kinds(
                "src/table.rs",
                format!("[{}]\n", bytes.join(", ")).as_bytes()
            ),
            vec![FindingKind::HexBytes { count: 16 }]
        );
    }

    #[test]
    fn scan_of_large_table_is_fast() {
        let row = format!("[{}],\n", byte_list(16, ", ", "0x"));
        let text = row.repeat(15_000);
        let started = Instant::now();
        let findings = check_file(Path::new("src/table.rs"), text.as_bytes());
        let elapsed = started.elapsed();
        assert_eq!(findings.len(), 15_000);
        assert!(elapsed < Duration::from_secs(2), "scan took {elapsed:?}");
        eprintln!("large table scan: {elapsed:?}");
    }

    #[test]
    fn flags_probe_shaders_named_in_another_manifest() {
        assert_eq!(
            kinds(
                "crates/emax-other/Cargo.toml",
                b"[features]\nprobe-shaders = []\n"
            ),
            vec![FindingKind::ProbeShadersEnabled]
        );
    }

    #[test]
    fn flags_probe_shaders_in_emax_gpu_default_features() {
        assert_eq!(
            kinds(
                "crates/emax-gpu/Cargo.toml",
                b"[features]\ndefault = [\n    \"probe-shaders\",\n]\n"
            ),
            vec![FindingKind::ProbeShadersEnabled]
        );
    }

    #[test]
    fn allows_probe_shaders_definition_in_emax_gpu_outside_default() {
        assert!(kinds(
            "crates/emax-gpu/Cargo.toml",
            b"[features]\ndefault = []\nprobe-shaders = [\"windows/Win32_Graphics_Direct3D_Dxc\"]\n"
        )
        .is_empty());
    }

    #[test]
    fn allows_manifests_without_the_probe_feature() {
        assert!(
            kinds(
                "crates/emax-other/Cargo.toml",
                b"[features]\ndefault = []\n"
            )
            .is_empty()
        );
        assert!(kinds("docs/notes.md", b"probe-shaders is an example feature\n").is_empty());
    }

    #[test]
    fn flags_unfiltered_run_ignored_in_workflow() {
        let text = "      - run: cargo nextest run --workspace --run-ignored only --no-fail-fast\n";
        assert_eq!(
            check_file(Path::new(".github/workflows/gpu-amd.yml"), text.as_bytes()),
            vec![Finding {
                path: PathBuf::from(".github/workflows/gpu-amd.yml"),
                line: Some(1),
                kind: FindingKind::UnfilteredRunIgnored,
            }]
        );
    }

    #[test]
    fn allows_filtered_run_ignored_in_workflow() {
        let text = format!("      - run: |\n          {GAME_CMD}\n");
        assert!(kinds(".github/workflows/gpu-amd.yml", text.as_bytes()).is_empty());
    }

    #[test]
    fn unfiltered_run_ignored_outside_workflows_is_not_flagged() {
        let text = "cargo nextest run --run-ignored only\n";
        assert!(kinds("docs/notes.md", text.as_bytes()).is_empty());
    }

    #[test]
    fn flags_a_yaml_workflow_run_ignored_without_a_filter() {
        let text = "      - run: cargo nextest run --workspace --run-ignored only\n";
        assert_eq!(
            check_file(Path::new(".github/workflows/gpu.yaml"), text.as_bytes()),
            vec![Finding {
                path: PathBuf::from(".github/workflows/gpu.yaml"),
                line: Some(1),
                kind: FindingKind::UnfilteredRunIgnored,
            }]
        );
    }

    #[test]
    fn allows_a_filtered_yaml_workflow() {
        let text = format!("      - run: {TITLE_CMD}\n");
        assert!(kinds(".github/workflows/test-title.yaml", text.as_bytes()).is_empty());
    }

    #[test]
    fn flags_a_run_ignored_filter_that_selects_everything() {
        for expression in ["'all()'", "\"all()\"", "'not (package(emax-shader))'"] {
            let text =
                format!("      - run: cargo nextest run --run-ignored only -E {expression}\n");
            assert_eq!(
                check_file(Path::new(".github/workflows/gpu-amd.yml"), text.as_bytes()),
                vec![Finding {
                    path: PathBuf::from(".github/workflows/gpu-amd.yml"),
                    line: Some(1),
                    kind: FindingKind::UnfilteredRunIgnored,
                }],
                "{expression} is not a test_title or game_data_ selection"
            );
        }
    }

    #[test]
    fn flags_run_ignored_filters_with_alternation() {
        for expression in ["'test(/game_data_|.)'", "'test(/test_title|slow/)'"] {
            let text =
                format!("      - run: cargo nextest run --run-ignored only -E {expression}\n");
            assert_eq!(
                kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![FindingKind::UnfilteredRunIgnored],
                "{expression} names a marker but its alternation selects every test"
            );
        }
    }

    #[test]
    fn flags_run_ignored_filters_with_wildcards() {
        for expression in [
            "'test(/test_title?/)'",
            "'test(/test.title/)'",
            "'test(/game_data_.*/)'",
            "'test(/(test_title|game_data_)/)'",
        ] {
            let text =
                format!("      - run: cargo nextest run --run-ignored only -E {expression}\n");
            assert_eq!(
                kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![FindingKind::UnfilteredRunIgnored],
                "{expression} adds a construct that widens the marker"
            );
        }
    }

    #[test]
    fn flags_run_ignored_filters_in_nextest_exact_and_substring_forms() {
        for expression in [
            "'test(=test_title)'",
            "'test(test_title)'",
            "'test(~test_title)'",
        ] {
            let text =
                format!("      - run: cargo nextest run --run-ignored only -E {expression}\n");
            assert_eq!(
                kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![FindingKind::UnfilteredRunIgnored],
                "{expression} is nextest's exact or substring form, not the accepted regex form"
            );
        }
    }

    #[test]
    fn flags_a_non_marker_filterset_or_attached_filter_alone() {
        for option in ["--filterset 'all()'", "-Eall()"] {
            let text =
                format!("      - run: cargo nextest run --workspace --run-ignored only {option}\n");
            assert_eq!(
                unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![1],
                "{option} alone selects tests outside the marker"
            );
        }
    }

    #[test]
    fn allows_only_the_exact_hosted_ignored_commands() {
        for command in ALLOWED_IGNORED_COMMANDS {
            let text = format!("      - run: |\n          {command}\n");
            assert!(
                kinds(".github/workflows/gpu-amd.yml", text.as_bytes()).is_empty(),
                "{command} is the exact hosted command"
            );
        }
        let text =
            "          cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)'\n";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::UnfilteredRunIgnored],
            "a marker filter outside the exact hosted command is fail-closed"
        );
    }

    #[test]
    fn flags_run_ignored_all_even_with_a_test_title_filter() {
        for expression in ["'test(/test_title/)'", "'test(/game_data_/)'"] {
            let text = format!(
                "      - run: cargo nextest run --workspace --run-ignored all -E {expression}\n"
            );
            assert_eq!(
                check_file(Path::new(".github/workflows/gpu-amd.yml"), text.as_bytes()),
                vec![Finding {
                    path: PathBuf::from(".github/workflows/gpu-amd.yml"),
                    line: Some(1),
                    kind: FindingKind::UnfilteredRunIgnored,
                }],
                "{expression} cannot make --run-ignored all safe"
            );
        }
    }

    #[test]
    fn flags_a_negated_run_ignored_filter() {
        for expression in [
            "'not (test(/test_title/))'",
            "'not(test(/test_title/))'",
            "'not (test(/game_data_/))'",
        ] {
            let text = format!(
                "          cargo nextest run --workspace --run-ignored only -E {expression}\n"
            );
            assert_eq!(
                kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![FindingKind::UnfilteredRunIgnored],
                "{expression} selects the complement"
            );
        }
    }

    #[test]
    fn ignores_a_commented_run_ignored_mention() {
        let text = "\
on:
  push:
jobs:
  hosted:
    runs-on: windows-latest
    steps:
      # Never use --run-ignored all on the hosted runner.
      - run: cargo nextest run --workspace
";
        assert!(kinds(".github/workflows/ci.yml", text.as_bytes()).is_empty());
    }

    #[test]
    fn flags_an_ignored_flag_in_an_env_value() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  test:
    runs-on: windows-latest
    env:
      NT_FLAGS: \"--run-ignored all\"
    steps:
      - run: cargo nextest run $env:NT_FLAGS
";
        assert_eq!(
            kinds(".github/workflows/ci.yml", text.as_bytes()),
            vec![FindingKind::UnfilteredRunIgnored],
            "the flag is a workflow value, not an allowlisted command"
        );
    }

    #[test]
    fn flags_an_ignored_flag_in_a_matrix_value() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  test:
    runs-on: windows-latest
    strategy:
      matrix:
        flags: [\"--run-ignored all\"]
    steps:
      - run: cargo nextest run ${{ matrix.flags }}
";
        assert_eq!(
            kinds(".github/workflows/ci.yml", text.as_bytes()),
            vec![FindingKind::UnfilteredRunIgnored],
            "the matrix value is not an allowlisted command"
        );
    }

    #[test]
    fn flags_a_vars_runs_on_as_self_hosted() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  gpu:
    runs-on: ${{ vars.GPU_RUNNER }}
    if: github.repository == 'negexx/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/upload-artifact@v4
";
        assert!(
            kinds(".github/workflows/gpu.yml", text.as_bytes()).contains(
                &FindingKind::SelfHostedGuardrail("uploads artifacts".to_owned())
            )
        );
    }

    #[test]
    fn flags_a_group_runs_on_as_self_hosted() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  gpu:
    runs-on:
      group: gpu-pool
    if: github.repository == 'negexx/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/upload-artifact@v4
";
        assert!(
            kinds(".github/workflows/gpu.yml", text.as_bytes()).contains(
                &FindingKind::SelfHostedGuardrail("uploads artifacts".to_owned())
            )
        );
    }

    #[test]
    fn flags_upload_pages_artifact_on_self_hosted() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  gpu:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'negexx/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/upload-pages-artifact@v3
";
        assert!(
            kinds(".github/workflows/gpu.yml", text.as_bytes()).contains(
                &FindingKind::SelfHostedGuardrail("uploads artifacts".to_owned())
            )
        );
    }

    #[test]
    fn flags_a_quoted_runs_on_key() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  gpu:
    \"runs-on\": ${{ vars.GPU }}
    if: github.repository == 'negexx/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/upload-artifact@v4
";
        assert!(
            kinds(".github/workflows/gpu.yml", text.as_bytes()).contains(
                &FindingKind::SelfHostedGuardrail("uploads artifacts".to_owned())
            )
        );
    }

    #[test]
    fn flags_a_runs_on_key_with_space_before_colon() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  gpu:
    runs-on : ${{ vars.GPU }}
    if: github.repository == 'negexx/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/upload-artifact@v4
";
        assert!(
            kinds(".github/workflows/gpu.yml", text.as_bytes()).contains(
                &FindingKind::SelfHostedGuardrail("uploads artifacts".to_owned())
            )
        );
    }

    #[test]
    fn flags_a_flow_style_runs_on_with_a_variable() {
        let text = "\
on:
  push:
    branches: [main]
jobs: {gpu: {runs-on: ${{ vars.X }}, steps: [{uses: actions/upload-artifact@v4}]}}
";
        assert!(
            kinds(".github/workflows/gpu.yml", text.as_bytes()).contains(
                &FindingKind::SelfHostedGuardrail("uploads artifacts".to_owned())
            )
        );
    }

    #[test]
    fn flags_a_block_list_runs_on_as_self_hosted() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  gpu:
    runs-on:
      - self-hosted
      - windows
    if: github.repository == 'negexx/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/upload-artifact@v4
";
        assert!(
            kinds(".github/workflows/gpu.yml", text.as_bytes()).contains(
                &FindingKind::SelfHostedGuardrail("uploads artifacts".to_owned())
            )
        );
    }

    #[test]
    fn flags_a_mixed_hosted_and_variable_list_as_self_hosted() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  gpu:
    runs-on: [windows-latest, ${{ matrix.x }}]
    if: github.repository == 'negexx/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/upload-artifact@v4
";
        assert!(
            kinds(".github/workflows/gpu.yml", text.as_bytes()).contains(
                &FindingKind::SelfHostedGuardrail("uploads artifacts".to_owned())
            )
        );
    }

    #[test]
    fn runs_on_key_values_reads_every_shape() {
        for (line, expected) in [
            (
                "runs-on: windows-latest",
                vec![Some("windows-latest".to_owned())],
            ),
            (
                "\"runs-on\": windows-latest",
                vec![Some("windows-latest".to_owned())],
            ),
            (
                "'runs-on' : windows-latest",
                vec![Some("windows-latest".to_owned())],
            ),
            (
                "RUNS-ON: windows-latest",
                vec![Some("windows-latest".to_owned())],
            ),
            (
                "runs-on: windows-latest # comment",
                vec![Some("windows-latest".to_owned())],
            ),
            (
                "runs-on: ${{ fromJSON('[\"a\",\"b\"]') }}",
                vec![Some("${{ fromJSON('[\"a\",\"b\"]') }}".to_owned())],
            ),
            (
                "jobs: {a: {runs-on: [windows-latest, ubuntu-latest], steps: []}}",
                vec![Some("[windows-latest, ubuntu-latest]".to_owned())],
            ),
            (
                "{runs-on: {group: gpu, labels: [x]}, steps: []}",
                vec![Some("{group: gpu, labels: [x]}".to_owned())],
            ),
            ("runs-on:", vec![None]),
            (
                "runs-on: windows-latest, foo",
                vec![Some("windows-latest, foo".to_owned())],
            ),
            ("runs-on windows-latest", vec![None]),
        ] {
            assert_eq!(runs_on_key_values(line), expected, "line: {line:?}");
        }
    }

    #[test]
    fn a_block_scalar_runs_on_with_a_comma_is_self_hosted() {
        assert!(workflow_may_be_self_hosted(&[
            "jobs:",
            "  gpu:",
            "    runs-on: windows-latest, foo",
        ]));
    }

    #[test]
    fn hosted_runs_on_shapes_are_not_self_hosted() {
        for lines in [
            &["jobs:", "  gpu:", "    'runs-on': windows-latest"][..],
            &["jobs:", "  gpu:", "    RUNS-ON: windows-latest"][..],
            &["jobs: {a: {runs-on: [windows-latest, ubuntu-latest], steps: []}}"][..],
            &["jobs:", "  gpu:", "    runs-on: windows-latest # comment"][..],
        ] {
            assert!(
                !workflow_may_be_self_hosted(lines),
                "{lines:?} must be hosted"
            );
        }
    }

    #[test]
    fn hosted_runner_labels_are_exact_github_images() {
        for label in [
            "windows-latest",
            "ubuntu-24.04",
            "ubuntu-24.04-arm",
            "macos-15",
            "macos-14-xlarge",
            "Windows-2025",
        ] {
            assert!(is_hosted_runner_label(label), "{label} is a hosted label");
        }
        for label in [
            "windows-rdna2",
            "windows-gpu-box",
            "ubuntu-",
            "windows-latest-gpu",
            "macos-15-arm-gpu",
            "ubuntu-24.04.1.2",
        ] {
            assert!(
                !is_hosted_runner_label(label),
                "{label} must fail closed as self-hosted"
            );
        }
    }

    #[test]
    fn flags_a_flow_style_runs_on_with_a_custom_label() {
        let text = "\
on:
  push:
    branches: [main]
jobs: {gpu: {runs-on: windows-gpu, steps: [{uses: actions/upload-artifact@v4}]}}
";
        assert!(
            kinds(".github/workflows/gpu.yml", text.as_bytes()).contains(
                &FindingKind::SelfHostedGuardrail("uploads artifacts".to_owned())
            )
        );
    }

    #[test]
    fn allows_a_hosted_flow_style_job_without_flags() {
        let text = "\
on:
  push:
    branches: [main]
jobs: {gpu: {runs-on: windows-latest, steps: []}}
";
        assert!(kinds(".github/workflows/gpu.yml", text.as_bytes()).is_empty());
    }

    #[test]
    fn allows_a_plain_hosted_windows_job_with_no_flags() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  test:
    runs-on: windows-latest
    steps:
      - run: cargo test
";
        assert!(kinds(".github/workflows/ci.yml", text.as_bytes()).is_empty());
    }

    #[test]
    fn a_double_quoted_scalar_keeps_an_escaped_quote_before_a_hash() {
        let text = "      - run: \"echo \\\" #tag\\\" && cargo nextest run --workspace --run-ignored all\"\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/ci.yml", text.as_bytes()),
            vec![1],
            "the escaped quote is scalar content, so the shell runs --run-ignored all"
        );
    }

    #[test]
    fn a_single_quoted_scalar_keeps_a_doubled_quote_before_a_hash() {
        let text =
            "      - run: 'echo '' #tag'' && cargo nextest run --workspace --run-ignored all'\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/ci.yml", text.as_bytes()),
            vec![1],
            "a doubled quote is scalar content, so the shell runs --run-ignored all"
        );
    }

    #[test]
    fn allows_a_filtered_run_ignored_in_a_folded_run_block() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --profile ci --run-ignored only
          -E 'test(/test_title/)' --no-tests=fail
";
        assert!(
            kinds(".github/workflows/test-title.yml", text.as_bytes()).is_empty(),
            "the folded lines join into the exact hosted command"
        );
    }

    #[test]
    fn flags_a_folded_same_indent_marker_that_escapes_the_join() {
        for marker in ['\\', '`'] {
            let text = format!(
                "\
      - run: >-
          cargo nextest run --workspace --run-ignored only {marker}
          -E 'test(/test_title/)'
"
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
                vec![2],
                "YAML folds to {marker:?} plus a space, so the shell sees an escaped space and \
                 `-E` is a positional test-name filter, not an option"
            );
        }
    }

    #[test]
    fn allows_a_filtered_run_ignored_after_a_more_indented_backslash() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --profile ci --run-ignored only \\
            -E 'test(/test_title/)' --no-tests=fail
";
        assert!(
            kinds(".github/workflows/test-title.yml", text.as_bytes()).is_empty(),
            "YAML preserves the break before a more-indented line, so the shell joins the exact \
             hosted command and `-E` is an option"
        );
    }

    #[test]
    fn allows_a_filtered_run_ignored_in_a_literal_run_block() {
        for continuation in ['\\', '`'] {
            let text = format!(
                "\
      - run: |
          cargo nextest run --workspace --profile ci --run-ignored only {continuation}
            -E 'test(/test_title/)' --no-tests=fail
"
            );
            assert!(
                kinds(".github/workflows/test-title.yml", text.as_bytes()).is_empty(),
                "a literal block continued with {continuation:?} joins the exact hosted command"
            );
        }
    }

    #[test]
    fn allows_a_filtered_run_ignored_nested_in_an_if_in_a_literal_run_block() {
        let text = "\
      - run: |
          if [ -n \"$CI\" ]; then
            cargo nextest run --workspace --profile ci --run-ignored only \\
              -E 'test(/test_title/)' --no-tests=fail
          fi
";
        assert!(
            kinds(".github/workflows/test-title.yml", text.as_bytes()).is_empty(),
            "the continuation joins the nested command to the exact hosted command"
        );
    }

    #[test]
    fn a_hash_inside_a_literal_run_block_is_not_a_yaml_comment() {
        let text = "\
      - run: |
          echo \"build #1\"
          cargo nextest run --workspace -E 'test(/test_title/)' --no-run
          cargo nextest run --workspace --run-ignored only
";
        assert_eq!(
            check_file(
                Path::new(".github/workflows/test-title.yml"),
                text.as_bytes()
            ),
            vec![Finding {
                path: PathBuf::from(".github/workflows/test-title.yml"),
                line: Some(4),
                kind: FindingKind::UnfilteredRunIgnored,
            }],
            "the # is command text, so the third command has no filter"
        );
    }

    #[test]
    fn flags_a_later_run_ignored_command_in_a_literal_run_block() {
        let text = "\
      - run: |
          cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' ; cargo nextest run --workspace --run-ignored all
";
        assert_eq!(
            check_file(
                Path::new(".github/workflows/test-title.yml"),
                text.as_bytes()
            ),
            vec![Finding {
                path: PathBuf::from(".github/workflows/test-title.yml"),
                line: Some(2),
                kind: FindingKind::UnfilteredRunIgnored,
            }],
            "the second command on the literal line has no filter of its own"
        );
    }

    #[test]
    fn flags_a_second_unfiltered_run_ignored_in_the_same_run_block() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only
          -E 'test(/test_title/)'
          cargo nextest run --workspace --run-ignored all
";
        assert_eq!(
            check_file(
                Path::new(".github/workflows/test-title.yml"),
                text.as_bytes()
            ),
            vec![
                Finding {
                    path: PathBuf::from(".github/workflows/test-title.yml"),
                    line: Some(2),
                    kind: FindingKind::UnfilteredRunIgnored,
                },
                Finding {
                    path: PathBuf::from(".github/workflows/test-title.yml"),
                    line: Some(4),
                    kind: FindingKind::UnfilteredRunIgnored,
                },
            ],
            "a filtered command does not license an unfiltered one after it"
        );
    }

    #[test]
    fn flags_run_ignored_equals_all_after_a_filtered_command() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only
          -E 'test(/test_title/)'
          cargo nextest run --workspace --run-ignored=all
";
        assert_eq!(
            check_file(
                Path::new(".github/workflows/test-title.yml"),
                text.as_bytes()
            ),
            vec![
                Finding {
                    path: PathBuf::from(".github/workflows/test-title.yml"),
                    line: Some(2),
                    kind: FindingKind::UnfilteredRunIgnored,
                },
                Finding {
                    path: PathBuf::from(".github/workflows/test-title.yml"),
                    line: Some(4),
                    kind: FindingKind::UnfilteredRunIgnored,
                },
            ],
            "the =all form must be read like the separated form"
        );
    }

    #[test]
    fn flags_a_second_unfiltered_run_ignored_in_a_literal_run_block() {
        let text = "\
      - run: |
          cargo nextest run --workspace --run-ignored only \\
            -E 'test(/test_title/)'
          cargo nextest run --workspace --run-ignored all
";
        assert_eq!(
            check_file(
                Path::new(".github/workflows/test-title.yml"),
                text.as_bytes()
            ),
            vec![
                Finding {
                    path: PathBuf::from(".github/workflows/test-title.yml"),
                    line: Some(2),
                    kind: FindingKind::UnfilteredRunIgnored,
                },
                Finding {
                    path: PathBuf::from(".github/workflows/test-title.yml"),
                    line: Some(4),
                    kind: FindingKind::UnfilteredRunIgnored,
                },
            ],
            "the filtered command is not exact, and the command without the filter is flagged"
        );
    }

    #[test]
    fn flags_an_unfiltered_command_before_a_filtered_one_in_a_literal_run_block() {
        let text = "\
      - run: |
          cargo nextest run --workspace --run-ignored only
          cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)'
";
        assert_eq!(
            check_file(
                Path::new(".github/workflows/test-title.yml"),
                text.as_bytes()
            ),
            vec![
                Finding {
                    path: PathBuf::from(".github/workflows/test-title.yml"),
                    line: Some(2),
                    kind: FindingKind::UnfilteredRunIgnored,
                },
                Finding {
                    path: PathBuf::from(".github/workflows/test-title.yml"),
                    line: Some(3),
                    kind: FindingKind::UnfilteredRunIgnored,
                },
            ],
            "the first is unfiltered and the second is outside the exact allowlist"
        );
    }

    #[test]
    fn flags_an_ignored_command_that_borrows_a_filter_from_an_earlier_literal_command() {
        let text = "\
      - run: |
          cargo nextest run --workspace -E 'test(/test_title/)' --no-run
          cargo nextest run --workspace --run-ignored only
";
        assert_eq!(
            check_file(
                Path::new(".github/workflows/test-title.yml"),
                text.as_bytes()
            ),
            vec![Finding {
                path: PathBuf::from(".github/workflows/test-title.yml"),
                line: Some(3),
                kind: FindingKind::UnfilteredRunIgnored,
            }],
            "the -E on the first command must not license the ignored run"
        );
    }

    #[test]
    fn flags_an_ignored_command_that_borrows_a_filter_across_a_folded_separator() {
        let text = "\
      - run: >-
          cargo nextest run --workspace -E 'test(/test_title/)' ; cargo nextest run --workspace --run-ignored only
";
        assert_eq!(
            check_file(
                Path::new(".github/workflows/test-title.yml"),
                text.as_bytes()
            ),
            vec![Finding {
                path: PathBuf::from(".github/workflows/test-title.yml"),
                line: Some(2),
                kind: FindingKind::UnfilteredRunIgnored,
            }],
            "the -E before the semicolon must not license the ignored run"
        );
    }

    #[test]
    fn flags_a_later_run_ignored_only_command_in_a_folded_run_block() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' ; cargo nextest run --workspace --run-ignored only
";
        assert_eq!(
            check_file(
                Path::new(".github/workflows/test-title.yml"),
                text.as_bytes()
            ),
            vec![Finding {
                path: PathBuf::from(".github/workflows/test-title.yml"),
                line: Some(2),
                kind: FindingKind::UnfilteredRunIgnored,
            }],
            "the -E before the semicolon must not license the later only mode"
        );
    }

    #[test]
    fn flags_a_command_after_a_folded_paragraph_break() {
        let text = "\
      - run: >-
          cargo nextest run --workspace -E 'test(/test_title/)' --no-run

          cargo nextest run --workspace --run-ignored only
";
        assert_eq!(
            check_file(
                Path::new(".github/workflows/test-title.yml"),
                text.as_bytes()
            ),
            vec![Finding {
                path: PathBuf::from(".github/workflows/test-title.yml"),
                line: Some(4),
                kind: FindingKind::UnfilteredRunIgnored,
            }],
            "a blank line in a folded block is a shell newline, so the -E above must not license it"
        );
    }

    #[test]
    fn flags_a_filtered_ignored_run_in_a_compound_command() {
        for text in [
            "      - run: cargo fmt --check && cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)'\n",
            "      - run: >-\n          cargo fmt --check ; cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)'\n",
        ] {
            assert!(
                !unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes())
                    .is_empty(),
                "a compound command is not the exact hosted command: {text:?}"
            );
        }
    }

    #[test]
    fn flags_filtered_ignored_commands_that_are_not_the_exact_hosted_command() {
        for command in [
            "cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)'",
            "cargo nextest run --workspace --run-ignored=only -E 'test(/test_title/)'",
            "cargo nextest run --workspace --run-ignored ignored-only -E 'test(/test_title/)'",
            "cargo nextest run --workspace --run-ignored only -rE 'test(/test_title/)'",
        ] {
            let text = format!("          {command}\n");
            assert_eq!(
                kinds(".github/workflows/test-title.yml", text.as_bytes()),
                vec![FindingKind::UnfilteredRunIgnored],
                "{command:?} is not one of the exact hosted commands"
            );
        }
    }

    #[test]
    fn flags_repeated_filters_that_union_in_a_non_marker_selection() {
        for filters in [
            "-E 'test(/test_title/)' -E 'all()'",
            "-E 'test(/test_title/)' -E 'test(/not_a_selected_marker/)'",
            "-E 'test(/test_title/)' --filterset 'all()'",
            "-E 'test(/test_title/)' --filterset=all()",
            "-E 'test(/test_title/)' -Eall()",
            "-E 'test(/test_title/)' -rE 'all()'",
            "-E 'test(/test_title/)' -rEall()",
        ] {
            let text = format!(
                "      - run: cargo nextest run --workspace --run-ignored only {filters}\n"
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
                vec![1],
                "{filters} adds a filter that selects tests outside the marker"
            );
        }
    }

    #[test]
    fn flags_repeated_marker_filters_that_are_not_the_exact_hosted_command() {
        let text = "      - run: cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --filterset 'test(/game_data_/)'\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
            vec![1],
            "a repeated marker filter outside the exact hosted command is fail-closed"
        );
    }

    #[test]
    fn flags_positive_filtersets_that_are_not_the_exact_hosted_command() {
        for option in [
            "--filterset 'test(/test_title/)'",
            "--filterset='test(/test_title/)'",
        ] {
            let text =
                format!("          cargo nextest run --workspace --run-ignored only {option}\n");
            assert_eq!(
                kinds(".github/workflows/test-title.yml", text.as_bytes()),
                vec![FindingKind::UnfilteredRunIgnored],
                "{option} is not one of the exact hosted commands"
            );
        }
    }

    #[test]
    fn a_yaml_quoted_scalar_is_split_into_shell_commands() {
        let text = "      - run: \"cargo nextest run --workspace -E 'test(/test_title/)' ; cargo nextest run --workspace --run-ignored only\"\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
            vec![1],
            "the -E belongs to the command before the semicolon, not the ignored one"
        );
    }

    #[test]
    fn a_literal_block_keeps_shell_quotes_on_its_command() {
        for command in [
            "'cargo.exe' nextest run --workspace --run-ignored only '--no-tests=fail'",
            "'/opt/my tools/cargo' nextest run --workspace --run-ignored only -E 'all()'",
        ] {
            let text = format!("      - run: |\n          {command}\n");
            assert_eq!(
                unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![2],
                "a literal block keeps its shell quotes, so {command:?} is an unfiltered run"
            );
        }
    }

    #[test]
    fn a_folded_block_keeps_shell_quotes_on_its_command() {
        for command in [
            "'cargo.exe' nextest run --workspace --run-ignored only '--no-tests=fail'",
            "'/opt/my tools/cargo' nextest run --workspace --run-ignored only -E 'all()'",
        ] {
            let text = format!("      - run: >-\n          {command}\n");
            assert_eq!(
                unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![2],
                "a folded block keeps its shell quotes, so {command:?} is an unfiltered run"
            );
        }
    }

    #[test]
    fn a_quoted_dash_e_inside_a_test_argument_is_not_a_filter() {
        let text = "      - run: cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' -- --skip 'name -E other'\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
            vec![1],
            "the command is not one of the exact hosted commands"
        );
    }

    #[test]
    fn flags_ignored_alias_without_a_filter() {
        let text = "      - run: cargo nextest run --workspace --ignored\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "--ignored is --run-ignored only"
        );
    }

    #[test]
    fn flags_ignored_alias_outside_the_exact_hosted_command() {
        let text = "      - run: cargo nextest run --workspace --ignored -E 'test(/test_title/)'\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
            vec![1],
            "the only-mode alias outside the exact hosted command is fail-closed"
        );
    }

    #[test]
    fn flags_include_ignored_alias_with_a_marker_filter() {
        let text = "      - run: cargo nextest run --workspace --include-ignored -E 'test(/test_title/)'\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "--include-ignored is --run-ignored all, which no filter makes safe"
        );
    }

    #[test]
    fn flags_include_ignored_alias_without_a_filter() {
        let text = "      - run: cargo nextest run --workspace --include-ignored\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1]
        );
    }

    #[test]
    fn flags_a_later_run_ignored_command_on_the_same_line() {
        for separator in [";", "&&", "||"] {
            let text = format!(
                "      - run: cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' {separator} cargo nextest run --workspace --run-ignored all\n"
            );
            assert_eq!(
                check_file(
                    Path::new(".github/workflows/test-title.yml"),
                    text.as_bytes()
                ),
                vec![Finding {
                    path: PathBuf::from(".github/workflows/test-title.yml"),
                    line: Some(1),
                    kind: FindingKind::UnfilteredRunIgnored,
                }],
                "the command after {separator} has no filter of its own"
            );
        }
    }

    fn unfiltered_findings(path: &str, bytes: &[u8]) -> Vec<usize> {
        check_file(Path::new(path), bytes)
            .into_iter()
            .filter(|finding| finding.kind == FindingKind::UnfilteredRunIgnored)
            .map(|finding| finding.line.expect("workflow findings carry a line"))
            .collect()
    }

    #[test]
    fn a_run_ignored_finding_falls_back_to_the_block_header() {
        let with_header = RunBlock {
            text: String::new(),
            lines: Vec::new(),
            covered: 3..4,
            scalar: ScalarStyle::ShellText,
            header: Some(3),
        };
        assert_eq!(
            run_ignored_finding_line(&with_header, 0),
            4,
            "a missing span falls back to the header line"
        );
        let first_line = RunBlock {
            text: String::new(),
            lines: Vec::new(),
            covered: 5..6,
            scalar: ScalarStyle::ShellText,
            header: None,
        };
        assert_eq!(
            run_ignored_finding_line(&first_line, 0),
            6,
            "without a header the fallback is the block's first line"
        );
    }

    #[test]
    fn a_shell_comment_does_not_filter_a_literal_run_block() {
        let text = "\
      - run: |
          cargo nextest run --workspace --run-ignored only # -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2],
            "the shell ignores the comment, so the command has no filter"
        );
    }

    #[test]
    fn a_shell_comment_does_not_filter_a_folded_run_block() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only # -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2],
            "a folded block's shell comment cannot supply the filter"
        );
    }

    #[test]
    fn a_shell_comment_line_does_not_filter_a_literal_run_block() {
        let text = "\
      - run: |
          cargo nextest run --workspace --run-ignored only \\
            # -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2],
            "the continued command has no filter, only a comment that looks like one"
        );
    }

    #[test]
    fn a_commented_continuation_ends_a_literal_command() {
        for continuation in ['\\', '`'] {
            let text = format!(
                "\
      - run: |
          cargo nextest run --workspace --run-ignored only {continuation}
            # -E 'test(/test_title/)'
          cargo nextest run --workspace -E 'test(/test_title/)'
"
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![2],
                "a {continuation:?} joins the comment line, which ends the command; the -E below is a new command"
            );
        }
    }

    #[test]
    fn a_continuation_marker_inside_a_shell_comment_ends_a_literal_command() {
        for marker in ['\\', '`'] {
            let text = format!(
                "\
      - run: |
          cargo nextest run --workspace --run-ignored only # trailing {marker}
            -E 'test(/test_title/)'
"
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![2],
                "a {marker:?} inside a shell comment is comment text, so the command ends at the newline"
            );
        }
    }

    #[test]
    fn continuation_markers_follow_escape_parity() {
        for marker in ['\\', '`'] {
            let even = format!(
                "\
      - run: |
          cargo nextest run --workspace --run-ignored only {marker}{marker}
            -E 'test(/test_title/)'
"
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/gpu-amd.yml", even.as_bytes()),
                vec![2],
                "the first {marker:?} escapes the second, so the command ends at the newline"
            );
            let odd = format!(
                "\
      - run: |
          cargo nextest run --workspace --run-ignored only {marker}{marker}{marker}
            -E 'test(/test_title/)'
"
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/gpu-amd.yml", odd.as_bytes()),
                vec![2],
                "the -E continues the command, but the command is not one of the exact hosted commands"
            );
        }
    }

    #[test]
    fn a_continuation_marker_before_trailing_space_or_a_comment_ends_the_command() {
        for marker in ['\\', '`'] {
            for tail in [format!("{marker}   "), format!("{marker} # note")] {
                let text = format!(
                    "\
      - run: |
          cargo nextest run --workspace --run-ignored only {tail}
            -E 'test(/test_title/)'
"
                );
                assert_eq!(
                    unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
                    vec![2],
                    "{tail:?} is not a line continuation, so the -E is a new command"
                );
            }
        }
    }

    #[test]
    fn a_folded_shell_comment_comments_out_the_rest_of_the_shell_line() {
        let text = "\
      - run: >-
          echo start # note
          cargo nextest run --workspace --run-ignored all
";
        assert!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()).is_empty(),
            "the folded lines are one shell line, so # comments out the command below it"
        );
    }

    #[test]
    fn a_whole_line_folded_shell_comment_comments_out_the_shell_line() {
        let text = "\
      - run: >-
          # note
          cargo nextest run --workspace --run-ignored all
";
        assert!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()).is_empty(),
            "a folded # note line comments out everything folded onto the same shell line"
        );
    }

    #[test]
    fn a_blank_line_resumes_parsing_after_a_folded_shell_comment() {
        let text = "\
      - run: >-
          echo start # note
          cargo nextest run --workspace --run-ignored all

          cargo nextest run --workspace --run-ignored only
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![5],
            "the blank line starts a new shell line, so the command after it is live"
        );
    }

    #[test]
    fn skipped_folded_lines_do_not_repeat_a_finding() {
        let text = "\
      - run: >-
          echo start # note
          cargo nextest run --workspace --run-ignored all
          cargo nextest run --workspace --run-ignored all

          cargo nextest run --workspace --run-ignored only
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![6],
            "the two commented-out lines are consumed by the block, not re-scanned as block starts"
        );
    }

    #[test]
    fn a_whole_line_shell_comment_mentioning_run_ignored_is_ignored() {
        let text = "\
      - run: |
          # Never use --run-ignored all on this runner.
          cargo nextest run --workspace
";
        assert!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()).is_empty(),
            "a shell comment is not a command"
        );
    }

    #[test]
    fn a_quoted_hash_is_command_text_not_a_shell_comment() {
        let text = "\
      - run: |
          echo \"build #1\" && cargo nextest run --workspace --run-ignored all
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2],
            "the quoted # is not a comment, so --run-ignored all is a command"
        );
    }

    #[test]
    fn a_sibling_comment_ends_an_inline_folded_run_block() {
        let text = "  - run: >-\n      cargo nextest run --workspace --run-ignored only\n      -E 'test(/test_title/)'\n    # Not part of the block.\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2],
            "the filtered command is still not one of the exact hosted commands"
        );
        let scoped = "  - run: >-\n      cargo nextest run --workspace --run-ignored only\n    # -E 'test(/test_title/)'\n      -E 'test(/test_title/)'\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", scoped.as_bytes()),
            vec![2],
            "a comment at the key column ends the block, so the filter below is not its own"
        );
        let sibling_key = "  - run: >-\n      cargo nextest run --workspace --run-ignored only\n    -E 'test(/test_title/)'\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", sibling_key.as_bytes()),
            vec![2],
            "a sibling key at the key column is not folded into the command"
        );
    }

    #[test]
    fn content_at_the_key_column_plus_one_is_folded_into_the_run_block() {
        let included = concat!(
            "  - run: >-\n",
            "     cargo nextest run --workspace --run-ignored only\n",
            "     -E 'test(/test_title/)'\n",
        );
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", included.as_bytes()),
            vec![2],
            "content one column past the key is block content, but the command is not exact"
        );
        let excluded = concat!(
            "  - run: >-\n",
            "     cargo nextest run --workspace --run-ignored only\n",
            "    -E 'test(/test_title/)'\n",
        );
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", excluded.as_bytes()),
            vec![2],
            "content at the key column ends the block, so its -E is a new command"
        );
    }

    #[test]
    fn a_sibling_comment_ends_an_inline_literal_run_block() {
        let text = "  - run: |\n      cargo nextest run --workspace --run-ignored only \\\n        -E 'test(/test_title/)'\n    # Not part of the block.\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2],
            "the command is not one of the exact hosted commands"
        );
        let scoped = "  - run: |\n      cargo nextest run --workspace --run-ignored only \\\n    # -E 'test(/test_title/)'\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", scoped.as_bytes()),
            vec![2],
            "a comment at the key column ends the block, so it cannot continue the command"
        );
        let sibling_key = "  - run: |\n      cargo nextest run --workspace --run-ignored only \\\n    -E 'test(/test_title/)'\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", sibling_key.as_bytes()),
            vec![2],
            "a sibling key at the key column does not continue the command"
        );
    }

    #[test]
    fn a_folded_block_preserves_the_break_before_a_more_indented_line() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only
            -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2],
            "YAML keeps the break before a more-indented line, so the filter is its own command"
        );
    }

    #[test]
    fn allows_a_folded_backslash_continuation_into_a_more_indented_line() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only \\
            -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2],
            "the unescaped backslash joins the break, but the command is not one of the exact \
             hosted commands"
        );
    }

    #[test]
    fn a_folded_backslash_before_a_comment_does_not_join_a_more_indented_filter() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only \\
          # note
            -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2],
            "the backslash escapes the folded space, so the comment ends the command and the -E is its own"
        );
    }

    #[test]
    fn a_folded_backtick_break_is_not_a_bash_continuation() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only `
            -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2],
            "a backtick opens a command substitution in bash, so the filter is a separate command"
        );
    }

    #[test]
    fn flags_a_folded_command_that_is_not_the_exact_hosted_command() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only \\

          -E 'test(/test_title/)'
";
        assert_eq!(
            kinds(".github/workflows/test-title.yml", text.as_bytes()),
            vec![FindingKind::UnfilteredRunIgnored],
            "one blank line preserves exactly one break, so the shell continues, but the command \
             is not one of the exact hosted commands"
        );
    }

    #[test]
    fn flags_a_folded_marker_across_two_blank_lines() {
        for marker in ['\\', '`'] {
            let text = format!(
                "\
      - run: >-
          cargo nextest run --workspace --run-ignored only {marker}


          -E 'test(/test_title/)'
"
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
                vec![2],
                "two blank lines preserve two breaks, so the shell leaves a newline after \
                 {marker:?} and -E is its own command"
            );
        }
    }

    #[test]
    fn flags_a_folded_marker_with_a_blank_line_before_a_more_indented_line() {
        for marker in ['\\', '`'] {
            let text = format!(
                "\
      - run: >-
          cargo nextest run --workspace --run-ignored only {marker}

            -E 'test(/test_title/)'
"
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
                vec![2],
                "the blank line and the more-indented line each preserve a break after \
                 {marker:?}, so -E is its own command"
            );
        }
    }

    #[test]
    fn flags_a_folded_more_indented_marker_across_one_blank_line() {
        for marker in ['\\', '`'] {
            let text = format!(
                "\
      - run: >-
          echo start
            cargo nextest run --workspace --run-ignored only {marker}

          -E 'test(/test_title/)'
"
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
                vec![3],
                "a more-indented marker line preserves a break after itself, and the blank \
                 line another, so -E is its own command"
            );
        }
    }

    #[test]
    fn flags_a_folded_backtick_across_one_blank_line() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only `

          -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
            vec![2],
            "a backtick is not a bash continuation in a folded block, blank line or not"
        );
    }

    #[test]
    fn a_more_indented_command_is_a_separate_shell_line() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)'
            cargo nextest run --workspace --run-ignored all
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2, 3],
            "the filtered command is not one of the exact hosted commands, and the more-indented \
             line is a separate command"
        );
    }

    #[test]
    fn a_folded_base_indent_comment_does_not_cover_a_more_indented_command() {
        let text = "\
      - run: >-
          # note
            cargo nextest run --workspace --run-ignored all
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![3],
            "the preserved break leaves the more-indented command on its own live line"
        );
    }

    #[test]
    fn a_more_indented_comment_does_not_cover_a_base_indent_command() {
        let text = "\
      - run: >-
          cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)'
            # note
          cargo nextest run --workspace --run-ignored all
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![2, 4],
            "the filtered command is outside the exact allowlist, and the more-indented comment \
             ends at its own preserved line"
        );
    }

    #[test]
    fn block_scalar_indent_reads_the_explicit_indicator() {
        assert_eq!(block_scalar_indent("  - run: >2"), Some(6));
        assert_eq!(block_scalar_indent("run: |1"), Some(1));
        assert_eq!(block_scalar_indent("  - run: |-"), None);
        assert_eq!(block_scalar_indent("  - run: >"), None);
    }

    #[test]
    fn a_hash_inside_a_single_line_double_quoted_scalar_is_a_shell_comment() {
        let text = r#"      - run: "cargo nextest run --workspace --run-ignored only # -E 'test(/test_title/)'"
"#;
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "the YAML quotes are syntax, so the shell sees the # as a comment"
        );
    }

    #[test]
    fn a_hash_inside_a_single_line_single_quoted_scalar_is_a_shell_comment() {
        let text = r#"      - run: 'cargo nextest run --workspace --run-ignored only # -E ''test(/test_title/)'''
"#;
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "a doubled YAML quote is one shell quote, so the # still starts a comment"
        );
    }

    #[test]
    fn a_hash_inside_a_multi_line_quoted_scalar_is_a_shell_comment() {
        let text = "\
      - run: \"cargo nextest run --workspace --run-ignored only
              # -E 'test(/test_title/)'\"
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "a quoted scalar spans lines, so its # is shell text, not a YAML comment"
        );
    }

    #[test]
    fn a_newline_escape_in_a_quoted_scalar_separates_shell_commands() {
        let text = r#"      - run: "cargo nextest run --workspace -E 'test(/test_title/)' \ncargo nextest run --workspace --run-ignored only"
"#;
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "the decoded newline makes the ignored command a separate, unfiltered command"
        );
    }

    #[test]
    fn a_filter_after_a_double_dash_does_not_filter_an_ignored_run() {
        let text = "      - run: cargo nextest run --workspace --run-ignored only -- -E 'test(/test_title/)'\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "nextest rejects -E after --, so it cannot have filtered the ignored run"
        );
    }

    #[test]
    fn ignored_test_aliases_after_a_double_dash_are_still_read() {
        let text = "      - run: cargo nextest run --workspace -E 'test(/test_title/)' -- --include-ignored\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "--include-ignored after -- still selects every ignored test"
        );
    }

    #[test]
    fn flags_a_double_dash_tail_outside_the_exact_hosted_command() {
        let text = "      - run: cargo nextest run --workspace --ignored -E 'test(/test_title/)' -- --skip slow\n";
        assert_eq!(
            unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
            vec![1],
            "the command is not one of the exact hosted commands"
        );
    }

    #[test]
    fn a_single_pipe_separates_commands() {
        let text = "\
      - run: cargo nextest run --workspace -E 'test(/test_title/)' --no-run | cargo nextest run --workspace --run-ignored only
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "the command after the pipe has no filter of its own"
        );
    }

    #[test]
    fn a_single_ampersand_separates_commands() {
        let text = "\
      - run: cargo nextest run --workspace -E 'test(/test_title/)' --no-run & cargo nextest run --workspace --run-ignored only
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "the command after the background separator has no filter of its own"
        );
    }

    #[test]
    fn a_redirect_is_not_a_command_boundary() {
        for redirect in ["> nextest.log", "2>&1", "&> nextest.log", ">&2", "<&0"] {
            let text = format!(
                "      - run: cargo nextest run --workspace --run-ignored only {redirect} -E 'test(/test_title/)'\n"
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![1],
                "{redirect} is a redirection, not a command boundary, but the command is not exact"
            );
        }
    }

    #[test]
    fn a_quoted_hash_does_not_truncate_a_yaml_scalar() {
        let text = r#"      - run: "echo 'build #1' && cargo nextest run --workspace --run-ignored all"
"#;
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "the # sits inside a quoted YAML scalar and is command text"
        );
    }

    #[test]
    fn a_plain_run_scalar_continues_on_the_next_line() {
        let text = "\
      - run: cargo nextest run --workspace --run-ignored only
          -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "the plain scalar folds into one command, but it is not one of the exact hosted commands"
        );
    }

    #[test]
    fn a_sibling_key_ends_a_plain_run_scalar() {
        let text = "\
- run: cargo nextest run --workspace --run-ignored only
  shell: bash -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "shell: at the key column is a sibling key, not plain-scalar content"
        );
    }

    #[test]
    fn a_block_scalar_indicator_after_an_anchor_starts_a_block() {
        let text = "\
      - run: &test cargo nextest run --workspace --run-ignored=only
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![1],
            "an anchored plain scalar is still one command with no filter"
        );
        let block = "\
      - run: &tests |
          cargo nextest run --workspace --run-ignored only \\
            -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", block.as_bytes()),
            vec![2],
            "the anchored block's command is not one of the exact hosted commands"
        );
        let tagged_block = "\
      - run: !tag |
          cargo nextest run --workspace --run-ignored only \\
            -E 'test(/test_title/)'
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", tagged_block.as_bytes()),
            vec![2],
            "the tagged block's command is not one of the exact hosted commands"
        );
        let two_commands = "\
      - run: &tests |
          cargo nextest run --workspace -E 'test(/test_title/)' --no-run
          cargo nextest run --workspace --run-ignored only
";
        assert_eq!(
            unfiltered_findings(".github/workflows/gpu-amd.yml", two_commands.as_bytes()),
            vec![3],
            "only the ignored command is outside the exact allowlist"
        );
    }

    #[test]
    fn strip_shell_comment_keeps_quoted_hashes() {
        assert_eq!(strip_shell_comment("cargo fmt # note"), "cargo fmt ");
        assert_eq!(strip_shell_comment("echo 'a #b' # note"), "echo 'a #b' ");
        assert_eq!(strip_shell_comment("echo \"a #b\""), "echo \"a #b\"");
        assert_eq!(strip_shell_comment("# whole line"), "");
        assert_eq!(strip_shell_comment("cargo fmt"), "cargo fmt");
    }

    #[test]
    fn flags_a_game_data_test_named_with_test_title() {
        let text =
            "#[test]\n#[ignore = \"needs EMAX_GAME_DIR\"]\nfn game_data_test_title_overlay() {}\n";
        assert_eq!(
            check_file(
                Path::new("crates/emax-loader/tests/overlay.rs"),
                text.as_bytes()
            ),
            vec![Finding {
                path: PathBuf::from("crates/emax-loader/tests/overlay.rs"),
                line: Some(3),
                kind: FindingKind::GameDataTestNamed,
            }]
        );
    }

    #[test]
    fn flags_a_game_data_test_declared_after_another_declaration_on_its_line() {
        let text = "#[test] fn helper() {} #[test] fn game_data_test_title_overlay() {}\n";
        assert_eq!(
            check_file(
                Path::new("crates/emax-loader/tests/overlay.rs"),
                text.as_bytes()
            ),
            vec![Finding {
                path: PathBuf::from("crates/emax-loader/tests/overlay.rs"),
                line: Some(1),
                kind: FindingKind::GameDataTestNamed,
            }],
            "the scan must see every declaration on the line"
        );
    }

    #[test]
    fn flags_a_game_data_test_in_a_test_title_path() {
        let text = "#[test]\nfn game_data_overlay_reads_the_install() {}\n";
        assert_eq!(
            kinds(
                "crates/emax-loader/tests/test_title_overlay.rs",
                text.as_bytes()
            ),
            vec![FindingKind::GameDataTestNamed]
        );
    }

    #[test]
    fn allows_a_game_data_test_without_the_test_title_marker() {
        let text = "#[test]\nfn game_data_overlay_reads_the_install() {}\n";
        assert!(
            kinds("crates/emax-loader/tests/overlay.rs", text.as_bytes()).is_empty(),
            "the hosted filter does not select this test"
        );
    }

    #[test]
    fn game_data_rule_skips_non_rust_sources_and_its_own_source() {
        let text = "fn game_data_test_title_x() {}\n";
        assert!(kinds("docs/notes.md", text.as_bytes()).is_empty());
        assert!(kinds("xtask/src/policy.rs", text.as_bytes()).is_empty());
    }

    #[test]
    fn flags_a_game_data_test_outside_the_crates_directory() {
        let text = "fn game_data_test_title_overlay() {}\n";
        assert_eq!(
            kinds("xtask/tests/overlay.rs", text.as_bytes()),
            vec![FindingKind::GameDataTestNamed],
            "the hosted test_title filter reaches every workspace source"
        );
    }

    #[test]
    fn allows_a_game_data_test_that_mentions_test_title_in_a_comment() {
        let text = "\
// The hosted test_title filter never selects these tests.
#[test]
#[ignore = \"needs EMAX_GAME_DIR\"]
fn game_data_overlay_reads_the_install() {
    // test_title is mentioned only in this comment.
}
";
        assert!(
            kinds("crates/emax-loader/tests/overlay.rs", text.as_bytes()).is_empty(),
            "a comment mention must not turn a game_data test into a finding"
        );
    }

    #[test]
    fn flags_a_game_data_test_inside_a_test_title_module() {
        let text = "\
#[cfg(test)]
mod test_title {
    #[test]
    fn game_data_overlay_reads_the_install() {}
}
";
        assert_eq!(
            check_file(Path::new("crates/emax-loader/src/tls.rs"), text.as_bytes()),
            vec![Finding {
                path: PathBuf::from("crates/emax-loader/src/tls.rs"),
                line: Some(4),
                kind: FindingKind::GameDataTestNamed,
            }],
            "nextest includes the module path, so the hosted filter selects this test"
        );
    }

    #[test]
    fn a_commented_test_title_module_does_not_flag_a_game_data_test() {
        let text = "\
// mod test_title {
#[test]
fn game_data_overlay_reads_the_install() {}
";
        assert!(
            kinds("crates/emax-loader/src/tls.rs", text.as_bytes()).is_empty(),
            "a commented module declaration is not a declaration"
        );
    }

    #[test]
    fn allows_a_self_hosted_workflow_with_main_only_triggers_and_no_uploads() {
        let text = "\
on:
  push:
    branches: [main]
  schedule:
    - cron: \"0 3 * * *\"
  workflow_dispatch:
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/checkout@v4
";
        assert!(kinds(".github/workflows/gpu-amd.yml", text.as_bytes()).is_empty());
    }

    #[test]
    fn allows_an_inline_push_branches_filter_in_a_block_mapping_on() {
        let text = "\
on:
  push: {branches: [main]}
  workflow_dispatch:
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()).is_empty(),
            "a flow-mapping push value still names branches: [main]"
        );
    }

    #[test]
    fn flags_uploads_and_caches_in_a_self_hosted_workflow() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/upload-artifact@v4
      - uses: actions/cache@v4
      - uses: Swatinem/rust-cache@v2
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![
                FindingKind::SelfHostedGuardrail("uploads artifacts".to_owned()),
                FindingKind::SelfHostedGuardrail("caches dependencies".to_owned()),
                FindingKind::SelfHostedGuardrail("caches dependencies".to_owned()),
            ]
        );
    }

    #[test]
    fn flags_uploads_in_a_workflow_that_targets_the_amd_gpu_label() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  amd:
    runs-on: [windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/upload-artifact@v4
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "uploads artifacts".to_owned()
            )],
            "the amd-gpu label reaches the runner that holds the game"
        );
    }

    #[test]
    fn flags_a_self_hosted_workflow_with_a_pull_request_trigger() {
        let text = "\
on:
  push:
    branches: [main]
  pull_request:
jobs:
  amd:
    runs-on: self-hosted
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "trigger `pull_request`".to_owned()
            )]
        );
    }

    #[test]
    fn flags_a_pull_request_trigger_in_a_block_sequence_on() {
        let text = "\
on:
  - pull_request
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "trigger `pull_request`".to_owned()
            )],
            "a block sequence on: names triggers just like a block mapping"
        );
    }

    #[test]
    fn flags_a_trigger_in_a_flow_sequence_on() {
        let text = "\
on:
  [push, pull_request]
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![
                FindingKind::SelfHostedGuardrail("push is not restricted to main".to_owned()),
                FindingKind::SelfHostedGuardrail("trigger `pull_request`".to_owned()),
            ],
            "a flow sequence cannot restrict push to main"
        );
    }

    #[test]
    fn flags_a_pull_request_trigger_in_a_plain_scalar_on() {
        let text = "\
on:
  pull_request
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "trigger `pull_request`".to_owned()
            )],
            "a plain scalar on: names a trigger"
        );
    }

    #[test]
    fn flags_a_pull_request_trigger_in_a_flow_mapping_on() {
        let text = "\
on:
  {push: {branches: [main]}, pull_request: {}}
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "trigger `pull_request`".to_owned()
            )],
            "the flow mapping's push is restricted to main, so only pull_request is a finding"
        );
    }

    #[test]
    fn flags_an_unparsable_on_block() {
        let text = "\
on:
  [push, pull_request
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "has an unparsable trigger block".to_owned()
            )],
            "an unparsable trigger block must fail closed"
        );
    }

    #[test]
    fn flags_uploads_under_an_uppercase_self_hosted_label() {
        for label in [
            "[SELF-HOSTED, windows]",
            "Self-Hosted",
            "[windows, AMD-GPU]",
        ] {
            let text = format!(
                "\
on:
  push:
    branches: [main]
jobs:
  amd:
    runs-on: {label}
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/upload-artifact@v4
"
            );
            assert_eq!(
                kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![FindingKind::SelfHostedGuardrail(
                    "uploads artifacts".to_owned()
                )],
                "GitHub matches runner labels case-insensitively: {label}"
            );
        }
    }

    #[test]
    fn flags_a_pull_request_trigger_under_a_mixed_case_self_hosted_label() {
        for label in [
            "[SELF-HOSTED, windows]",
            "Self-Hosted",
            "[windows, AMD-GPU]",
        ] {
            let text = format!(
                "\
on:
  push:
    branches: [main]
  pull_request:
jobs:
  amd:
    runs-on: {label}
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
"
            );
            assert_eq!(
                kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![FindingKind::SelfHostedGuardrail(
                    "trigger `pull_request`".to_owned()
                )],
                "GitHub matches runner labels case-insensitively: {label}"
            );
        }
    }

    #[test]
    fn flags_a_self_hosted_workflow_with_a_bare_push_trigger() {
        let text = "\
on:
  push:
  workflow_dispatch:
jobs:
  amd:
    runs-on: [self-hosted, windows]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "push is not restricted to main".to_owned()
            )]
        );
    }

    #[test]
    fn flags_a_self_hosted_push_trigger_with_a_tag_filter() {
        let text = "\
on:
  push:
    branches: [main]
    tags: ['v*']
  workflow_dispatch:
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "push is not restricted to main".to_owned()
            )],
            "a tag push is not a push to main"
        );
    }

    #[test]
    fn flags_a_self_hosted_push_trigger_with_a_tags_ignore_filter() {
        let text = "\
on:
  push:
    branches: [main]
    tags-ignore: ['legacy-*']
  workflow_dispatch:
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "push is not restricted to main".to_owned()
            )],
            "tags-ignore still lets a tag push start the self-hosted job"
        );
    }

    #[test]
    fn flags_a_self_hosted_push_trigger_with_a_quoted_tags_key() {
        let text = "\
on:
  push:
    branches: [main]
    'tags': ['v*']
  workflow_dispatch:
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "push is not restricted to main".to_owned()
            )],
            "a quoted tags key is still a tags key"
        );
    }

    #[test]
    fn flags_a_self_hosted_push_trigger_with_a_second_branch() {
        let text = "\
on:
  push:
    branches: [main, dev]
  workflow_dispatch:
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "push is not restricted to main".to_owned()
            )]
        );
    }

    #[test]
    fn flags_a_self_hosted_workflow_without_an_on_block() {
        let text = "\
name: gpu-amd
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "has no on: trigger block".to_owned()
            )],
            "a missing trigger block must fail closed"
        );
    }

    #[test]
    fn flags_a_self_hosted_job_without_the_repository_and_pull_request_guard() {
        for guard in [
            "",
            "    if: github.event_name != 'pull_request'\n",
            "    if: github.repository == 'owner/emax'\n",
        ] {
            let text = format!(
                "\
on:
  push:
    branches: [main]
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
{guard}"
            );
            assert_eq!(
                kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![FindingKind::SelfHostedGuardrail(
                    "job `amd` has no repository and pull_request guard".to_owned()
                )],
                "the guard {guard:?} is missing a clause"
            );
        }
        let step_if = "\
on:
  push:
    branches: [main]
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    steps:
      - name: test
        if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
";
        assert_eq!(
            kinds(".github/workflows/gpu-amd.yml", step_if.as_bytes()),
            vec![FindingKind::SelfHostedGuardrail(
                "job `amd` has no repository and pull_request guard".to_owned()
            )],
            "a step-level if: is not the job's second guard"
        );
    }

    #[test]
    fn flags_jobs_that_are_self_hosted_by_their_runs_on_value() {
        for runs_on in [
            "    runs-on: [gpu-box]",
            "    runs-on: ${{ vars.RUNNER }}",
            "    runs-on:\n      group: amd",
            "  gpu: {runs-on: my-gpu, steps: []}",
        ] {
            let text = if runs_on.starts_with("  gpu:") {
                format!("on:\n  push:\n    branches: [main]\njobs:\n{runs_on}\n")
            } else {
                format!("on:\n  push:\n    branches: [main]\njobs:\n  gpu:\n{runs_on}\n")
            };
            assert_eq!(
                kinds(".github/workflows/gpu-amd.yml", text.as_bytes()),
                vec![FindingKind::SelfHostedGuardrail(
                    "job `gpu` has no repository and pull_request guard".to_owned()
                )],
                "the job must be checked from its runs-on value: {runs_on:?}"
            );
        }
    }

    #[test]
    fn allows_a_hosted_job_beside_a_guarded_self_hosted_job() {
        let text = "\
on:
  push:
    branches: [main]
jobs:
  amd:
    runs-on: [self-hosted, windows, amd-gpu]
    if: github.repository == 'owner/emax' && github.event_name != 'pull_request'
    steps:
      - uses: actions/checkout@v4
  hosted:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
";
        assert!(
            kinds(".github/workflows/gpu-amd.yml", text.as_bytes()).is_empty(),
            "the hosted job does not need the self-hosted job's guard"
        );
    }

    #[test]
    fn self_hosted_rule_ignores_comments_and_hosted_workflows() {
        let text = "\
# The self-hosted AMD runner is never used here.
on:
  push:
  pull_request:
jobs:
  hosted:
    runs-on: windows-latest
    steps:
      - uses: Swatinem/rust-cache@v2
";
        assert!(kinds(".github/workflows/ci.yml", text.as_bytes()).is_empty());
    }

    #[test]
    fn self_hosted_rule_reads_only_workflow_files() {
        let text = "runs-on: [self-hosted]\n";
        assert!(kinds("docs/runner.md", text.as_bytes()).is_empty());
    }

    #[test]
    fn shader_oracle_outside_its_crate_is_a_finding() {
        assert_eq!(
            kinds(
                "crates/emax-shader/Cargo.toml",
                b"[features]\nshader-oracle = []\n"
            ),
            vec![FindingKind::ShaderOracleOutsideItsCrate]
        );
    }

    #[test]
    fn flags_shader_oracle_in_emax_shader_tests_default_features() {
        assert_eq!(
            kinds(
                "crates/emax-shader-tests/Cargo.toml",
                b"[package]\npublish = false\n[features]\ndefault = [\n    \"shader-oracle\",\n]\n"
            ),
            vec![FindingKind::ShaderOracleInDefaultFeatures]
        );
    }

    #[test]
    fn allows_shader_oracle_definition_in_emax_shader_tests_outside_default() {
        assert!(kinds(
            "crates/emax-shader-tests/Cargo.toml",
            b"[package]\npublish = false\n[features]\ndefault = []\nshader-oracle = [\"windows/Win32_Graphics_Direct3D_Dxc\"]\n"
        )
        .is_empty());
    }

    #[test]
    fn a_publishable_emax_shader_tests_manifest_is_a_finding() {
        assert_eq!(
            kinds(
                "crates/emax-shader-tests/Cargo.toml",
                b"[package]\nname = \"emax-shader-tests\"\nversion = \"0.0.0\"\n"
            ),
            vec![FindingKind::ShaderTestsPublishEnabled]
        );
    }

    #[test]
    fn allows_emax_shader_tests_manifest_with_publish_false() {
        assert!(
            kinds(
                "crates/emax-shader-tests/Cargo.toml",
                b"[package]\nname = \"emax-shader-tests\"\npublish = false\n"
            )
            .is_empty()
        );
    }

    #[test]
    fn depending_on_emax_shader_tests_is_a_finding() {
        for table in ["dependencies", "dev-dependencies", "build-dependencies"] {
            let manifest =
                format!("[{table}]\nemax-shader-tests = {{ path = \"../emax-shader-tests\" }}\n");
            assert_eq!(
                kinds("crates/emax-gpu/Cargo.toml", manifest.as_bytes()),
                vec![FindingKind::DependsOnShaderTests],
                "a {table} entry"
            );
        }
    }

    #[test]
    fn allows_emax_shader_tests_manifest_to_name_itself() {
        assert!(
            kinds(
                "crates/emax-shader-tests/Cargo.toml",
                b"[package]\nname = \"emax-shader-tests\"\npublish = false\n"
            )
            .is_empty()
        );
    }

    #[test]
    fn emax_shader_tests_name_outside_manifests_is_not_flagged() {
        assert!(kinds("Cargo.lock", b"name = \"emax-shader-tests\"\n").is_empty());
        assert!(kinds("docs/notes.md", b"emax-shader-tests holds the oracle\n").is_empty());
    }

    #[test]
    fn flags_a_real_account_name_in_a_windows_path() {
        for separator in ['\\', '/'] {
            let text = windows_user_path("mallory", separator);
            assert_eq!(
                kinds("notes/setup.md", text.as_bytes()),
                vec![FindingKind::UserPath],
                "the {separator:?} separator"
            );
        }
    }

    #[test]
    fn flags_a_real_account_name_in_a_linux_home_path() {
        let text = unix_user_path("mallory");
        assert_eq!(
            kinds("notes/setup.md", text.as_bytes()),
            vec![FindingKind::UserPath]
        );
    }

    #[test]
    fn flags_a_user_path_on_its_own_line() {
        let text = format!("first line\n{}\n", windows_user_path("mallory", '\\'));
        assert_eq!(
            check_file(Path::new("notes/setup.md"), text.as_bytes()),
            vec![Finding {
                path: PathBuf::from("notes/setup.md"),
                line: Some(2),
                kind: FindingKind::UserPath,
            }]
        );
    }

    #[test]
    fn flags_a_real_account_name_after_an_uppercase_drive_and_users() {
        let text = format!("C:{sep}USERS{sep}mallory{sep}proj", sep = '\\');
        assert_eq!(
            kinds("notes/setup.md", text.as_bytes()),
            vec![FindingKind::UserPath]
        );
    }

    #[test]
    fn flags_a_real_account_name_in_an_escaped_windows_path() {
        let text = "let checkout = \"C:\\\\Users\\\\mallory\\\\proj\";\n";
        assert_eq!(
            kinds("notes/setup.md", text.as_bytes()),
            vec![FindingKind::UserPath],
            "ordinary Rust, JSON and TOML strings double every backslash"
        );
    }

    #[test]
    fn flags_escaped_user_paths_with_one_or_two_separators_on_either_side() {
        for (before, after) in [("\\\\", "\\\\"), ("\\\\", "\\"), ("\\", "\\\\")] {
            let text = format!("C:{before}Users{after}mallory{after}proj\n");
            assert_eq!(
                kinds("notes/setup.md", text.as_bytes()),
                vec![FindingKind::UserPath],
                "{text:?} is still an absolute user path"
            );
        }
    }

    #[test]
    fn allows_placeholder_account_names() {
        for account in [
            "someone",
            "example-user",
            "runneradmin",
            "runner",
            "public",
            "<user>",
            "<name>",
            "<account>",
            "<username>",
        ] {
            for text in [
                windows_user_path(account, '\\'),
                windows_user_path(account, '/'),
                unix_user_path(account),
            ] {
                assert!(
                    kinds("notes/setup.md", text.as_bytes()).is_empty(),
                    "{account} is a placeholder"
                );
            }
        }
    }

    #[test]
    fn allows_users_mentions_without_a_drive_or_a_name() {
        let mut texts = vec![
            "the Users folder\n".to_owned(),
            "Users\\someone\\proj\n".to_owned(),
            "see /home/ for details\n".to_owned(),
        ];
        for separators in ["\\", "\\\\"] {
            texts.push(format!("C:{separators}Users\n"));
            texts.push(format!("C:{separators}Users{separators}\n"));
            texts.push(format!("the profile root C:{separators}Users holds them\n"));
        }
        for text in texts {
            assert!(
                kinds("notes/setup.md", text.as_bytes()).is_empty(),
                "{text:?} is not a user path"
            );
        }
    }

    #[test]
    fn allows_windows_system_profile_folders() {
        for account in ["Default", "default", "All Users", "all users", "ALL USERS"] {
            for text in [
                format!("C:\\Users\\{account}\\AppData"),
                format!("C:\\\\Users\\\\{account}\\\\AppData"),
            ] {
                assert!(
                    kinds("notes/setup.md", format!("{text}\n").as_bytes()).is_empty(),
                    "{text} names a built-in profile folder, not a person"
                );
            }
        }
    }

    #[test]
    fn windows_default_profile_is_allowed_but_linux_home_default_is_flagged() {
        let account = "default";
        let windows = format!("C:{sep}Users{sep}{account}{sep}AppData\n", sep = '\\');
        assert!(
            kinds("notes/setup.md", windows.as_bytes()).is_empty(),
            "Default is a built-in Windows profile folder"
        );
        assert_eq!(
            kinds("notes/setup.md", unix_user_path(account).as_bytes()),
            vec![FindingKind::UserPath],
            "default is still an account name on Linux"
        );
    }

    fn windows_user_path(account: &str, separator: char) -> String {
        format!("C:{separator}Users{separator}{account}{separator}proj{separator}notes.md")
    }

    fn unix_user_path(account: &str) -> String {
        format!("/home/{account}/proj/notes.md")
    }

    fn last_hook_command(hook: &str) -> Option<&str> {
        hook.lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty() && !line.starts_with('#'))
    }

    #[test]
    fn the_versioned_pre_push_hook_runs_the_policy() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let hook = fs::read_to_string(root.join("tools").join("hooks").join("pre-push"))
            .expect("tools/hooks/pre-push must exist");
        assert!(
            hook.starts_with("#!/bin/sh\n"),
            "the hook needs a POSIX shebang for Git on Windows"
        );
        assert_eq!(
            last_hook_command(&hook),
            Some("exec cargo xtask policy"),
            "the hook's last command must exec the policy so a finding fails the push: {hook}"
        );
    }

    #[test]
    fn the_hook_check_rejects_masked_policy_exit_statuses() {
        for (mutation, hook) in [
            (
                "masked with ||",
                "#!/bin/sh\nexec cargo xtask policy || true\n",
            ),
            (
                "masked with ; exit 0",
                "#!/bin/sh\ncargo xtask policy; exit 0\n",
            ),
            (
                "masked with ; true",
                "#!/bin/sh\ncargo xtask policy; true\n",
            ),
            ("commented out", "#!/bin/sh\n# exec cargo xtask policy\n"),
        ] {
            assert_ne!(
                last_hook_command(hook),
                Some("exec cargo xtask policy"),
                "{mutation} must fail the hook check"
            );
        }
    }

    #[test]
    fn hosted_ci_runs_the_policy_before_the_build_gates() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let ci = fs::read_to_string(root.join(".github").join("workflows").join("ci.yml"))
            .expect("ci.yml");
        let policy = ci.find("name: Policy").expect("a Policy step");
        for gate in [
            "name: Check",
            "name: Test (nextest on WARP)",
            "name: Clippy",
            "name: Format check",
        ] {
            let position = ci.find(gate).unwrap_or_else(|| panic!("a {gate} step"));
            assert!(policy < position, "the policy gate must run before {gate}");
        }
    }

    #[test]
    fn repo_has_no_findings() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let findings = scan(&root).expect("scan the repository");
        assert!(
            findings.is_empty(),
            "policy findings in the repository: {findings:#?}"
        );
    }

    fn title_parts() -> (&'static str, &'static str) {
        TITLE_CMD
            .split_once(" -E ")
            .expect("TITLE_CMD contains an -E filter")
    }

    fn game_parts() -> (&'static str, &'static str) {
        GAME_CMD
            .split_once(" -E ")
            .expect("GAME_CMD contains an -E filter")
    }

    fn exact_allowed_and_changed_flagged_with(text: &str, needle: &str, replacement: &str) {
        assert!(
            kinds(".github/workflows/test-title.yml", text.as_bytes()).is_empty(),
            "the exact hosted command must be clean: {text:?}"
        );
        let changed = text.replace(needle, replacement);
        assert_eq!(
            kinds(".github/workflows/test-title.yml", changed.as_bytes()),
            vec![FindingKind::UnfilteredRunIgnored],
            "one changed filter character must be a finding: {text:?}"
        );
    }

    fn exact_allowed_and_changed_flagged(text: &str) {
        exact_allowed_and_changed_flagged_with(text, "test_title", "test_titlX");
    }

    fn exact_game_allowed_and_changed_flagged(text: &str) {
        exact_allowed_and_changed_flagged_with(text, "game_data_", "game_datX_");
    }

    fn title_folded(indent: &str) -> String {
        let (head, tail) = title_parts();
        format!("{indent}- run: >-\n{indent}    {head}\n{indent}    -E {tail}\n")
    }

    #[test]
    fn exact_hosted_command_in_a_folded_block_is_parsed() {
        exact_allowed_and_changed_flagged(&title_folded("      "));
    }

    #[test]
    fn exact_hosted_command_in_a_literal_continuation_is_parsed() {
        let (head, tail) = title_parts();
        let text = format!(
            "      - run: |\n          {head} {}\n            -E {tail}\n",
            "\\"
        );
        exact_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_hosted_command_after_a_more_indented_backslash_is_parsed() {
        let (head, tail) = title_parts();
        let text = format!(
            "      - run: >-\n          {head} {}\n            -E {tail}\n",
            "\\"
        );
        exact_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_hosted_command_nested_in_an_if_is_parsed() {
        let (head, tail) = title_parts();
        let text = format!(
            "      - run: |\n          if [ -n \"$CI\" ]; then\n            {head} {}\n              -E {tail}\n          fi\n",
            "\\"
        );
        exact_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_hosted_command_in_an_inline_quoted_scalar_is_parsed() {
        let text = format!("      - run: \"{TITLE_CMD}\"\n");
        exact_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_hosted_command_after_a_comment_marker_is_parsed() {
        let text = format!(
            "      - run: |\n          # hosted test-title selection\n          {TITLE_CMD}\n"
        );
        exact_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_hosted_command_ignores_a_sibling_key() {
        let (head, tail) = title_parts();
        // The sibling line holds command text, not a `#` comment: shell-comment stripping would
        // hide a comment even if the block-end check missed it, so this test would pass either way.
        let sibling = tail.replace("test_title", "test_titlX");
        let text = format!("  - run: >-\n      {head}\n      -E {tail}\n    -E {sibling}\n");
        exact_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_hosted_command_with_a_trailing_shell_comment_is_parsed() {
        let text = format!("      - run: |\n          {TITLE_CMD} # hosted selection\n");
        exact_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_hosted_command_with_a_trailing_yaml_comment_is_parsed() {
        let text = format!("      - run: {TITLE_CMD} # hosted selection\n");
        exact_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_hosted_command_in_a_plain_multiline_scalar_is_parsed() {
        let (head, tail) = title_parts();
        let text = format!("      - run: {head}\n          -E {tail}\n");
        exact_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_hosted_command_across_a_folded_blank_line_is_parsed() {
        let (head, tail) = title_parts();
        let text = format!(
            "      - run: >-\n          {head} {}\n\n          -E {tail}\n",
            "\\"
        );
        exact_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_game_command_in_an_anchored_block_is_parsed() {
        let text = format!("      - run: &a |\n          {GAME_CMD}\n");
        exact_game_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_game_command_in_a_tagged_block_is_parsed() {
        let text = format!("      - run: !tag |\n          {GAME_CMD}\n");
        exact_game_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_game_command_in_an_anchored_block_with_a_continuation_is_parsed() {
        let (head, tail) = game_parts();
        let text = format!("      - run: &a |\n          {head} \\\n            -E {tail}\n");
        exact_game_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_game_command_in_a_tagged_block_with_a_continuation_is_parsed() {
        let (head, tail) = game_parts();
        let text = format!("      - run: !tag |\n          {head} \\\n            -E {tail}\n");
        exact_game_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn exact_hosted_command_marker_parity_is_parsed() {
        let (head, tail) = title_parts();
        for marker in ['\\', '`'] {
            let odd = format!(
                "      - run: |\n          {head} {}\n            -E {tail}\n",
                marker
            );
            exact_allowed_and_changed_flagged(&odd);
            let even = format!(
                "      - run: |\n          {head} {}\n            -E {tail}\n",
                marker.to_string().repeat(2)
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/test-title.yml", even.as_bytes()),
                vec![2],
                "two {marker:?} markers escape each other, so the first command is unfiltered"
            );
            let original_odd = format!(
                "      - run: |\n          {head} {}\n            -E {tail}\n",
                marker.to_string().repeat(3)
            );
            assert_eq!(
                unfiltered_findings(".github/workflows/test-title.yml", original_odd.as_bytes()),
                vec![2],
                "three {marker:?} markers join, but leave one literal marker, so the command is not exact"
            );
        }
    }

    #[test]
    fn exact_hosted_command_with_a_redirection_is_one_finding() {
        assert_eq!(
            shell_commands("a 2>&1 b").len(),
            1,
            "2>&1 is a redirection, not a command boundary"
        );
        assert_eq!(
            shell_commands("a >&2 b").len(),
            1,
            ">&2 is a redirection, not a command boundary"
        );
        assert_eq!(
            shell_commands("a &> b").len(),
            1,
            "&> is a redirection, not a command boundary"
        );
        assert_eq!(
            shell_commands("a & b").len(),
            2,
            "a bare & is a command boundary"
        );
        for redirect in ["> out.txt", "2>&1"] {
            let text = format!("      - run: {TITLE_CMD} {redirect}\n");
            assert_eq!(
                unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
                vec![1],
                "{redirect} must not split the command into a clean allowlisted one"
            );
        }
    }

    #[test]
    fn exact_hosted_command_one_column_past_the_key_is_parsed() {
        let (head, tail) = title_parts();
        let text = format!("  - run: >-\n     {head}\n     -E {tail}\n");
        exact_allowed_and_changed_flagged(&text);
    }

    #[test]
    fn quoted_filter_special_characters_do_not_split_the_command() {
        let special = TITLE_CMD.replace("test_title", "test_title #;&&");
        let text = format!("      - run: |\n          {special}\n");
        let lines = workflow_lines(&text);
        let block = run_block(&lines, 1);
        assert!(
            block.text.contains("#;&&"),
            "a quote-aware comment strip must keep the # inside the filter: {:?}",
            block.text
        );
        assert_eq!(
            shell_commands(&block.text).len(),
            1,
            "the quoted #, ; and && must stay inside one shell command"
        );
        assert_eq!(
            unfiltered_findings(".github/workflows/test-title.yml", text.as_bytes()),
            vec![2],
            "the quoted #, ; and && stay inside one filter and one finding"
        );
    }
}
