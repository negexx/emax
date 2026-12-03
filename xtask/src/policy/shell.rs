//! Shell and YAML parsing for workflow `run:` blocks.

use std::ops::Range;

/// A YAML scalar's own quotes are syntax, not shell quoting: a `run: "..."` value reaches the
/// shell without them. Strip one matching outer pair when it wraps the whole command, returning
/// the quote character and the byte offset of the content in `command`.
pub(super) fn unquote_scalar(command: &str) -> Option<(usize, u8, &str)> {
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
pub(super) fn decode_quoted_scalar(value: &str, quote: u8) -> (String, Vec<usize>) {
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
pub(super) fn decode_yaml_escape(bytes: &[u8], index: usize) -> Option<(char, usize)> {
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
pub(super) fn hex_escape(bytes: &[u8], start: usize, width: usize) -> Option<char> {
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
pub(super) fn strip_shell_comments(text: &str) -> (String, Vec<usize>) {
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
pub(super) struct WorkflowLine<'a> {
    pub(super) text: &'a str,
    shell_comment: bool,
    continuation: bool,
}

/// Workflow lines with YAML comments removed. A `#` inside a block scalar's content is literal
/// command text, not a comment, so those lines get only their shell comment stripped. A `#`
/// inside an inline quoted scalar is literal too, and the scalar may span lines, so its
/// continuation lines are kept verbatim until the closing quote.
pub(super) fn workflow_lines(text: &str) -> Vec<WorkflowLine<'_>> {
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
pub(super) struct BlockState {
    key_column: usize,
    base: Option<usize>,
}

/// True when a line belongs to the current block scalar, recording the first content line's
/// indentation as the block's base. A non-empty line at or past the base is content; a line
/// before it ends the block.
pub(super) fn block_line_continues(state: &mut BlockState, line: &str) -> bool {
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
pub(super) fn closing_quote(text: &str, quote: u8) -> Option<usize> {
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
pub(super) fn unclosed_run_quote(line: &str) -> Option<u8> {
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
pub(super) fn ends_with_continuation(line: &str) -> bool {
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
pub(super) fn starts_block_scalar(line: &str) -> bool {
    block_scalar_value(line).is_some()
}

/// The value of a line that carries a block-scalar indicator, after any leading anchor or tag.
pub(super) fn block_scalar_value(line: &str) -> Option<&str> {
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
pub(super) fn block_scalar_indent(line: &str) -> Option<usize> {
    let indicator = &block_scalar_value(line)?[1..];
    let digit = indicator
        .chars()
        .find_map(|ch| ch.to_digit(10))
        .filter(|digit| (1..=9).contains(digit))?;
    Some(key_column(line) + digit as usize)
}

/// The value after any leading YAML anchors (`&name`) and tags (`!tag`).
pub(super) fn strip_node_prefix(value: &str) -> &str {
    let mut rest = value.trim_start();
    while let Some(stripped) = rest.strip_prefix(['&', '!']) {
        let end = stripped.find(char::is_whitespace).unwrap_or(stripped.len());
        rest = stripped[end..].trim_start();
    }
    rest
}

/// Where a workflow line's block scalar must end: the key offset (`run:` in `- run: |`), or the
/// first key character of any other syntax line.
pub(super) fn key_column(line: &str) -> usize {
    run_key_at(line).unwrap_or_else(|| {
        let trimmed = line.trim_start();
        let after_dash = trimmed.strip_prefix("- ").map_or(trimmed, str::trim_start);
        line.len() - after_dash.len()
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunStyle {
    Literal,
    Folded,
}

/// How the quotes around a `run:` value are to be read. An inline quoted scalar's outer pair is
/// YAML syntax and never reaches the shell; block-scalar content and plain scalars carry only
/// shell quoting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScalarStyle {
    InlineQuoted,
    ShellText,
}

/// A `run:` scalar and the line spans that produced its text, so a `--run-ignored` maps back to
/// the command that holds it. `covered` is every line the block consumed, including commented or
/// blank lines that never produced text, so the caller does not scan them again as block starts.
pub(super) struct RunBlock {
    pub(super) text: String,
    pub(super) lines: Vec<(usize, Range<usize>)>,
    pub(super) covered: Range<usize>,
    pub(super) scalar: ScalarStyle,
    /// The `run:` header line, or `None` when `index` is not a run command (an `env:` or matrix
    /// value, for example).
    pub(super) header: Option<usize>,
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
pub(super) fn run_block(lines: &[WorkflowLine<'_>], index: usize) -> RunBlock {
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
pub(super) fn block_extent(
    lines: &[WorkflowLine<'_>],
    parent: usize,
    after: &str,
) -> (usize, usize) {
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
pub(super) fn run_key_at(line: &str) -> Option<usize> {
    let trimmed = line.trim_start();
    let after_dash = trimmed.strip_prefix("- ").map_or(trimmed, str::trim_start);
    let key_start = line.len() - after_dash.len();
    after_dash.starts_with("run:").then_some(key_start)
}

/// The shell commands in a run block: separators inside quotes do not split, and a newline is
/// always a separator (a literal block's line break or a folded block's paragraph break).
pub(super) fn shell_commands(text: &str) -> Vec<Range<usize>> {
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
pub(super) fn is_redirection_ampersand(bytes: &[u8], index: usize) -> bool {
    bytes.get(index + 1) == Some(&b'>') || (index > 0 && matches!(bytes[index - 1], b'>' | b'<'))
}

/// A shell word: its quoting removed, with the byte offset where it starts in the command.
pub(super) struct ShellToken {
    value: String,
    start: usize,
}

/// Split a command into shell words. Quotes group whitespace and are removed, and a backslash or
/// backtick escapes the next character. A marker followed by a newline is a continuation and the
/// pair is removed; one followed by any other whitespace keeps the whitespace literally, which is
/// what the space YAML folds after a trailing marker becomes.
pub(super) fn shell_tokens(command: &str) -> Vec<ShellToken> {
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
pub(super) enum IgnoredMode {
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
pub(super) fn ignored_mode(tokens: &[ShellToken]) -> Option<IgnoredMode> {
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
pub(super) fn parse_ignored_mode(value: &str) -> Option<IgnoredMode> {
    match value {
        "default" => Some(IgnoredMode::Default),
        "only" | "ignored-only" => Some(IgnoredMode::Only),
        "all" => Some(IgnoredMode::All),
        _ => None,
    }
}

/// The byte offsets of every token that names an ignored-test mode, however it is spelled.
pub(super) fn ignored_flags(tokens: &[ShellToken]) -> Vec<usize> {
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
pub(super) fn run_ignored_is_filtered(tokens: &[ShellToken]) -> bool {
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
pub(super) fn filter_expressions(tokens: &[ShellToken]) -> Option<Vec<&str>> {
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
pub(super) fn short_filter(token: &str) -> Option<&str> {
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
pub(super) fn is_positive_test_filter(expression: &str) -> bool {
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
pub(super) fn is_literal_filter_regex(body: &str) -> bool {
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

/// YAML comments start at `#` when it is the first character or follows whitespace, outside any
/// quoted scalar. Inside a double-quoted scalar a backslash escapes the next character, and inside
/// a single-quoted one a doubled quote escapes itself, so neither closes the scalar.
pub(super) fn strip_yaml_comment(line: &str) -> &str {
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
pub(super) fn strip_shell_comment(line: &str) -> &str {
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

pub(super) fn yaml_indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}
