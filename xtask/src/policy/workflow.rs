//! Workflow checks: ignored-test filters and self-hosted runner guardrails.

use std::path::Path;

use super::shell::{
    RunBlock, ScalarStyle, decode_quoted_scalar, ignored_flags, run_block, run_ignored_is_filtered,
    shell_commands, shell_tokens, strip_shell_comments, strip_yaml_comment, unquote_scalar,
    workflow_lines, yaml_indent,
};
use super::{Finding, FindingKind, display_path, finding};

/// The hosted CI selects ignored tests with `test(/test_title/)` alone, so a game-data test
/// (`EMAX_GAME_DIR`, never hosted) must not carry that marker in its nextest path or name. The
/// scanned path is the file path; the name is the declared function, and a `test_title` module
/// declaration also puts the marker in every test name inside it. Comments are not declarations.
/// A `#[path = "..."] mod name;` declaration is not resolved, so a module pointing at a file whose
/// path carries `test_title` is missed. Accepted limitation: resolving it would need a module-tree
/// walk the policy does not have.
pub(super) fn check_game_data_test_names(path: &Path, bytes: &[u8]) -> Vec<Finding> {
    let display = display_path(path);
    // The policy's own tests embed the marker in fixtures, so only that source is exempt.
    if !display.ends_with(".rs")
        || display == "xtask/src/policy.rs"
        || display == "xtask/src/policy/mod.rs"
    {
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
pub(super) fn declared_names<'a>(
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

pub(super) fn is_workflow_file(path: &Path) -> bool {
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
pub(super) const ALLOWED_IGNORED_COMMANDS: &[&str] = &[
    "cargo nextest run --workspace --profile ci --run-ignored only -E 'test(/test_title/)' --no-tests=fail",
    "cargo nextest run --workspace --profile ci --run-ignored only -E 'test(/^game_data_/)' --failure-output never --success-output never",
];

/// Reports every occurrence of an ignored-test flag in a workflow file unless the whole parsed
/// command is one of [`ALLOWED_IGNORED_COMMANDS`]. A line that is not inside a `run:` block (an
/// `env:`, `with:` or matrix value) is itself the command, so any flag there is a finding. The
/// per-command parsing is still used to recognise the exact allowlisted commands and to map a
/// finding back to the physical line that held the flag.
pub(super) fn check_run_ignored(path: &Path, bytes: &[u8]) -> Vec<Finding> {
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
                // Defence in depth: every allowlisted command is filtered today, but keep the
                // per-command check so a future entry that forgets a filter cannot be a bypass.
                let allowed = ALLOWED_IGNORED_COMMANDS
                    .iter()
                    .any(|allowed| *allowed == normalized)
                    && run_ignored_is_filtered(&tokens);
                if allowed {
                    continue;
                }
                for flag in flags {
                    let at = map[inner.start + flag];
                    let line = run_ignored_finding_line(&block, at);
                    if findings.iter().any(|finding| finding.line == Some(line)) {
                        continue;
                    }
                    findings.push(finding(path, Some(line), FindingKind::UnfilteredRunIgnored));
                }
            }
        }
    }
    findings
}

/// The 1-based source line for an ignored flag at `at` in `block.text`. A flag offset that falls
/// outside every recorded span still fails closed at the block's header, or at its first line when
/// the block has no header.
pub(super) fn run_ignored_finding_line(block: &RunBlock, at: usize) -> usize {
    block
        .lines
        .iter()
        .find(|(_, span)| span.contains(&at))
        .map(|(line, _)| line + 1)
        .or_else(|| block.header.map(|line| line + 1))
        .unwrap_or(block.covered.start + 1)
}

/// True when a workflow line names any ignored-test flag. A quoted mention is re-checked as a
/// shell word before it can produce a finding. This is an accident guard on raw text, not an
/// adversarial one; shell quoting tricks such as `--run-ig""nored` are out of scope.
pub(super) fn mentions_ignored_flag(line: &str) -> bool {
    line.contains("--run-ignored")
        || line.contains("--ignored")
        || line.contains("--include-ignored")
}

/// Runner labels that select the machine holding a copy of the game. GitHub compares runner
/// labels case-insensitively, so every comparison lowercases the workflow line first.
pub(super) const SELF_HOSTED_LABELS: &[&str] = &["self-hosted", "amd-gpu"];

pub(super) fn line_mentions_self_hosted(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    SELF_HOSTED_LABELS.iter().any(|label| lower.contains(label))
}

/// GitHub-hosted runner operating systems. A label is hosted only when it is `<os>-latest` or
/// `<os>-<digits>[.<digits>]` with an optional single known suffix; any other label is
/// self-hosted.
const HOSTED_RUNNER_OSES: &[&str] = &["ubuntu", "windows", "macos"];
const HOSTED_RUNNER_SUFFIXES: &[&str] = &["arm", "xlarge", "large"];

pub(super) fn is_hosted_runner_label(label: &str) -> bool {
    let label = label.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
    let Some((os, version)) = label.split_once('-') else {
        return false;
    };
    if !HOSTED_RUNNER_OSES.contains(&os) {
        return false;
    }
    if version == "latest" {
        return true;
    }
    let (version, suffix) = match version.rsplit_once('-') {
        Some((version, suffix)) => (version, Some(suffix)),
        None => (version, None),
    };
    if let Some(suffix) = suffix
        && !HOSTED_RUNNER_SUFFIXES.contains(&suffix)
    {
        return false;
    }
    let mut parts = version.split('.');
    let Some(major) = parts.next() else {
        return false;
    };
    let minor = parts.next();
    if parts.next().is_some() {
        return false;
    }
    if major.is_empty() || !major.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    if let Some(minor) = minor
        && (minor.is_empty() || !minor.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return false;
    }
    true
}

pub(super) fn runs_on_is_hosted(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.contains("${{") {
        return false;
    }
    if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        return inner.split(',').all(is_hosted_runner_label);
    }
    is_hosted_runner_label(value)
}

/// Every `runs-on` key on a line, with its value. `None` means the key is present but its value
/// is empty or cannot be extracted cleanly; both fail closed. The key may be quoted, have spaces
/// before the colon, or sit inside a flow mapping.
pub(super) fn runs_on_key_values(line: &str) -> Vec<Option<String>> {
    let line = strip_yaml_comment(line);
    let lower = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    let mut values = Vec::new();
    let mut from = 0;
    while let Some(relative) = lower[from..].find("runs-on") {
        let at = from + relative;
        let mut cursor = at + "runs-on".len();
        if matches!(bytes.get(cursor), Some(b'"' | b'\'')) {
            cursor += 1;
        }
        while bytes
            .get(cursor)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&b':') {
            from = at + "runs-on".len();
            continue;
        }
        cursor += 1;
        while bytes
            .get(cursor)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            cursor += 1;
        }
        let (value, next) = runs_on_value(line, cursor, in_flow_mapping(line, at));
        values.push(value);
        from = next.max(at + "runs-on".len());
    }
    if values.is_empty() && lower.contains("runs-on") {
        // The text names the key but no `key:` shape could be read; fail closed.
        values.push(None);
    }
    values
}

/// True when `at` sits inside a `{ … }` flow mapping on the same line. A `runs-on` value inside
/// one ends at the next top-level separator; everywhere else the whole rest of the line is the
/// value, so a comma cannot leave a hosted-looking prefix.
fn in_flow_mapping(line: &str, at: usize) -> bool {
    let bytes = line.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut index = 0;
    while index < at {
        let byte = bytes[index];
        if let Some(open) = quote {
            if byte == b'\\' {
                index += 2;
                continue;
            }
            if byte == open {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => quote = Some(byte),
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        index += 1;
    }
    depth > 0
}

/// Reads one `runs-on` value from `start`. Inside a flow mapping the value ends at the next
/// top-level `,` or `}`, with nested brackets and quotes skipped. Outside one it runs to the end
/// of the line: `windows-latest, foo` is a single unreadable value, not a hosted prefix. An empty
/// value is `None` (the block-list or `group:`/`labels:` form), which fails closed.
fn runs_on_value(line: &str, start: usize, flow: bool) -> (Option<String>, usize) {
    let bytes = line.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut end = line.len();
    let mut index = start;
    while flow && index < line.len() {
        let byte = bytes[index];
        if let Some(open) = quote {
            if byte == b'\\' {
                index += 2;
                continue;
            }
            if byte == open {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => quote = Some(byte),
            b'[' | b'{' | b'(' => depth += 1,
            b']' | b'}' | b')' => {
                if depth == 0 {
                    end = index;
                    break;
                }
                depth -= 1;
            }
            b',' if depth == 0 => {
                end = index;
                break;
            }
            _ => {}
        }
        index += 1;
    }
    let value = line[start..end].trim();
    let next = if flow && end < line.len() {
        end + 1
    } else {
        end
    };
    (
        if value.is_empty() {
            None
        } else {
            Some(value.to_owned())
        },
        next,
    )
}

/// True when any line names a self-hosted label, or carries a `runs-on` value that is absent,
/// unreadable or not a hosted label. The workflow check and the per-job guard check both use
/// this predicate so they cannot disagree about which jobs are self-hosted.
pub(super) fn lines_may_be_self_hosted(lines: &[&str]) -> bool {
    for line in lines {
        if line_mentions_self_hosted(line) {
            return true;
        }
        for value in runs_on_key_values(line) {
            match value {
                Some(value) if runs_on_is_hosted(&value) => {}
                _ => return true,
            }
        }
    }
    false
}

pub(super) fn workflow_may_be_self_hosted(lines: &[&str]) -> bool {
    lines_may_be_self_hosted(lines)
}

/// Rules for a workflow that runs on a self-hosted runner: that machine holds a copy of the
/// game, so the workflow may not upload artifacts or caches, may not be triggered from a fork
/// (`pull_request`) or an issue comment, and every self-hosted job carries the repository guard.
/// Only `push` to `main`, `schedule` and `workflow_dispatch` are allowed.
pub(super) fn check_self_hosted_workflow(path: &Path, bytes: &[u8]) -> Vec<Finding> {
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
pub(super) struct TriggerEntry {
    name: String,
    main_only_push: bool,
}

pub(super) fn check_self_hosted_triggers(path: &Path, lines: &[&str]) -> Vec<Finding> {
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
pub(super) fn on_block_triggers(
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

pub(super) fn block_mapping_triggers(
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
pub(super) fn block_sequence_triggers(
    children: &[(usize, &str)],
) -> Option<Vec<(TriggerEntry, usize)>> {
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

pub(super) fn plain_scalar_triggers(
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

pub(super) fn flow_or_scalar_triggers(value: &str) -> Option<Vec<TriggerEntry>> {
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

pub(super) fn is_event_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Split a flow collection's contents at top-level separators, respecting nested brackets and
/// quotes. `None` means the node is unbalanced, so the caller fails closed.
pub(super) fn split_flow_fields(text: &str, separator: char) -> Option<Vec<&str>> {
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
pub(super) fn push_flow_is_main_only(value: &str) -> bool {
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

pub(super) fn flow_list(value: &str) -> Vec<String> {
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
pub(super) fn workflow_on_block(lines: &[&str]) -> Option<(usize, usize)> {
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

pub(super) fn trigger_key(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let (key, _) = trimmed.split_once(':')?;
    let key = key.trim().trim_matches(['"', '\'']);
    (!key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'))
    .then(|| key.to_owned())
}

pub(super) fn push_is_main_only(lines: &[&str], key_index: usize, end: usize) -> bool {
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
pub(super) fn check_self_hosted_job_guards(path: &Path, lines: &[&str]) -> Vec<Finding> {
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
        if !lines_may_be_self_hosted(block) {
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
        let name = strip_quotes(
            lines[start]
                .trim_start()
                .split_once(':')
                .map_or(lines[start].trim_start(), |(name, _)| name)
                .trim(),
        );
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
pub(super) fn line_has_repository_guard(line: &str) -> bool {
    let Some(value) = line.trim_start().strip_prefix("if:") else {
        return false;
    };
    let compact: String = value
        .chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '"' | '\''))
        .collect();
    compact.contains("github.repository==") && compact.contains("github.event_name!=pull_request")
}

pub(super) fn inline_list(value: &str) -> Vec<String> {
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

pub(super) fn strip_quotes(value: &str) -> &str {
    value.trim_matches(['"', '\''])
}
