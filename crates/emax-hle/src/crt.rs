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
//!
//! The file entry points (`fopen`, `_wfopen`, both `_Fiopen` overloads, `fclose`, `remove` and `_wstat64`) open and
//! delete through the loader-published [`crate::title::FileApi`], so a title file stream obeys the same copy-on-write
//! or read-only policy as every other file call. UCRT receives a `DuplicateHandle` of the hooked handle through
//! `_open_osfhandle` and `_fdopen`; the hooked original closes as soon as that duplicate is live, so the overlay path
//! lease is released at open and the stream itself holds only a plain native handle. `OpenMode::open_tuple` records how
//! that changes what a live stream shares with the rest of the process.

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

/// `ENOENT` (`errno.h`): a file or directory name does not exist.
const ENOENT: i32 = 2;
/// `EIO` (`errno.h`): an I/O failure with no more specific `errno`.
const EIO: i32 = 5;
/// `E2BIG` (`errno.h`): the argument list is too long.
const E2BIG: i32 = 7;
/// `ENOEXEC` (`errno.h`): the image is not an executable format.
const ENOEXEC: i32 = 8;
/// `EBADF` (`errno.h`): a descriptor or stream is not open for the operation.
const EBADF: i32 = 9;
/// `ECHILD` (`errno.h`): the call found no child process.
const ECHILD: i32 = 10;
/// `EAGAIN` (`errno.h`): the resource is temporarily unavailable.
const EAGAIN: i32 = 11;
/// `ENOMEM` (`errno.h`): the system is out of memory.
const ENOMEM: i32 = 12;
/// `EACCES` (`errno.h`): the file exists but the access is refused.
const EACCES: i32 = 13;
/// `EEXIST` (`errno.h`): the name already exists where an exclusive create was asked for.
const EEXIST: i32 = 17;
/// `EXDEV` (`errno.h`): the operation names a different device.
const EXDEV: i32 = 18;
/// `EMFILE` (`errno.h`): the process has no free descriptors.
const EMFILE: i32 = 24;
/// `ENOSPC` (`errno.h`): the device has no free space.
const ENOSPC: i32 = 28;
/// `EPIPE` (`errno.h`): the pipe's other end is closed.
const EPIPE: i32 = 32;
/// `ENOTEMPTY` (`errno.h`): a directory removal found entries.
const ENOTEMPTY: i32 = 41;
/// `EILSEQ` (`errno.h`): a character cannot be encoded.
const EILSEQ: i32 = 42;

/// The Win32 errors UCRT's `__acrt_errno_from_os_error` names, with the values in `winerror.h`.
const ERROR_INVALID_FUNCTION: u32 = 1;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_TOO_MANY_OPEN_FILES: u32 = 4;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_ARENA_TRASHED: u32 = 7;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_INVALID_BLOCK: u32 = 9;
const ERROR_BAD_ENVIRONMENT: u32 = 10;
const ERROR_BAD_FORMAT: u32 = 11;
const ERROR_INVALID_ACCESS: u32 = 12;
const ERROR_INVALID_DATA: u32 = 13;
const ERROR_INVALID_DRIVE: u32 = 15;
const ERROR_CURRENT_DIRECTORY: u32 = 16;
const ERROR_NOT_SAME_DEVICE: u32 = 17;
const ERROR_NO_MORE_FILES: u32 = 18;
const ERROR_WRITE_PROTECT: u32 = 19;
const ERROR_SHARING_BUFFER_EXCEEDED: u32 = 36;
const ERROR_BAD_NETPATH: u32 = 53;
const ERROR_NETWORK_ACCESS_DENIED: u32 = 65;
const ERROR_BAD_NET_NAME: u32 = 67;
const ERROR_FILE_EXISTS: u32 = 80;
const ERROR_CANNOT_MAKE: u32 = 82;
const ERROR_FAIL_I24: u32 = 83;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_NO_PROC_SLOTS: u32 = 89;
const ERROR_DRIVE_LOCKED: u32 = 108;
const ERROR_BROKEN_PIPE: u32 = 109;
const ERROR_DISK_FULL: u32 = 112;
const ERROR_INVALID_TARGET_HANDLE: u32 = 114;
const ERROR_WAIT_NO_CHILDREN: u32 = 128;
const ERROR_CHILD_NOT_COMPLETE: u32 = 129;
const ERROR_DIRECT_ACCESS_HANDLE: u32 = 130;
const ERROR_NEGATIVE_SEEK: u32 = 131;
const ERROR_SEEK_ON_DEVICE: u32 = 132;
const ERROR_DIR_NOT_EMPTY: u32 = 145;
const ERROR_NOT_LOCKED: u32 = 158;
const ERROR_BAD_PATHNAME: u32 = 161;
const ERROR_MAX_THRDS_REACHED: u32 = 164;
const ERROR_LOCK_FAILED: u32 = 167;
const ERROR_ALREADY_EXISTS: u32 = 183;
const ERROR_INVALID_STARTING_CODESEG: u32 = 188;
const ERROR_INFLOOP_IN_RELOC_CHAIN: u32 = 202;
const ERROR_FILENAME_EXCED_RANGE: u32 = 206;
const ERROR_NESTING_NOT_ALLOWED: u32 = 215;
const ERROR_NO_UNICODE_TRANSLATION: u32 = 1113;
const ERROR_NOT_ENOUGH_QUOTA: u32 = 1816;

/// `GENERIC_READ` (`winnt.h`).
const GENERIC_READ: u32 = 0x8000_0000;
/// `GENERIC_WRITE` (`winnt.h`).
const GENERIC_WRITE: u32 = 0x4000_0000;
/// `FILE_SHARE_READ` (`winnt.h`): a read stream shares the file with other readers.
const FILE_SHARE_READ: u32 = 0x0000_0001;
/// `CREATE_NEW` (`winbase.h`): the name must not exist.
const CREATE_NEW: u32 = 1;
/// `CREATE_ALWAYS` (`winbase.h`): create a new file or truncate the existing one.
const CREATE_ALWAYS: u32 = 2;
/// `OPEN_EXISTING` (`winbase.h`): the name must exist.
const OPEN_EXISTING: u32 = 3;
/// `OPEN_ALWAYS` (`winbase.h`): open the existing file or create it.
const OPEN_ALWAYS: u32 = 4;
/// `FILE_END` (`winbase.h`): seek relative to the end of the file.
const FILE_END: u32 = 2;

/// `_O_RDWR` (`fcntl.h`): the descriptor may read and write.
const _O_RDWR: i32 = 0x0002;
/// `_O_APPEND` (`fcntl.h`): every write goes to the end of the file.
const _O_APPEND: i32 = 0x0008;
/// `_O_TEXT` (`fcntl.h`): the descriptor translates CRLF.
const _O_TEXT: i32 = 0x4000;
/// `_O_BINARY` (`fcntl.h`): the descriptor performs no translation.
const _O_BINARY: i32 = 0x8000;

/// `FILE_ATTRIBUTE_READONLY` (`winnt.h`).
const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
/// `FILE_ATTRIBUTE_DIRECTORY` (`winnt.h`).
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
/// `_S_IFDIR` (`sys/stat.h`): a directory's type bits.
const _S_IFDIR: u16 = 0x4000;
/// `_S_IFREG` (`sys/stat.h`): a regular file's type bits.
const _S_IFREG: u16 = 0x8000;
/// `_S_IREAD` (`sys/stat.h`).
const _S_IREAD: u16 = 0x0100;
/// `_S_IWRITE` (`sys/stat.h`).
const _S_IWRITE: u16 = 0x0080;
/// `_S_IEXEC` (`sys/stat.h`): the execute/search permission bit, owner.
const _S_IEXEC: u16 = 0x0040;

/// Seconds between the `FILETIME` epoch (1601-01-01) and the Unix epoch.
const FILETIME_EPOCH_SECONDS: i64 = 11_644_473_600;
/// The longest path any file entry point accepts, in ANSI bytes or UTF-16 units.
const MAX_PATH_UNITS: usize = 0x8000;
/// The longest `fopen` mode string the entry points accept, in units.
const MAX_MODE_UNITS: usize = 64;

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

    windows::core::link!("kernel32.dll" "system" fn MultiByteToWideChar(
        codepage: u32,
        dwflags: u32,
        lpmultibytestring: *const u8,
        cbmultibyte: i32,
        lpwidecharstring: *mut u16,
        cchwidechar: i32,
    ) -> i32);

    windows::core::link!("kernel32.dll" "system" fn SetFilePointerEx(
        hfile: *mut c_void,
        lidistancetomove: i64,
        linewfilepointer: *mut i64,
        dwmovemethod: u32,
    ) -> i32);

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

/// The Universal C runtime's stream and descriptor entry points. They are not Win32 functions, so `link!` names them
/// directly in `ucrtbase.dll`, the same DLL the import table forwards these names to.
mod ucrtbase {
    use std::ffi::c_void;

    windows::core::link!("ucrtbase.dll" "C" fn _open_osfhandle(osfhandle: isize, flags: i32) -> i32);
    windows::core::link!("ucrtbase.dll" "C" fn _fdopen(fd: i32, mode: *const u8) -> *mut c_void);
    windows::core::link!("ucrtbase.dll" "C" fn _close(fd: i32) -> i32);
    windows::core::link!("ucrtbase.dll" "C" fn fclose(stream: *mut c_void) -> i32);
    windows::core::link!("ucrtbase.dll" "C" fn _errno() -> *mut i32);
    windows::core::link!("ucrtbase.dll" "C" fn __doserrno() -> *mut u32);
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

/// One `FILETIME` as `WIN32_FILE_ATTRIBUTE_DATA` carries it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FileTime {
    low: u32,
    high: u32,
}

/// `WIN32_FILE_ATTRIBUTE_DATA` (`fileapi.h`) with the field layout this crate needs. The `windows` crate gates the
/// real type behind `Win32_Storage_FileSystem`, which this crate does not call otherwise, so the hook reads the same
/// bytes into this shape.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FileAttributeData {
    attributes: u32,
    creation: FileTime,
    access: FileTime,
    write: FileTime,
    size_high: u32,
    size_low: u32,
}

/// `struct _stat64` (`sys/stat.h`) with the MSVC x64 layout, including its two internal paddings.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Stat64 {
    pub st_dev: u32,
    pub st_ino: u16,
    pub st_mode: u16,
    pub st_nlink: i16,
    pub st_uid: i16,
    pub st_gid: i16,
    pub st_rdev: u32,
    pub st_size: i64,
    pub st_atime: i64,
    pub st_mtime: i64,
    pub st_ctime: i64,
}

/// How a parsed `fopen` or `ios_base::openmode` opens a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OpenMode {
    access: OpenAccess,
    disposition: OpenDisposition,
    append: bool,
    /// `ios_base::ate`: seek to the end once the file is open, without making every write append.
    ate: bool,
    binary: bool,
}

/// The access a stream requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenAccess {
    Read,
    Write,
    ReadWrite,
}

/// What the open does with the name's current state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenDisposition {
    Existing,
    Replace,
    OpenOrCreate,
    CreateNew,
}

impl OpenMode {
    /// The `CreateFileW` access and sharing the stream's access needs.
    ///
    /// The tuple is one the hook accepts, and it governs only the open itself: the hooked handle owns the overlay path
    /// lease and closes as soon as UCRT's duplicate is live, so the requested sharing lasts no longer than the open.
    /// The live stream's sharing is the duplicate's own — the overlay's read, write and delete in an overlay boot, the
    /// native open's in a read-only boot. Native UCRT `fopen` shares read and write instead. That is a deliberate
    /// difference: the stricter live-handle probe is what protects a live stream from a delete or rename while it is
    /// open.
    ///
    /// A known difference: a `"r"` stream opened on a file that exists only in the base keeps reading the base bytes
    /// after a later writable open copies the file up, where native Windows would show the new bytes.
    fn open_tuple(self) -> (u32, u32) {
        match self.access {
            OpenAccess::Read => (GENERIC_READ, FILE_SHARE_READ),
            OpenAccess::Write | OpenAccess::ReadWrite => (GENERIC_READ | GENERIC_WRITE, 0),
        }
    }

    /// The `CreateFileW` disposition this mode maps to.
    fn disposition_value(self) -> u32 {
        match self.disposition {
            OpenDisposition::Existing => OPEN_EXISTING,
            OpenDisposition::Replace => CREATE_ALWAYS,
            OpenDisposition::OpenOrCreate => OPEN_ALWAYS,
            OpenDisposition::CreateNew => CREATE_NEW,
        }
    }

    /// The `_open_osfhandle` flags that describe the descriptor to UCRT.
    fn crt_flags(self) -> i32 {
        let mut flags = match self.access {
            OpenAccess::Read => 0,
            OpenAccess::Write | OpenAccess::ReadWrite => _O_RDWR,
        };
        if self.append {
            flags |= _O_APPEND;
        }
        flags | if self.binary { _O_BINARY } else { _O_TEXT }
    }

    /// The `_fdopen` mode string, consistent with [`Self::crt_flags`].
    fn fdopen_mode(self) -> &'static [u8] {
        match (self.append, self.access, self.binary) {
            (true, OpenAccess::ReadWrite, true) => b"a+b\0",
            (true, OpenAccess::ReadWrite, false) => b"a+t\0",
            (true, _, true) => b"ab\0",
            (true, _, false) => b"at\0",
            (false, OpenAccess::Read, true) => b"rb\0",
            (false, OpenAccess::Read, false) => b"rt\0",
            (false, _, true) => b"r+b\0",
            (false, _, false) => b"r+t\0",
        }
    }
}

/// Sets the calling thread's `errno` and `_doserrno`, as UCRT's own file entry points do.
fn set_errno(errno: i32, doserrno: u32) {
    // SAFETY: both accessors return the calling thread's live slots for the life of the thread.
    unsafe {
        let slot = ucrtbase::_errno();
        if !slot.is_null() {
            *slot = errno;
        }
        let dos = ucrtbase::__doserrno();
        if !dos.is_null() {
            *dos = doserrno;
        }
    }
}

/// The calling thread's last Win32 error.
fn win32_error() -> u32 {
    // SAFETY: `GetLastError` reads only the calling thread's error code.
    unsafe { kernel32::GetLastError() }
}

/// UCRT's Win32-error to `errno` mapping for the file entry points: the table, the contiguous `EACCES` range and the
/// `ENOEXEC` range of Microsoft's UCrt `errno.cpp` (`__acrt_errno_from_os_error`), with its `EINVAL` fallback.
fn errno_for(code: u32) -> i32 {
    match code {
        ERROR_INVALID_FUNCTION
        | ERROR_INVALID_ACCESS
        | ERROR_INVALID_DATA
        | ERROR_INVALID_PARAMETER
        | ERROR_NEGATIVE_SEEK => EINVAL,
        ERROR_FILE_NOT_FOUND
        | ERROR_PATH_NOT_FOUND
        | ERROR_INVALID_DRIVE
        | ERROR_NO_MORE_FILES
        | ERROR_BAD_NETPATH
        | ERROR_BAD_NET_NAME
        | ERROR_BAD_PATHNAME
        | ERROR_FILENAME_EXCED_RANGE => ENOENT,
        ERROR_TOO_MANY_OPEN_FILES => EMFILE,
        ERROR_ACCESS_DENIED
        | ERROR_CURRENT_DIRECTORY
        | ERROR_NETWORK_ACCESS_DENIED
        | ERROR_CANNOT_MAKE
        | ERROR_FAIL_I24
        | ERROR_DRIVE_LOCKED
        | ERROR_SEEK_ON_DEVICE
        | ERROR_NOT_LOCKED
        | ERROR_LOCK_FAILED => EACCES,
        ERROR_INVALID_HANDLE | ERROR_INVALID_TARGET_HANDLE | ERROR_DIRECT_ACCESS_HANDLE => EBADF,
        ERROR_ARENA_TRASHED
        | ERROR_NOT_ENOUGH_MEMORY
        | ERROR_INVALID_BLOCK
        | ERROR_NOT_ENOUGH_QUOTA => ENOMEM,
        ERROR_BAD_ENVIRONMENT => E2BIG,
        ERROR_BAD_FORMAT => ENOEXEC,
        ERROR_NOT_SAME_DEVICE => EXDEV,
        ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS => EEXIST,
        ERROR_NO_PROC_SLOTS | ERROR_MAX_THRDS_REACHED | ERROR_NESTING_NOT_ALLOWED => EAGAIN,
        ERROR_BROKEN_PIPE => EPIPE,
        ERROR_DISK_FULL => ENOSPC,
        ERROR_WAIT_NO_CHILDREN | ERROR_CHILD_NOT_COMPLETE => ECHILD,
        ERROR_DIR_NOT_EMPTY => ENOTEMPTY,
        ERROR_NO_UNICODE_TRANSLATION => EILSEQ,
        // The table's whole range from `ERROR_WRITE_PROTECT` through `ERROR_SHARING_BUFFER_EXCEEDED` is `EACCES`;
        // it covers the sharing and lock violations the overlay raises.
        ERROR_WRITE_PROTECT..=ERROR_SHARING_BUFFER_EXCEEDED => EACCES,
        ERROR_INVALID_STARTING_CODESEG..=ERROR_INFLOOP_IN_RELOC_CHAIN => ENOEXEC,
        _ => EINVAL,
    }
}

fn set_errno_from_win32(code: u32) {
    set_errno(errno_for(code), code);
}

/// Parses an `fopen` mode string (`r`, `w`, `a`, an optional `+`, `b`/`t`, and `x` with `w`).
///
/// Anything else, `ccs=` included, is `EINVAL`; MSVC accepts `x` only as a create-new flag on a write mode.
pub(crate) fn parse_mode(mode: &[u16]) -> Result<OpenMode, i32> {
    let Some(first) = mode.first().copied() else {
        return Err(EINVAL);
    };
    let (access, disposition, append) = match first {
        unit if unit == u16::from(b'r') => (OpenAccess::Read, OpenDisposition::Existing, false),
        unit if unit == u16::from(b'w') => (OpenAccess::Write, OpenDisposition::Replace, false),
        unit if unit == u16::from(b'a') => (OpenAccess::Write, OpenDisposition::OpenOrCreate, true),
        _ => return Err(EINVAL),
    };
    let mut read_write = false;
    let mut binary = false;
    let mut text = false;
    let mut exclusive = false;
    for &unit in &mode[1..] {
        match unit {
            unit if unit == u16::from(b'+') => read_write = true,
            unit if unit == u16::from(b'b') => binary = true,
            unit if unit == u16::from(b't') => text = true,
            unit if unit == u16::from(b'x') => exclusive = true,
            _ => return Err(EINVAL),
        }
    }
    if exclusive && first != u16::from(b'w') {
        return Err(EINVAL);
    }
    let access = if read_write {
        OpenAccess::ReadWrite
    } else {
        access
    };
    let disposition = if exclusive {
        OpenDisposition::CreateNew
    } else {
        disposition
    };
    Ok(OpenMode {
        access,
        disposition,
        append,
        ate: false,
        binary: binary && !text,
    })
}

/// Maps the MSVC `ios_base::openmode` bits to the same open plan.
///
/// The bits are MSVC's own (`<xiosbase>`: `in` 0x01, `out` 0x02, `ate` 0x04, `app` 0x08, `trunc` 0x10, `binary` 0x20,
/// `_Nocreate` 0x40, `_Noreplace` 0x80), not the C `fopen` letters.
///
/// MSVC's `valid[]` table (`crt\src\stl\fiopen.cpp`) decides which combinations a stream open accepts: `_Nocreate`
/// first becomes `in`, `app` implies `out`, `ate` is dropped, and the result must match one of that table's entries.
/// Any other combination returns `EINVAL` without touching the filesystem.
fn ios_open_mode(mode: i32) -> Result<OpenMode, i32> {
    const IOS_IN: i32 = 0x01;
    const IOS_OUT: i32 = 0x02;
    const IOS_ATE: i32 = 0x04;
    const IOS_APP: i32 = 0x08;
    const IOS_TRUNC: i32 = 0x10;
    const IOS_BINARY: i32 = 0x20;
    const IOS_NOCREATE: i32 = 0x40;
    const IOS_NOREPLACE: i32 = 0x80;

    /// MSVC's `valid[]` table, in its own order, after `_Nocreate` and `app` are folded in.
    const VALID: [i32; 20] = [
        IOS_IN,
        IOS_OUT,
        IOS_OUT | IOS_TRUNC,
        IOS_OUT | IOS_APP,
        IOS_IN | IOS_BINARY,
        IOS_OUT | IOS_BINARY,
        IOS_OUT | IOS_TRUNC | IOS_BINARY,
        IOS_OUT | IOS_APP | IOS_BINARY,
        IOS_IN | IOS_OUT,
        IOS_IN | IOS_OUT | IOS_TRUNC,
        IOS_IN | IOS_OUT | IOS_APP,
        IOS_IN | IOS_OUT | IOS_BINARY,
        IOS_IN | IOS_OUT | IOS_TRUNC | IOS_BINARY,
        IOS_IN | IOS_OUT | IOS_APP | IOS_BINARY,
        IOS_OUT | IOS_NOREPLACE,
        IOS_OUT | IOS_TRUNC | IOS_NOREPLACE,
        IOS_OUT | IOS_IN | IOS_TRUNC | IOS_NOREPLACE,
        IOS_OUT | IOS_BINARY | IOS_NOREPLACE,
        IOS_OUT | IOS_BINARY | IOS_TRUNC | IOS_NOREPLACE,
        IOS_OUT | IOS_IN | IOS_TRUNC | IOS_BINARY | IOS_NOREPLACE,
    ];

    let ate = mode & IOS_ATE != 0;
    let mut mode = mode;
    if mode & IOS_NOCREATE != 0 {
        mode |= IOS_IN; // the file must exist
    }
    if mode & IOS_APP != 0 {
        mode |= IOS_OUT; // `app` implies `out`
    }
    let mode = mode & !(IOS_ATE | IOS_NOCREATE);
    if !VALID.contains(&mode) {
        return Err(EINVAL);
    }
    let input = mode & IOS_IN != 0;
    let output = mode & IOS_OUT != 0;
    let append = mode & IOS_APP != 0;
    let truncate = mode & IOS_TRUNC != 0;
    let noreplace = mode & IOS_NOREPLACE != 0;
    let writes = output || append || truncate || noreplace;
    let access = if input && writes {
        OpenAccess::ReadWrite
    } else if writes {
        OpenAccess::Write
    } else {
        OpenAccess::Read
    };
    // `_Noreplace` is checked before `trunc`: MSVC's table collapses every `_Noreplace` combination onto
    // `wx`/`w+x`/`wbx`, so `out|trunc|_Noreplace` must refuse an existing name, never truncate it.
    let disposition = if noreplace {
        OpenDisposition::CreateNew
    } else if append {
        OpenDisposition::OpenOrCreate
    } else if truncate {
        OpenDisposition::Replace
    } else if !writes || input {
        OpenDisposition::Existing
    } else {
        OpenDisposition::Replace
    };
    Ok(OpenMode {
        access,
        disposition,
        append,
        ate,
        binary: mode & IOS_BINARY != 0,
    })
}

/// Copies a NUL-terminated UTF-16 string, terminator included, bounded by the Win32 path limit.
///
/// # Safety
/// `pointer` is null or points to a readable NUL-terminated UTF-16 string.
unsafe fn copy_wide(pointer: *const u16) -> Result<Vec<u16>, u32> {
    let mut units = Vec::new();
    let mut cursor = 0usize;
    loop {
        if cursor == MAX_PATH_UNITS {
            return Err(ERROR_FILENAME_EXCED_RANGE);
        }
        // SAFETY: the caller guarantees a readable NUL-terminated string, and the scan has not reached the
        // terminator before `cursor` reaches the bound.
        let unit = unsafe { *pointer.add(cursor) };
        units.push(unit);
        cursor += 1;
        if unit == 0 {
            break;
        }
    }
    if units.len() == 1 {
        return Err(ERROR_INVALID_PARAMETER);
    }
    Ok(units)
}

/// Copies a NUL-terminated ANSI string's units, without the terminator, bounded by the mode-string limit.
///
/// # Safety
/// `pointer` is null or points to a readable NUL-terminated ANSI string.
unsafe fn narrow_mode(pointer: *const c_char) -> Result<Vec<u16>, ()> {
    let mut units = Vec::new();
    for cursor in 0..MAX_MODE_UNITS {
        // SAFETY: the caller guarantees a readable NUL-terminated string; the scan stops at the terminator.
        let byte = unsafe { *pointer.add(cursor).cast::<u8>() };
        if byte == 0 {
            return if units.is_empty() { Err(()) } else { Ok(units) };
        }
        if byte > 0x7F {
            return Err(());
        }
        units.push(u16::from(byte));
    }
    Err(())
}

/// Converts a NUL-terminated ANSI path to UTF-16 through `CP_ACP`, terminator included, bounded by the path limit.
///
/// # Safety
/// `pointer` is null or points to a readable NUL-terminated ANSI string.
unsafe fn ansi_to_wide(pointer: *const u8) -> Result<Vec<u16>, u32> {
    let mut length = 0usize;
    // SAFETY: the caller guarantees a readable NUL-terminated string; the scan stops at the terminator or the bound.
    while length < MAX_PATH_UNITS && unsafe { *pointer.add(length) } != 0 {
        length += 1;
    }
    if length == MAX_PATH_UNITS {
        return Err(ERROR_FILENAME_EXCED_RANGE);
    }
    if length == 0 {
        return Err(ERROR_INVALID_PARAMETER);
    }
    let Ok(length) = i32::try_from(length) else {
        return Err(ERROR_FILENAME_EXCED_RANGE);
    };
    // SAFETY: `pointer` is readable for `length` bytes; a null destination with a zero size is the size query.
    let required = unsafe {
        kernel32::MultiByteToWideChar(CP_ACP, 0, pointer, length, std::ptr::null_mut(), 0)
    };
    if required <= 0 {
        return Err(win32_error());
    }
    let mut wide = vec![0u16; required as usize + 1];
    // SAFETY: `wide` has room for exactly the units the size query reported, plus the terminator this module adds.
    let written = unsafe {
        kernel32::MultiByteToWideChar(CP_ACP, 0, pointer, length, wide.as_mut_ptr(), required)
    };
    if written <= 0 {
        return Err(win32_error());
    }
    wide.truncate(written as usize);
    wide.push(0);
    Ok(wide)
}

/// The drive number of the published title path (`A` is 1), or 0 when no title is published on a drive-letter path.
fn drive_number() -> u32 {
    let Some(module) = title::module() else {
        return 0;
    };
    match module.path().components().next() {
        Some(std::path::Component::Prefix(prefix)) => match prefix.kind() {
            std::path::Prefix::Disk(letter) => {
                u32::from(letter.to_ascii_uppercase()) - u32::from(b'A') + 1
            }
            _ => 0,
        },
        _ => 0,
    }
}

/// Whether `path` (UTF-16 units, terminator optional) ends in one of UCRT's executable extensions.
///
/// UCRT's `has_executable_extension` takes the last `.` anywhere in the path and compares the rest case-insensitively
/// against `.exe`, `.cmd`, `.bat` and `.com` (`filesystem\stat.cpp`).
fn has_executable_extension(path: &[u16]) -> bool {
    let used = path
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(path.len());
    let Some(dot) = path[..used]
        .iter()
        .rposition(|&unit| unit == u16::from(b'.'))
    else {
        return false;
    };
    let extension = &path[dot + 1..used];
    [b"exe".as_slice(), b"cmd", b"bat", b"com"]
        .iter()
        .any(|known| {
            extension.len() == known.len()
                && extension.iter().zip(*known).all(|(&unit, &byte)| {
                    unit <= u16::from(u8::MAX) && (unit as u8).eq_ignore_ascii_case(&byte)
                })
        })
}

/// UCRT's `convert_to_stat_mode` (`filesystem\stat.cpp`): the type bits, read/write from the attributes, execute from
/// the extension, then the owner bits propagated to group and other.
fn stat_mode(attributes: u32, path: &[u16]) -> u16 {
    let mut mode = if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        _S_IFDIR | _S_IEXEC
    } else {
        _S_IFREG
    };
    mode |= if attributes & FILE_ATTRIBUTE_READONLY != 0 {
        _S_IREAD
    } else {
        _S_IREAD | _S_IWRITE
    };
    if has_executable_extension(path) {
        mode |= _S_IEXEC;
    }
    mode |= (mode & 0o700) >> 3;
    mode |= (mode & 0o700) >> 6;
    mode
}

/// A `FILETIME` as Unix seconds.
fn filetime_seconds(time: FileTime) -> i64 {
    let ticks = (u64::from(time.high) << 32) | u64::from(time.low);
    let seconds = i64::try_from(ticks / 10_000_000).unwrap_or(i64::MAX);
    seconds.saturating_sub(FILETIME_EPOCH_SECONDS)
}

/// Opens one title path through the published hooks and hands UCRT a duplicate of the hooked handle.
///
/// The hooked handle owns the path lease and closes as soon as UCRT's duplicate is live: the hook close runs before
/// this function returns, so the lease is released at open and no close path can leak it. The stream then holds a
/// plain native handle that only UCRT closes, whether through this module's `fclose` or a `fclose` the CRT DLL calls
/// itself; nothing tracks the `FILE*`, so nothing can go stale behind a native close.
fn open_stream(name: &[u16], mode: OpenMode) -> *mut c_void {
    if name.last() != Some(&0) {
        set_errno(EINVAL, 0);
        return std::ptr::null_mut();
    }
    let Some(api) = title::file_api() else {
        tracing::warn!("a CRT stream was opened before the loader published its file hooks");
        set_errno(EIO, 0);
        return std::ptr::null_mut();
    };
    let (access, share) = mode.open_tuple();
    // SAFETY: `name` ends in a NUL unit, so its pointer is a NUL-terminated title path that outlives the call; the
    // optional pointers are null and the tuple is one of the hook's accepted shapes.
    let handle = unsafe {
        (api.create_file_w)(
            name.as_ptr(),
            access,
            share,
            std::ptr::null(),
            mode.disposition_value(),
            0,
            std::ptr::null_mut(),
        )
    };
    if handle.is_null() || handle as usize == usize::MAX {
        set_errno_from_win32(win32_error());
        return std::ptr::null_mut();
    }
    if mode.append || mode.ate {
        // SAFETY: `handle` is the live native handle the hook just returned, and a null new-position pointer keeps
        // `FILE_END` as the only position source.
        let moved =
            unsafe { kernel32::SetFilePointerEx(handle, 0, std::ptr::null_mut(), FILE_END) };
        if moved == 0 {
            let error = win32_error();
            // SAFETY: `handle` is the hook's live handle and this is its one close.
            let _ = unsafe { (api.close_handle)(handle) };
            set_errno_from_win32(error);
            return std::ptr::null_mut();
        }
    }
    let mut duplicate = windows::Win32::Foundation::HANDLE(std::ptr::null_mut());
    // SAFETY: both process handles are the current process's pseudo handle; `handle` is live and `duplicate` is a
    // live out slot. `DUPLICATE_SAME_ACCESS` copies the access the hook opened with.
    let duplicated = unsafe {
        windows::Win32::Foundation::DuplicateHandle(
            windows::Win32::System::Threading::GetCurrentProcess(),
            windows::Win32::Foundation::HANDLE(handle),
            windows::Win32::System::Threading::GetCurrentProcess(),
            &mut duplicate,
            0,
            false,
            windows::Win32::Foundation::DUPLICATE_SAME_ACCESS,
        )
    };
    if duplicated.is_err() {
        let error = win32_error();
        // SAFETY: `handle` is the hook's live handle and this is its one close.
        let _ = unsafe { (api.close_handle)(handle) };
        set_errno_from_win32(error);
        return std::ptr::null_mut();
    }
    // SAFETY: `duplicate` is a live handle with the original's access; `_open_osfhandle` takes ownership of it on
    // success and leaves it open on failure.
    let descriptor = unsafe { ucrtbase::_open_osfhandle(duplicate.0 as isize, mode.crt_flags()) };
    if descriptor == -1 {
        // SAFETY: `duplicate` is still owned here because `_open_osfhandle` failed.
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(duplicate) };
        // SAFETY: `handle` is the hook's live handle and this is its one close.
        let _ = unsafe { (api.close_handle)(handle) };
        set_errno(EMFILE, 0);
        return std::ptr::null_mut();
    }
    // UCRT now owns the duplicate, so the hooked original has done its work. Closing it immediately releases the
    // registry entry and the overlay path lease before any stream exists; the stream itself holds only a plain
    // native handle, which is why a `fclose` called from inside the CRT DLL cannot leave a lease or entry behind.
    // SAFETY: `handle` is the hook's live handle and this is its one close.
    let closed = unsafe { (api.close_handle)(handle) };
    if closed == 0 {
        let error = win32_error();
        // SAFETY: the descriptor owns the live duplicate and its stream has not been created, so this is its one
        // close.
        let _ = unsafe { ucrtbase::_close(descriptor) };
        set_errno_from_win32(error);
        return std::ptr::null_mut();
    }
    // SAFETY: `descriptor` is the live descriptor `_open_osfhandle` returned, and the mode string is NUL-terminated
    // and consistent with the descriptor's flags.
    let stream = unsafe { ucrtbase::_fdopen(descriptor, mode.fdopen_mode().as_ptr()) };
    if stream.is_null() {
        // SAFETY: `_fdopen` failed, so the descriptor still holds the duplicate and is closed exactly once here.
        let _ = unsafe { ucrtbase::_close(descriptor) };
        set_errno(EBADF, 0);
        return std::ptr::null_mut();
    }
    stream
}

/// `fopen`: opens a title path through the loader's file hooks.
///
/// # Safety
/// `name` and `mode` are null or NUL-terminated ANSI strings; the returned `FILE*` is closed exactly once through
/// [`fclose`].
pub unsafe extern "C" fn fopen(name: *const c_char, mode: *const c_char) -> *mut c_void {
    if name.is_null() || mode.is_null() {
        set_errno(EINVAL, 0);
        return std::ptr::null_mut();
    }
    // SAFETY: the caller supplies a NUL-terminated ANSI mode string.
    let units = match unsafe { narrow_mode(mode) } {
        Ok(units) => units,
        Err(()) => {
            set_errno(EINVAL, 0);
            return std::ptr::null_mut();
        }
    };
    let open = match parse_mode(&units) {
        Ok(open) => open,
        Err(errno) => {
            set_errno(errno, 0);
            return std::ptr::null_mut();
        }
    };
    // SAFETY: the caller supplies a NUL-terminated ANSI path.
    let wide = match unsafe { ansi_to_wide(name.cast()) } {
        Ok(wide) => wide,
        Err(code) => {
            set_errno_from_win32(code);
            return std::ptr::null_mut();
        }
    };
    open_stream(&wide, open)
}

/// `_wfopen`: the wide-name form of [`fopen`].
///
/// # Safety
/// `name` and `mode` are null or NUL-terminated UTF-16 strings; the returned `FILE*` is closed exactly once through
/// [`fclose`].
pub unsafe extern "C" fn _wfopen(name: *const u16, mode: *const u16) -> *mut c_void {
    if name.is_null() || mode.is_null() {
        set_errno(EINVAL, 0);
        return std::ptr::null_mut();
    }
    // SAFETY: the caller supplies a NUL-terminated UTF-16 mode string.
    let units = match unsafe { copy_wide(mode) } {
        Ok(units) => units,
        Err(code) => {
            set_errno_from_win32(code);
            return std::ptr::null_mut();
        }
    };
    let units = units.strip_suffix(&[0u16]).unwrap_or(&units);
    let open = match parse_mode(units) {
        Ok(open) => open,
        Err(errno) => {
            set_errno(errno, 0);
            return std::ptr::null_mut();
        }
    };
    // SAFETY: the caller supplies a NUL-terminated UTF-16 path.
    let wide = match unsafe { copy_wide(name) } {
        Ok(wide) => wide,
        Err(code) => {
            set_errno_from_win32(code);
            return std::ptr::null_mut();
        }
    };
    open_stream(&wide, open)
}

/// `fclose`: closes the stream through UCRT.
///
/// Every stream this module opened holds only a plain native handle (the hooked original closed at open), and every
/// other `FILE*` is UCRT's own, so the close is always UCRT's and there is nothing left to release.
///
/// # Safety
/// `stream` is null or a live `FILE*`, closed exactly once here.
pub unsafe extern "C" fn fclose(stream: *mut c_void) -> i32 {
    if stream.is_null() {
        set_errno(EINVAL, 0);
        return -1;
    }
    // SAFETY: the caller guarantees `stream` is a live FILE*; UCRT closes it exactly once here.
    unsafe { ucrtbase::fclose(stream) }
}

/// `remove`: deletes a title file through the loader's delete hook.
///
/// # Safety
/// `name` is null or a NUL-terminated ANSI path.
pub unsafe extern "C" fn remove(name: *const c_char) -> i32 {
    if name.is_null() {
        set_errno(EINVAL, 0);
        return -1;
    }
    // SAFETY: the caller supplies a NUL-terminated ANSI path.
    let wide = match unsafe { ansi_to_wide(name.cast()) } {
        Ok(wide) => wide,
        Err(code) => {
            set_errno_from_win32(code);
            return -1;
        }
    };
    let Some(api) = title::file_api() else {
        set_errno(EIO, 0);
        return -1;
    };
    // SAFETY: `wide` ends in a NUL unit, so its pointer is a NUL-terminated title path that outlives the call.
    if unsafe { (api.delete_file_w)(wide.as_ptr()) } == 0 {
        set_errno_from_win32(win32_error());
        return -1;
    }
    0
}

/// `_wstat64`: fills `struct _stat64` from the loader's attributes hook.
///
/// # Safety
/// `name` is null or a NUL-terminated UTF-16 path, and `buffer` is null or points to a live writable `Stat64`.
pub unsafe extern "C" fn _wstat64(name: *const u16, buffer: *mut Stat64) -> i32 {
    if name.is_null() || buffer.is_null() {
        set_errno(EINVAL, 0);
        return -1;
    }
    let Some(api) = title::file_api() else {
        set_errno(EIO, 0);
        return -1;
    };
    // SAFETY: the caller supplies a NUL-terminated UTF-16 path.
    let wide = match unsafe { copy_wide(name) } {
        Ok(wide) => wide,
        Err(code) => {
            set_errno_from_win32(code);
            return -1;
        }
    };
    let mut data = FileAttributeData::default();
    // SAFETY: `wide` ends in a NUL unit, and `data` is a live writable `WIN32_FILE_ATTRIBUTE_DATA`-shaped output for
    // the standard level (0).
    let ok = unsafe {
        (api.get_file_attributes_ex_w)(
            wide.as_ptr(),
            0,
            (&mut data as *mut FileAttributeData).cast(),
        )
    };
    if ok == 0 {
        set_errno_from_win32(win32_error());
        return -1;
    }
    let kind = stat_mode(data.attributes, &wide);
    // UCRT stores the zero-based drive index: `drive_number - 1` with "A"=0, "B"=1 (`filesystem\stat.cpp`). The
    // helper returns A=1, so subtract one; an unknown drive (0) stays 0.
    let drive = drive_number().saturating_sub(1);
    let size = (u64::from(data.size_high) << 32) | u64::from(data.size_low);
    let stat = Stat64 {
        st_dev: drive,
        st_ino: 0,
        st_mode: kind,
        st_nlink: 1,
        st_uid: 0,
        st_gid: 0,
        st_rdev: drive,
        st_size: i64::try_from(size).unwrap_or(i64::MAX),
        st_atime: filetime_seconds(data.access),
        st_mtime: filetime_seconds(data.write),
        st_ctime: filetime_seconds(data.creation),
    };
    // SAFETY: `buffer` is non-null and the caller made it a live writable `Stat64`.
    unsafe { buffer.write(stat) };
    0
}

/// The narrow `_Fiopen` overload: opens a C++ stream's file through the same hooks as [`fopen`].
///
/// MSVC passes its `prot` on to `_fsopen`; this HLE opens through the loader's file hooks instead, whose only sharing
/// modes are the read-only read lease and the exclusive write lease, so `prot` is ignored rather than reinterpreted.
///
/// # Safety
/// `name` is null or a NUL-terminated ANSI path; the returned `FILE*` is closed exactly once through [`fclose`].
pub unsafe extern "C" fn fiopen_narrow(name: *const c_char, mode: i32, _prot: i32) -> *mut c_void {
    if name.is_null() {
        set_errno(EINVAL, 0);
        return std::ptr::null_mut();
    }
    let open = match ios_open_mode(mode) {
        Ok(open) => open,
        Err(errno) => {
            set_errno(errno, 0);
            return std::ptr::null_mut();
        }
    };
    // SAFETY: the caller supplies a NUL-terminated ANSI path.
    let wide = match unsafe { ansi_to_wide(name.cast()) } {
        Ok(wide) => wide,
        Err(code) => {
            set_errno_from_win32(code);
            return std::ptr::null_mut();
        }
    };
    open_stream(&wide, open)
}

/// The wide `_Fiopen` overload: the wide-name form of [`fiopen_narrow`].
///
/// # Safety
/// `name` is null or a NUL-terminated UTF-16 path; the returned `FILE*` is closed exactly once through [`fclose`].
pub unsafe extern "C" fn fiopen_wide(name: *const u16, mode: i32, _prot: i32) -> *mut c_void {
    if name.is_null() {
        set_errno(EINVAL, 0);
        return std::ptr::null_mut();
    }
    let open = match ios_open_mode(mode) {
        Ok(open) => open,
        Err(errno) => {
            set_errno(errno, 0);
            return std::ptr::null_mut();
        }
    };
    // SAFETY: the caller supplies a NUL-terminated UTF-16 path.
    let wide = match unsafe { copy_wide(name) } {
        Ok(wide) => wide,
        Err(code) => {
            set_errno_from_win32(code);
            return std::ptr::null_mut();
        }
    };
    open_stream(&wide, open)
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
    use std::ffi::{CStr, CString, OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicI32, Ordering as AtomicOrdering};
    use std::sync::{Mutex, MutexGuard};
    use std::time::{SystemTime, UNIX_EPOCH};

    use windows::Win32::Foundation::{SetLastError, WIN32_ERROR};

    use super::{
        _S_IEXEC, _S_IFDIR, _S_IFREG, _S_IREAD, _S_IWRITE, _wstat64, CP_ACP, CP_UTF7, CP_UTF8,
        E2BIG, EACCES, EAGAIN, EBADF, ECHILD, EEXIST, EILSEQ, EINVAL, EMFILE, ENOENT, ENOEXEC,
        ENOMEM, ENOSPC, ENOTEMPTY, EPIPE, EXDEV, EXPANDED_ARGUMENTS_MODE, FileAttributeData,
        FileTime, OpenAccess, OpenDisposition, OpenMode, Stat64, ThrowArguments, build_argv,
        configure, configure_narrow_argv, errno_for, fclose, fiopen_narrow, fiopen_wide, p_argc,
        p_argv, parse_mode, remove, throw_arguments, title_args, to_narrow,
    };
    use crate::title::{self, FileApi, TitleModule, TitleVa};

    mod native {
        use std::ffi::c_void;

        windows::core::link!("kernel32.dll" "system" fn CreateFileW(
            lpfilename: *const u16,
            dwdesiredaccess: u32,
            dwsharemode: u32,
            lpsecurityattributes: *const c_void,
            dwcreationdisposition: u32,
            dwflagsandattributes: u32,
            htemplatefile: *mut c_void,
        ) -> *mut c_void);
        windows::core::link!("kernel32.dll" "system" fn CloseHandle(handle: *mut c_void) -> i32);
    }

    mod ucrt {
        use std::ffi::c_void;

        windows::core::link!("ucrtbase.dll" "C" fn tmpfile() -> *mut c_void);
        windows::core::link!("ucrtbase.dll" "C" fn fread(
            buffer: *mut c_void,
            size: usize,
            count: usize,
            stream: *mut c_void,
        ) -> usize);
        windows::core::link!("ucrtbase.dll" "C" fn fwrite(
            buffer: *const c_void,
            size: usize,
            count: usize,
            stream: *mut c_void,
        ) -> usize);
        windows::core::link!("ucrtbase.dll" "C" fn _errno() -> *mut i32);
    }

    /// A unique temporary directory removed when the test ends.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir()
                .join(format!("emax-crt-{label}-{}-{nanos}", std::process::id()));
            if let Err(error) = std::fs::create_dir_all(&path) {
                panic!("creating the CRT fixture {label} failed: {error}");
            }
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The units of a NUL-terminated UTF-16 string the test owns.
    fn wide_units(pointer: *const u16) -> Vec<u16> {
        let mut units = Vec::new();
        let mut cursor = 0usize;
        // SAFETY: every test passes a live NUL-terminated string to the fakes and hooks under test.
        while cursor < 0x8000 && unsafe { *pointer.add(cursor) } != 0 {
            // SAFETY: the scan has not reached the terminator yet, so this unit is part of the string.
            units.push(unsafe { *pointer.add(cursor) });
            cursor += 1;
        }
        units
    }

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn errno() -> i32 {
        // SAFETY: `_errno` returns the calling thread's live errno slot.
        unsafe { *ucrt::_errno() }
    }

    fn file_time(time: SystemTime) -> FileTime {
        let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
        let ticks = since
            .as_secs()
            .saturating_add(11_644_473_600)
            .saturating_mul(10_000_000)
            .saturating_add(u64::from(since.subsec_nanos()) / 100);
        FileTime {
            low: ticks as u32,
            high: (ticks >> 32) as u32,
        }
    }

    fn unix_seconds(time: SystemTime) -> i64 {
        let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
    }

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

    fn drive_number(path: &Path) -> u32 {
        match path.components().next() {
            Some(std::path::Component::Prefix(prefix)) => match prefix.kind() {
                std::path::Prefix::Disk(letter) => {
                    u32::from(letter.to_ascii_uppercase()) - u32::from(b'A') + 1
                }
                _ => 0,
            },
            _ => 0,
        }
    }

    #[test]
    fn stat64_layout_matches_msvc_x64() {
        assert_eq!(std::mem::size_of::<Stat64>(), 56);
        assert_eq!(std::mem::offset_of!(Stat64, st_dev), 0);
        assert_eq!(std::mem::offset_of!(Stat64, st_ino), 4);
        assert_eq!(std::mem::offset_of!(Stat64, st_mode), 6);
        assert_eq!(std::mem::offset_of!(Stat64, st_nlink), 8);
        assert_eq!(std::mem::offset_of!(Stat64, st_uid), 10);
        assert_eq!(std::mem::offset_of!(Stat64, st_gid), 12);
        assert_eq!(std::mem::offset_of!(Stat64, st_rdev), 16);
        assert_eq!(std::mem::offset_of!(Stat64, st_size), 24);
        assert_eq!(std::mem::offset_of!(Stat64, st_atime), 32);
        assert_eq!(std::mem::offset_of!(Stat64, st_mtime), 40);
        assert_eq!(std::mem::offset_of!(Stat64, st_ctime), 48);
    }

    #[test]
    fn parse_mode_table() {
        let cases: [(&str, Result<OpenMode, i32>); 16] = [
            (
                "r",
                Ok(OpenMode {
                    access: OpenAccess::Read,
                    disposition: OpenDisposition::Existing,
                    append: false,
                    ate: false,
                    binary: false,
                }),
            ),
            (
                "w",
                Ok(OpenMode {
                    access: OpenAccess::Write,
                    disposition: OpenDisposition::Replace,
                    append: false,
                    ate: false,
                    binary: false,
                }),
            ),
            (
                "a",
                Ok(OpenMode {
                    access: OpenAccess::Write,
                    disposition: OpenDisposition::OpenOrCreate,
                    append: true,
                    ate: false,
                    binary: false,
                }),
            ),
            (
                "r+",
                Ok(OpenMode {
                    access: OpenAccess::ReadWrite,
                    disposition: OpenDisposition::Existing,
                    append: false,
                    ate: false,
                    binary: false,
                }),
            ),
            (
                "w+",
                Ok(OpenMode {
                    access: OpenAccess::ReadWrite,
                    disposition: OpenDisposition::Replace,
                    append: false,
                    ate: false,
                    binary: false,
                }),
            ),
            (
                "a+",
                Ok(OpenMode {
                    access: OpenAccess::ReadWrite,
                    disposition: OpenDisposition::OpenOrCreate,
                    append: true,
                    ate: false,
                    binary: false,
                }),
            ),
            (
                "wx",
                Ok(OpenMode {
                    access: OpenAccess::Write,
                    disposition: OpenDisposition::CreateNew,
                    append: false,
                    ate: false,
                    binary: false,
                }),
            ),
            (
                "w+x",
                Ok(OpenMode {
                    access: OpenAccess::ReadWrite,
                    disposition: OpenDisposition::CreateNew,
                    append: false,
                    ate: false,
                    binary: false,
                }),
            ),
            (
                "rb",
                Ok(OpenMode {
                    access: OpenAccess::Read,
                    disposition: OpenDisposition::Existing,
                    append: false,
                    ate: false,
                    binary: true,
                }),
            ),
            (
                "rt",
                Ok(OpenMode {
                    access: OpenAccess::Read,
                    disposition: OpenDisposition::Existing,
                    append: false,
                    ate: false,
                    binary: false,
                }),
            ),
            (
                "r+b",
                Ok(OpenMode {
                    access: OpenAccess::ReadWrite,
                    disposition: OpenDisposition::Existing,
                    append: false,
                    ate: false,
                    binary: true,
                }),
            ),
            ("ccs=UTF-8", Err(EINVAL)),
            ("", Err(EINVAL)),
            ("rh", Err(EINVAL)),
            ("rx", Err(EINVAL)),
            ("x", Err(EINVAL)),
        ];
        for (text, expected) in cases {
            let units: Vec<u16> = text.encode_utf16().collect();
            assert_eq!(parse_mode(&units), expected, "{text:?}");
        }
    }

    #[test]
    fn errno_table_follows_ucrt() {
        // Microsoft's UCrt `errno.cpp`, `__acrt_errno_from_os_error`: the table entries this module can produce,
        // its contiguous EACCES range (19..=36), and the EINVAL fallback.
        let cases: [(u32, i32); 52] = [
            (1, EINVAL),
            (2, ENOENT),
            (3, ENOENT),
            (4, EMFILE),
            (5, EACCES),
            (6, EBADF),
            (7, ENOMEM),
            (8, ENOMEM),
            (9, ENOMEM),
            (10, E2BIG),
            (11, ENOEXEC),
            (12, EINVAL),
            (13, EINVAL),
            (14, EINVAL), // ERROR_OUTOFMEMORY: absent from the table, so the EINVAL fallback applies
            (15, ENOENT),
            (16, EACCES),
            (17, EXDEV),
            (18, ENOENT),
            (19, EACCES),
            (32, EACCES),
            (33, EACCES),
            (36, EACCES),
            (53, ENOENT),
            (65, EACCES),
            (67, ENOENT),
            (80, EEXIST),
            (82, EACCES),
            (83, EACCES),
            (87, EINVAL),
            (89, EAGAIN),
            (108, EACCES),
            (109, EPIPE),
            (112, ENOSPC),
            (114, EBADF),
            (128, ECHILD),
            (129, ECHILD),
            (130, EBADF),
            (131, EINVAL),
            (132, EACCES),
            (145, ENOTEMPTY),
            (158, EACCES),
            (161, ENOENT),
            (164, EAGAIN),
            (167, EACCES),
            (183, EEXIST),
            (206, ENOENT),
            (215, EAGAIN),
            (1113, EILSEQ),
            (1816, ENOMEM),
            (188, ENOEXEC), // the ENOEXEC range starts at ERROR_INVALID_STARTING_CODESEG
            (202, ENOEXEC), // and ends at ERROR_INFLOOP_IN_RELOC_CHAIN
            (9999, EINVAL),
        ];
        for (code, expected) in cases {
            assert_eq!(errno_for(code), expected, "Win32 error {code}");
        }
    }

    #[test]
    fn fclose_forwards_untracked_streams() {
        // SAFETY: `tmpfile` creates and owns the anonymous stream it returns.
        let stream = unsafe { ucrt::tmpfile() };
        assert!(!stream.is_null(), "tmpfile creates an untracked stream");
        // SAFETY: `stream` is the live FILE* `tmpfile` returned and is closed exactly once.
        assert_eq!(unsafe { fclose(stream) }, 0);
    }

    #[test]
    // Windows only: clearing the flag removes FILE_ATTRIBUTE_READONLY before the fixture is deleted, and the
    // project builds for Windows alone.
    #[allow(clippy::permissions_set_readonly_false)]
    fn wstat64_matches_attributes() {
        use std::os::windows::fs::MetadataExt;

        unsafe extern "system" fn attributes(
            name: *const u16,
            level: i32,
            info: *mut c_void,
        ) -> i32 {
            if name.is_null() || info.is_null() || level != 0 {
                return 0;
            }
            // SAFETY: `name` is the NUL-terminated path the entry point received.
            let units = wide_units(name);
            let path = PathBuf::from(OsString::from_wide(&units));
            let metadata = match std::fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => return 0,
            };
            let size = metadata.len();
            let data = FileAttributeData {
                attributes: metadata.file_attributes(),
                creation: file_time(metadata.created().unwrap_or(UNIX_EPOCH)),
                access: file_time(metadata.accessed().unwrap_or(UNIX_EPOCH)),
                write: file_time(metadata.modified().unwrap_or(UNIX_EPOCH)),
                size_high: (size >> 32) as u32,
                size_low: size as u32,
            };
            // SAFETY: `info` is non-null and the entry point made it a live writable output.
            unsafe { info.cast::<FileAttributeData>().write(data) };
            1
        }
        unsafe extern "system" fn create(
            _name: *const u16,
            _access: u32,
            _share: u32,
            _security: *const c_void,
            _disposition: u32,
            _flags: u32,
            _template: *mut c_void,
        ) -> *mut c_void {
            std::ptr::null_mut()
        }
        unsafe extern "system" fn close(_handle: *mut c_void) -> i32 {
            0
        }
        unsafe extern "system" fn delete(_name: *const u16) -> i32 {
            0
        }

        let root = TempDir::new("wstat64");
        let file = root.path.join("file.bin");
        let directory = root.path.join("directory");
        let readonly = root.path.join("readonly.bin");
        let program = root.path.join("program.exe");
        std::fs::write(&file, b"1234567").expect("the fixture file is writable");
        std::fs::write(&readonly, b"ro").expect("the read-only fixture is writable");
        std::fs::write(&program, b"MZ").expect("the executable fixture is writable");
        std::fs::create_dir(&directory).expect("the fixture directory is creatable");
        let mut permissions = std::fs::metadata(&readonly)
            .expect("the read-only fixture has metadata")
            .permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&readonly, permissions)
            .expect("the fixture attribute is settable");
        assert!(
            title::publish(TitleModule::new(
                TitleVa::new(0x1_4000_0000),
                0x2000,
                &root.path,
            )),
            "this test process publishes the title once"
        );
        assert!(title::publish_file_api(FileApi {
            create_file_w: create,
            close_handle: close,
            delete_file_w: delete,
            get_file_attributes_ex_w: attributes,
            overlay: false,
        }));

        // UCRT's `convert_to_stat_mode` propagates the owner bits into group and other; this is the independent
        // expectation the assertions below compare against.
        let propagate = |owner: u16| owner | (owner >> 3) | (owner >> 6);
        let read_write = _S_IREAD | _S_IWRITE;
        let executable = _S_IEXEC | read_write;

        let metadata = std::fs::metadata(&file).expect("the fixture file has metadata");
        let mut stat = Stat64::default();
        let file_name = wide(&file.to_string_lossy());
        // SAFETY: `file_name` is NUL-terminated and `stat` is a live writable output.
        assert_eq!(unsafe { _wstat64(file_name.as_ptr(), &mut stat) }, 0);
        assert_eq!(stat.st_size, 7);
        assert_eq!(stat.st_mode & 0xF000, _S_IFREG);
        assert_eq!(
            stat.st_mode & 0o777,
            propagate(read_write),
            "read | write, owner bits propagated to group and other"
        );
        assert_eq!(stat.st_nlink, 1);
        assert_eq!(
            stat.st_mtime,
            unix_seconds(metadata.modified().expect("the fixture has a write time"))
        );
        // UCRT stores the zero-based drive index ("A"=0, "B"=1); `drive_number` here answers A=1.
        let drive = drive_number(&root.path);
        assert_ne!(drive, 0, "the fixture is on a drive letter");
        assert_eq!(stat.st_dev, drive - 1, "st_dev is the zero-based drive");
        assert_eq!(stat.st_rdev, drive - 1, "st_rdev is the zero-based drive");

        let mut directory_stat = Stat64::default();
        let directory_name = wide(&directory.to_string_lossy());
        // SAFETY: `directory_name` is NUL-terminated and `directory_stat` is a live writable output.
        assert_eq!(
            unsafe { _wstat64(directory_name.as_ptr(), &mut directory_stat) },
            0
        );
        assert_eq!(directory_stat.st_mode & 0xF000, _S_IFDIR);
        assert_eq!(
            directory_stat.st_mode & 0o777,
            propagate(executable),
            "a directory carries _S_IEXEC, propagated to group and other"
        );
        assert_eq!(directory_stat.st_nlink, 1);

        let mut program_stat = Stat64::default();
        let program_name = wide(&program.to_string_lossy());
        // SAFETY: `program_name` is NUL-terminated and `program_stat` is a live writable output.
        assert_eq!(
            unsafe { _wstat64(program_name.as_ptr(), &mut program_stat) },
            0
        );
        assert_eq!(
            program_stat.st_mode,
            _S_IFREG | propagate(executable),
            "an .exe file carries _S_IEXEC, propagated to group and other"
        );

        let mut readonly_stat = Stat64::default();
        let readonly_name = wide(&readonly.to_string_lossy());
        // SAFETY: `readonly_name` is NUL-terminated and `readonly_stat` is a live writable output.
        assert_eq!(
            unsafe { _wstat64(readonly_name.as_ptr(), &mut readonly_stat) },
            0
        );
        assert_eq!(
            readonly_stat.st_mode,
            _S_IFREG | propagate(_S_IREAD),
            "FILE_ATTRIBUTE_READONLY clears _S_IWRITE and keeps read, propagated to group and other"
        );
        let mut permissions = std::fs::metadata(&readonly)
            .expect("the read-only fixture has metadata")
            .permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&readonly, permissions)
            .expect("the fixture attribute is clearable");
    }

    #[test]
    fn remove_goes_through_the_delete_hook() {
        static NAMES: Mutex<Vec<Vec<u16>>> = Mutex::new(Vec::new());
        static STATUS: AtomicI32 = AtomicI32::new(1);

        unsafe extern "system" fn delete(name: *const u16) -> i32 {
            // SAFETY: `name` is the NUL-terminated path the entry point received.
            lock(&NAMES).push(wide_units(name));
            let status = STATUS.load(AtomicOrdering::SeqCst);
            if status == 0 {
                // SAFETY: `SetLastError` writes only the calling thread's error slot.
                unsafe { SetLastError(WIN32_ERROR(5)) };
            }
            status
        }
        unsafe extern "system" fn create(
            _name: *const u16,
            _access: u32,
            _share: u32,
            _security: *const c_void,
            _disposition: u32,
            _flags: u32,
            _template: *mut c_void,
        ) -> *mut c_void {
            std::ptr::null_mut()
        }
        unsafe extern "system" fn close(_handle: *mut c_void) -> i32 {
            0
        }
        unsafe extern "system" fn attributes(
            _name: *const u16,
            _level: i32,
            _info: *mut c_void,
        ) -> i32 {
            0
        }

        assert!(title::publish_file_api(FileApi {
            create_file_w: create,
            close_handle: close,
            delete_file_w: delete,
            get_file_attributes_ex_w: attributes,
            overlay: false,
        }));

        let name = CString::new(r"C:\titles\a\gone.bin").expect("the test name has no NUL");
        // SAFETY: `name` is NUL-terminated and outlives the call.
        assert_eq!(unsafe { remove(name.as_ptr()) }, 0);
        assert_eq!(
            lock(&NAMES).as_slice(),
            [utf16(r"C:\titles\a\gone.bin")],
            "remove converts the ANSI name through CP_ACP and calls the delete hook"
        );

        STATUS.store(0, AtomicOrdering::SeqCst);
        // SAFETY: `name` is NUL-terminated and outlives the call.
        assert_eq!(unsafe { remove(name.as_ptr()) }, -1);
        assert_eq!(errno(), super::EACCES, "a failed delete reports EACCES");
        assert_eq!(lock(&NAMES).len(), 2, "every call reaches the hook");
    }

    #[test]
    fn fiopen_noreplace_never_truncates() {
        static CALLS: Mutex<Vec<(u32, u32, u32)>> = Mutex::new(Vec::new());

        unsafe extern "system" fn create(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const c_void,
            disposition: u32,
            _flags: u32,
            _template: *mut c_void,
        ) -> *mut c_void {
            lock(&CALLS).push((access, share, disposition));
            // SAFETY: `name` is the caller's NUL-terminated path; the fake forwards the tuple under test to the
            // native open, which owns the returned handle.
            unsafe {
                native::CreateFileW(
                    name,
                    access,
                    share,
                    security,
                    disposition,
                    0,
                    std::ptr::null_mut(),
                )
            }
        }
        unsafe extern "system" fn close_handle(handle: *mut c_void) -> i32 {
            // SAFETY: the handle is one the fake create opened and has not closed.
            unsafe { native::CloseHandle(handle) }
        }
        unsafe extern "system" fn delete(_name: *const u16) -> i32 {
            0
        }
        unsafe extern "system" fn attributes(
            _name: *const u16,
            _level: i32,
            _info: *mut c_void,
        ) -> i32 {
            0
        }

        let root = TempDir::new("fiopen-noreplace");
        assert!(title::publish_file_api(FileApi {
            create_file_w: create,
            close_handle,
            delete_file_w: delete,
            get_file_attributes_ex_w: attributes,
            overlay: false,
        }));

        // MSVC's `valid[]` table collapses every `_Noreplace` combination onto `wx`/`w+x`/`wbx`: `trunc` beside
        // `_Noreplace` still means create-new, and an existing name is refused instead of truncated.
        const OUT: i32 = 0x02;
        const TRUNC: i32 = 0x10;
        const BINARY: i32 = 0x20;
        const NOREPLACE: i32 = 0x80;
        let combinations = [NOREPLACE, TRUNC | NOREPLACE, BINARY | NOREPLACE];
        for (index, mode) in combinations.into_iter().enumerate() {
            let name = root.path.join(format!("noreplace-{index}.bin"));
            let wide_name = wide(&name.to_string_lossy());
            // SAFETY: the path and the mode bits are live values; the entry point owns the returned stream.
            let stream = unsafe { fiopen_wide(wide_name.as_ptr(), OUT | mode, 0) };
            assert!(!stream.is_null(), "out|{mode:#x} creates a missing name");
            let payload = b"kept";
            // SAFETY: the payload is live for the call and the stream is the live FILE*.
            assert_eq!(
                unsafe { ucrt::fwrite(payload.as_ptr().cast(), 1, payload.len(), stream) },
                payload.len(),
                "the first open writes the bytes the second must not truncate"
            );
            // SAFETY: `stream` is the live FILE* the entry point returned.
            assert_eq!(unsafe { fclose(stream) }, 0);

            // SAFETY: the path and the mode bits are live values; the entry point owns the returned stream.
            let stream = unsafe { fiopen_wide(wide_name.as_ptr(), OUT | mode, 0) };
            assert!(
                stream.is_null(),
                "out|{mode:#x} refuses a name that now exists"
            );
            assert_eq!(errno(), EEXIST, "out|{mode:#x} reports EEXIST");
            assert_eq!(
                std::fs::read(&name).expect("the created fixture is readable"),
                payload,
                "out|{mode:#x} leaves the existing bytes unchanged"
            );
        }

        assert_eq!(
            lock(&CALLS).as_slice(),
            [
                (0xc000_0000, 0, 1),
                (0xc000_0000, 0, 1),
                (0xc000_0000, 0, 1),
                (0xc000_0000, 0, 1),
                (0xc000_0000, 0, 1),
                (0xc000_0000, 0, 1),
            ],
            "every _Noreplace combination maps to CREATE_NEW"
        );
    }

    #[test]
    fn fiopen_modes() {
        static CALLS: Mutex<Vec<(u32, u32, u32)>> = Mutex::new(Vec::new());

        unsafe extern "system" fn create(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const c_void,
            disposition: u32,
            _flags: u32,
            _template: *mut c_void,
        ) -> *mut c_void {
            lock(&CALLS).push((access, share, disposition));
            // SAFETY: `name` is the caller's NUL-terminated path; the fake forwards the tuple under test to the
            // native open, which owns the returned handle.
            unsafe {
                native::CreateFileW(
                    name,
                    access,
                    share,
                    security,
                    disposition,
                    0,
                    std::ptr::null_mut(),
                )
            }
        }
        unsafe extern "system" fn close_handle(handle: *mut c_void) -> i32 {
            // SAFETY: the handle is one the fake create opened and has not closed.
            unsafe { native::CloseHandle(handle) }
        }
        unsafe extern "system" fn delete(_name: *const u16) -> i32 {
            0
        }
        unsafe extern "system" fn attributes(
            _name: *const u16,
            _level: i32,
            _info: *mut c_void,
        ) -> i32 {
            0
        }

        let root = TempDir::new("fiopen");
        let existing = root.path.join("existing.bin");
        std::fs::write(&existing, b"existing").expect("the fixture file is writable");
        assert!(title::publish_file_api(FileApi {
            create_file_w: create,
            close_handle,
            delete_file_w: delete,
            get_file_attributes_ex_w: attributes,
            overlay: false,
        }));

        let read_mode = 0x01 | 0x20;
        let read_name = wide(&existing.to_string_lossy());
        // SAFETY: the path and the mode bits are live values; the entry point owns the returned stream.
        let stream = unsafe { fiopen_wide(read_name.as_ptr(), read_mode, 0) };
        assert!(!stream.is_null(), "in|binary opens the existing file");
        // SAFETY: `stream` is the live FILE* the entry point returned.
        assert_eq!(unsafe { fclose(stream) }, 0);

        let mut buffer = [0u8; 8];
        let ate_mode = 0x01 | 0x04;
        // SAFETY: the path and the mode bits are live values; the entry point owns the returned stream.
        let stream = unsafe { fiopen_wide(read_name.as_ptr(), ate_mode, 0) };
        assert!(!stream.is_null(), "in|ate opens the existing file");
        // SAFETY: `buffer` is live for the call and `stream` is the live FILE* the entry point returned.
        let read = unsafe { ucrt::fread(buffer.as_mut_ptr().cast(), 1, buffer.len(), stream) };
        assert_eq!(read, 0, "in|ate starts the stream at the end");
        // SAFETY: `stream` is the live FILE* the entry point returned.
        assert_eq!(unsafe { fclose(stream) }, 0);

        let written = root.path.join("written.bin");
        let written_name = CString::new(written.to_string_lossy().as_bytes())
            .expect("the fixture path has no NUL");
        let out_trunc = 0x02 | 0x10;
        // SAFETY: the path is NUL-terminated and the mode bits are live; the entry point owns the stream.
        let stream = unsafe { fiopen_narrow(written_name.as_ptr(), out_trunc, 0) };
        assert!(!stream.is_null(), "out|trunc creates the file");
        // SAFETY: `stream` is the live FILE* the entry point returned.
        assert_eq!(unsafe { fclose(stream) }, 0);
        assert!(written.is_file(), "out|trunc created the file");

        let appended = root.path.join("appended.bin");
        let appended_name = wide(&appended.to_string_lossy());
        let app = 0x08;
        // SAFETY: the path and the mode bits are live values; the entry point owns the returned stream.
        let stream = unsafe { fiopen_wide(appended_name.as_ptr(), app, 0) };
        assert!(!stream.is_null(), "app creates the file");
        // SAFETY: `stream` is the live FILE* the entry point returned.
        assert_eq!(unsafe { fclose(stream) }, 0);

        let binary = root.path.join("binary.bin");
        let binary_name = wide(&binary.to_string_lossy());
        let out_binary = 0x02 | 0x20;
        // SAFETY: the path and the mode bits are live values; the entry point owns the returned stream.
        let stream = unsafe { fiopen_wide(binary_name.as_ptr(), out_binary, 0) };
        assert!(!stream.is_null(), "out|binary creates a missing file");
        // SAFETY: `stream` is the live FILE* the entry point returned.
        assert_eq!(unsafe { fclose(stream) }, 0);
        assert!(binary.is_file(), "out|binary created the file");

        let exclusive = root.path.join("exclusive.bin");
        let exclusive_name = wide(&exclusive.to_string_lossy());
        let out_noreplace = 0x02 | 0x80;
        // SAFETY: the path and the mode bits are live values; the entry point owns the returned stream.
        let stream = unsafe { fiopen_wide(exclusive_name.as_ptr(), out_noreplace, 0) };
        assert!(!stream.is_null(), "out|_Noreplace creates a missing file");
        // SAFETY: `stream` is the live FILE* the entry point returned.
        assert_eq!(unsafe { fclose(stream) }, 0);
        // SAFETY: the path and the mode bits are live values; the entry point owns the returned stream.
        let stream = unsafe { fiopen_wide(exclusive_name.as_ptr(), out_noreplace, 0) };
        assert!(
            stream.is_null(),
            "out|_Noreplace refuses a name that now exists"
        );
        assert_eq!(errno(), EEXIST, "the refused create reports EEXIST");

        assert_eq!(
            lock(&CALLS).as_slice(),
            [
                (0x8000_0000, 1, 3),
                (0x8000_0000, 1, 3),
                (0xc000_0000, 0, 2),
                (0xc000_0000, 0, 4),
                (0xc000_0000, 0, 2),
                (0xc000_0000, 0, 1),
                (0xc000_0000, 0, 1),
            ],
            "the ios_base modes map to the hook tuples"
        );
    }
}
