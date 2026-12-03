//! Policy checks that keep game data, keys and BCPack tables out of the tree.

use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::allow::Allowlist;
use crate::files;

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
/// The inspect and run reports and the A5a boot descriptor carry private title details, and
/// `census-detail.json` carries row-level DLL and import names and is local only. `census.json` and
/// `a5-summary.json` hold only fixed labels and numbers and are shareable at the operator's discretion,
/// but every name here is still rejected so evidence stays out of the tree. Each entry is a
/// `<prefix>*<suffix>` file-name pattern, matched case-insensitively at any depth, which also covers
/// timestamped variants the launcher or an operator may write.
const PRIVATE_ARTIFACT_PATTERNS: &[(&str, &str)] = &[
    ("report", ".json"),
    ("run-report", ""),
    ("census-detail", ""),
    ("census", ".json"),
    ("a5-summary", ""),
    ("emax-boot", ""),
    (".emax-summary-", ".tmp"),
];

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

/// The hosted CI selects ignored tests with `test(/test_title/)` alone, so a game-data test
/// (`EMAX_GAME_DIR`, never hosted) must not carry that marker in its nextest path or name. The
/// scanned path is the file path; the name is the declared function, and a `test_title` module
/// declaration also puts the marker in every test name inside it. Comments are not declarations.
/// A `#[path = "..."] mod name;` declaration is not resolved, so a module pointing at a file whose
/// path carries `test_title` is missed. Accepted limitation: resolving it would need a module-tree
/// walk the policy does not have.
fn check_game_data_test_names(path: &Path, bytes: &[u8]) -> Vec<Finding> {
    let display = display_path(path);
    // The policy's own tests embed the marker in fixtures, so only that source is exempt.
    if !display.ends_with(".rs") || display == "xtask/src/policy.rs" {
        return Vec::new();
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let in_test_title_path = display.contains("test_title");
    let has_test_title_module =
        declared_names(text, "mod").any(|(_, name)| name.contains("test_title"));
    declared_names(text, "fn")
        .find(|(_, name)| {
            name.contains("game_data_")
                && (in_test_title_path || has_test_title_module || name.contains("test_title"))
        })
        .map(|(line, _)| vec![finding(path, Some(line), FindingKind::GameDataTestNamed)])
        .unwrap_or_default()
}

/// Declared `fn` or `mod` names with their 1-based line number, in source order. Every
/// declaration on a line is returned, and line comments are dropped so a comment that mentions a
/// name is not taken for a declaration.
fn declared_names<'a>(
    text: &'a str,
    keyword: &'static str,
) -> impl Iterator<Item = (usize, &'a str)> + 'a {
    text.lines().enumerate().flat_map(move |(index, line)| {
        let code = line.split("//").next().unwrap_or_default();
        let mut names = Vec::new();
        let mut words = code.split_whitespace();
        while let Some(word) = words.next() {
            if word != keyword {
                continue;
            }
            let Some(name) = words.next() else {
                break;
            };
            let name = name
                .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
                .next()
                .unwrap_or_default();
            if !name.is_empty() {
                names.push((index + 1, name));
            }
        }
        names
    })
}

fn is_workflow_file(path: &Path) -> bool {
    display_path(path)
        .strip_prefix(".github/workflows/")
        .is_some_and(|rest| {
            !rest.contains('/') && (rest.ends_with(".yml") || rest.ends_with(".yaml"))
        })
}

/// A workflow line that runs ignored tests must sit in a command whose every `-E`/`--filterset`
/// expression is a positive `test(...)` naming `test_title` or `game_data_`: ignored tests
/// include ones that leak commit until reboot and ones that need game data, and nextest unions
/// repeated filters, so one `all()` beside a valid filter still selects everything.
/// `--run-ignored all`, `--include-ignored` and a missing filter are rejected. The filter is
/// taken from the command that holds the ignored-test flag, never from another command in the
/// same `run:` block.
///
/// A nested wrapper shell (`bash -c '...'`, `pwsh -Command '...'`) is not inspected: its whole
/// command is one quoted word, and the rule accepts that trade-off. Both markers are accepted
/// on either runner: a `game_data_` filter on hosted selects nothing (those tests skip without
/// `EMAX_GAME_DIR`), and `check_game_data_test_names` keeps the `test_title` marker off every
/// game-data test, so the hosted/self-hosted split needs no separate rule.
const ALLOWED_IGNORED_COMMANDS: &[&str] = &[
    "cargo nextest run --workspace --profile ci --run-ignored only -E 'test(/test_title/)' --no-tests=fail",
    "cargo nextest run --workspace --profile ci --run-ignored only -E 'test(/^game_data_/)' --failure-output never --success-output never",
];

/// Reports every occurrence of an ignored-test flag in a workflow file unless the whole parsed
/// command is one of [`ALLOWED_IGNORED_COMMANDS`]. A line that is not inside a `run:` block (an
/// `env:`, `with:` or matrix value) is itself the command, so any flag there is a finding. The
/// per-command parsing is still used to recognise the exact allowlisted commands and to map a
/// finding back to the physical line that held the flag.
fn check_run_ignored(path: &Path, bytes: &[u8]) -> Vec<Finding> {
    if !is_workflow_file(path) {
        return Vec::new();
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let lines = workflow_lines(text);
    let mut findings = Vec::new();
    let mut checked = vec![false; lines.len()];
    for (index, line) in lines.iter().enumerate() {
        if checked[index] || !mentions_ignored_flag(line.text) {
            continue;
        }
        let block = run_block(&lines, index);
        checked[block.covered.clone()].fill(true);
        if block.header.is_none() {
            findings.push(finding(
                path,
                Some(index + 1),
                FindingKind::UnfilteredRunIgnored,
            ));
            continue;
        }
        if block.text.trim().is_empty() {
            continue;
        }
        for range in shell_commands(&block.text) {
            let raw = &block.text[range.clone()];
            // Only an inline quoted YAML scalar loses its outer quotes before the shell sees the
            // command; block-scalar content keeps every shell quote. Decode its escapes and strip
            // the shell comments the decoded text now carries, keeping a byte map back to the
            // block text so a finding lands on its source line.
            let (command, map): (String, Vec<usize>) = match block.scalar {
                ScalarStyle::InlineQuoted => match unquote_scalar(raw) {
                    Some((offset, quote, value)) => {
                        let (decoded, decoded_map) = decode_quoted_scalar(value, quote);
                        let (stripped, stripped_map) = strip_shell_comments(&decoded);
                        let map = stripped_map
                            .iter()
                            .map(|&at| range.start + offset + decoded_map[at])
                            .collect();
                        (stripped, map)
                    }
                    // An unbalanced scalar is not valid YAML; parse it as plain shell text.
                    None => (raw.to_owned(), range.clone().collect()),
                },
                ScalarStyle::ShellText => (raw.to_owned(), range.clone().collect()),
            };
            // A quoted YAML scalar's semicolons and `&&` are shell separators, not YAML text.
            for inner in shell_commands(&command) {
                let tokens = shell_tokens(&command[inner.clone()]);
                let flags = ignored_flags(&tokens);
                if flags.is_empty() {
                    continue;
                }
                let normalized = command[inner.clone()]
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let allowed = ALLOWED_IGNORED_COMMANDS
                    .iter()
                    .any(|allowed| *allowed == normalized)
                    && run_ignored_is_filtered(&tokens);
                if allowed {
                    continue;
                }
                for flag in flags {
                    let at = map[inner.start + flag];
                    if let Some((line_index, _)) =
                        block.lines.iter().find(|(_, span)| span.contains(&at))
                    {
                        if findings
                            .iter()
                            .any(|finding| finding.line == Some(line_index + 1))
                        {
                            continue;
                        }
                        findings.push(finding(
                            path,
                            Some(line_index + 1),
                            FindingKind::UnfilteredRunIgnored,
                        ));
                    }
                }
            }
        }
    }
    findings
}

/// True when a workflow line names any ignored-test flag. A quoted mention is re-checked as a
/// shell word before it can produce a finding.
fn mentions_ignored_flag(line: &str) -> bool {
    line.contains("--run-ignored")
        || line.contains("--ignored")
        || line.contains("--include-ignored")
}

/// A YAML scalar's own quotes are syntax, not shell quoting: a `run: "..."` value reaches the
/// shell without them. Strip one matching outer pair when it wraps the whole command, returning
/// the quote character and the byte offset of the content in `command`.
fn unquote_scalar(command: &str) -> Option<(usize, u8, &str)> {
    let trimmed = command.trim();
    let quote = match trimmed.as_bytes().first()? {
        b'\'' => b'\'',
        b'"' => b'"',
        _ => return None,
    };
    if trimmed.len() <= 1 || !trimmed.ends_with(quote as char) {
        return None;
    }
    let leading = command.len() - command.trim_start().len();
    Some((leading + 1, quote, &trimmed[1..trimmed.len() - 1]))
}

/// The bytes the shell sees after YAML unquotes an inline scalar, with the YAML escapes decoded:
/// `\n`, `\t`, `\r`, `\\`, `\"`, `\/`, `\xXX`, `\uXXXX`, `\UXXXXXXXX` and the named line and
/// space escapes. A single-quoted scalar's doubled quote becomes one quote. The map gives each
/// output byte's offset in `value`.
fn decode_quoted_scalar(value: &str, quote: u8) -> (String, Vec<usize>) {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut map = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if quote == b'\'' && bytes[index] == b'\'' && bytes.get(index + 1) == Some(&b'\'') {
            out.push(b'\'');
            map.push(index);
            index += 2;
            continue;
        }
        if quote == b'"'
            && bytes[index] == b'\\'
            && let Some((decoded, next)) = decode_yaml_escape(bytes, index)
        {
            let mut buffer = [0u8; 4];
            for &byte in decoded.encode_utf8(&mut buffer).as_bytes() {
                out.push(byte);
                map.push(index);
            }
            index = next;
            continue;
        }
        out.push(bytes[index]);
        map.push(index);
        index += 1;
    }
    (String::from_utf8_lossy(&out).into_owned(), map)
}

/// One YAML double-quoted escape starting at the backslash at `index`: the decoded character and
/// the index just past the escape. `None` when the escape is unknown or malformed, leaving the
/// caller to keep the bytes literally.
fn decode_yaml_escape(bytes: &[u8], index: usize) -> Option<(char, usize)> {
    let escaped = *bytes.get(index + 1)?;
    let (decoded, next) = match escaped {
        b'0' => ('\0', index + 2),
        b'a' => ('\x07', index + 2),
        b'b' => ('\x08', index + 2),
        b't' => ('\t', index + 2),
        b'n' => ('\n', index + 2),
        b'v' => ('\x0b', index + 2),
        b'f' => ('\x0c', index + 2),
        b'r' => ('\r', index + 2),
        b'e' => ('\x1b', index + 2),
        b' ' => (' ', index + 2),
        b'"' => ('"', index + 2),
        b'/' => ('/', index + 2),
        b'\\' => ('\\', index + 2),
        b'N' | b'L' | b'P' => ('\n', index + 2),
        b'_' => (' ', index + 2),
        b'x' => (hex_escape(bytes, index + 2, 2)?, index + 4),
        b'u' => (hex_escape(bytes, index + 2, 4)?, index + 6),
        b'U' => (hex_escape(bytes, index + 2, 8)?, index + 10),
        _ => return None,
    };
    Some((decoded, next))
}

/// The character a `\xXX`, `\uXXXX` or `\UXXXXXXXX` escape's hex digits encode. An invalid code
/// point becomes a newline, which can only split commands and so fails closed.
fn hex_escape(bytes: &[u8], start: usize, width: usize) -> Option<char> {
    let digits = bytes.get(start..start + width)?;
    let value = digits.iter().try_fold(0u32, |value, &digit| {
        char::from(digit)
            .to_digit(16)
            .map(|digit| value * 16 + digit)
    })?;
    Some(char::from_u32(value).unwrap_or('\n'))
}

/// The decoded scalar with shell comments removed: a `#` starts a comment at a word boundary
/// outside shell quotes and runs to the end of its line. The map gives each kept byte's offset in
/// `text`.
fn strip_shell_comments(text: &str) -> (String, Vec<usize>) {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut map = Vec::new();
    let mut index = 0;
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(open) = quote {
            if byte == open {
                quote = None;
            }
            out.push(byte);
            map.push(index);
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => {
                quote = Some(byte);
                out.push(byte);
                map.push(index);
                index += 1;
            }
            b'#' if index == 0
                || bytes[index - 1].is_ascii_whitespace()
                || matches!(bytes[index - 1], b';' | b'&' | b'|' | b'(') =>
            {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            _ => {
                out.push(byte);
                map.push(index);
                index += 1;
            }
        }
    }
    (String::from_utf8_lossy(&out).into_owned(), map)
}

/// A workflow line with its YAML comment removed. A block scalar's content lines also have their
/// shell comment removed, and `shell_comment` records that one started there: in a folded block
/// the shell comment runs to the end of the folded line, which covers the following same-indent
/// lines but not a more-indented one. `continuation` reads the shell-visible line: the
/// comment-stripped text before trimming, so a marker inside a comment or followed by whitespace
/// ends the command instead of joining the next line.
struct WorkflowLine<'a> {
    text: &'a str,
    shell_comment: bool,
    continuation: bool,
}

/// Workflow lines with YAML comments removed. A `#` inside a block scalar's content is literal
/// command text, not a comment, so those lines get only their shell comment stripped. A `#`
/// inside an inline quoted scalar is literal too, and the scalar may span lines, so its
/// continuation lines are kept verbatim until the closing quote.
fn workflow_lines(text: &str) -> Vec<WorkflowLine<'_>> {
    let mut lines = Vec::new();
    let mut block: Option<BlockState> = None;
    let mut quoted: Option<u8> = None;
    for line in text.lines() {
        if let Some(quote) = quoted {
            let end = closing_quote(line, quote);
            lines.push(WorkflowLine {
                text: end.map_or(line, |end| &line[..=end]),
                shell_comment: false,
                continuation: false,
            });
            if end.is_some() {
                quoted = None;
            }
            continue;
        }
        if let Some(state) = &mut block {
            if line.trim().is_empty() || block_line_continues(state, line) {
                let stripped = strip_shell_comment(line);
                lines.push(WorkflowLine {
                    text: stripped,
                    shell_comment: stripped.len() != line.len(),
                    continuation: ends_with_continuation(stripped),
                });
                continue;
            }
            block = None;
        }
        let stripped = strip_yaml_comment(line);
        if starts_block_scalar(stripped) {
            block = Some(BlockState {
                key_column: key_column(line),
                base: block_scalar_indent(stripped),
            });
        } else if let Some(quote) = unclosed_run_quote(stripped) {
            quoted = Some(quote);
        }
        lines.push(WorkflowLine {
            text: stripped,
            shell_comment: false,
            continuation: false,
        });
    }
    lines
}

/// A block scalar's content base: the explicit indicator's indentation, or the first content
/// line's indentation once one appears. Both are absolute columns.
struct BlockState {
    key_column: usize,
    base: Option<usize>,
}

/// True when a line belongs to the current block scalar, recording the first content line's
/// indentation as the block's base. A non-empty line at or past the base is content; a line
/// before it ends the block.
fn block_line_continues(state: &mut BlockState, line: &str) -> bool {
    let indent = yaml_indent(line);
    match state.base {
        Some(base) => indent >= base,
        None if indent > state.key_column => {
            state.base = Some(indent);
            true
        }
        None => false,
    }
}

/// The byte index of the closing quote of a YAML flow scalar, scanning from inside the scalar. A
/// doubled single quote escapes itself; a backslash escapes the next character in a double-quoted
/// scalar.
fn closing_quote(text: &str, quote: u8) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' && quote == b'"' {
            index += 2;
            continue;
        }
        if bytes[index] == quote {
            if quote == b'\'' && bytes.get(index + 1) == Some(&b'\'') {
                index += 2;
                continue;
            }
            return Some(index);
        }
        index += 1;
    }
    None
}

/// The quote character of a `run:` value that opens a flow scalar it does not close on the same
/// line. The scalar's continuation lines are content, not YAML comments.
fn unclosed_run_quote(line: &str) -> Option<u8> {
    let run_at = run_key_at(line)?;
    let value = strip_node_prefix(line[run_at + "run:".len()..].trim_start());
    let quote = match value.as_bytes().first()? {
        b'\'' => b'\'',
        b'"' => b'"',
        _ => return None,
    };
    closing_quote(&value[1..], quote).is_none().then_some(quote)
}

/// True when the shell-visible line ends in a continuation marker: a bash backslash or a
/// PowerShell backtick as its final byte, in an odd number, because a doubled marker escapes
/// itself instead of the newline. Pass the line with its shell comment removed and its trailing
/// whitespace intact: whitespace or a comment after the marker ends the command, and a marker
/// inside a comment is comment text.
fn ends_with_continuation(line: &str) -> bool {
    let marker = match line.as_bytes().last() {
        Some(&marker) if matches!(marker, b'\\' | b'`') => marker,
        _ => return false,
    };
    let trailing = line
        .bytes()
        .rev()
        .take_while(|&byte| byte == marker)
        .count();
    trailing % 2 == 1
}

/// True when a YAML line's value starts with a block-scalar indicator (`|` or `>`, with optional
/// chomping and indentation modifiers), as in `run: |`, `run: >-` or `- run: |2`. An anchor or tag
/// may sit between the key and the indicator.
fn starts_block_scalar(line: &str) -> bool {
    block_scalar_value(line).is_some()
}

/// The value of a line that carries a block-scalar indicator, after any leading anchor or tag.
fn block_scalar_value(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("- ").map_or(trimmed, str::trim_start);
    let value = match rest.split_once(':') {
        Some((_, value)) => value.trim_start(),
        None if matches!(rest.chars().next(), Some('|' | '>')) => rest,
        None => return None,
    };
    let value = strip_node_prefix(value);
    matches!(value.chars().next(), Some('|' | '>')).then_some(value)
}

/// The absolute content indentation an explicit block-scalar indicator declares (`|2`, `>2`,
/// including after a chomping indicator), measured from the key column as YAML does.
fn block_scalar_indent(line: &str) -> Option<usize> {
    let indicator = &block_scalar_value(line)?[1..];
    let digit = indicator
        .chars()
        .find_map(|ch| ch.to_digit(10))
        .filter(|digit| (1..=9).contains(digit))?;
    Some(key_column(line) + digit as usize)
}

/// The value after any leading YAML anchors (`&name`) and tags (`!tag`).
fn strip_node_prefix(value: &str) -> &str {
    let mut rest = value.trim_start();
    while let Some(stripped) = rest.strip_prefix(['&', '!']) {
        let end = stripped.find(char::is_whitespace).unwrap_or(stripped.len());
        rest = stripped[end..].trim_start();
    }
    rest
}

/// Where a workflow line's block scalar must end: the key offset (`run:` in `- run: |`), or the
/// first key character of any other syntax line.
fn key_column(line: &str) -> usize {
    run_key_at(line).unwrap_or_else(|| {
        let trimmed = line.trim_start();
        let after_dash = trimmed.strip_prefix("- ").map_or(trimmed, str::trim_start);
        line.len() - after_dash.len()
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunStyle {
    Literal,
    Folded,
}

/// How the quotes around a `run:` value are to be read. An inline quoted scalar's outer pair is
/// YAML syntax and never reaches the shell; block-scalar content and plain scalars carry only
/// shell quoting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarStyle {
    InlineQuoted,
    ShellText,
}

/// A `run:` scalar and the line spans that produced its text, so a `--run-ignored` maps back to
/// the command that holds it. `covered` is every line the block consumed, including commented or
/// blank lines that never produced text, so the caller does not scan them again as block starts.
struct RunBlock {
    text: String,
    lines: Vec<(usize, Range<usize>)>,
    covered: Range<usize>,
    scalar: ScalarStyle,
    /// The `run:` header line, or `None` when `index` is not a run command (an `env:` or matrix
    /// value, for example).
    header: Option<usize>,
}

impl RunBlock {
    fn single(index: usize, line: &str) -> Self {
        let line = strip_shell_comment(line).trim();
        Self {
            text: line.to_owned(),
            lines: vec![(index, 0..line.len())],
            covered: index..index + 1,
            scalar: ScalarStyle::ShellText,
            header: None,
        }
    }

    fn push_line(&mut self, index: usize, line: &str) {
        let start = self.text.len();
        self.text.push_str(line);
        self.lines.push((index, start..self.text.len()));
    }
}

/// The commands of the `run:` block holding `index`. A literal `|` block starts a new command at
/// each newline unless the previous line continues with `\` or a PowerShell backtick; an empty or
/// comment-only line ends that continuation. A folded `>` or plain scalar folds its lines into
/// one, except that a blank line is a paragraph break and stays a shell newline; a shell comment
/// started on a folded line covers the lines after it up to such a break. Both kinds also start
/// new commands at `;`, `&&`, `||`, `|` and `&`.
fn run_block(lines: &[WorkflowLine<'_>], index: usize) -> RunBlock {
    let indent = yaml_indent(lines[index].text);
    let parent = (0..index).rev().find(|&previous| {
        !lines[previous].text.trim().is_empty()
            && yaml_indent(lines[previous].text) < indent
            && run_key_at(lines[previous].text).is_some()
    });
    // Without a parent block, an inline `run:` line is its own header: a plain scalar may be
    // continued on the following lines, which YAML folds into the same command.
    let Some(parent) = parent.or_else(|| run_key_at(lines[index].text).map(|_| index)) else {
        return RunBlock::single(index, lines[index].text);
    };
    let header = lines[parent].text;
    let Some(run_at) = run_key_at(header) else {
        return RunBlock::single(index, lines[index].text);
    };
    let inline = header[run_at + "run:".len()..].trim();
    let after = strip_node_prefix(inline).trim();
    let (base, end) = block_extent(lines, parent, after);
    if end <= index {
        return RunBlock::single(index, lines[index].text);
    }
    let style = if after.starts_with('|') {
        RunStyle::Literal
    } else {
        RunStyle::Folded
    };
    let block_scalar = after.starts_with('|') || after.starts_with('>');
    let scalar = if !block_scalar && after.starts_with(['\'', '"']) {
        ScalarStyle::InlineQuoted
    } else {
        ScalarStyle::ShellText
    };
    let mut block = RunBlock {
        text: String::new(),
        lines: Vec::new(),
        covered: parent..end,
        scalar,
        header: Some(parent),
    };
    if !block_scalar && !after.is_empty() {
        block.push_line(parent, after);
    }
    let mut paragraph_break = false;
    // strip_shell_comment tracks quotes per physical line: a quote opened on one folded line or
    // an escaped quote is not modelled, so a `#` after one may be read as a comment start.
    // Accepted limitation.
    let mut commented = false;
    let mut more_indented = false;
    // The marker that ended the previous content line, when that marker was an unescaped line
    // continuation, and which kind of line has replaced its break since. YAML folds the break into
    // a space only when it preserves none; otherwise it keeps one break per blank line, and one
    // more when the marker line or the next content line is more-indented. A comment line
    // survives in both styles and blocks the join.
    let mut previous_marker: Option<u8> = None;
    let mut marker_more_indented = false;
    let mut skipped_comment = false;
    let mut skipped_blank = 0usize;
    // In a folded block, YAML does not fold a line indented past the block's base into the
    // previous line: the break before and after it stays a newline, so the shell sees a separate
    // command. A plain or quoted scalar folds every continuation line, whatever its indent.
    let preserve_more = block_scalar && style == RunStyle::Folded;
    for (offset, line) in lines[parent + 1..end].iter().enumerate() {
        let indent = yaml_indent(line.text);
        let more = preserve_more && indent > base;
        let text = line.text.trim();
        if text.is_empty() {
            if line.shell_comment {
                skipped_comment = true;
            } else {
                skipped_blank += 1;
            }
            if style == RunStyle::Literal {
                if !line.shell_comment {
                    paragraph_break = !block.text.is_empty();
                    commented = false;
                }
            } else if line.shell_comment {
                if more {
                    paragraph_break = !block.text.is_empty();
                    commented = false;
                    more_indented = true;
                } else {
                    commented = true;
                    more_indented = false;
                }
            } else {
                paragraph_break = !block.text.is_empty();
                commented = false;
                more_indented = false;
            }
            continue;
        }
        // A comment on a base-indent folded line covers the same-indent lines folded after it,
        // but the preserved break before a more-indented line ends that comment.
        if commented && !more {
            continue;
        }
        if !block.text.is_empty() {
            // YAML turns the break after a trailing marker into a space unless it preserves the
            // break (a literal block, a more-indented folded line or a paragraph break). Bash
            // keeps a backslash-escaped space inside the word but removes a backslash-newline
            // pair, so a preserved break after a marker is a continuation and the marker goes;
            // an escaped space keeps the marker, which the shell tokenizer reads as text. A
            // backtick only continues in a `|` block: in `>` bash opens a command substitution.
            let preserve = style == RunStyle::Literal || paragraph_break || more_indented || more;
            if preserve {
                let continues = match (style, previous_marker) {
                    (RunStyle::Literal, Some(_)) => !skipped_comment && skipped_blank == 0,
                    (RunStyle::Folded, Some(b'\\')) => {
                        !skipped_comment
                            && skipped_blank + usize::from(marker_more_indented || more) == 1
                    }
                    _ => false,
                };
                if continues {
                    block.text.pop();
                    if let Some((_, span)) = block.lines.last_mut() {
                        span.end = block.text.len();
                    }
                    block.text.push(' ');
                } else {
                    block.text.push('\n');
                }
            } else {
                block.text.push(' ');
            }
        }
        paragraph_break = false;
        block.push_line(parent + 1 + offset, text);
        previous_marker = if line.continuation {
            line.text.as_bytes().last().copied()
        } else {
            None
        };
        marker_more_indented = more && previous_marker.is_some();
        skipped_comment = false;
        skipped_blank = 0;
        more_indented = more;
        commented = style == RunStyle::Folded && line.shell_comment && !more;
    }
    block
}

/// The content base and exclusive end of the `run:` block under `parent`. A block scalar's base is
/// its explicit indicator or its first content line's indentation; a plain or quoted scalar folds
/// lines indented past the key, and its base is the first continuation line.
fn block_extent(lines: &[WorkflowLine<'_>], parent: usize, after: &str) -> (usize, usize) {
    let key_column = key_column(lines[parent].text);
    let explicit = if after.starts_with(['|', '>']) {
        block_scalar_indent(lines[parent].text)
    } else {
        None
    };
    let mut base = explicit;
    let mut end = lines.len();
    for (offset, line) in lines[parent + 1..].iter().enumerate() {
        // A block scalar's `# note` line is content, not a blank line, even though its shell
        // comment left no command text; it still fixes the block's base indentation.
        if line.text.trim().is_empty() && !line.shell_comment {
            continue;
        }
        let indent = yaml_indent(line.text);
        match base {
            Some(base) if indent >= base => {}
            Some(_) => {
                end = parent + 1 + offset;
                break;
            }
            None if indent > key_column => base = Some(indent),
            None => {
                end = parent + 1 + offset;
                break;
            }
        }
    }
    (base.unwrap_or(key_column + 1), end)
}

/// Byte offset of the `run:` key in a workflow line, if the line carries one, including the
/// `- run:` sequence-item form.
fn run_key_at(line: &str) -> Option<usize> {
    let trimmed = line.trim_start();
    let after_dash = trimmed.strip_prefix("- ").map_or(trimmed, str::trim_start);
    let key_start = line.len() - after_dash.len();
    after_dash.starts_with("run:").then_some(key_start)
}

/// The shell commands in a run block: separators inside quotes do not split, and a newline is
/// always a separator (a literal block's line break or a folded block's paragraph break).
fn shell_commands(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut commands = Vec::new();
    let mut start = 0;
    let mut index = 0;
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        if let Some(open) = quote {
            if bytes[index] == open {
                quote = None;
            }
            index += 1;
            continue;
        }
        let separator = match bytes[index] {
            b'\'' | b'"' => {
                quote = Some(bytes[index]);
                index += 1;
                continue;
            }
            b';' => 1,
            b'&' if bytes.get(index + 1) == Some(&b'&') => 2,
            b'|' if bytes.get(index + 1) == Some(&b'|') => 2,
            b'&' if is_redirection_ampersand(bytes, index) => {
                index += 1;
                continue;
            }
            b'&' | b'|' => 1,
            b'\n' => 1,
            _ => {
                index += 1;
                continue;
            }
        };
        commands.push(start..index);
        index += separator;
        start = index;
    }
    commands.push(start..bytes.len());
    commands.retain(|range| !text[range.clone()].trim().is_empty());
    commands
}

/// True when `&` belongs to a redirection rather than a background separator: `2>&1`, `>&2`,
/// `<&0` and `&> file` are one shell word, not a command boundary.
fn is_redirection_ampersand(bytes: &[u8], index: usize) -> bool {
    bytes.get(index + 1) == Some(&b'>') || (index > 0 && matches!(bytes[index - 1], b'>' | b'<'))
}

/// A shell word: its quoting removed, with the byte offset where it starts in the command.
struct ShellToken {
    value: String,
    start: usize,
}

/// Split a command into shell words. Quotes group whitespace and are removed, and a backslash or
/// backtick escapes the next character. A marker followed by a newline is a continuation and the
/// pair is removed; one followed by any other whitespace keeps the whitespace literally, which is
/// what the space YAML folds after a trailing marker becomes.
fn shell_tokens(command: &str) -> Vec<ShellToken> {
    let mut tokens = Vec::new();
    let mut chars = command.char_indices().peekable();
    while let Some(&(start, ch)) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let mut value = String::new();
        while let Some(&(_, ch)) = chars.peek() {
            match ch {
                '\'' => {
                    chars.next();
                    for (_, quoted) in chars.by_ref() {
                        if quoted == '\'' {
                            break;
                        }
                        value.push(quoted);
                    }
                }
                '"' => {
                    chars.next();
                    while let Some((_, quoted)) = chars.next() {
                        match quoted {
                            '"' => break,
                            '\\' | '`' => {
                                if let Some((_, escaped)) = chars.next()
                                    && !escaped.is_whitespace()
                                {
                                    value.push(escaped);
                                }
                            }
                            other => value.push(other),
                        }
                    }
                }
                '\\' | '`' => {
                    chars.next();
                    match chars.next() {
                        Some((_, '\n')) => break,
                        Some((_, escaped)) => value.push(escaped),
                        None => {}
                    }
                }
                other if other.is_whitespace() => break,
                other => {
                    value.push(other);
                    chars.next();
                }
            }
        }
        tokens.push(ShellToken { value, start });
    }
    tokens
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IgnoredMode {
    Default,
    Only,
    All,
}

/// The ignored-test mode a command requests. `None` when the command names no ignored-test flag
/// or when its flags are malformed, duplicated or contradictory, so the caller fails closed.
/// `--ignored` and `--include-ignored` are nextest's documented libtest-style arguments,
/// equivalent to `--run-ignored ignored-only` and `--run-ignored all`; 0.9.152's clap parser
/// only accepts them after `--`, but the policy scans them wherever the shell would, so a later
/// version cannot open a bypass.
fn ignored_mode(tokens: &[ShellToken]) -> Option<IgnoredMode> {
    let mut mode: Option<IgnoredMode> = None;
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index].value.as_str();
        let requested = if token == "--run-ignored" {
            index += 1;
            parse_ignored_mode(tokens.get(index)?.value.as_str())?
        } else if let Some(value) = token.strip_prefix("--run-ignored=") {
            parse_ignored_mode(value)?
        } else if token == "--ignored" {
            IgnoredMode::Only
        } else if token == "--include-ignored" {
            IgnoredMode::All
        } else {
            index += 1;
            continue;
        };
        if mode.replace(requested).is_some() {
            return None;
        }
        index += 1;
    }
    mode
}

/// Nextest's `--run-ignored` values; `ignored-only` is the alias its help names for `--ignored`.
fn parse_ignored_mode(value: &str) -> Option<IgnoredMode> {
    match value {
        "default" => Some(IgnoredMode::Default),
        "only" | "ignored-only" => Some(IgnoredMode::Only),
        "all" => Some(IgnoredMode::All),
        _ => None,
    }
}

/// The byte offsets of every token that names an ignored-test mode, however it is spelled.
fn ignored_flags(tokens: &[ShellToken]) -> Vec<usize> {
    tokens
        .iter()
        .filter(|token| {
            token.value == "--ignored"
                || token.value == "--include-ignored"
                || token.value == "--run-ignored"
                || token.value.starts_with("--run-ignored=")
        })
        .map(|token| token.start)
        .collect()
}

/// A command is filtered only when every ignored-test flag selects the `only` mode and every
/// `-E`/`--filterset` expression is a positive `test(...)` naming the selected tests.
fn run_ignored_is_filtered(tokens: &[ShellToken]) -> bool {
    ignored_mode(tokens) == Some(IgnoredMode::Only)
        && filter_expressions(tokens).is_some_and(|filters| {
            filters
                .iter()
                .all(|expression| is_positive_test_filter(expression))
        })
}

/// Every `-E`/`--filterset` expression before a `--` in a command, with shell quotes removed.
/// Nextest rejects filters after `--` (exit 96), so they cannot have selected tests. `None` when
/// an option is missing its value or the command carries no filter.
fn filter_expressions(tokens: &[ShellToken]) -> Option<Vec<&str>> {
    let mut filters = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index].value.as_str();
        if token == "--" {
            break;
        }
        let expression = if token == "-E" || token == "--filterset" {
            index += 1;
            tokens.get(index)?.value.as_str()
        } else if let Some(expression) = token.strip_prefix("--filterset=") {
            expression
        } else if let Some(expression) = token.strip_prefix("-E") {
            expression.strip_prefix('=').unwrap_or(expression)
        } else if let Some(expression) = short_filter(token) {
            if expression.is_empty() {
                index += 1;
                tokens.get(index)?.value.as_str()
            } else {
                expression
            }
        } else {
            index += 1;
            continue;
        };
        filters.push(expression);
        index += 1;
    }
    (!filters.is_empty()).then_some(filters)
}

/// The attached value of a single-dash short-option cluster containing `E` (`-rE expr`,
/// `-rEall()`), or an empty slice when the value is the next token. Nextest's only `E` short
/// option is `-E`/`--filterset`.
fn short_filter(token: &str) -> Option<&str> {
    if token.starts_with("--") {
        return None;
    }
    let cluster = token.strip_prefix('-')?;
    let (_, expression) = cluster.split_once('E')?;
    Some(expression.strip_prefix('=').unwrap_or(expression))
}

/// A single `test(...)` atom whose regular expression names the selected tests. Compound or
/// negated expressions are rejected rather than parsed, so a new shape fails closed. Only the
/// regex form `test(/.../)` is accepted; nextest's exact and substring forms are not. A marker
/// inside an alternation or beside a wildcard (`test(/game_data_|.)`) names the marker but still
/// selects every ignored test, so the regex may hold only the literal marker and anchors.
fn is_positive_test_filter(expression: &str) -> bool {
    let expression = expression.trim();
    let Some(inner) = expression
        .strip_prefix("test(")
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return false;
    };
    let Some(body) = inner
        .strip_prefix('/')
        .and_then(|rest| rest.strip_suffix('/'))
    else {
        return false;
    };
    (body.contains("test_title") || body.contains("game_data_")) && is_literal_filter_regex(body)
}

/// True when a filter regex adds no construct that can select text the literal marker does not.
/// `^` and `$` are anchors and only narrow the selection; a backslash may escape punctuation.
/// Classes, groups, repetition and alternation all widen it, and `\d`-style escapes stand for a
/// whole class, so both are rejected.
fn is_literal_filter_regex(body: &str) -> bool {
    let bytes = body.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => {
                let Some(&escaped) = bytes.get(index + 1) else {
                    return false;
                };
                if escaped.is_ascii_alphanumeric() {
                    return false;
                }
                index += 2;
            }
            b'^' | b'$' => index += 1,
            b'|' | b'.' | b'*' | b'+' | b'?' | b'(' | b')' | b'[' | b']' | b'{' | b'}' => {
                return false;
            }
            _ => index += 1,
        }
    }
    true
}

/// Runner labels that select the machine holding a copy of the game. GitHub compares runner
/// labels case-insensitively, so every comparison lowercases the workflow line first.
const SELF_HOSTED_LABELS: &[&str] = &["self-hosted", "amd-gpu"];

fn line_mentions_self_hosted(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    SELF_HOSTED_LABELS.iter().any(|label| lower.contains(label))
}

/// GitHub-hosted runner label families. A job counts as self-hosted unless every `runs-on` value
/// is a plain literal from one of these families; `${{ ... }}`, a mapping (`group:`/`labels:`),
/// a block list, or any other literal fails closed.
const HOSTED_RUNNER_PREFIXES: &[&str] = &["ubuntu-", "windows-", "macos-"];

fn is_hosted_runner_label(label: &str) -> bool {
    let label = label.trim().trim_matches(['"', '\'']);
    HOSTED_RUNNER_PREFIXES
        .iter()
        .any(|prefix| label.starts_with(prefix))
}

fn runs_on_is_hosted(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.contains("${{") {
        return false;
    }
    if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        return inner.split(',').all(is_hosted_runner_label);
    }
    is_hosted_runner_label(value)
}

fn workflow_may_be_self_hosted(lines: &[&str]) -> bool {
    for line in lines {
        if line_mentions_self_hosted(line) {
            return true;
        }
        let Some(value) = line.trim().strip_prefix("runs-on:") else {
            continue;
        };
        if !runs_on_is_hosted(value) {
            return true;
        }
    }
    false
}

/// Rules for a workflow that runs on a self-hosted runner: that machine holds a copy of the
/// game, so the workflow may not upload artifacts or caches, may not be triggered from a fork
/// (`pull_request`) or an issue comment, and every self-hosted job carries the repository guard.
/// Only `push` to `main`, `schedule` and `workflow_dispatch` are allowed.
fn check_self_hosted_workflow(path: &Path, bytes: &[u8]) -> Vec<Finding> {
    if !is_workflow_file(path) {
        return Vec::new();
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().map(strip_yaml_comment).collect();
    if !workflow_may_be_self_hosted(&lines) {
        return Vec::new();
    }
    let mut findings = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("upload-") && lower.contains("artifact") {
            findings.push(finding(
                path,
                Some(index + 1),
                FindingKind::SelfHostedGuardrail("uploads artifacts".to_owned()),
            ));
        }
        if lower.contains("actions/cache") || lower.contains("rust-cache") {
            findings.push(finding(
                path,
                Some(index + 1),
                FindingKind::SelfHostedGuardrail("caches dependencies".to_owned()),
            ));
        }
    }
    findings.extend(check_self_hosted_triggers(path, &lines));
    findings.extend(check_self_hosted_job_guards(path, &lines));
    findings
}

/// One `on:` event, with whether a `push` is restricted to `main` and no tags.
struct TriggerEntry {
    name: String,
    main_only_push: bool,
}

fn check_self_hosted_triggers(path: &Path, lines: &[&str]) -> Vec<Finding> {
    let Some((start, end)) = workflow_on_block(lines) else {
        return vec![finding(
            path,
            None,
            FindingKind::SelfHostedGuardrail("has no on: trigger block".to_owned()),
        )];
    };
    let Some(triggers) = on_block_triggers(lines, start, end) else {
        return vec![finding(
            path,
            Some(start + 1),
            FindingKind::SelfHostedGuardrail("has an unparsable trigger block".to_owned()),
        )];
    };
    triggers
        .into_iter()
        .filter_map(|(trigger, line)| match trigger.name.as_str() {
            "schedule" | "workflow_dispatch" => None,
            "push" if trigger.main_only_push => None,
            "push" => Some(finding(
                path,
                Some(line + 1),
                FindingKind::SelfHostedGuardrail("push is not restricted to main".to_owned()),
            )),
            other => Some(finding(
                path,
                Some(line + 1),
                FindingKind::SelfHostedGuardrail(format!("trigger `{other}`")),
            )),
        })
        .collect()
}

/// Every trigger of the top-level `on:` node, whatever YAML shape it takes: an inline or following
/// flow sequence or mapping, a block sequence, a block mapping, or a plain scalar. `None` when a
/// shape cannot be read, so the caller fails closed instead of silently missing a trigger.
fn on_block_triggers(
    lines: &[&str],
    start: usize,
    end: usize,
) -> Option<Vec<(TriggerEntry, usize)>> {
    let head = lines[start].trim_start();
    let value = head
        .strip_prefix("on:")
        .or_else(|| head.strip_prefix("\"on\":"))
        .or_else(|| head.strip_prefix("'on':"))
        .unwrap_or_default()
        .trim();
    if !value.is_empty() {
        let entries = flow_or_scalar_triggers(value)?;
        return Some(entries.into_iter().map(|entry| (entry, start)).collect());
    }
    let base = lines[start + 1..end]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| yaml_indent(line))
        .min()?;
    let children: Vec<(usize, &str)> = lines[start + 1..end]
        .iter()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty() && yaml_indent(line) == base)
        .map(|(offset, line)| (start + 1 + offset, line.trim_start()))
        .collect();
    let line = children.first()?.0;
    let first = children.first()?.1;
    if first.starts_with('-') {
        block_sequence_triggers(&children)
    } else if first.starts_with('[') || first.starts_with('{') {
        // A flow collection may continue on indented lines, which YAML folds with spaces.
        let joined = lines[start + 1..end]
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let entries = flow_or_scalar_triggers(&joined)?;
        Some(entries.into_iter().map(|entry| (entry, line)).collect())
    } else if first.contains(':') {
        block_mapping_triggers(lines, &children, end)
    } else {
        plain_scalar_triggers(lines, start, end)
    }
}

fn block_mapping_triggers(
    lines: &[&str],
    children: &[(usize, &str)],
    end: usize,
) -> Option<Vec<(TriggerEntry, usize)>> {
    let mut triggers = Vec::new();
    for &(index, text) in children {
        let name = trigger_key(text)?;
        let main_only_push = name == "push" && push_is_main_only(lines, index, end);
        triggers.push((
            TriggerEntry {
                name,
                main_only_push,
            },
            index,
        ));
    }
    (!triggers.is_empty()).then_some(triggers)
}

/// The supported form is the inline mapping on the item (`- push: {branches: [main]}`); a
/// nested `branches:` block under a sequence-item `push:` is fail-closed (not main-only).
fn block_sequence_triggers(children: &[(usize, &str)]) -> Option<Vec<(TriggerEntry, usize)>> {
    let mut triggers = Vec::new();
    for &(index, text) in children {
        let item = text.strip_prefix('-')?.trim();
        if item.is_empty() {
            return None;
        }
        let (name, value) = match item.split_once(':') {
            Some((name, value)) => (name.trim(), value.trim()),
            None => (item, ""),
        };
        let name = strip_quotes(name).to_owned();
        if !is_event_name(&name) {
            return None;
        }
        triggers.push((
            TriggerEntry {
                main_only_push: name == "push" && push_flow_is_main_only(value),
                name,
            },
            index,
        ));
    }
    (!triggers.is_empty()).then_some(triggers)
}

fn plain_scalar_triggers(
    lines: &[&str],
    start: usize,
    end: usize,
) -> Option<Vec<(TriggerEntry, usize)>> {
    let mut first = None;
    let mut folded = Vec::new();
    for (offset, line) in lines[start + 1..end].iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        first.get_or_insert(start + 1 + offset);
        folded.push(line.trim());
    }
    let name = strip_quotes(&folded.join(" ")).to_owned();
    is_event_name(&name).then(|| {
        vec![(
            TriggerEntry {
                name,
                main_only_push: false,
            },
            first.unwrap_or(start),
        )]
    })
}

fn flow_or_scalar_triggers(value: &str) -> Option<Vec<TriggerEntry>> {
    let value = value.trim();
    if let Some(inner) = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        let mut triggers = Vec::new();
        for field in split_flow_fields(inner, ',')? {
            let name = strip_quotes(field.trim()).to_owned();
            if !is_event_name(&name) {
                return None;
            }
            triggers.push(TriggerEntry {
                name,
                main_only_push: false,
            });
        }
        return (!triggers.is_empty()).then_some(triggers);
    }
    if let Some(inner) = value
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    {
        let mut triggers = Vec::new();
        for field in split_flow_fields(inner, ',')? {
            let field = field.trim();
            if field.is_empty() {
                continue;
            }
            let (name, value) = field.split_once(':')?;
            let name = strip_quotes(name.trim()).to_owned();
            if !is_event_name(&name) {
                return None;
            }
            triggers.push(TriggerEntry {
                main_only_push: name == "push" && push_flow_is_main_only(value.trim()),
                name,
            });
        }
        return (!triggers.is_empty()).then_some(triggers);
    }
    let name = strip_quotes(value).to_owned();
    is_event_name(&name).then(|| {
        vec![TriggerEntry {
            name,
            main_only_push: false,
        }]
    })
}

fn is_event_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Split a flow collection's contents at top-level separators, respecting nested brackets and
/// quotes. `None` means the node is unbalanced, so the caller fails closed.
fn split_flow_fields(text: &str, separator: char) -> Option<Vec<&str>> {
    let bytes = text.as_bytes();
    let mut fields = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(open) if byte == open => quote = None,
            Some(open) if byte == b'\\' && open == b'"' => index += 1,
            Some(_) => {}
            None => match byte {
                b'\'' | b'"' => quote = Some(byte),
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth = depth.checked_sub(1)?,
                _ if depth == 0 && byte == separator as u8 => {
                    fields.push(&text[start..index]);
                    start = index + 1;
                }
                _ => {}
            },
        }
        index += 1;
    }
    if quote.is_some() || depth != 0 {
        return None;
    }
    fields.push(&text[start..]);
    Some(fields)
}

/// A `push` filter inside a flow mapping is main-only when it names `branches: [main]` and no
/// `tags`/`tags-ignore`. Every other shape (empty, plain, unterminated) is not main-only.
fn push_flow_is_main_only(value: &str) -> bool {
    let value = value.trim();
    let Some(inner) = value
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    let Some(fields) = split_flow_fields(inner, ',') else {
        return false;
    };
    let mut branches: Option<Vec<String>> = None;
    for field in fields {
        let field = field.trim();
        if field.is_empty() {
            continue;
        }
        let Some((key, value)) = field.split_once(':') else {
            return false;
        };
        match strip_quotes(key.trim()) {
            "branches" => branches = Some(flow_list(value)),
            "tags" | "tags-ignore" => return false,
            _ => {}
        }
    }
    branches.as_deref().is_some_and(|names| names == ["main"])
}

fn flow_list(value: &str) -> Vec<String> {
    let value = value.trim();
    let Some(inner) = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    else {
        let name = strip_quotes(value);
        return if name.is_empty() {
            Vec::new()
        } else {
            vec![name.to_owned()]
        };
    };
    split_flow_fields(inner, ',')
        .unwrap_or_default()
        .into_iter()
        .map(|item| strip_quotes(item.trim()).to_owned())
        .filter(|item| !item.is_empty())
        .collect()
}

/// The top-level `on:` block: the line index and the index one past its last child.
fn workflow_on_block(lines: &[&str]) -> Option<(usize, usize)> {
    let start = lines.iter().position(|line| {
        let trimmed = line.trim_start();
        yaml_indent(line) == 0
            && (trimmed.starts_with("on:")
                || trimmed.starts_with("\"on\":")
                || trimmed.starts_with("'on':"))
    })?;
    let end = lines[start + 1..]
        .iter()
        .position(|line| !line.trim().is_empty() && yaml_indent(line) == 0)
        .map_or(lines.len(), |offset| start + 1 + offset);
    Some((start, end))
}

fn trigger_key(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let (key, _) = trimmed.split_once(':')?;
    let key = key.trim().trim_matches(['"', '\'']);
    (!key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'))
    .then(|| key.to_owned())
}

fn push_is_main_only(lines: &[&str], key_index: usize, end: usize) -> bool {
    let trimmed = lines[key_index].trim_start();
    let Some((key, value)) = trimmed.split_once(':') else {
        return false;
    };
    if strip_quotes(key.trim()) != "push" {
        return false;
    }
    let value = value.trim();
    if !value.is_empty() {
        return push_flow_is_main_only(value);
    }
    let indent = yaml_indent(lines[key_index]);
    let block_end = lines[key_index + 1..end]
        .iter()
        .position(|line| !line.trim().is_empty() && yaml_indent(line) <= indent)
        .map_or(end, |offset| key_index + 1 + offset);
    let mut branches: Option<Vec<String>> = None;
    let mut has_tags = false;
    let mut index = key_index + 1;
    while index < block_end {
        let trimmed = lines[index].trim_start();
        if let Some((key, _)) = trimmed.split_once(':')
            && matches!(strip_quotes(key.trim()), "tags" | "tags-ignore")
        {
            has_tags = true;
        }
        if let Some(rest) = trimmed.strip_prefix("branches:") {
            let rest = rest.trim();
            if rest.is_empty() {
                let mut names = Vec::new();
                for child in &lines[index + 1..block_end] {
                    let child = child.trim();
                    if child.is_empty() {
                        continue;
                    }
                    if let Some(item) = child.strip_prefix('-') {
                        names.push(strip_quotes(item.trim()).to_owned());
                    } else {
                        break;
                    }
                }
                branches = Some(names);
            } else {
                branches = Some(inline_list(rest));
            }
        }
        index += 1;
    }
    !has_tags && branches.as_deref().is_some_and(|names| names == ["main"])
}

/// Every self-hosted job carries `if: github.repository == '<owner>/emax' &&
/// github.event_name != 'pull_request'` as a second guard (`.claude/rules/ci-workflows.md`). The
/// owner half is read as the expression, not a fixed name, so the check holds for a fork.
fn check_self_hosted_job_guards(path: &Path, lines: &[&str]) -> Vec<Finding> {
    let Some(jobs) = lines
        .iter()
        .position(|line| yaml_indent(line) == 0 && line.trim_start().starts_with("jobs:"))
    else {
        return Vec::new();
    };
    let jobs_end = lines[jobs + 1..]
        .iter()
        .position(|line| !line.trim().is_empty() && yaml_indent(line) == 0)
        .map_or(lines.len(), |offset| jobs + 1 + offset);
    let Some(job_indent) = lines[jobs + 1..jobs_end]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| yaml_indent(line))
        .min()
    else {
        return Vec::new();
    };
    let starts: Vec<usize> = (jobs + 1..jobs_end)
        .filter(|&index| !lines[index].trim().is_empty() && yaml_indent(lines[index]) == job_indent)
        .collect();
    let mut findings = Vec::new();
    for (position, &start) in starts.iter().enumerate() {
        let end = starts.get(position + 1).copied().unwrap_or(jobs_end);
        let block = &lines[start..end];
        if !block.iter().any(|line| line_mentions_self_hosted(line)) {
            continue;
        }
        let child_indent = block[1..]
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| yaml_indent(line))
            .min()
            .unwrap_or(job_indent + 1);
        if block
            .iter()
            .any(|line| yaml_indent(line) == child_indent && line_has_repository_guard(line))
        {
            continue;
        }
        let name = strip_quotes(lines[start].trim_start().trim_end_matches(':').trim());
        findings.push(finding(
            path,
            Some(start + 1),
            FindingKind::SelfHostedGuardrail(format!(
                "job `{name}` has no repository and pull_request guard"
            )),
        ));
    }
    findings
}

/// Presence-only, not semantic: any `if:` that names both expressions passes, even one with the
/// opposite meaning. The independent trigger check (only `push` to `main`, `schedule` and
/// `workflow_dispatch`) is the real guard.
fn line_has_repository_guard(line: &str) -> bool {
    let Some(value) = line.trim_start().strip_prefix("if:") else {
        return false;
    };
    let compact: String = value
        .chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '"' | '\''))
        .collect();
    compact.contains("github.repository==") && compact.contains("github.event_name!=pull_request")
}

fn inline_list(value: &str) -> Vec<String> {
    let value = value.trim();
    let Some(inner) = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    else {
        return vec![strip_quotes(value).to_owned()];
    };
    inner
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| strip_quotes(item).to_owned())
        .collect()
}

fn strip_quotes(value: &str) -> &str {
    value.trim_matches(['"', '\''])
}

/// YAML comments start at `#` when it is the first character or follows whitespace, outside any
/// quoted scalar. Inside a double-quoted scalar a backslash escapes the next character, and inside
/// a single-quoted one a doubled quote escapes itself, so neither closes the scalar.
fn strip_yaml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(b'"') if byte == b'\\' => {
                index += 2;
                continue;
            }
            Some(b'\'') if byte == b'\'' && bytes.get(index + 1) == Some(&b'\'') => {
                index += 2;
                continue;
            }
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None if matches!(byte, b'\'' | b'"') => quote = Some(byte),
            None if byte == b'#' && (index == 0 || bytes[index - 1].is_ascii_whitespace()) => {
                return &line[..index];
            }
            None => {}
        }
        index += 1;
    }
    line
}

/// Shell comments start at an unquoted `#` that begins a word; a `#` inside single or double
/// quotes is command text. A comment runs to the end of its line, so the rest of a block's
/// command stream ends there.
fn strip_shell_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    for (index, byte) in bytes.iter().enumerate() {
        match quote {
            Some(open) if *byte == open => quote = None,
            Some(_) => {}
            None if matches!(byte, b'\'' | b'"') => quote = Some(*byte),
            None if *byte == b'#'
                && (index == 0
                    || bytes[index - 1].is_ascii_whitespace()
                    || matches!(bytes[index - 1], b';' | b'&' | b'|' | b'(')) =>
            {
                return &line[..index];
            }
            None => {}
        }
    }
    line
}

fn yaml_indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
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

fn check_name(path: &Path) -> Vec<Finding> {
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

fn a5_artifact_name(path: &Path) -> Option<String> {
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

fn is_snapshot(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("snap"))
}

/// The DLLs the generated test title imports. A snapshot may name only these (or a redacted
/// placeholder): anything else is evidence of a real title's import table.
const SYNTHETIC_TITLE_DLLS: &[&str] = &["kernelx.dll", "xgameruntime.dll", "xaudio2_9.dll"];

fn is_synthetic_title_dll(dll: &str) -> bool {
    let dll = dll.to_ascii_lowercase();
    dll.starts_with("emax_synthetic_")
        || dll == "[redacted]"
        || SYNTHETIC_TITLE_DLLS.contains(&dll.as_str())
}

fn line_dll_name(line: &str) -> Option<&str> {
    let start = line.find("\"dll\"")?;
    let rest = line[start + "\"dll\"".len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn is_json_data(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("json") || extension.eq_ignore_ascii_case("jsonl")
        })
}

fn line_has_true_key(line: &str, key: &str) -> bool {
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

/// Account segments that stand for a person rather than naming one, so they may appear in
/// examples. A real account name is never allowed.
const PLACEHOLDER_ACCOUNTS: &[&str] = &[
    "someone",
    "example-user",
    "runneradmin",
    "runner",
    "public",
    "<user>",
    "<name>",
    "<account>",
    "<username>",
];

/// Windows' built-in profile folders, not people: allowed after `C:\Users\`, but a Linux home
/// directory named `default` is still an account name.
const WINDOWS_PROFILE_FOLDERS: &[&str] = &["default", "all users"];

fn line_has_user_path(line: &str) -> bool {
    let bytes = line.as_bytes();
    (0..bytes.len()).any(|at| {
        if is_users_at(bytes, at) {
            return drive_before_users(bytes, at)
                && user_account_after_users(bytes, at + 5).is_some_and(|start| {
                    account_at(bytes, start).is_some() && !is_placeholder_at(bytes, start)
                });
        }
        if bytes[at..].starts_with(b"/home/") {
            return account_at(bytes, at + 6).is_some_and(|name| !is_placeholder(name));
        }
        false
    })
}

/// One or two separators may sit on either side of `Users`: a single one is a path, and a
/// doubled one is the same path inside an ordinary Rust, JSON or TOML string literal.
fn drive_before_users(bytes: &[u8], users_at: usize) -> bool {
    let mut index = users_at;
    let mut separators = 0;
    while separators < 2 && index > 0 && matches!(bytes[index - 1], b'\\' | b'/') {
        separators += 1;
        index -= 1;
    }
    if separators == 0 || index < 2 {
        return false;
    }
    bytes[index - 1] == b':'
        && bytes[index - 2].is_ascii_alphabetic()
        && (index < 3 || !bytes[index - 3].is_ascii_alphanumeric())
}

/// The byte just past one or two separators that follow `Users`, if there are any.
fn user_account_after_users(bytes: &[u8], start: usize) -> Option<usize> {
    if !matches!(bytes.get(start), Some(b'\\' | b'/')) {
        return None;
    }
    let mut index = start + 1;
    if matches!(bytes.get(index), Some(b'\\' | b'/')) {
        index += 1;
    }
    Some(index)
}

/// A placeholder may contain a space (`all users`), so it is matched against the raw bytes and
/// must end at a non-account byte.
fn is_placeholder_at(bytes: &[u8], start: usize) -> bool {
    PLACEHOLDER_ACCOUNTS
        .iter()
        .chain(WINDOWS_PROFILE_FOLDERS)
        .any(|account| {
            let account = account.as_bytes();
            bytes
                .get(start..start + account.len())
                .is_some_and(|window| window.eq_ignore_ascii_case(account))
                && bytes
                    .get(start + account.len())
                    .is_none_or(|byte| !is_account_byte(*byte))
        })
}

fn is_users_at(bytes: &[u8], at: usize) -> bool {
    bytes
        .get(at..at + 5)
        .is_some_and(|window| window.eq_ignore_ascii_case(b"users"))
}

fn account_at(bytes: &[u8], start: usize) -> Option<&[u8]> {
    let rest = bytes.get(start..)?;
    let end = rest
        .iter()
        .position(|byte| !is_account_byte(*byte))
        .unwrap_or(rest.len());
    (end > 0).then_some(&rest[..end])
}

fn is_account_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(byte, b'_' | b'-' | b'.' | b'%' | b'$' | b'*' | b'<' | b'>')
}

fn is_placeholder(name: &[u8]) -> bool {
    PLACEHOLDER_ACCOUNTS
        .iter()
        .any(|account| account.as_bytes().eq_ignore_ascii_case(name))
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

/// A text-valid file that starts with executable magic is a renaming of an image that lost its
/// NUL bytes, not source text.
fn has_executable_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"MZ") || bytes.starts_with(b"\x7fELF")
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
                "the ignore rules keep untracked {name} out of the listing"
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
}
