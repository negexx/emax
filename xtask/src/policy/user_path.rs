//! Absolute user-path detection for the policy scan.

/// Account segments that stand for a person rather than naming one, so they may appear in
/// examples. A real account name is never allowed.
pub(super) const PLACEHOLDER_ACCOUNTS: &[&str] = &[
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
pub(super) const WINDOWS_PROFILE_FOLDERS: &[&str] = &["default", "all users"];

pub(super) fn line_has_user_path(line: &str) -> bool {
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
pub(super) fn drive_before_users(bytes: &[u8], users_at: usize) -> bool {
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
pub(super) fn user_account_after_users(bytes: &[u8], start: usize) -> Option<usize> {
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
pub(super) fn is_placeholder_at(bytes: &[u8], start: usize) -> bool {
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

pub(super) fn is_users_at(bytes: &[u8], at: usize) -> bool {
    bytes
        .get(at..at + 5)
        .is_some_and(|window| window.eq_ignore_ascii_case(b"users"))
}

pub(super) fn account_at(bytes: &[u8], start: usize) -> Option<&[u8]> {
    let rest = bytes.get(start..)?;
    let end = rest
        .iter()
        .position(|byte| !is_account_byte(*byte))
        .unwrap_or(rest.len());
    (end > 0).then_some(&rest[..end])
}

pub(super) fn is_account_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(byte, b'_' | b'-' | b'.' | b'%' | b'$' | b'*' | b'<' | b'>')
}

pub(super) fn is_placeholder(name: &[u8]) -> bool {
    PLACEHOLDER_ACCOUNTS
        .iter()
        .any(|account| account.as_bytes().eq_ignore_ascii_case(name))
}
