//! The title's own C runtime startup state: `_configure_narrow_argv` and the `__p___argc`/`__p___argv` accessors.
//!
//! The title shares the dedicated host's process, so the process command line starts with the host executable: the
//! launcher runs `<host> [host arguments] -- <title arguments>`. Windows' own argv and the UCRT startup state
//! therefore describe the host, not the title, and reading them in place would hand the title the host's path and
//! arguments. This module parses the title's half of the command line with the MSVC 2008+ rules, prepends the
//! published title path as `argv[0]`, narrows the result in the process ANSI code page, and publishes it through the
//! CRT accessors. Nothing here logs the title path: tracing events carry fixed text and numbers only.

use std::ffi::{CString, c_char};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};

use crate::title;

/// `_crt_argv_expanded_arguments`: the UCRT startup asked for wildcard expansion of the title's arguments.
const EXPANDED_ARGUMENTS_MODE: i32 = 2;
/// `CP_ACP` (`winnls.h`): the system's default Windows ANSI code page, which the narrow startup state uses.
const CP_ACP: u32 = 0;
/// The largest command line Windows can hold, in UTF-16 units, terminator included (`CreateProcessW`'s limit).
const MAX_COMMAND_LINE: usize = 0x8000;

const BACKSLASH: u16 = b'\\' as u16;
const QUOTE: u16 = b'"' as u16;
const SPACE: u16 = b' ' as u16;
const TAB: u16 = b'\t' as u16;

/// `EINVAL` (`errno.h`): the requested argument configuration cannot be satisfied.
pub const EINVAL: i32 = 22;

mod kernel32 {
    windows::core::link!("kernel32.dll" "system" fn WideCharToMultiByte(
        codepage: u32,
        dwflags: u32,
        lpwidecharstr: windows::core::PCWSTR,
        cchwidechar: i32,
        lpmultibytestr: *mut u8,
        cbmultibyte: i32,
        lpdefaultchar: windows::core::PCSTR,
        lpuseddefaultchar: *mut i32,
    ) -> i32);

    windows::core::link!("kernel32.dll" "system" fn GetCommandLineW() -> windows::core::PCWSTR);
}

/// The tokens after the first argument equal to `--`, excluding `argv[0]`, or none when the line has no separator.
///
/// A quoted `--` counts as the separator too: quotes are removed while the line is parsed, so `"--"` is the same
/// token the host wrote the separator with. An argument may be empty, as `""` produces.
pub fn title_args(command_line: &[u16]) -> Vec<Vec<u16>> {
    let mut arguments = parse_arguments(command_line);
    // `argv[0]` is the host's path. Only the tokens after it can separate the title's arguments from the host's.
    let Some(separator) = arguments
        .iter()
        .skip(1)
        .position(|argument| is_separator(argument))
    else {
        return Vec::new();
    };
    arguments.drain(..=separator + 1);
    arguments
}

/// Splits a command line into arguments with the MSVC 2008+ rules: white space outside quotes separates arguments;
/// `2n` backslashes before a quote become `n` backslashes and toggle quoting, and `2n+1` become `n` backslashes and a
/// literal quote; a backslash run anywhere else stays literal. Quotes are not part of the argument.
fn parse_arguments(command_line: &[u16]) -> Vec<Vec<u16>> {
    let mut arguments = Vec::new();
    let mut argument = Vec::new();
    let mut started = false;
    let mut quoted = false;
    let mut cursor = 0;
    while cursor < command_line.len() {
        let unit = command_line[cursor];
        if unit == BACKSLASH {
            let start = cursor;
            while cursor < command_line.len() && command_line[cursor] == BACKSLASH {
                cursor += 1;
            }
            let count = cursor - start;
            if cursor < command_line.len() && command_line[cursor] == QUOTE {
                argument.extend(std::iter::repeat_n(BACKSLASH, count / 2));
                if count % 2 == 0 {
                    quoted = !quoted;
                } else {
                    argument.push(QUOTE);
                }
                cursor += 1;
            } else {
                argument.extend(std::iter::repeat_n(BACKSLASH, count));
            }
            started = true;
        } else if unit == QUOTE {
            quoted = !quoted;
            started = true;
            cursor += 1;
        } else if (unit == SPACE || unit == TAB) && !quoted {
            if started {
                arguments.push(std::mem::take(&mut argument));
                started = false;
            }
            cursor += 1;
        } else {
            argument.push(unit);
            started = true;
            cursor += 1;
        }
    }
    if started {
        arguments.push(argument);
    }
    arguments
}

fn is_separator(argument: &[u16]) -> bool {
    argument == [b'-' as u16, b'-' as u16]
}

/// Narrows `arg` in `code_page`, returning the bytes and whether the conversion replaced any character with the
/// default `?`.
///
/// The title's CRT startup calls `WideCharToMultiByte` exactly as this does: `CP_ACP`, no flags, `?` as the default
/// character, and the `used_default` flag collected so the caller can report a lossy argument without the bytes.
pub fn to_narrow(arg: &[u16], code_page: u32) -> (Vec<u8>, bool) {
    let Ok(length) = i32::try_from(arg.len()) else {
        return (Vec::new(), true);
    };
    if length == 0 {
        return (Vec::new(), false);
    }
    let wide = windows::core::PCWSTR(arg.as_ptr());
    let default_char = windows::core::PCSTR(c"?".as_ptr().cast());
    // SAFETY: `arg` is a live slice of `length` UTF-16 units; a null output buffer with a zero size is
    // `WideCharToMultiByte`'s size query, and `default_char` is a NUL-terminated one-byte string.
    let required = unsafe {
        kernel32::WideCharToMultiByte(
            code_page,
            0,
            wide,
            length,
            std::ptr::null_mut(),
            0,
            default_char,
            std::ptr::null_mut(),
        )
    };
    if required <= 0 {
        return (Vec::new(), true);
    }
    let mut bytes = vec![0u8; required as usize];
    let mut used_default = 0i32;
    // SAFETY: `bytes` is writable for exactly the byte count the size query reported for this input, and
    // `used_default` is a live `BOOL` slot.
    let written = unsafe {
        kernel32::WideCharToMultiByte(
            code_page,
            0,
            wide,
            length,
            bytes.as_mut_ptr(),
            required,
            default_char,
            &mut used_default,
        )
    };
    if written <= 0 {
        return (Vec::new(), true);
    }
    bytes.truncate(written as usize);
    (bytes, used_default != 0)
}

/// Narrows `title_path` and every title argument in `command_line`, returning `argv` and whether any argument was
/// lossy. `argv[0]` is the title path, never the host's.
pub fn build_argv(title_path: &Path, command_line: &[u16], code_page: u32) -> (Vec<Vec<u8>>, bool) {
    let mut argv = Vec::new();
    let path: Vec<u16> = title_path.as_os_str().encode_wide().collect();
    let (path, mut lossy) = to_narrow(&path, code_page);
    argv.push(path);
    for argument in title_args(command_line) {
        let (argument, argument_lossy) = to_narrow(&argument, code_page);
        argv.push(argument);
        lossy |= argument_lossy;
    }
    (argv, lossy)
}

/// The title's argument vector: the narrowed arguments, leaked for the process's lifetime, and the null-terminated
/// `char*` array `__p___argv` publishes.
struct Argv {
    /// The narrowed arguments; every pointer in `pointers` addresses one of these buffers.
    arguments: &'static [CString],
    /// The `char*` values `__p___argv` publishes, ending in a null pointer.
    pointers: Box<[*mut c_char]>,
}

// SAFETY: `arguments` is immutable after construction and `pointers` is built once in `new` and never changed, so
// the raw pointers it holds stay valid and may be handed to any thread.
unsafe impl Send for Argv {}
unsafe impl Sync for Argv {}

impl Argv {
    fn new(arguments: Vec<Vec<u8>>) -> Option<Self> {
        let arguments: Vec<CString> = arguments
            .into_iter()
            .map(CString::new)
            .collect::<Result<_, _>>()
            .ok()?;
        // Leaked: the title keeps pointers into these buffers for the rest of the process's life.
        let arguments: &'static [CString] = Box::leak(arguments.into_boxed_slice());
        let mut pointers: Vec<*mut c_char> = arguments
            .iter()
            .map(|argument| argument.as_ptr().cast_mut())
            .collect();
        pointers.push(std::ptr::null_mut());
        Some(Self {
            arguments,
            pointers: pointers.into_boxed_slice(),
        })
    }

    fn argc(&self) -> i32 {
        i32::try_from(self.arguments.len()).unwrap_or(i32::MAX)
    }

    fn argv(&self) -> *mut *mut c_char {
        self.pointers.as_ptr().cast_mut()
    }
}

/// The argv built by the one successful `_configure_narrow_argv`; a process hosts one title.
static ARGV: OnceLock<Argv> = OnceLock::new();

/// The process's `argc` variable, as `__p___argc` exposes it: zero until the title's arguments are configured.
static ARGC: AtomicI32 = AtomicI32::new(0);

/// The process's `argv` variable, as `__p___argv` exposes it: null until the title's arguments are configured.
static ARGV_POINTER: AtomicPtr<*mut c_char> = AtomicPtr::new(std::ptr::null_mut());

/// Replaces the process's narrow argv with the title's: `argv[0]` is the published title path and the rest are the
/// tokens after the host's `--`.
///
/// Runs once; a second call returns zero without rebuilding. Without a published title there is no argv that belongs
/// to the title, so the call reports `EINVAL` instead of exposing the host's.
///
/// # Safety
/// The loader installs this address in the title's import slot, so the call comes from the title's own CRT startup.
/// It must run before any title thread reads the accessors, because the values it publishes are not re-synchronised
/// afterwards.
pub unsafe extern "C" fn configure_narrow_argv(mode: i32) -> i32 {
    if ARGV.get().is_some() {
        return 0;
    }
    if mode == EXPANDED_ARGUMENTS_MODE {
        tracing::debug!(mode, "argv wildcard expansion is not supported; unexpanded");
    }
    let Some(module) = title::module() else {
        tracing::warn!(
            "argv configuration ran before a title was published; returning an invalid-argument status"
        );
        return EINVAL;
    };
    let command_line = process_command_line();
    let (arguments, lossy) = build_argv(module.path(), &command_line, CP_ACP);
    if lossy {
        tracing::debug!("a title argument is not representable in the ANSI code page");
    }
    let Some(argv) = Argv::new(arguments) else {
        tracing::warn!(
            "an argument contains a null character; returning an invalid-argument status"
        );
        return EINVAL;
    };
    let argv = ARGV.get_or_init(|| argv);
    ARGC.store(argv.argc(), Ordering::SeqCst);
    ARGV_POINTER.store(argv.argv(), Ordering::SeqCst);
    0
}

/// Returns the address of the process's `argc` variable, as `__p___argc` does. Zero before
/// [`configure_narrow_argv`] publishes the title's count.
pub extern "C" fn p_argc() -> *mut i32 {
    ARGC.as_ptr()
}

/// Returns the address of the process's `argv` variable, as `__p___argv` does. Null before
/// [`configure_narrow_argv`] publishes the title's array.
pub extern "C" fn p_argv() -> *mut *mut *mut c_char {
    ARGV_POINTER.as_ptr()
}

fn process_command_line() -> Vec<u16> {
    // SAFETY: `GetCommandLineW` takes no arguments and returns the process's own NUL-terminated command line, which
    // stays valid and immutable for the process's lifetime.
    let line = unsafe { kernel32::GetCommandLineW() };
    if line.0.is_null() {
        return Vec::new();
    }
    let mut length = 0usize;
    // SAFETY: the returned string is NUL-terminated and bounded by the system's command-line limit; the scan stops
    // at the NUL and at the limit, so every unit it reads belongs to the string.
    while length < MAX_COMMAND_LINE && unsafe { *line.0.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: the loop stopped at or before the terminating NUL, so the first `length` units are initialised parts
    // of the process's command line.
    unsafe { std::slice::from_raw_parts(line.0, length) }.to_vec()
}

#[cfg(test)]
mod tests {
    use std::ffi::CStr;
    use std::path::Path;

    use super::{EINVAL, build_argv, configure_narrow_argv, p_argc, p_argv, title_args, to_narrow};
    use crate::title::{self, TitleModule, TitleVa};

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn utf16_arguments(arguments: Vec<Vec<u16>>) -> Vec<String> {
        arguments
            .into_iter()
            .map(|argument| String::from_utf16_lossy(&argument))
            .collect()
    }

    #[test]
    fn title_args_follow_the_first_double_dash() {
        let line = utf16(r#"C:\h\emax-host.exe -- --emax-mode=argv"#);
        assert_eq!(
            utf16_arguments(title_args(&line)),
            vec![String::from("--emax-mode=argv")]
        );
    }

    #[test]
    fn title_args_are_empty_without_a_separator() {
        assert!(title_args(&utf16(r#"C:\h\emax-host.exe"#)).is_empty());
        assert!(title_args(&utf16(r#"C:\h\emax-host.exe --"#)).is_empty());
    }

    #[test]
    fn title_args_use_msvc_quoting() {
        assert_eq!(
            utf16_arguments(title_args(&utf16(r#"h -- "a b" c\"d e\\\"f"#))),
            vec![
                String::from("a b"),
                String::from("c\"d"),
                String::from("e\\\"f"),
            ]
        );
        assert_eq!(
            utf16_arguments(title_args(&utf16(r#"h "--" x"#))),
            vec![String::from("x")]
        );
        assert_eq!(
            utf16_arguments(title_args(&utf16("h -- \"\" y"))),
            vec![String::new(), String::from("y")]
        );
    }

    #[test]
    fn to_narrow_reports_lossy_characters() {
        assert_eq!(to_narrow(&utf16("é"), 1252), (vec![0xE9], false));
        // CP1252 best-fits Greek letters (for example `Ω` becomes `O`) without setting `used_default`, so the
        // unrepresentable control is a letter the code page has no look-alike for.
        assert_eq!(to_narrow(&utf16("Ж"), 1252), (vec![b'?'], true));
    }

    #[test]
    fn build_argv_starts_with_the_title_path() {
        let (argv, lossy) = build_argv(Path::new(r"C:\t\game.exe"), &utf16("h -- x"), 1252);
        assert_eq!(
            argv,
            vec![b"C:\\t\\game.exe".to_vec(), b"x".to_vec()],
            "argv starts with the title path and carries its parsed arguments"
        );
        assert!(!lossy, "the arguments are representable");
    }

    #[test]
    fn p_argc_and_p_argv_read_zero_and_null_before_configuration() {
        let argc = p_argc();
        assert!(!argc.is_null(), "the argc cell has a stable address");
        // SAFETY: `p_argc` returns the address of the process-lifetime argc cell; this test process has not called
        // `configure_narrow_argv`, so the cell still holds its initial zero.
        assert_eq!(unsafe { *argc }, 0);

        let argv = p_argv();
        assert!(!argv.is_null(), "the argv cell has a stable address");
        // SAFETY: `p_argv` returns the address of the process-lifetime argv cell; nothing has configured it in this
        // test process, so it still holds the initial null pointer.
        assert!(unsafe { *argv }.is_null());
    }

    #[test]
    fn configure_without_a_published_title_returns_einval() {
        // SAFETY: the entry point only reads process state and writes the process-lifetime cells, and this test
        // process stands in for the title's single-threaded CRT startup.
        assert_eq!(unsafe { configure_narrow_argv(1) }, EINVAL);
        assert_eq!(EINVAL, 22);
        // SAFETY: the failed call published no arguments, so the cells still hold their initial values.
        assert_eq!(unsafe { *p_argc() }, 0);
        // SAFETY: as above: the argv cell is still the initial null pointer.
        assert!(unsafe { *p_argv() }.is_null());
    }

    #[test]
    fn configure_publishes_the_title_argv_and_a_second_call_reuses_it() {
        let path = Path::new(r"C:\titles\a\game.exe");
        assert!(
            title::publish(TitleModule::new(TitleVa::new(0x1_4000_0000), 0x2000, path)),
            "this test process starts with an empty title slot"
        );

        // SAFETY: the entry point only reads the process line and the published title and writes the
        // process-lifetime cells; this test process stands in for the title's single-threaded CRT startup.
        assert_eq!(unsafe { configure_narrow_argv(1) }, 0);

        let argc = p_argc();
        let argv = p_argv();
        assert!(!argc.is_null(), "the argc cell has a stable address");
        assert!(!argv.is_null(), "the argv cell has a stable address");
        // SAFETY: `argc` is the process-lifetime cell the call above just wrote.
        let count = unsafe { *argc };
        assert!(count >= 1, "argv[0] is the title path");

        // SAFETY: the call above published a `char**` array whose last element is a null pointer.
        let array = unsafe { *argv };
        assert!(!array.is_null(), "the title's argv array is published");
        let mut observed = 0i32;
        // SAFETY: the array is null-terminated, so the scan stops at or before the trailing null.
        while !unsafe { *array.add(observed as usize) }.is_null() {
            observed += 1;
        }
        assert_eq!(observed, count, "argc counts exactly the array's strings");

        // SAFETY: `argv[0]` is a live NUL-terminated string the process owns.
        let first = unsafe { CStr::from_ptr(*array) };
        assert_eq!(first.to_bytes(), br"C:\titles\a\game.exe");

        // SAFETY: as the first call: the entry point reads process state and writes the same cells.
        assert_eq!(unsafe { configure_narrow_argv(0) }, 0);
        assert_eq!(p_argc(), argc, "the argc cell keeps its address");
        assert_eq!(p_argv(), argv, "the argv cell keeps its address");
        // SAFETY: the second call returned without rebuilding, so the cell still holds the count read above.
        assert_eq!(unsafe { *argc }, count);
    }
}
