//! The title's own C runtime state: `_configure_narrow_argv` and the `__p___argc`/`__p___argv` accessors, plus the
//! `_CxxThrowException` entry point that must know the title's image base.
//!
//! The title shares the dedicated host's process, so the process command line starts with the host executable: the
//! launcher runs `<host> [host arguments] -- <title arguments>`. Windows' own argv and the UCRT startup state
//! therefore describe the host, not the title, and reading them in place would hand the title the host's path and
//! arguments. This module parses the title's half of the command line with the MSVC 2008+ rules, prepends the
//! published title path as `argv[0]`, narrows the result in the process ANSI code page, and publishes it through the
//! CRT accessors. Nothing here logs the title path: tracing events carry fixed text and numbers only.
//!
//! The throw entry point exists for the same reason: Windows' `RtlPcToFileHeader` does not know the loader-mapped
//! title, so a forwarded `_CxxThrowException` would raise with image base 0. This module raises the same exception
//! with the title's base instead.

use std::ffi::{CString, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};

use crate::title::{self, TitleModule, TitleVa};

/// `_crt_argv_expanded_arguments`: the UCRT startup asked for wildcard expansion of the title's arguments.
const EXPANDED_ARGUMENTS_MODE: i32 = 2;
/// `CP_ACP` (`winnls.h`): the system's default Windows ANSI code page, which the narrow startup state uses.
const CP_ACP: u32 = 0;
/// `CP_UTF7` (`winnls.h`): the UTF-7 code page, which requires null default-character pointers.
const CP_UTF7: u32 = 65000;
/// `CP_UTF8` (`winnls.h`): the UTF-8 code page, which requires null default-character pointers.
const CP_UTF8: u32 = 65001;
/// `ERROR_ARITHMETIC_OVERFLOW` (`winerror.h`): the input length does not fit the API's `int`.
const ERROR_ARITHMETIC_OVERFLOW: u32 = 534;
/// The largest command line Windows can hold, in UTF-16 units, terminator included (`CreateProcessW`'s limit).
const MAX_COMMAND_LINE: usize = 0x8000;

const BACKSLASH: u16 = b'\\' as u16;
const QUOTE: u16 = b'"' as u16;
const SPACE: u16 = b' ' as u16;
const TAB: u16 = b'\t' as u16;

/// `EINVAL` (`errno.h`): the requested argument configuration cannot be satisfied.
pub const EINVAL: i32 = 22;

/// `0xE06D7363`: the MSVC C++ exception code, what vcruntime's `_CxxThrowException` raises.
const CXX_EXCEPTION_CODE: u32 = 0xE06D_7363;
/// `EXCEPTION_NONCONTINUABLE` (`winnt.h`): a C++ throw cannot resume at the throw site.
const EXCEPTION_NONCONTINUABLE: u32 = 1;
/// The magic first parameter of the x64 C++ exception, from Raymond Chen's "Decoding the parameters of a thrown C++
/// exception (0xE06D7363)".
const CXX_EXCEPTION_MAGIC: usize = 0x1993_0520;

mod kernel32 {
    use std::ffi::c_void;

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

    windows::core::link!("kernel32.dll" "system" fn GetACP() -> u32);

    windows::core::link!("kernel32.dll" "system" fn GetLastError() -> u32);

    windows::core::link!("kernel32.dll" "system-unwind" fn RaiseException(
        dwexceptioncode: u32,
        dwexceptionflags: u32,
        nnumberofarguments: u32,
        lparguments: *const usize,
    ));

    windows::core::link!("kernel32.dll" "system" fn RtlPcToFileHeader(
        pcvalue: *const c_void,
        baseofimage: *mut *mut c_void,
    ) -> *mut c_void);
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
/// `code_page` may be `CP_ACP` or an explicit code page. The UTF-7 and UTF-8 code pages require both
/// default-character pointers to be null, so this passes nulls and reports no lossy characters: UTF-8 represents every
/// valid UTF-16 string. Other code pages use `?` as the default character and report whether it was used. A failed
/// conversion returns the Win32 error code from `GetLastError`.
pub fn to_narrow(arg: &[u16], code_page: u32) -> Result<(Vec<u8>, bool), u32> {
    let Ok(length) = i32::try_from(arg.len()) else {
        return Err(ERROR_ARITHMETIC_OVERFLOW);
    };
    if length == 0 {
        return Ok((Vec::new(), false));
    }
    let effective_code_page = if code_page == CP_ACP {
        // SAFETY: `GetACP` takes no arguments and returns the process's ANSI code page.
        unsafe { kernel32::GetACP() }
    } else {
        code_page
    };
    let null_default = effective_code_page == CP_UTF7 || effective_code_page == CP_UTF8;
    let wide = windows::core::PCWSTR(arg.as_ptr());
    let default_char = if null_default {
        windows::core::PCSTR::null()
    } else {
        windows::core::PCSTR(c"?".as_ptr().cast())
    };
    let mut used_default = 0i32;
    let used_default_ptr = if null_default {
        std::ptr::null_mut()
    } else {
        &mut used_default as *mut i32
    };
    // SAFETY: `arg` is a live slice of `length` UTF-16 units; a null output buffer with a zero size is
    // `WideCharToMultiByte`'s size query. `default_char` is null for the UTF code pages and otherwise points at a
    // NUL-terminated `?` byte, and `used_default_ptr` is null for those pages and otherwise a live `BOOL` slot.
    let required = unsafe {
        kernel32::WideCharToMultiByte(
            code_page,
            0,
            wide,
            length,
            std::ptr::null_mut(),
            0,
            default_char,
            used_default_ptr,
        )
    };
    if required <= 0 {
        // SAFETY: `GetLastError` takes no arguments and reports the failing call's error.
        return Err(unsafe { kernel32::GetLastError() });
    }
    let mut bytes = vec![0u8; required as usize];
    // SAFETY: `bytes` is writable for exactly the byte count the size query reported for this input; `default_char`
    // and `used_default_ptr` have the same null-or-live shapes as the size query.
    let written = unsafe {
        kernel32::WideCharToMultiByte(
            code_page,
            0,
            wide,
            length,
            bytes.as_mut_ptr(),
            required,
            default_char,
            used_default_ptr,
        )
    };
    if written <= 0 {
        // SAFETY: `GetLastError` takes no arguments and reports the failing call's error.
        return Err(unsafe { kernel32::GetLastError() });
    }
    bytes.truncate(written as usize);
    Ok((bytes, used_default != 0))
}

/// Narrows `title_path` and every title argument in `command_line`, returning `argv` and whether any argument was
/// lossy. `argv[0]` is the title path, never the host's.
pub fn build_argv(
    title_path: &Path,
    command_line: &[u16],
    code_page: u32,
) -> Result<(Vec<Vec<u8>>, bool), u32> {
    let mut argv = Vec::new();
    let path: Vec<u16> = title_path.as_os_str().encode_wide().collect();
    let (path, mut lossy) = to_narrow(&path, code_page)?;
    argv.push(path);
    for argument in title_args(command_line) {
        let (argument, argument_lossy) = to_narrow(&argument, code_page)?;
        argv.push(argument);
        lossy |= argument_lossy;
    }
    Ok((argv, lossy))
}

/// The title's argument vector: the narrowed strings and the null-terminated `char*` array `__p___argv` publishes,
/// both leaked for the process's lifetime.
struct Argv {
    /// The number of strings, as `__p___argc` publishes it.
    count: i32,
    /// The `char*` values `__p___argv` publishes, ending in a null pointer. The array itself, and every string it
    /// points at, belongs to the title after publication.
    pointers: *mut *mut c_char,
}

// SAFETY: the strings and the pointer array are leaked for the process's lifetime. `configure` publishes them before
// any other title thread reads them, and the title owns writes to both afterwards, so nothing aliases them through a
// shared reference and Rust never frees them.
unsafe impl Send for Argv {}
unsafe impl Sync for Argv {}

impl Argv {
    fn new(arguments: Vec<Vec<u8>>) -> Option<Self> {
        let count = i32::try_from(arguments.len()).unwrap_or(i32::MAX);
        let arguments: Vec<CString> = arguments
            .into_iter()
            .map(CString::new)
            .collect::<Result<_, _>>()
            .ok()?;
        let mut pointers: Vec<*mut c_char> = Vec::with_capacity(arguments.len() + 1);
        for argument in arguments {
            // Leaked: the title keeps a pointer to this buffer, and may rewrite it, for the rest of the process's
            // life.
            pointers.push(argument.into_raw());
        }
        pointers.push(std::ptr::null_mut());
        // Leaked: `__p___argv` hands the array itself to the title, which may reorder its entries.
        let pointers = Box::leak(pointers.into_boxed_slice());
        Some(Self {
            count,
            pointers: pointers.as_mut_ptr(),
        })
    }

    fn argc(&self) -> i32 {
        self.count
    }

    fn argv(&self) -> *mut *mut c_char {
        self.pointers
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
    configure(title::module(), &process_command_line(), mode, CP_ACP)
}

/// The body of [`configure_narrow_argv`], with the title and the command line passed explicitly so a test can pin
/// the wildcard-mode behaviour against a known line instead of the host process's own. `code_page` is the narrowing
/// code page; the entry point passes `CP_ACP`.
fn configure(title: Option<&TitleModule>, command_line: &[u16], mode: i32, code_page: u32) -> i32 {
    if ARGV.get().is_some() {
        return 0;
    }
    if mode == EXPANDED_ARGUMENTS_MODE {
        tracing::debug!(mode, "argv wildcard expansion is not supported; unexpanded");
    }
    let Some(module) = title else {
        tracing::warn!(
            "argv configuration ran before a title was published; returning an invalid-argument status"
        );
        return EINVAL;
    };
    let (arguments, lossy) = match build_argv(module.path(), command_line, code_page) {
        Ok(arguments) => arguments,
        Err(error) => {
            tracing::warn!(
                error,
                "an argument could not be converted to the ANSI code page; returning an invalid-argument status"
            );
            return EINVAL;
        }
    };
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

/// The MSVC C++ exception payload: the exception code, `EXCEPTION_NONCONTINUABLE`, and the four `RaiseException`
/// parameters.
pub struct ThrowArguments {
    pub code: u32,
    pub flags: u32,
    pub parameters: [usize; 4],
}

/// The arguments `_CxxThrowException` raises with: exception code `0xE06D7363`, `EXCEPTION_NONCONTINUABLE`, and the
/// four parameters magic `0x19930520`, the thrown object, the `ThrowInfo` and the image base that owns the throw info.
///
/// On x64, vcruntime answers the image base with `RtlPcToFileHeader`, which knows only the modules Windows loaded.
/// The title is mapped by the emax loader, so a `throw_info` inside the title image takes `title`'s base instead;
/// anything else takes `pc_to_base`'s answer, zero included, exactly as vcruntime would pass it. The parameter format
/// is public: Raymond Chen, "Decoding the parameters of a thrown C++ exception (0xE06D7363)".
pub fn throw_arguments(
    object: *mut c_void,
    throw_info: *const c_void,
    title: Option<&TitleModule>,
    pc_to_base: impl Fn(usize) -> usize,
) -> ThrowArguments {
    let throw_info_address = throw_info as usize;
    let image_base = match title {
        Some(module) if module.contains(TitleVa::new(throw_info_address as u64)) => {
            module.base().get() as usize
        }
        _ => pc_to_base(throw_info_address),
    };
    ThrowArguments {
        code: CXX_EXCEPTION_CODE,
        flags: EXCEPTION_NONCONTINUABLE,
        parameters: [
            CXX_EXCEPTION_MAGIC,
            object as usize,
            throw_info_address,
            image_base,
        ],
    }
}

/// Raises the C++ exception vcruntime's `_CxxThrowException` raises, with the title's image base for a `ThrowInfo`
/// inside the title image.
///
/// A forwarded title `throw` would crash: the PC's vcruntime finds the image base with `RtlPcToFileHeader`, which does
/// not see the hand-mapped title, and raises with image base 0. Catching needs nothing else: the frame handlers read
/// the image base from the dispatcher context, which the loader-registered function table supplies. See Raymond
/// Chen, "Decoding the parameters of a thrown C++ exception (0xE06D7363)", and Microsoft Learn `RaiseException` and
/// `RtlPcToFileHeader`.
///
/// The entry point is `extern "C-unwind"` because the raised exception must unwind through this frame into the title's
/// handler; a non-unwinding ABI would make that unwind undefined behaviour.
///
/// # Safety
/// The loader installs this address in the title's import slot, so the call comes from the title's own code. `object`
/// and `throw_info` must be the thrown object and its descriptor for the duration of the dispatch, as the MSVC ABI
/// requires; nothing here reads through them.
pub unsafe extern "C-unwind" fn cxx_throw_exception(
    object: *mut c_void,
    throw_info: *const c_void,
) -> ! {
    let arguments = throw_arguments(object, throw_info, title::module(), |address| {
        let mut module_base = std::ptr::null_mut();
        // SAFETY: `RtlPcToFileHeader` only reads the process's loaded-module list; the address is never dereferenced
        // here, and `module_base` is a live out-parameter that receives a null base when no loaded module owns the
        // address.
        let base =
            unsafe { kernel32::RtlPcToFileHeader(address as *const c_void, &mut module_base) };
        base as usize
    });
    // SAFETY: the four parameters describe the thrown object and its `ThrowInfo`, which the title owns for the whole
    // dispatch, and `RaiseException` only reads them. The raised C++ exception is expected to unwind through this frame
    // to the title's handler, and this frame holds no Rust values with destructors at the call; the `system-unwind` ABI
    // makes that unwinding defined. The noncontinuable flag means the dispatch never resumes at the throw site: the
    // call returns only if no handler runs, and `unreachable!` below names that invariant.
    unsafe {
        kernel32::RaiseException(
            arguments.code,
            arguments.flags,
            arguments.parameters.len() as u32,
            arguments.parameters.as_ptr(),
        );
    }
    unreachable!("RaiseException with EXCEPTION_NONCONTINUABLE does not return");
}

#[cfg(test)]
mod tests {
    // Several tests write the process-global ARGV, ARGC and ARGV_POINTER cells, and one publishes the process-global
    // title. They rely on cargo nextest's one-process-per-test model, which the project mandates, and would depend on
    // test order under plain `cargo test`.
    use std::ffi::{CStr, c_void};
    use std::path::Path;

    use super::{
        CP_ACP, CP_UTF7, CP_UTF8, EINVAL, EXPANDED_ARGUMENTS_MODE, ThrowArguments, build_argv,
        configure, configure_narrow_argv, p_argc, p_argv, throw_arguments, title_args, to_narrow,
    };
    use crate::title::{self, TitleModule, TitleVa};

    const TITLE_BASE: u64 = 0x1_4000_0000;
    const TITLE_SIZE: u64 = 0x2000;

    fn title_image() -> TitleModule {
        TitleModule::new(
            TitleVa::new(TITLE_BASE),
            TITLE_SIZE,
            Path::new(r"C:\t\game.exe"),
        )
    }

    fn address(value: usize) -> *const c_void {
        std::ptr::without_provenance(value)
    }

    fn assert_cxx_exception_layout(arguments: &ThrowArguments) {
        assert_eq!(arguments.code, 0xE06D_7363);
        assert_eq!(arguments.flags, 1, "EXCEPTION_NONCONTINUABLE");
        assert_eq!(arguments.parameters[0], 0x1993_0520);
    }

    #[test]
    fn throw_arguments_carry_the_msvc_cxx_exception_payload() {
        let object = 0x1000usize;
        let throw_info = 0x2000usize;
        let arguments =
            throw_arguments(address(object).cast_mut(), address(throw_info), None, |_| 0);
        assert_cxx_exception_layout(&arguments);
        assert_eq!(arguments.parameters[1], object);
        assert_eq!(arguments.parameters[2], throw_info);
    }

    #[test]
    fn throw_arguments_take_the_title_base_inside_the_image() {
        let title = title_image();
        for throw_info in [TITLE_BASE, TITLE_BASE + TITLE_SIZE - 1] {
            let arguments = throw_arguments(
                std::ptr::null_mut(),
                address(throw_info as usize),
                Some(&title),
                |address| {
                    panic!(
                        "the system lookup is not asked about {address:#x} inside the title image"
                    )
                },
            );
            assert_cxx_exception_layout(&arguments);
            assert_eq!(arguments.parameters[3], TITLE_BASE as usize);
        }
    }

    #[test]
    fn throw_arguments_outside_the_image_ask_for_the_system_base() {
        let title = title_image();
        // `base + size` is the first byte past the image: it must not take the title's base.
        for throw_info in [TITLE_BASE + TITLE_SIZE, 0x0000_7FFB_1234_5678] {
            let arguments = throw_arguments(
                std::ptr::null_mut(),
                address(throw_info as usize),
                Some(&title),
                |address| {
                    assert_eq!(address, throw_info as usize, "the lookup sees throw_info");
                    0x7FF8_0000usize
                },
            );
            assert_cxx_exception_layout(&arguments);
            assert_eq!(arguments.parameters[3], 0x7FF8_0000);
        }
    }

    #[test]
    fn throw_arguments_are_zero_without_a_title_and_without_a_system_base() {
        let throw_info = TITLE_BASE as usize;
        let arguments =
            throw_arguments(std::ptr::null_mut(), address(throw_info), None, |address| {
                assert_eq!(address, throw_info, "the lookup sees throw_info");
                0
            });
        assert_cxx_exception_layout(&arguments);
        assert_eq!(arguments.parameters[3], 0);
    }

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
        assert_eq!(to_narrow(&utf16("é"), 1252), Ok((vec![0xE9], false)));
        // CP1252 best-fits Greek letters without setting `used_default`: `Ω` becomes `O` (0x4F). The lossy control
        // is a letter the code page has no look-alike for.
        assert_eq!(to_narrow(&utf16("Ω"), 1252), Ok((vec![b'O'], false)));
        assert_eq!(to_narrow(&utf16("Ж"), 1252), Ok((vec![b'?'], true)));
    }

    #[test]
    fn to_narrow_encodes_utf8_without_a_default_character() {
        assert_eq!(
            to_narrow(&utf16("é"), CP_UTF8),
            Ok((vec![0xC3, 0xA9], false))
        );
        assert_eq!(
            to_narrow(&utf16("Ж"), CP_UTF8),
            Ok((vec![0xD0, 0x96], false))
        );
        assert_eq!(to_narrow(&utf16(""), CP_UTF8), Ok((vec![], false)));
    }

    #[test]
    fn to_narrow_encodes_utf7_without_a_default_character() {
        assert_eq!(
            to_narrow(&utf16("abc"), CP_UTF7),
            Ok((vec![b'a', b'b', b'c'], false))
        );
    }

    #[test]
    fn to_narrow_reports_the_win32_error_for_an_invalid_code_page() {
        // 12345 names no installed code page; measured on this machine, `WideCharToMultiByte` fails with
        // `ERROR_INVALID_PARAMETER` (87).
        assert_eq!(to_narrow(&utf16("x"), 12345), Err(87));
    }

    #[test]
    fn build_argv_starts_with_the_title_path() {
        let (argv, lossy) = build_argv(Path::new(r"C:\t\game.exe"), &utf16("h -- x"), 1252)
            .expect("the 1252 conversion succeeds");
        assert_eq!(
            argv,
            vec![b"C:\\t\\game.exe".to_vec(), b"x".to_vec()],
            "argv starts with the title path and carries its parsed arguments"
        );
        assert!(!lossy, "the arguments are representable");
    }

    #[test]
    fn build_argv_encodes_utf8_paths_and_arguments() {
        let (argv, lossy) = build_argv(Path::new(r"C:\t\é.exe"), &utf16("h -- é"), CP_UTF8)
            .expect("the UTF-8 conversion succeeds");
        assert_eq!(
            argv,
            vec![r"C:\t\é.exe".as_bytes().to_vec(), "é".as_bytes().to_vec()],
            "the title path and its argument use UTF-8 bytes"
        );
        assert!(!lossy, "UTF-8 represents both strings");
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
    fn configure_with_an_invalid_code_page_returns_einval_without_publishing() {
        let path = Path::new(r"C:\titles\a\game.exe");
        let module = TitleModule::new(TitleVa::new(0x1_4000_0000), 0x2000, path);
        // 12345 names no installed code page; the conversion fails with `ERROR_INVALID_PARAMETER` (87).
        assert_eq!(configure(Some(&module), &utf16("h -- x"), 1, 12345), EINVAL);
        // SAFETY: the failed call published no arguments, so the cells still hold their initial values; a later call
        // can retry.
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

    #[test]
    fn configure_in_expanded_mode_publishes_the_unexpanded_argv() {
        let path = Path::new(r"C:\titles\a\game.exe");
        let module = TitleModule::new(TitleVa::new(0x1_4000_0000), 0x2000, path);
        assert_eq!(EXPANDED_ARGUMENTS_MODE, 2, "UCRT's expanded-arguments mode");

        // The pattern matches this package's `Cargo.toml` in the test working directory, so an implementation
        // that expanded in mode 2 would publish that name instead of the literal token.
        assert_eq!(
            configure(
                Some(&module),
                &utf16(r#"C:\h\host.exe -- *.toml"#),
                EXPANDED_ARGUMENTS_MODE,
                CP_ACP
            ),
            0,
            "the wildcard mode is accepted without expansion"
        );

        let argc = p_argc();
        let argv = p_argv();
        assert!(!argc.is_null(), "the argc cell has a stable address");
        assert!(!argv.is_null(), "the argv cell has a stable address");
        // SAFETY: `argc` is the process-lifetime cell the call above just wrote.
        assert_eq!(unsafe { *argc }, 2, "argv[0] and the wildcard argument");

        // SAFETY: the call above published a `char**` array whose last element is a null pointer.
        let array = unsafe { *argv };
        assert!(!array.is_null(), "the title's argv array is published");
        // SAFETY: `argv[0]` is a live NUL-terminated string the process owns.
        assert_eq!(
            unsafe { CStr::from_ptr(*array) }.to_bytes(),
            br"C:\titles\a\game.exe"
        );
        // SAFETY: `argv[1]` is a live NUL-terminated string the process owns.
        assert_eq!(
            unsafe { CStr::from_ptr(*array.add(1)) }.to_bytes(),
            b"*.toml",
            "the wildcard survives as a literal argument"
        );
        // SAFETY: the array is null-terminated after its `argc` strings, as the configure above published it.
        assert!(
            unsafe { *array.add(2) }.is_null(),
            "the array ends exactly after argc strings"
        );
    }

    #[test]
    fn configure_publishes_a_argv_the_title_may_write() {
        let path = Path::new(r"C:\titles\a\game.exe");
        let module = TitleModule::new(TitleVa::new(0x1_4000_0000), 0x2000, path);
        assert_eq!(configure(Some(&module), &utf16("h -- arg"), 1, CP_ACP), 0);

        let argc = p_argc();
        let argv = p_argv();
        // SAFETY: the configure above wrote the process-lifetime argc cell.
        assert_eq!(unsafe { *argc }, 2, "argv[0] and the argument");

        // SAFETY: the configure above published a `char**` array whose last element is a null pointer.
        let array = unsafe { *argv };
        assert!(!array.is_null(), "the title's argv array is published");
        // SAFETY: `argv[1]` is a live NUL-terminated string the process owns.
        assert_eq!(unsafe { CStr::from_ptr(*array.add(1)) }.to_bytes(), b"arg");

        // The C runtime lets the title rewrite an argument's string in place; this process stands in for the
        // single-threaded title.
        // SAFETY: `argv[1]` addresses `arg\0`, four writable bytes the title owns after publication.
        unsafe {
            let second = *array.add(1);
            *second = b'A' as std::ffi::c_char;
        }
        // SAFETY: the buffer is still NUL-terminated at offset 3.
        assert_eq!(
            unsafe { CStr::from_ptr(*array.add(1)) }.to_bytes(),
            b"Arg",
            "a title write through the published pointer is visible on read-back"
        );

        // The title may also reorder the array's entries.
        // SAFETY: both entries address live strings and the trailing null stays in place, so swapping the
        // two non-null slots keeps every pointer the title can reach valid.
        unsafe {
            let first = *array;
            let second = *array.add(1);
            *array = second;
            *array.add(1) = first;
        }
        // SAFETY: both entries still address the live strings read above.
        unsafe {
            assert_eq!(CStr::from_ptr(*array).to_bytes(), b"Arg");
            assert_eq!(
                CStr::from_ptr(*array.add(1)).to_bytes(),
                br"C:\titles\a\game.exe"
            );
        }
    }
}
