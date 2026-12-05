//! Module identity and library loading for the title.
//!
//! The loader maps the title itself, so Windows' own module queries describe the host executable. These entry points
//! answer for the title's published identity (`crate::title::module`) and forward every other query to `kernel32`.
//!
//! Loading is restricted to System32: a name with a path separator is refused, the `LoadLibraryEx` search flags are
//! rewritten to `LOAD_LIBRARY_SEARCH_SYSTEM32`, and a file handle is refused. `FreeLibrary` forwards only for handles
//! this module issued; every other handle returns `TRUE` without dropping a host reference.

use std::collections::HashMap;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::{Mutex, MutexGuard, OnceLock};

use crate::imports;
use crate::title::TitleModule;

use super::kernel32;

/// `ERROR_MOD_NOT_FOUND` (`winerror.h`): the module or one of its dependencies could not be found.
const ERROR_MOD_NOT_FOUND: u32 = 126;
/// `ERROR_PROC_NOT_FOUND` (`winerror.h`): the named procedure is not exported by the module.
const ERROR_PROC_NOT_FOUND: u32 = 127;
/// `ERROR_INVALID_PARAMETER` (`winerror.h`): one argument is not valid for the call.
const ERROR_INVALID_PARAMETER: u32 = 87;
/// `ERROR_INSUFFICIENT_BUFFER` (`winerror.h`): the buffer is too small for the result.
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// `CP_ACP` (`winnls.h`): the system's ANSI code page.
const CP_ACP: u32 = 0;
/// `CP_UTF8` (`winnls.h`): the UTF-8 code page.
const CP_UTF8: u32 = 65001;
/// `LOAD_LIBRARY_SEARCH_SYSTEM32` (`libloaderapi.h`): resolve the name only in System32.
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
/// Every `LoadLibraryEx` search flag, including `LOAD_WITH_ALTERED_SEARCH_PATH`, that title input may set and the HLE
/// clears before adding the System32-only flag.
const REWRITTEN_LOAD_FLAGS: u32 = 0x0000_0008
    | 0x0000_0100
    | 0x0000_0200
    | 0x0000_0400
    | 0x0000_0800
    | 0x0000_1000
    | 0x0000_2000
    | 0x0000_4000;

/// The longest module name accepted before the search for its NUL gives up.
const MAX_MODULE_NAME_UNITS: usize = 32 * 1024;

/// The loader, module, memory-mutation and file entry points that must never leave `GetProcAddress` as raw Win32
/// functions, whether or not a rule row owns them. Spellings are listed explicitly: a prefix comparison would also
/// catch unrelated exports.
/// This guards against accidental bypass only, not a determined one: a title can still walk an export table itself.
const SENSITIVE_EXPORTS: &[&str] = &[
    // Library loading and release.
    "LoadLibraryA",
    "LoadLibraryW",
    "LoadLibraryExA",
    "LoadLibraryExW",
    "LoadPackagedLibrary",
    "FreeLibrary",
    "FreeLibraryAndExitThread",
    // kernel32 and kernelbase forward this to ntdll's `TpCallbackUnloadDllOnCompletion`, which neither module
    // exports under that name, so the by-address alias check cannot recognise it.
    "FreeLibraryWhenCallbackReturns",
    // Module handles, exports and paths.
    "GetModuleHandleA",
    "GetModuleHandleW",
    "GetModuleHandleExA",
    "GetModuleHandleExW",
    "GetProcAddress",
    "GetProcAddressForCaller",
    "GetModuleFileNameA",
    "GetModuleFileNameW",
    "GetModuleFileNameExA",
    "GetModuleFileNameExW",
    // kernel32 exports these at its own addresses and the plain names not at all, so the by-address alias check
    // cannot recognise them.
    "K32GetModuleFileNameExA",
    "K32GetModuleFileNameExW",
    "LdrLoadDll",
    "LdrUnloadDll",
    "LdrGetProcedureAddress",
    "LdrGetProcedureAddressEx",
    "LdrGetProcedureAddressForCaller",
    "LdrGetDllHandle",
    "LdrGetDllHandleEx",
    "LdrGetDllHandleByMapping",
    "LdrGetDllHandleByName",
    "LdrResolveDelayLoadedAPI",
    "LdrResolveDelayLoadsFromDll",
    "ResolveDelayLoadedAPI",
    "ResolveDelayLoadsFromDll",
    "TpCallbackUnloadDllOnCompletion",
    "RtlFindExportedRoutineByName",
    // Memory allocation and protection.
    "VirtualAlloc",
    "VirtualAlloc2",
    "VirtualAlloc2FromApp",
    "VirtualAllocEx",
    "VirtualAllocExNuma",
    "VirtualAllocFromApp",
    "VirtualFree",
    "VirtualFreeEx",
    "VirtualLock",
    "VirtualProtect",
    "VirtualProtectEx",
    "VirtualProtectFromApp",
    "VirtualQuery",
    "VirtualQueryEx",
    "VirtualUnlock",
    "VirtualUnlockEx",
    "NtAllocateVirtualMemory",
    "NtAllocateVirtualMemoryEx",
    "NtProtectVirtualMemory",
    "NtFreeVirtualMemory",
    // Memory writes.
    "WriteProcessMemory",
    "NtWriteVirtualMemory",
    "AllocateUserPhysicalPages",
    "AllocateUserPhysicalPagesNuma",
    "MapUserPhysicalPages",
    "MapUserPhysicalPagesScatter",
    "OpenFileMappingA",
    "OpenFileMappingW",
    "OpenFileMappingFromApp",
    // File mappings.
    "CreateFileMappingA",
    "CreateFileMappingW",
    "CreateFileMapping2",
    "CreateFileMappingNumaA",
    "CreateFileMappingNumaW",
    "CreateFileMappingFromApp",
    "MapViewOfFile",
    "MapViewOfFile2",
    "MapViewOfFile3",
    "MapViewOfFile3FromApp",
    "MapViewOfFileEx",
    "MapViewOfFileExNuma",
    "MapViewOfFileFromApp",
    "MapViewOfFileNuma2",
    "UnmapViewOfFile",
    "UnmapViewOfFile2",
    "UnmapViewOfFileEx",
    // NT section and view entry points.
    "NtMapViewOfSection",
    "NtMapViewOfSectionEx",
    "NtUnmapViewOfSection",
    "NtUnmapViewOfSectionEx",
    "NtCreateSection",
    "NtCreateSectionEx",
    "NtOpenSection",
    "NtExtendSection",
    // NT file entry points. Their `Zw*` spellings are covered by the same-module alias check.
    "NtCreateFile",
    "NtOpenFile",
    "NtWriteFile",
    "NtWriteFileGather",
    "NtSetInformationFile",
    "NtDeleteFile",
    // File and directory entry points.
    "CreateFileA",
    "CreateFileW",
    "CreateFile2",
    "CreateFile3",
    "CreateFile2FromAppW",
    "CreateFileFromAppW",
    "CreateFileTransactedA",
    "CreateFileTransactedW",
    "DeleteFileA",
    "DeleteFileW",
    "DeleteFile2A",
    "DeleteFile2W",
    "DeleteFileTransactedA",
    "DeleteFileTransactedW",
    "DeleteFileFromAppW",
    "MoveFileA",
    "MoveFileW",
    "MoveFileExA",
    "MoveFileExW",
    "MoveFileWithProgressA",
    "MoveFileWithProgressW",
    "MoveFileWithProgressTransactedW",
    "MoveFileTransactedA",
    "MoveFileTransactedW",
    "MoveFileFromAppW",
    "CopyFileA",
    "CopyFileW",
    "CopyFile2",
    "CopyFileExA",
    "CopyFileExW",
    "CopyFileTransactedA",
    "CopyFileTransactedW",
    "CopyFileFromAppW",
    "ReplaceFile",
    "ReplaceFileA",
    "ReplaceFileW",
    "ReplaceFileExInternal",
    "ReplaceFileFromAppW",
    "CreateDirectoryA",
    "CreateDirectoryW",
    "CreateDirectory2A",
    "CreateDirectory2W",
    "CreateDirectoryExA",
    "CreateDirectoryExW",
    "CreateDirectoryTransactedA",
    "CreateDirectoryTransactedW",
    "CreateDirectoryFromAppW",
    "RemoveDirectoryA",
    "RemoveDirectoryW",
    "RemoveDirectory2A",
    "RemoveDirectory2W",
    "RemoveDirectoryTransactedA",
    "RemoveDirectoryTransactedW",
    "RemoveDirectoryFromAppW",
    "SetFileAttributesA",
    "SetFileAttributesW",
    "SetFileAttributesTransactedA",
    "SetFileAttributesTransactedW",
    "SetFileAttributesFromAppW",
    // File writes and links.
    "SetFileInformationByHandle",
    "CreateHardLinkA",
    "CreateHardLinkW",
    "CreateHardLinkTransactedA",
    "CreateHardLinkTransactedW",
    "CreateSymbolicLinkA",
    "CreateSymbolicLinkW",
    "CreateSymbolicLinkTransactedA",
    "CreateSymbolicLinkTransactedW",
    "OpenFile",
    "_lcreat",
    "_lopen",
    "_lwrite",
    "_hwrite",
];

/// The replacement for a wide character the ANSI code page cannot represent.
const DEFAULT_ANSI_CHAR: &[u8] = b"?\0";

/// Whether `name` names `title`: its file name with or without `.exe`, or its absolute path, ASCII-case-insensitively.
/// A trailing NUL on either string is ignored, so a caller may pass the win32 string directly.
pub fn names_title(name: &[u16], title: &TitleModule) -> bool {
    let name = before_nul(name);
    if name.is_empty() {
        return false;
    }
    let path: Vec<u16> = title.path().as_os_str().encode_wide().collect();
    if ascii_eq_ignore_case(name, &path) {
        return true;
    }
    let Some(file_name) = title.path().file_name() else {
        return false;
    };
    let file_name: Vec<u16> = file_name.encode_wide().collect();
    ascii_eq_ignore_case(name, &file_name) || ascii_eq_ignore_case(name, exe_stem(&file_name))
}

/// Whether `name` contains `\`, `/` or `:`, any of which can select a directory outside System32.
pub fn has_path_separator(name: &[u16]) -> bool {
    name.iter()
        .any(|&unit| unit == u16::from(b'\\') || unit == u16::from(b'/') || unit == u16::from(b':'))
}

/// The flags the HLE passes to `LoadLibraryExW`: every search flag is cleared and `LOAD_LIBRARY_SEARCH_SYSTEM32` is
/// set, while the data and resource flags are kept because they still resolve only in System32.
pub fn rewrite_load_flags(flags: u32) -> u32 {
    (flags & !REWRITTEN_LOAD_FLAGS) | LOAD_LIBRARY_SEARCH_SYSTEM32
}

/// `text` up to its first NUL, so a caller may pass a win32 string with its terminator.
fn before_nul(text: &[u16]) -> &[u16] {
    match text.iter().position(|&unit| unit == 0) {
        Some(end) => &text[..end],
        None => text,
    }
}

/// ASCII-case-insensitive comparison of two UTF-16 strings. Units outside ASCII must match exactly.
fn ascii_eq_ignore_case(left: &[u16], right: &[u16]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(&a, &b)| ascii_lower(a) == ascii_lower(b))
}

/// `unit` folded to ASCII lower case. A unit outside ASCII is returned unchanged.
fn ascii_lower(unit: u16) -> u16 {
    if unit < 0x80 {
        u16::from((unit as u8).to_ascii_lowercase())
    } else {
        unit
    }
}

/// `file_name` without a trailing `.exe` in any ASCII case, or `file_name` when it has no such suffix.
fn exe_stem(file_name: &[u16]) -> &[u16] {
    const EXE: [u16; 4] = [b'.' as u16, b'e' as u16, b'x' as u16, b'e' as u16];
    match file_name.len().checked_sub(EXE.len()) {
        Some(stem_length) if ascii_eq_ignore_case(&file_name[stem_length..], &EXE) => {
            &file_name[..stem_length]
        }
        _ => file_name,
    }
}

/// Copies `path` into `buffer` with `GetModuleFileNameW`'s truncation rule: a large enough buffer gets the whole path
/// plus a NUL and no error; a buffer with `buffer.len() == path.len()` gets `path.len() - 1` units plus a NUL and
/// returns the buffer size with `ERROR_INSUFFICIENT_BUFFER`; an empty buffer returns 0 with the same error.
pub fn copy_path_w(path: &[u16], buffer: &mut [u16]) -> (u32, Option<u32>) {
    if buffer.is_empty() {
        return (0, Some(ERROR_INSUFFICIENT_BUFFER));
    }
    let copy = path.len().min(buffer.len() - 1);
    buffer[..copy].copy_from_slice(&path[..copy]);
    buffer[copy] = 0;
    if copy == path.len() {
        (path.len() as u32, None)
    } else {
        (buffer.len() as u32, Some(ERROR_INSUFFICIENT_BUFFER))
    }
}

/// Copies `path` into `buffer` with `GetModuleFileNameA`'s truncation rule, applied to bytes.
fn copy_path_a(path: &[u8], buffer: &mut [u8]) -> (u32, Option<u32>) {
    if buffer.is_empty() {
        return (0, Some(ERROR_INSUFFICIENT_BUFFER));
    }
    let copy = path.len().min(buffer.len() - 1);
    buffer[..copy].copy_from_slice(&path[..copy]);
    buffer[copy] = 0;
    if copy == path.len() {
        (path.len() as u32, None)
    } else {
        (buffer.len() as u32, Some(ERROR_INSUFFICIENT_BUFFER))
    }
}

/// The module handles a `LoadLibrary*` HLE call issued, with how many live references each holds.
#[derive(Debug, Default)]
pub struct LoadedModules {
    counts: HashMap<usize, u32>,
}

impl LoadedModules {
    /// Records one reference to `handle`, which a successful `LoadLibrary*` call returned.
    pub fn issued(&mut self, handle: usize) {
        *self.counts.entry(handle).or_insert(0) += 1;
    }

    /// Drops one reference to `handle` and reports whether it was counted. The last reference removes the handle.
    pub fn release(&mut self, handle: usize) -> bool {
        let Some(count) = self.counts.get_mut(&handle) else {
            return false;
        };
        *count -= 1;
        if *count == 0 {
            self.counts.remove(&handle);
        }
        true
    }
}

/// The process-wide issued handles. One host process loads one title, so the set lives as long as the process does.
static LOADED: OnceLock<Mutex<LoadedModules>> = OnceLock::new();

fn loaded() -> &'static Mutex<LoadedModules> {
    LOADED.get_or_init(|| Mutex::new(LoadedModules::default()))
}

/// The issued-handle set. A panic cannot leave it inconsistent beyond a missing allocation, so poisoning is ignored.
fn lock_loaded() -> MutexGuard<'static, LoadedModules> {
    match loaded().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// The title's base as the `HMODULE` a title call compares against, or `None` before publication.
fn title_base(title: Option<&TitleModule>) -> Option<usize> {
    title.map(|title| title.base().get() as usize)
}

/// The title's mapped base in the pointer width of a module handle.
fn module_handle(title: &TitleModule) -> *mut c_void {
    title.base().get() as usize as *mut c_void
}

/// `name` as a NUL-terminated UTF-16 vector, or `None` when no NUL appears within the accepted module-name length.
///
/// # Safety
/// `name` is non-null and points to a readable NUL-terminated UTF-16 string.
unsafe fn wide_name(name: *const u16) -> Option<Vec<u16>> {
    let mut units = Vec::new();
    for index in 0..MAX_MODULE_NAME_UNITS {
        // SAFETY: the caller contract guarantees a NUL-terminated string, so unit `index` is readable until the NUL.
        let unit = unsafe { *name.add(index) };
        units.push(unit);
        if unit == 0 {
            return Some(units);
        }
    }
    None
}

/// `name` converted from the ANSI code page to a NUL-terminated UTF-16 vector.
///
/// # Safety
/// `name` is non-null and points to a readable NUL-terminated ANSI string.
unsafe fn ansi_name(name: *const u8) -> Option<Vec<u16>> {
    // SAFETY: the caller contract guarantees a NUL-terminated ANSI string; a null output with length 0 is a size query.
    let required =
        unsafe { kernel32::MultiByteToWideChar(CP_ACP, 0, name, -1, ptr::null_mut(), 0) };
    if required <= 0 {
        return None;
    }
    let mut wide = vec![0u16; required as usize];
    // SAFETY: `wide` is writable for its whole length, which the call is told.
    let written = unsafe {
        kernel32::MultiByteToWideChar(CP_ACP, 0, name, -1, wide.as_mut_ptr(), wide.len() as i32)
    };
    if written <= 0 {
        return None;
    }
    wide.truncate(written as usize);
    Some(wide)
}

/// Whether a conversion on `code_page` produces UTF-8: `CP_UTF8` itself, or `CP_ACP` when the ANSI code page is 65001.
fn utf8_code_page(code_page: u32, ansi_code_page: u32) -> bool {
    code_page == CP_UTF8 || (code_page == CP_ACP && ansi_code_page == CP_UTF8)
}

/// The default-character replacement for a conversion: `None` for UTF-8, whose documented contract requires both
/// default-character pointers to be null, and `?` otherwise.
fn default_ansi_char(utf8: bool) -> Option<&'static [u8]> {
    if utf8 { None } else { Some(DEFAULT_ANSI_CHAR) }
}

/// `path` converted to `code_page`, without its terminator. `Err` is the failed conversion's Win32 error, or
/// `ERROR_INVALID_PARAMETER` for a failure that left the error at zero.
fn narrow_path_in(code_page: u32, path: &[u16]) -> Result<Vec<u8>, u32> {
    let mut wide = Vec::with_capacity(path.len() + 1);
    wide.extend_from_slice(path);
    wide.push(0);
    // SAFETY: `GetACP` takes no arguments and touches no memory.
    let ansi_code_page = unsafe { kernel32::GetACP() };
    let default_char = default_ansi_char(utf8_code_page(code_page, ansi_code_page))
        .map_or(ptr::null(), |bytes| bytes.as_ptr());
    // SAFETY: `wide` is NUL-terminated and outlives the call; a null output with length 0 is a size query.
    let required = unsafe {
        kernel32::WideCharToMultiByte(
            code_page,
            0,
            wide.as_ptr(),
            -1,
            ptr::null_mut(),
            0,
            default_char,
            ptr::null_mut(),
        )
    };
    if required <= 0 {
        return Err(conversion_error());
    }
    let mut narrow = vec![0u8; required as usize];
    // SAFETY: `narrow` is writable for its whole length, which the call is told.
    let written = unsafe {
        kernel32::WideCharToMultiByte(
            code_page,
            0,
            wide.as_ptr(),
            -1,
            narrow.as_mut_ptr(),
            narrow.len() as i32,
            default_char,
            ptr::null_mut(),
        )
    };
    if written <= 0 {
        return Err(conversion_error());
    }
    narrow.truncate(written as usize);
    if narrow.last() == Some(&0) {
        narrow.pop();
    }
    Ok(narrow)
}

/// The last Win32 error of a failed conversion, with `ERROR_INVALID_PARAMETER` for one that left it at zero.
fn conversion_error() -> u32 {
    // SAFETY: `GetLastError` only reads the calling thread's error slot.
    let code = unsafe { kernel32::GetLastError() };
    if code == 0 {
        ERROR_INVALID_PARAMETER
    } else {
        code
    }
}

/// `GetModuleHandleW`'s decision for a known or absent title.
///
/// # Safety
/// As `GetModuleHandleW`: `name` is null or a NUL-terminated UTF-16 string that stays valid for the call.
unsafe fn get_module_handle_w_for(title: Option<&TitleModule>, name: *const u16) -> *mut c_void {
    if name.is_null() {
        return match title {
            Some(title) => module_handle(title),
            // SAFETY: a null name is `GetModuleHandleW`'s own-process query.
            None => unsafe { kernel32::GetModuleHandleW(ptr::null()) },
        };
    }
    // SAFETY: the caller guarantees `name` is non-null and NUL-terminated, which is `wide_name`'s contract.
    let Some(name) = (unsafe { wide_name(name) }) else {
        // SAFETY: `SetLastError` only writes the calling thread's error slot.
        unsafe { kernel32::SetLastError(ERROR_MOD_NOT_FOUND) };
        return ptr::null_mut();
    };
    if let Some(title) = title
        && names_title(&name, title)
    {
        return module_handle(title);
    }
    // SAFETY: `name` is NUL-terminated and outlives the call.
    unsafe { kernel32::GetModuleHandleW(name.as_ptr()) }
}

/// `GetModuleHandleA`'s decision for a known or absent title.
///
/// # Safety
/// As `GetModuleHandleA`: `name` is null or a NUL-terminated ANSI string that stays valid for the call.
unsafe fn get_module_handle_a_for(title: Option<&TitleModule>, name: *const u8) -> *mut c_void {
    if name.is_null() {
        // SAFETY: a null name is the own-process query in either form.
        return unsafe { get_module_handle_w_for(title, ptr::null()) };
    }
    // SAFETY: the caller guarantees `name` is non-null and NUL-terminated, which is `ansi_name`'s contract.
    let Some(name) = (unsafe { ansi_name(name) }) else {
        // SAFETY: `SetLastError` only writes the calling thread's error slot.
        unsafe { kernel32::SetLastError(ERROR_MOD_NOT_FOUND) };
        return ptr::null_mut();
    };
    // SAFETY: the converted name is NUL-terminated and outlives the call.
    unsafe { get_module_handle_w_for(title, name.as_ptr()) }
}

/// `GetModuleFileNameW`'s decision for a known or absent title.
///
/// # Safety
/// As `GetModuleFileNameW`: `buffer` is null or writable for `size` UTF-16 units, and `size` is its length.
unsafe fn get_module_file_name_w_for(
    title: Option<&TitleModule>,
    module: *mut c_void,
    buffer: *mut u16,
    size: u32,
) -> u32 {
    if let Some(title) = title
        && (module.is_null() || module as usize == title.base().get() as usize)
    {
        let path: Vec<u16> = title.path().as_os_str().encode_wide().collect();
        let buffer = if buffer.is_null() || size == 0 {
            &mut []
        } else {
            // SAFETY: the caller guarantees `buffer` is writable for `size` units.
            unsafe { std::slice::from_raw_parts_mut(buffer, size as usize) }
        };
        let (written, error) = copy_path_w(&path, buffer);
        if let Some(error) = error {
            // SAFETY: `SetLastError` only writes the calling thread's error slot.
            unsafe { kernel32::SetLastError(error) };
        }
        return written;
    }
    // SAFETY: the caller upholds `GetModuleFileNameW`'s contract.
    unsafe { kernel32::GetModuleFileNameW(module, buffer, size) }
}

/// `GetModuleFileNameA`'s decision for a known or absent title.
///
/// # Safety
/// As `GetModuleFileNameA`: `buffer` is null or writable for `size` bytes, and `size` is its length.
unsafe fn get_module_file_name_a_for(
    title: Option<&TitleModule>,
    module: *mut c_void,
    buffer: *mut u8,
    size: u32,
) -> u32 {
    // SAFETY: the caller upholds `GetModuleFileNameA`'s contract; production converts through the ANSI code page.
    unsafe { get_module_file_name_a_with_code_page(title, module, buffer, size, CP_ACP) }
}

/// [`get_module_file_name_a_for`] with the conversion code page named, so a test can exercise the failure branch.
///
/// # Safety
/// As `GetModuleFileNameA`: `buffer` is null or writable for `size` bytes, and `size` is its length.
unsafe fn get_module_file_name_a_with_code_page(
    title: Option<&TitleModule>,
    module: *mut c_void,
    buffer: *mut u8,
    size: u32,
    code_page: u32,
) -> u32 {
    if let Some(title) = title
        && (module.is_null() || module as usize == title.base().get() as usize)
    {
        let path: Vec<u16> = title.path().as_os_str().encode_wide().collect();
        let narrow = narrow_path_in(code_page, &path);
        let path = match narrow {
            Ok(path) => path,
            Err(error) => {
                // SAFETY: `SetLastError` only writes the calling thread's error slot. Win32 leaves the buffer contents
                // undefined on failure, so it is untouched here.
                unsafe { kernel32::SetLastError(error) };
                return 0;
            }
        };
        let buffer = if buffer.is_null() || size == 0 {
            &mut []
        } else {
            // SAFETY: the caller guarantees `buffer` is writable for `size` bytes.
            unsafe { std::slice::from_raw_parts_mut(buffer, size as usize) }
        };
        let (written, error) = copy_path_a(&path, buffer);
        if let Some(error) = error {
            // SAFETY: `SetLastError` only writes the calling thread's error slot.
            unsafe { kernel32::SetLastError(error) };
        }
        return written;
    }
    // SAFETY: the caller upholds `GetModuleFileNameA`'s contract.
    unsafe { kernel32::GetModuleFileNameA(module, buffer, size) }
}

/// `LoadLibraryExW`'s decision for a known or absent title.
///
/// # Safety
/// As `LoadLibraryExW`: `name` is null or a NUL-terminated UTF-16 string that stays valid for the call.
unsafe fn load_library_ex_w_for(
    title: Option<&TitleModule>,
    name: *const u16,
    file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    if !file.is_null() {
        tracing::debug!("module load refused: invalid file handle");
        // SAFETY: `SetLastError` only writes the calling thread's error slot.
        unsafe { kernel32::SetLastError(ERROR_INVALID_PARAMETER) };
        return ptr::null_mut();
    }

    let owned;
    let name = if name.is_null() {
        ptr::null()
    } else {
        // SAFETY: the caller guarantees `name` is non-null and NUL-terminated, which is `wide_name`'s contract.
        let Some(units) = (unsafe { wide_name(name) }) else {
            tracing::debug!("module load refused: the name is unterminated or too long");
            // SAFETY: `SetLastError` only writes the calling thread's error slot.
            unsafe { kernel32::SetLastError(ERROR_MOD_NOT_FOUND) };
            return ptr::null_mut();
        };
        if let Some(title) = title
            && names_title(&units, title)
        {
            return module_handle(title);
        }
        if has_path_separator(&units) {
            tracing::debug!("module load refused: outside System32");
            // SAFETY: `SetLastError` only writes the calling thread's error slot.
            unsafe { kernel32::SetLastError(ERROR_MOD_NOT_FOUND) };
            return ptr::null_mut();
        }
        owned = units;
        owned.as_ptr()
    };

    // SAFETY: `name` is null or NUL-terminated and outlives the call; the rewritten flags keep the search in System32.
    let loaded =
        unsafe { kernel32::LoadLibraryExW(name, ptr::null_mut(), rewrite_load_flags(flags)) };
    if !loaded.is_null() {
        lock_loaded().issued(loaded as usize);
    }
    loaded
}

/// `LoadLibraryExA`'s decision for a known or absent title.
///
/// # Safety
/// As `LoadLibraryExA`: `name` is null or a NUL-terminated ANSI string that stays valid for the call.
unsafe fn load_library_ex_a_for(
    title: Option<&TitleModule>,
    name: *const u8,
    file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    if file.is_null() && !name.is_null() {
        // SAFETY: the caller guarantees `name` is non-null and NUL-terminated, which is `ansi_name`'s contract.
        let Some(units) = (unsafe { ansi_name(name) }) else {
            tracing::debug!("module load refused: outside System32");
            // SAFETY: `SetLastError` only writes the calling thread's error slot.
            unsafe { kernel32::SetLastError(ERROR_MOD_NOT_FOUND) };
            return ptr::null_mut();
        };
        // SAFETY: the converted name is NUL-terminated and outlives the call; the handle is null here.
        return unsafe { load_library_ex_w_for(title, units.as_ptr(), file, flags) };
    }
    // SAFETY: a null name or a non-null file handle is refused by the W decision.
    unsafe { load_library_ex_w_for(title, ptr::null(), file, flags) }
}

/// `LoadLibraryW`'s decision for a known or absent title.
///
/// # Safety
/// As `LoadLibraryW`: `name` is null or a NUL-terminated UTF-16 string that stays valid for the call.
unsafe fn load_library_w_for(title: Option<&TitleModule>, name: *const u16) -> *mut c_void {
    // SAFETY: `LoadLibraryW` is `LoadLibraryExW` with no file handle and no flags.
    unsafe { load_library_ex_w_for(title, name, ptr::null_mut(), 0) }
}

/// Whether `name` is `GetProcAddress`'s ordinal form: an ordinal lives in the low word and the high word is zero.
fn is_ordinal(name: *const u8) -> bool {
    name as usize >> 16 == 0
}

/// `module`'s real export of `symbol`, resolved through Win32 rather than the HLE, or null when the module lacks it.
fn real_export(module: *mut c_void, symbol: &str) -> *mut c_void {
    let mut name = Vec::with_capacity(symbol.len() + 1);
    name.extend_from_slice(symbol.as_bytes());
    name.push(0);
    // SAFETY: `name` is NUL-terminated and outlives the call; `module` is a module handle per the caller's contract.
    unsafe { kernel32::GetProcAddress(module, name.as_ptr()) }
}

/// What the queried module's real export at a forwarded address is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportMatch {
    /// An HLE-owned name, answered with its HLE entry.
    Owned(&'static str),
    /// A deny-only sensitive name, refused.
    Denied(&'static str),
}

/// The HLE-owned or deny-only symbol that `module` really exports at `address`, if any. An owned name wins when the
/// same address is also in the deny set, since the HLE owns it either way.
fn refused_export_at(module: *mut c_void, address: *mut c_void) -> Option<ExportMatch> {
    // Cost: resolves the HLE-owned and deny-set names on every forwarded query, with no cache (spec "Follow-ups").
    let owned = imports::hle_names().find(|symbol| real_export(module, symbol) == address);
    if let Some(symbol) = owned {
        return Some(ExportMatch::Owned(symbol));
    }
    SENSITIVE_EXPORTS
        .iter()
        .find(|symbol| real_export(module, symbol) == address)
        .copied()
        .map(ExportMatch::Denied)
}

/// What `GetProcAddress` answers for a forwarded `address`: an HLE-owned export keeps the forwarded call's last error
/// and is answered with its HLE entry, a deny-only one is refused, and an unrestricted one is returned unchanged.
fn resolve_forwarded(module: *mut c_void, address: *mut c_void, error: u32) -> *mut c_void {
    match refused_export_at(module, address) {
        Some(ExportMatch::Owned(symbol)) => {
            // `hle_names` and `hle_owner` read the same rows, so an owned name always has an entry.
            if let Some(entry) = imports::hle_owner(symbol) {
                tracing::debug!(symbol, "GetProcAddress answered an HLE-owned export");
                // SAFETY: `SetLastError` only writes the calling thread's error slot.
                unsafe { kernel32::SetLastError(error) };
                return entry as usize as *mut c_void;
            }
            tracing::warn!(
                symbol,
                "GetProcAddress refused an HLE-owned export without an entry"
            );
        }
        Some(ExportMatch::Denied(symbol)) => {
            tracing::warn!(symbol, "GetProcAddress refused a sensitive export");
        }
        None => {
            // The comparisons above called `GetProcAddress` again, so restore the forwarded call's real last error.
            // SAFETY: `SetLastError` only writes the calling thread's error slot.
            unsafe { kernel32::SetLastError(error) };
            return address;
        }
    }
    // SAFETY: `SetLastError` only writes the calling thread's error slot.
    unsafe { kernel32::SetLastError(ERROR_PROC_NOT_FOUND) };
    ptr::null_mut()
}

/// `GetProcAddress`'s decision for a known or absent title.
///
/// # Safety
/// As `GetProcAddress`: `module` is a module handle, and `name` is null or a low-word ordinal (high word zero), or a
/// NUL-terminated ANSI name.
unsafe fn get_proc_address_for(
    title: Option<&TitleModule>,
    module: *mut c_void,
    name: *const u8,
) -> *mut c_void {
    if title_base(title) == Some(module as usize) {
        // SAFETY: `SetLastError` only writes the calling thread's error slot; the name pointer is never read.
        unsafe { kernel32::SetLastError(ERROR_PROC_NOT_FOUND) };
        return ptr::null_mut();
    }
    if module.is_null() || name.is_null() {
        // SAFETY: the caller upholds `GetProcAddress`'s contract; a null handle or name is forwarded so Win32 reports
        // the failure with its own last error.
        return unsafe { kernel32::GetProcAddress(module, name) };
    }
    // The ordinal and alias paths start from an address the module really exports, so they need no export check.
    if is_ordinal(name) {
        // SAFETY: the caller upholds `GetProcAddress`'s contract; a low-word pointer is an ordinal lookup.
        let address = unsafe { kernel32::GetProcAddress(module, name) };
        if address.is_null() {
            return address;
        }
        // SAFETY: `GetLastError` only reads the calling thread's error slot.
        let error = unsafe { kernel32::GetLastError() };
        return resolve_forwarded(module, address, error);
    }
    // SAFETY: the caller guarantees a non-ordinal name is a readable NUL-terminated ANSI string.
    let symbol = unsafe { std::ffi::CStr::from_ptr(name.cast()) }.to_bytes();
    let symbol = std::str::from_utf8(symbol).ok();
    // A boot that published the file hooks owns every handle its close hook issued, so `CloseHandle` must reach that
    // hook rather than the raw export — under an overlay and in a read-only boot, which still owns registry handles.
    // The forwarded answer doubles as the real-export check: a module that does not export the name keeps Win32's
    // null answer, exactly as for every other owned name.
    //
    // This by-name lookup is the only one redirected. An ordinal lookup takes the branch above and still returns
    // kernel32's raw export, because `resolve_forwarded` maps only the HLE-owned names. That path would close a
    // registry handle behind the registry. No title has been seen importing `CloseHandle` by ordinal through
    // `GetProcAddress`, so this is a known gap rather than a supported path.
    if symbol == Some("CloseHandle")
        && let Some(api) = crate::title::file_api()
    {
        // SAFETY: the caller upholds `GetProcAddress`'s contract.
        let forwarded = unsafe { kernel32::GetProcAddress(module, name) };
        if !forwarded.is_null() {
            // The event below may run a subscriber that touches the error slot, so the forwarded call's answer is
            // captured and restored around it: the caller sees the error the forwarded lookup left.
            // SAFETY: `GetLastError` only reads the calling thread's error slot.
            let error = unsafe { kernel32::GetLastError() };
            tracing::debug!(
                symbol,
                "GetProcAddress answered the file-hooks close entry point"
            );
            // SAFETY: `SetLastError` only writes the calling thread's error slot.
            unsafe { kernel32::SetLastError(error) };
            return api.close_handle as usize as *mut c_void;
        }
    }
    if let Some(symbol) = symbol
        && let Some(address) = imports::hle_owner(symbol)
        // Win32 returns NULL for a name the module does not export; answering the HLE entry would invent one.
        && !real_export(module, symbol).is_null()
    {
        return address as usize as *mut c_void;
    }
    // Fast path: refuse before calling Win32 at all. It is not the only guard — the address check below also refuses
    // a deny-set name, because a forwarded deny-set name resolves to its own real export.
    if let Some(symbol) = symbol
        && SENSITIVE_EXPORTS.contains(&symbol)
    {
        tracing::warn!(symbol, "GetProcAddress refused a sensitive export");
        // SAFETY: `SetLastError` only writes the calling thread's error slot.
        unsafe { kernel32::SetLastError(ERROR_PROC_NOT_FOUND) };
        return ptr::null_mut();
    }
    // SAFETY: the caller upholds `GetProcAddress`'s contract.
    let address = unsafe { kernel32::GetProcAddress(module, name) };
    if address.is_null() {
        return address;
    }
    // SAFETY: `GetLastError` only reads the calling thread's error slot.
    let error = unsafe { kernel32::GetLastError() };
    resolve_forwarded(module, address, error)
}

/// `FreeLibrary`'s decision for a known or absent title.
///
/// # Safety
/// As `FreeLibrary`: `module` is a module handle.
unsafe fn free_library_for(title: Option<&TitleModule>, module: *mut c_void) -> i32 {
    if title_base(title) == Some(module as usize) {
        return 1;
    }
    if module.is_null() || !lock_loaded().release(module as usize) {
        return 1;
    }
    // SAFETY: the caller upholds `FreeLibrary`'s contract, and the handle is one this HLE issued.
    unsafe { kernel32::FreeLibrary(module) }
}

/// Answers `GetModuleHandleW` for the title and forwards every other name.
///
/// # Safety
/// As `GetModuleHandleW`: `name` is null or a NUL-terminated UTF-16 string that stays valid for the call.
pub unsafe extern "system" fn GetModuleHandleW(name: *const u16) -> *mut c_void {
    // SAFETY: the caller upholds `GetModuleHandleW`'s contract; the title slot is immutable for the process lifetime.
    unsafe { get_module_handle_w_for(crate::title::module(), name) }
}

/// Answers `GetModuleHandleA` for the title and forwards every other name.
///
/// # Safety
/// As `GetModuleHandleA`: `name` is null or a NUL-terminated ANSI string that stays valid for the call.
pub unsafe extern "system" fn GetModuleHandleA(name: *const u8) -> *mut c_void {
    // SAFETY: the caller upholds `GetModuleHandleA`'s contract; the title slot is immutable for the process lifetime.
    unsafe { get_module_handle_a_for(crate::title::module(), name) }
}

/// Answers `GetModuleFileNameW` for the title's base (or Win32's null "this executable" handle) and forwards every
/// other module.
///
/// # Safety
/// As `GetModuleFileNameW`: `buffer` is null or writable for `size` UTF-16 units, and `size` is its length.
pub unsafe extern "system" fn GetModuleFileNameW(
    module: *mut c_void,
    buffer: *mut u16,
    size: u32,
) -> u32 {
    // SAFETY: the caller upholds `GetModuleFileNameW`'s contract; the title slot is immutable for the process lifetime.
    unsafe { get_module_file_name_w_for(crate::title::module(), module, buffer, size) }
}

/// Answers `GetModuleFileNameA` for the title's base (or Win32's null "this executable" handle) and forwards every
/// other module.
///
/// # Safety
/// As `GetModuleFileNameA`: `buffer` is null or writable for `size` bytes, and `size` is its length.
pub unsafe extern "system" fn GetModuleFileNameA(
    module: *mut c_void,
    buffer: *mut u8,
    size: u32,
) -> u32 {
    // SAFETY: the caller upholds `GetModuleFileNameA`'s contract; the title slot is immutable for the process lifetime.
    unsafe { get_module_file_name_a_for(crate::title::module(), module, buffer, size) }
}

/// Loads a module from System32 only, answers the title's own name, and refuses a path-qualified name and a file
/// handle.
///
/// # Safety
/// As `LoadLibraryExW`: `name` is null or a NUL-terminated UTF-16 string that stays valid for the call.
pub unsafe extern "system" fn LoadLibraryExW(
    name: *const u16,
    file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    // SAFETY: the caller upholds `LoadLibraryExW`'s contract; no title state is needed to restrict the search.
    unsafe { load_library_ex_w_for(crate::title::module(), name, file, flags) }
}

/// Loads a module from System32 only, answers the title's own name, and refuses a path-qualified name and a file
/// handle.
///
/// # Safety
/// As `LoadLibraryExA`: `name` is null or a NUL-terminated ANSI string that stays valid for the call.
pub unsafe extern "system" fn LoadLibraryExA(
    name: *const u8,
    file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    // SAFETY: the caller upholds `LoadLibraryExA`'s contract; no title state is needed to restrict the search.
    unsafe { load_library_ex_a_for(crate::title::module(), name, file, flags) }
}

/// Loads a module from System32 only, answers the title's own name, and refuses a path-qualified name.
///
/// # Safety
/// As `LoadLibraryW`: `name` is null or a NUL-terminated UTF-16 string that stays valid for the call.
pub unsafe extern "system" fn LoadLibraryW(name: *const u16) -> *mut c_void {
    // SAFETY: the caller upholds `LoadLibraryW`'s contract; no title state is needed to restrict the search.
    unsafe { load_library_w_for(crate::title::module(), name) }
}

/// Answers an HLE-owned name, an alias of one, or its ordinal with its HLE entry; refuses a deny-only sensitive
/// export and any alias of one; and forwards every other query unchanged.
///
/// # Safety
/// As `GetProcAddress`: `module` is a module handle, and `name` is null or a low-word ordinal (high word zero), or a
/// NUL-terminated ANSI name.
pub unsafe extern "system" fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void {
    // SAFETY: the caller upholds `GetProcAddress`'s contract; the title slot is immutable for the process lifetime.
    unsafe { get_proc_address_for(crate::title::module(), module, name) }
}

/// Releases a module only when this HLE loaded it; the title's base and every unknown handle return `TRUE`.
///
/// # Safety
/// As `FreeLibrary`: `module` is a module handle.
pub unsafe extern "system" fn FreeLibrary(module: *mut c_void) -> i32 {
    // SAFETY: the caller upholds `FreeLibrary`'s contract; the title slot is immutable for the process lifetime.
    unsafe { free_library_for(crate::title::module(), module) }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::ffi::CString;
    use std::path::{Path, PathBuf};

    use windows::Win32::Foundation::GetLastError;

    use crate::title::TitleVa;

    /// Removes a file the test created when the test ends, including on a panicking assertion.
    struct RemoveFileOnDrop(PathBuf);

    impl Drop for RemoveFileOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn title() -> TitleModule {
        TitleModule::new(
            TitleVa::new(0x1_4000_0000),
            0x20_0000,
            Path::new(r"C:\t\game.exe"),
        )
    }

    fn base(title: &TitleModule) -> *mut c_void {
        title.base().get() as usize as *mut c_void
    }

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    fn last_error() -> u32 {
        // SAFETY: `GetLastError` takes no arguments and touches no memory.
        unsafe { GetLastError() }.0
    }

    fn narrow_path(path: &[u16]) -> Result<Vec<u8>, u32> {
        narrow_path_in(CP_ACP, path)
    }

    /// The ordinals `module` exports, `Base..Base + NumberOfFunctions`, read from its mapped PE image.
    fn export_ordinal_range(module: *mut c_void) -> std::ops::Range<u16> {
        let image = module.cast::<u8>();
        // SAFETY: `module` is a mapped PE image from `GetModuleHandleW`, so the DOS header's `e_lfanew` field at
        // offset 0x3c is in bounds. The read needs no alignment.
        let nt_offset = unsafe { ptr::read_unaligned(image.add(0x3c).cast::<u32>()) } as usize;
        // SAFETY: `e_lfanew` points at the mapped `IMAGE_NT_HEADERS64`, whose optional-header magic follows the
        // 24-byte signature and file header.
        let magic = unsafe { ptr::read_unaligned(image.add(nt_offset + 0x18).cast::<u16>()) };
        assert_eq!(magic, 0x20b, "the queried module is a PE32+ image");
        // SAFETY: a PE32+ optional header carries its export data directory at offset 112, in bounds because the
        // header comes from the image. The read needs no alignment.
        let export_rva =
            unsafe { ptr::read_unaligned(image.add(nt_offset + 0x18 + 112).cast::<u32>()) }
                as usize;
        assert_ne!(export_rva, 0, "the queried module has an export directory");
        // SAFETY: the export directory's `Base` field is at offset 16 of the mapped directory named by the header.
        let base = unsafe { ptr::read_unaligned(image.add(export_rva + 16).cast::<u32>()) };
        // SAFETY: `NumberOfFunctions` follows `Base` at offset 20 of the same mapped export directory.
        let count = unsafe { ptr::read_unaligned(image.add(export_rva + 20).cast::<u32>()) };
        let base = u16::try_from(base).expect("an export base fits a 16-bit ordinal");
        let count = u16::try_from(count).expect("an export count fits a 16-bit ordinal");
        let end = base
            .checked_add(count)
            .expect("the export ordinals fit 16 bits");
        base..end
    }

    #[test]
    fn names_title_matches_file_name_with_or_without_exe_in_any_case() {
        let title = title();
        for name in ["game.exe", "GAME", "Game.EXE", r"C:\t\game.exe"] {
            assert!(names_title(&utf16(name), &title), "{name}");
        }
        for name in ["game.dll", "kernel32.dll", r"C:\u\game.exe"] {
            assert!(!names_title(&utf16(name), &title), "{name}");
        }
    }

    #[test]
    fn has_path_separator() {
        for name in [r"a\b", "a/b", "C:x"] {
            assert!(super::has_path_separator(&utf16(name)), "{name}");
        }
        assert!(!super::has_path_separator(&utf16("version.dll")));
    }

    #[test]
    fn rewrite_load_flags() {
        assert_eq!(super::rewrite_load_flags(0x0), 0x800);
        assert_eq!(super::rewrite_load_flags(0x8), 0x800);
        assert_eq!(super::rewrite_load_flags(0x2 | 0x200), 0x2 | 0x800);
        assert_eq!(super::rewrite_load_flags(0x20), 0x20 | 0x800);
    }

    #[test]
    fn copy_path_w_follows_win32_truncation() {
        let path = utf16(r"C:\t\game.exe");
        let length = path.len();

        let mut roomy = vec![0xffffu16; length + 1];
        let (written, error) = copy_path_w(&path, &mut roomy);
        assert_eq!((written, error), (length as u32, None));
        assert_eq!(&roomy[..length], &path[..]);
        assert_eq!(roomy[length], 0);

        let mut exact = vec![0xffffu16; length];
        let (written, error) = copy_path_w(&path, &mut exact);
        assert_eq!(
            (written, error),
            (length as u32, Some(ERROR_INSUFFICIENT_BUFFER))
        );
        assert_eq!(&exact[..length - 1], &path[..length - 1]);
        assert_eq!(exact[length - 1], 0);

        let (written, error) = copy_path_w(&path, &mut []);
        assert_eq!((written, error), (0, Some(ERROR_INSUFFICIENT_BUFFER)));
    }

    #[test]
    fn narrow_path_in_converts_utf8_with_a_non_ascii_path() {
        let path = utf16(r"C:\t\gäme.exe");

        let narrow = narrow_path_in(CP_UTF8, &path).expect("UTF-8 represents the whole path");

        assert_eq!(narrow, r"C:\t\gäme.exe".as_bytes());
        assert_eq!(
            String::from_utf8(narrow).expect("the output is UTF-8"),
            r"C:\t\gäme.exe"
        );
    }

    #[test]
    fn narrow_path_in_rejects_an_uninstalled_code_page() {
        // 12345 names no installed or available code page, so WideCharToMultiByte fails with ERROR_INVALID_PARAMETER.
        let error = narrow_path_in(12345, &utf16("game.exe"))
            .expect_err("a code page that is not installed cannot convert");

        assert_eq!(error, ERROR_INVALID_PARAMETER);
    }

    #[test]
    fn utf8_code_page_is_utf8_directly_or_through_the_ansi_page() {
        assert!(utf8_code_page(CP_UTF8, 1252));
        assert!(utf8_code_page(CP_ACP, CP_UTF8));
        assert!(!utf8_code_page(CP_ACP, 1252));
        assert!(!utf8_code_page(1252, CP_UTF8));
    }

    #[test]
    fn default_ansi_char_is_null_only_for_utf8() {
        assert_eq!(default_ansi_char(true), None);
        assert_eq!(default_ansi_char(false), Some(b"?\0".as_slice()));
    }

    #[test]
    fn get_module_file_name_a_fails_with_a_real_error_when_conversion_fails() {
        let title = title();
        let base = base(&title);
        let mut buffer = [0xffu8; 32];

        // SAFETY: `buffer` is writable for its whole length, which is what the call is told; the uninstalled code page
        // fails the conversion before any byte is copied.
        let written = unsafe {
            get_module_file_name_a_with_code_page(
                Some(&title),
                base,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                12345,
            )
        };

        assert_eq!(
            written, 0,
            "a failed conversion is not a successful empty path"
        );
        assert_ne!(last_error(), 0, "the failure keeps a real last error");
        assert_eq!(last_error(), ERROR_INVALID_PARAMETER);
        assert_eq!(
            buffer, [0xff; 32],
            "Win32 leaves the buffer untouched on failure"
        );
    }

    #[test]
    fn loaded_modules_release_only_what_was_issued() {
        let mut loaded = LoadedModules::default();
        loaded.issued(0x1000);
        loaded.issued(0x1000);
        assert!(loaded.release(0x1000));
        assert!(loaded.release(0x1000));
        assert!(!loaded.release(0x1000));
        assert!(!loaded.release(0x2000));
    }

    #[test]
    fn get_module_handle_without_a_title_forwards_the_null_name() {
        // SAFETY: a null name is Win32's own-process query.
        let forwarded = unsafe { kernel32::GetModuleHandleW(ptr::null()) };
        // SAFETY: as above, and no title is published in this process.
        let answered = unsafe { get_module_handle_w_for(None, ptr::null()) };
        assert_eq!(answered, forwarded);
        assert!(!answered.is_null());
    }

    #[test]
    fn load_library_ex_w_loads_and_frees_a_system32_module() {
        let name = wide("version.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; null file handle and no flags are documented.
        let loaded = unsafe { load_library_ex_w_for(None, name.as_ptr(), ptr::null_mut(), 0) };
        assert!(!loaded.is_null(), "version.dll loads from System32");
        // SAFETY: `loaded` is the non-null handle just returned by the HLE, which counted it.
        let freed = unsafe { free_library_for(None, loaded) };
        assert_ne!(freed, 0, "a handle the HLE issued is released");
    }

    #[test]
    fn load_library_refuses_a_path_and_a_file_handle() {
        let path = wide(r"..\version.dll");
        // SAFETY: `path` is NUL-terminated and outlives the call.
        let loaded = unsafe { load_library_w_for(None, path.as_ptr()) };
        assert!(loaded.is_null(), "a path-qualified name is refused");
        assert_eq!(last_error(), ERROR_MOD_NOT_FOUND);

        let name = wide("version.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; the file handle value is deliberately invalid.
        let loaded = unsafe { load_library_ex_w_for(None, name.as_ptr(), ptr::dangling_mut(), 0) };
        assert!(loaded.is_null(), "a file-backed load is refused");
        assert_eq!(last_error(), ERROR_INVALID_PARAMETER);

        // SAFETY: `path` is NUL-terminated and outlives the call; the file handle is null.
        let loaded = unsafe { load_library_ex_w_for(None, path.as_ptr(), ptr::null_mut(), 0) };
        assert!(loaded.is_null(), "the Ex form refuses a path too");
        assert_eq!(last_error(), ERROR_MOD_NOT_FOUND);
    }

    #[test]
    fn load_library_refuses_an_absolute_system32_path_win32_would_load() {
        // A bare LoadLibraryExW would load this path; the HLE refuses every path-qualified name instead.
        let system_root = std::env::var("SystemRoot").expect("SystemRoot is set on Windows");
        let path = wide(&format!(r"{system_root}\System32\version.dll"));
        // SAFETY: `path` is NUL-terminated and outlives the call; the file handle is null and no flags are set.
        let win32 = unsafe { kernel32::LoadLibraryExW(path.as_ptr(), ptr::null_mut(), 0) };
        assert!(
            !win32.is_null(),
            "the premise: Win32 loads an absolute System32 path"
        );
        // SAFETY: `win32` is the reference just loaded.
        assert_ne!(unsafe { kernel32::FreeLibrary(win32) }, 0);

        // SAFETY: `path` is NUL-terminated and outlives the call; the file handle is null and no flags are set.
        let loaded = unsafe { load_library_ex_w_for(None, path.as_ptr(), ptr::null_mut(), 0) };
        assert!(
            loaded.is_null(),
            "an absolute System32 path Win32 would load is refused"
        );
        assert_eq!(last_error(), ERROR_MOD_NOT_FOUND);
    }

    #[test]
    fn load_library_does_not_search_the_application_directory() {
        // A copy beside the test executable is what Win32's default search would find; the rewritten flags must not.
        let system_root = std::env::var("SystemRoot").expect("SystemRoot is set on Windows");
        let source = Path::new(&system_root).join("System32").join("version.dll");
        let executable = std::env::current_exe().expect("the test executable has a path");
        let directory = executable
            .parent()
            .expect("the test executable has a directory");
        let name = format!("emax_beside_{}.dll", std::process::id());
        let copy = directory.join(&name);
        let _cleanup = RemoveFileOnDrop(copy.clone());
        std::fs::copy(&source, &copy)
            .expect("a loadable System32 module copies beside the executable");

        // Prove the premise first: Win32's default search finds the copy beside the test executable.
        let bare = wide(&name);
        // SAFETY: `bare` is NUL-terminated and outlives the call; a null file handle and no flags are the default
        // search order.
        let win32 = unsafe { kernel32::LoadLibraryExW(bare.as_ptr(), ptr::null_mut(), 0) };
        assert!(
            !win32.is_null(),
            "the premise: Win32's default search loads the beside-binary copy"
        );
        let mut found = vec![0u16; 260];
        // SAFETY: `found` is writable for its whole length, which is what the call is told; `win32` is live.
        let found_length =
            unsafe { kernel32::GetModuleFileNameW(win32, found.as_mut_ptr(), found.len() as u32) };
        assert!(found_length > 0, "the loaded module has a path");
        let found = String::from_utf16_lossy(&found[..found_length as usize]);
        assert!(
            found.eq_ignore_ascii_case(&copy.to_string_lossy()),
            "Win32 loaded {found}, which is the beside-binary copy"
        );
        // SAFETY: `win32` is the reference just loaded by this test.
        assert_ne!(unsafe { kernel32::FreeLibrary(win32) }, 0);

        let name = wide(&name);
        // SAFETY: `name` is NUL-terminated and outlives the call; the file handle is null and no flags are set.
        let loaded = unsafe { load_library_ex_w_for(None, name.as_ptr(), ptr::null_mut(), 0) };
        if !loaded.is_null() {
            // SAFETY: `loaded` is the non-null handle just returned by the HLE, which counted it.
            unsafe { free_library_for(None, loaded) };
        }
        assert!(
            loaded.is_null(),
            "a module beside the test executable is not searched"
        );
        assert_eq!(last_error(), ERROR_MOD_NOT_FOUND);
    }

    #[test]
    fn free_library_never_drops_a_handle_it_did_not_issue() {
        let name = wide("kernel32.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
        let kernel32 = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!kernel32.is_null());
        assert!(
            !lock_loaded().release(kernel32 as usize),
            "GetModuleHandle does not issue the handle"
        );

        // SAFETY: `kernel32` is the handle just returned; the HLE never counted it because GetModuleHandle did not
        // load it, so this must not reach Win32's FreeLibrary.
        let freed = unsafe { free_library_for(None, kernel32) };
        assert_ne!(freed, 0);
        assert!(
            !lock_loaded().release(kernel32 as usize),
            "FreeLibrary leaves the issued set untouched"
        );
        // SAFETY: as above; a second lookup still finds the host's kernel32.
        assert!(!unsafe { get_module_handle_w_for(None, name.as_ptr()) }.is_null());

        // A module this test loads by hand is pinned by that reference alone: FreeLibrary must not drop it.
        let unpinned = ["version.dll", "winhttp.dll", "dwmapi.dll", "psapi.dll"]
            .into_iter()
            .find(|dll| {
                let name = wide(dll);
                // SAFETY: `name` is NUL-terminated and outlives the call.
                unsafe { kernel32::GetModuleHandleW(name.as_ptr()) }.is_null()
            })
            .expect("the test process has not loaded every candidate module");
        let unpinned_name = wide(unpinned);
        // SAFETY: `unpinned_name` is NUL-terminated and outlives the call; the System32-only flag keeps the search
        // there. The returned reference belongs to this test, not to the HLE.
        let handle = unsafe {
            kernel32::LoadLibraryExW(
                unpinned_name.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        assert!(!handle.is_null(), "{unpinned} loads from System32");
        assert!(
            !lock_loaded().release(handle as usize),
            "the raw load issued nothing in the HLE's set"
        );
        // SAFETY: `handle` is the live reference taken just above, not one the HLE issued.
        assert_ne!(unsafe { free_library_for(None, handle) }, 0);
        // SAFETY: the query reads the module table; the HLE's FreeLibrary must not have dropped the test's reference.
        assert!(
            !unsafe { kernel32::GetModuleHandleW(unpinned_name.as_ptr()) }.is_null(),
            "FreeLibrary must not drop a reference it did not issue"
        );
        // SAFETY: `handle` is the reference this test still owns.
        assert_ne!(unsafe { kernel32::FreeLibrary(handle) }, 0);

        // SAFETY: an unknown low handle value must also be a no-op rather than a Win32 call.
        assert_ne!(unsafe { free_library_for(None, ptr::dangling_mut()) }, 0);
    }

    #[test]
    fn load_library_with_a_null_name_fails_like_win32() {
        let title = title();
        let base = base(&title);

        // Win32's LoadLibrary never returns the executable's base for a NULL name.
        // SAFETY: a null name is the documented NULL argument; no title memory is read.
        let loaded = unsafe { load_library_w_for(Some(&title), ptr::null()) };
        assert!(
            loaded.is_null(),
            "a NULL name is refused, not answered as the exe"
        );
        assert_ne!(loaded, base);
        assert_eq!(last_error(), ERROR_INVALID_PARAMETER);

        // SAFETY: as above, for the Ex form with a null name and a null file handle.
        let loaded =
            unsafe { load_library_ex_w_for(Some(&title), ptr::null(), ptr::null_mut(), 0) };
        assert!(loaded.is_null(), "the Ex form refuses a NULL name too");
        assert_ne!(loaded, base);
        assert_eq!(last_error(), ERROR_INVALID_PARAMETER);
        assert!(
            !lock_loaded().release(base as usize),
            "a refused load issues no reference"
        );
    }

    #[test]
    fn get_proc_address_forwards_by_name_and_ordinal() {
        let name = wide("kernel32.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call.
        let kernel32 = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!kernel32.is_null());

        let proc = CString::new("GetCurrentProcessId").expect("the name has no NUL");
        // SAFETY: `kernel32` is a live module handle and `proc` is a NUL-terminated ANSI string.
        let ours = unsafe { get_proc_address_for(None, kernel32, proc.as_ptr().cast()) };
        // SAFETY: as above; this is the same call the HLE forwards to.
        let win32 = unsafe { kernel32::GetProcAddress(kernel32, proc.as_ptr().cast()) };
        assert_eq!(ours, win32);
        assert!(!ours.is_null());

        for ordinal in [1u16, 16] {
            let pointer = ordinal as usize as *const u8;
            // SAFETY: a low-word pointer is a documented ordinal lookup, and `kernel32` is live.
            let ours = unsafe { get_proc_address_for(None, kernel32, pointer) };
            // SAFETY: as above.
            let win32 = unsafe { kernel32::GetProcAddress(kernel32, pointer) };
            assert_eq!(ours, win32, "ordinal {ordinal}");
        }
    }

    #[test]
    fn get_proc_address_answers_owned_names_with_their_hle_address() {
        let name = wide("kernel32.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
        let kernel32 = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!kernel32.is_null());

        for (symbol, hle) in [
            ("LoadLibraryExW", LoadLibraryExW as *const ()),
            ("GetProcAddress", GetProcAddress as *const ()),
        ] {
            let proc = CString::new(symbol).expect("the name has no NUL");
            // SAFETY: `kernel32` is a live module handle and `proc` is a NUL-terminated ANSI string.
            let ours = unsafe { get_proc_address_for(None, kernel32, proc.as_ptr().cast()) };
            // SAFETY: as above; the raw answer is the host's own kernel32 export.
            let raw = unsafe { kernel32::GetProcAddress(kernel32, proc.as_ptr().cast()) };
            assert_eq!(ours, hle as *mut c_void, "{symbol} is answered by HLE");
            assert!(!raw.is_null(), "{symbol} is a real kernel32 export");
            assert_ne!(ours, raw, "{symbol} must not leave as the raw export");
        }
    }

    #[test]
    fn get_proc_address_answers_an_owned_name_only_from_an_exporting_module() {
        let proc = CString::new("Sleep").expect("the name has no NUL");
        assert!(
            imports::hle_owner("Sleep").is_some(),
            "the premise: Sleep is HLE-owned"
        );

        let name = wide("user32.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; the System32-only flag keeps the search there.
        let user32 = unsafe {
            kernel32::LoadLibraryExW(name.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
        };
        assert!(!user32.is_null(), "user32.dll loads from System32");

        // SAFETY: `user32` is the live handle just loaded and `proc` is a NUL-terminated ANSI string.
        let win32 = unsafe { kernel32::GetProcAddress(user32, proc.as_ptr().cast()) };
        let win32_error = last_error();
        assert!(
            win32.is_null(),
            "the premise: user32.dll does not export Sleep"
        );

        // SAFETY: `user32` is live and `proc` is a NUL-terminated ANSI string.
        let ours = unsafe { get_proc_address_for(None, user32, proc.as_ptr().cast()) };
        assert!(
            ours.is_null(),
            "an owned name is not answered from a module that does not export it"
        );
        assert_eq!(last_error(), win32_error, "Win32's error is kept");

        // SAFETY: `user32` is the reference this test took.
        assert_ne!(unsafe { kernel32::FreeLibrary(user32) }, 0);

        let name = wide("kernel32.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
        let kernel32 = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!kernel32.is_null(), "kernel32.dll is loaded");

        // SAFETY: `kernel32` is live and `proc` is a NUL-terminated ANSI string.
        let ours = unsafe { get_proc_address_for(None, kernel32, proc.as_ptr().cast()) };
        assert_eq!(
            ours,
            crate::kernelx::Sleep as *const () as *mut c_void,
            "an exporting module still answers the HLE entry"
        );
    }

    #[test]
    fn get_proc_address_refuses_a_denied_name_without_an_hle_owner() {
        for (module_name, symbol) in [
            ("ntdll.dll", "LdrLoadDll"),
            ("kernelbase.dll", "MapViewOfFile3"),
        ] {
            let name = wide(module_name);
            // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
            let module = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
            assert!(!module.is_null(), "{module_name} is loaded");
            let proc = CString::new(symbol).expect("the name has no NUL");
            // SAFETY: `module` is live and `proc` is a NUL-terminated ANSI string.
            let raw = unsafe { kernel32::GetProcAddress(module, proc.as_ptr().cast()) };
            assert!(!raw.is_null(), "{module_name}!{symbol} is a real export");

            // SAFETY: as above.
            let ours = unsafe { get_proc_address_for(None, module, proc.as_ptr().cast()) };
            assert!(
                ours.is_null(),
                "{module_name}!{symbol} must not leave as the raw export"
            );
            assert_eq!(last_error(), ERROR_PROC_NOT_FOUND, "{symbol}");
        }
    }

    #[test]
    fn get_proc_address_refuses_raw_export_and_loader_entry_points() {
        for (module_name, symbol) in [
            ("kernelbase.dll", "GetProcAddressForCaller"),
            ("ntdll.dll", "RtlFindExportedRoutineByName"),
            ("kernelbase.dll", "ReplaceFileExInternal"),
        ] {
            let name = wide(module_name);
            // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
            let module = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
            assert!(!module.is_null(), "{module_name} is loaded");
            let proc = CString::new(symbol).expect("the name has no NUL");
            // SAFETY: `module` is live and `proc` is a NUL-terminated ANSI string.
            let raw = unsafe { kernel32::GetProcAddress(module, proc.as_ptr().cast()) };
            assert!(
                !raw.is_null(),
                "the premise: {module_name}!{symbol} is a real export"
            );

            // SAFETY: as above.
            let ours = unsafe { get_proc_address_for(None, module, proc.as_ptr().cast()) };
            assert!(
                ours.is_null(),
                "{module_name}!{symbol} must not leave as the raw export"
            );
            assert_eq!(last_error(), ERROR_PROC_NOT_FOUND, "{symbol}");
        }

        for (module_name, symbol) in [
            ("ntdll.dll", "LdrUnloadDll"),
            ("kernelbase.dll", "ResolveDelayLoadedAPI"),
            ("kernelbase.dll", "ResolveDelayLoadsFromDll"),
            ("ntdll.dll", "LdrResolveDelayLoadedAPI"),
            ("ntdll.dll", "LdrResolveDelayLoadsFromDll"),
            ("ntdll.dll", "TpCallbackUnloadDllOnCompletion"),
        ] {
            assert!(
                SENSITIVE_EXPORTS.contains(&symbol),
                "{symbol} is in the deny set"
            );
            let name = wide(module_name);
            // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
            let module = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
            assert!(!module.is_null(), "{module_name} is loaded");
            let proc = CString::new(symbol).expect("the name has no NUL");
            // SAFETY: `module` is live and `proc` is a NUL-terminated ANSI string.
            let raw = unsafe { kernel32::GetProcAddress(module, proc.as_ptr().cast()) };
            assert!(
                !raw.is_null(),
                "the premise: {module_name}!{symbol} is a real export"
            );

            // SAFETY: as above.
            let ours = unsafe { get_proc_address_for(None, module, proc.as_ptr().cast()) };
            assert!(
                ours.is_null(),
                "{module_name}!{symbol} must not leave as the raw export"
            );
            assert_eq!(last_error(), ERROR_PROC_NOT_FOUND, "{symbol}");
        }
    }

    #[test]
    fn get_proc_address_refuses_zw_aliases_of_denied_nt_exports() {
        let name = wide("ntdll.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
        let ntdll = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!ntdll.is_null(), "ntdll.dll is loaded");

        for (nt_name, zw_name) in [
            ("NtAllocateVirtualMemory", "ZwAllocateVirtualMemory"),
            ("NtProtectVirtualMemory", "ZwProtectVirtualMemory"),
            ("NtFreeVirtualMemory", "ZwFreeVirtualMemory"),
            ("NtCreateSection", "ZwCreateSection"),
            ("NtOpenSection", "ZwOpenSection"),
            ("NtExtendSection", "ZwExtendSection"),
            ("NtMapViewOfSection", "ZwMapViewOfSection"),
            ("NtUnmapViewOfSection", "ZwUnmapViewOfSection"),
            ("NtCreateSectionEx", "ZwCreateSectionEx"),
            ("NtMapViewOfSectionEx", "ZwMapViewOfSectionEx"),
            ("NtUnmapViewOfSectionEx", "ZwUnmapViewOfSectionEx"),
        ] {
            let nt = real_export(ntdll, nt_name);
            let zw = real_export(ntdll, zw_name);
            assert!(
                !nt.is_null(),
                "the premise: ntdll.dll!{nt_name} is a real export"
            );
            assert_eq!(zw, nt, "the premise: {zw_name} is an alias of {nt_name}");

            let proc = CString::new(zw_name).expect("the name has no NUL");
            // SAFETY: `ntdll` is live and `proc` is a NUL-terminated ANSI string.
            let ours = unsafe { get_proc_address_for(None, ntdll, proc.as_ptr().cast()) };
            assert!(
                ours.is_null(),
                "ntdll.dll!{zw_name} must not leave as the raw alias"
            );
            assert_eq!(last_error(), ERROR_PROC_NOT_FOUND, "{zw_name}");
        }
    }

    #[test]
    fn get_proc_address_refuses_the_free_library_callback_alias() {
        let proc = CString::new("FreeLibraryWhenCallbackReturns").expect("the name has no NUL");
        for module_name in ["kernel32.dll", "kernelbase.dll"] {
            let name = wide(module_name);
            // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
            let module = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
            assert!(!module.is_null(), "{module_name} is loaded");

            // SAFETY: `module` is live and `proc` is a NUL-terminated ANSI string.
            let raw = unsafe { kernel32::GetProcAddress(module, proc.as_ptr().cast()) };
            assert!(
                !raw.is_null(),
                "the premise: {module_name}!FreeLibraryWhenCallbackReturns is a real export"
            );
            assert!(
                real_export(module, "TpCallbackUnloadDllOnCompletion").is_null(),
                "the premise: {module_name} does not export TpCallbackUnloadDllOnCompletion, so the queried-module \
                 address comparison cannot recognise its own FreeLibraryWhenCallbackReturns"
            );

            // SAFETY: as above.
            let ours = unsafe { get_proc_address_for(None, module, proc.as_ptr().cast()) };
            assert!(
                ours.is_null(),
                "{module_name}!FreeLibraryWhenCallbackReturns must not leave as the raw export"
            );
            assert_eq!(last_error(), ERROR_PROC_NOT_FOUND, "{module_name}");
        }
        assert!(
            SENSITIVE_EXPORTS.contains(&"FreeLibraryWhenCallbackReturns"),
            "FreeLibraryWhenCallbackReturns is in the deny set"
        );
    }

    #[test]
    fn get_proc_address_refuses_k32_aliases_of_denied_module_path_exports() {
        let name = wide("kernelbase.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
        let kernelbase = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!kernelbase.is_null(), "kernelbase.dll is loaded");

        for (plain, alias) in [
            ("GetModuleFileNameExA", "K32GetModuleFileNameExA"),
            ("GetModuleFileNameExW", "K32GetModuleFileNameExW"),
        ] {
            let real = real_export(kernelbase, plain);
            let k32 = real_export(kernelbase, alias);
            assert!(
                !real.is_null(),
                "the premise: kernelbase.dll!{plain} is a real export"
            );
            assert_eq!(k32, real, "the premise: {alias} is an alias of {plain}");

            let proc = CString::new(alias).expect("the name has no NUL");
            // SAFETY: `kernelbase` is live and `proc` is a NUL-terminated ANSI string.
            let ours = unsafe { get_proc_address_for(None, kernelbase, proc.as_ptr().cast()) };
            assert!(
                ours.is_null(),
                "kernelbase.dll!{alias} must not leave as the raw alias"
            );
            assert_eq!(last_error(), ERROR_PROC_NOT_FOUND, "{alias}");
        }

        let name = wide("kernel32.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
        let kernel32 = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!kernel32.is_null(), "kernel32.dll is loaded");

        for (plain, alias) in [
            ("GetModuleFileNameExA", "K32GetModuleFileNameExA"),
            ("GetModuleFileNameExW", "K32GetModuleFileNameExW"),
        ] {
            let raw = real_export(kernel32, alias);
            assert!(
                !raw.is_null(),
                "the premise: kernel32.dll!{alias} is a real export"
            );
            assert!(
                real_export(kernel32, plain).is_null(),
                "the premise: kernel32.dll does not export {plain}, so the queried-module address comparison cannot \
                 recognise its own {alias}"
            );

            let proc = CString::new(alias).expect("the name has no NUL");
            // SAFETY: `kernel32` is live and `proc` is a NUL-terminated ANSI string.
            let ours = unsafe { get_proc_address_for(None, kernel32, proc.as_ptr().cast()) };
            assert!(
                ours.is_null(),
                "kernel32.dll!{alias} must not leave as the raw export"
            );
            assert_eq!(last_error(), ERROR_PROC_NOT_FOUND, "{alias}");
            assert!(
                SENSITIVE_EXPORTS.contains(&alias),
                "{alias} is in the deny set"
            );
        }
    }

    #[test]
    fn get_proc_address_refuses_the_nt_section_exports() {
        let name = wide("ntdll.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
        let ntdll = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!ntdll.is_null(), "ntdll.dll is loaded");

        for symbol in [
            "NtMapViewOfSection",
            "NtMapViewOfSectionEx",
            "NtUnmapViewOfSection",
            "NtUnmapViewOfSectionEx",
            "NtCreateSection",
            "NtCreateSectionEx",
            "NtOpenSection",
            "NtExtendSection",
        ] {
            assert!(
                SENSITIVE_EXPORTS.contains(&symbol),
                "{symbol} is in the deny set"
            );
            let raw = real_export(ntdll, symbol);
            assert!(
                !raw.is_null(),
                "the premise: ntdll.dll!{symbol} is a real export"
            );

            let proc = CString::new(symbol).expect("the name has no NUL");
            // SAFETY: `ntdll` is live and `proc` is a NUL-terminated ANSI string.
            let ours = unsafe { get_proc_address_for(None, ntdll, proc.as_ptr().cast()) };
            assert!(
                ours.is_null(),
                "ntdll.dll!{symbol} must not leave as the raw export"
            );
            assert_eq!(last_error(), ERROR_PROC_NOT_FOUND, "{symbol}");
        }
    }

    #[test]
    fn get_proc_address_refuses_the_file_and_memory_write_exports() {
        for (module_name, symbol) in [
            // NT file entry points.
            ("ntdll.dll", "NtCreateFile"),
            ("ntdll.dll", "NtOpenFile"),
            ("ntdll.dll", "NtWriteFile"),
            ("ntdll.dll", "NtWriteFileGather"),
            ("ntdll.dll", "NtSetInformationFile"),
            ("ntdll.dll", "NtDeleteFile"),
            // Win32 file entry points.
            ("kernel32.dll", "SetFileInformationByHandle"),
            ("kernel32.dll", "CreateHardLinkA"),
            ("kernel32.dll", "CreateHardLinkW"),
            ("kernel32.dll", "CreateHardLinkTransactedA"),
            ("kernel32.dll", "CreateHardLinkTransactedW"),
            ("kernel32.dll", "CreateSymbolicLinkA"),
            ("kernel32.dll", "CreateSymbolicLinkW"),
            ("kernel32.dll", "CreateSymbolicLinkTransactedA"),
            ("kernel32.dll", "CreateSymbolicLinkTransactedW"),
            ("kernel32.dll", "OpenFile"),
            ("kernel32.dll", "_lcreat"),
            ("kernel32.dll", "_lopen"),
            ("kernel32.dll", "_lwrite"),
            ("kernel32.dll", "_hwrite"),
            // Memory writes.
            ("kernel32.dll", "WriteProcessMemory"),
            ("ntdll.dll", "NtWriteVirtualMemory"),
            ("kernel32.dll", "AllocateUserPhysicalPages"),
            ("kernel32.dll", "AllocateUserPhysicalPagesNuma"),
            ("kernel32.dll", "MapUserPhysicalPages"),
            ("kernel32.dll", "MapUserPhysicalPagesScatter"),
            ("kernel32.dll", "OpenFileMappingA"),
            ("kernel32.dll", "OpenFileMappingW"),
            ("kernelbase.dll", "OpenFileMappingFromApp"),
        ] {
            assert!(
                SENSITIVE_EXPORTS.contains(&symbol),
                "{symbol} is in the deny set"
            );
            assert!(
                imports::hle_owner(symbol).is_none(),
                "the premise: {symbol} has no HLE owner, so the deny set is its only guard"
            );
            let name = wide(module_name);
            // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
            let module = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
            assert!(!module.is_null(), "{module_name} is loaded");
            assert!(
                !real_export(module, symbol).is_null(),
                "the premise: {module_name}!{symbol} is a real export"
            );

            let proc = CString::new(symbol).expect("the name has no NUL");
            // SAFETY: `module` is live and `proc` is a NUL-terminated ANSI string.
            let ours = unsafe { get_proc_address_for(None, module, proc.as_ptr().cast()) };
            assert!(
                ours.is_null(),
                "{module_name}!{symbol} must not leave as the raw export"
            );
            assert_eq!(last_error(), ERROR_PROC_NOT_FOUND, "{symbol}");
        }

        let name = wide("ntdll.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
        let ntdll = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!ntdll.is_null(), "ntdll.dll is loaded");
        let nt = real_export(ntdll, "NtCreateFile");
        let zw = real_export(ntdll, "ZwCreateFile");
        assert!(
            !nt.is_null(),
            "the premise: ntdll.dll!NtCreateFile is a real export"
        );
        assert_eq!(
            zw, nt,
            "the premise: ZwCreateFile is an alias of NtCreateFile"
        );
        let proc = CString::new("ZwCreateFile").expect("the name has no NUL");
        // SAFETY: `ntdll` is live and `proc` is a NUL-terminated ANSI string.
        let ours = unsafe { get_proc_address_for(None, ntdll, proc.as_ptr().cast()) };
        assert!(
            ours.is_null(),
            "ntdll.dll!ZwCreateFile must not leave as the raw alias"
        );
        assert_eq!(last_error(), ERROR_PROC_NOT_FOUND, "ZwCreateFile");
    }

    #[test]
    fn get_proc_address_answers_the_ordinal_of_an_owned_export_with_hle() {
        let name = wide("kernel32.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
        let kernel32 = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!kernel32.is_null());
        let owned = CString::new("LoadLibraryExW").expect("the name has no NUL");
        // SAFETY: `kernel32` is live and `owned` is a NUL-terminated ANSI string.
        let real = unsafe { kernel32::GetProcAddress(kernel32, owned.as_ptr().cast()) };
        assert!(!real.is_null(), "the named export exists");

        // kernel32 exports `LoadLibraryExW` at ordinal 1021; search its own export range rather than hard-coding it.
        let ordinals = export_ordinal_range(kernel32);
        let ordinal = (ordinals.start..ordinals.end)
            .map(|ordinal| ordinal as usize as *const u8)
            .find(|&ordinal| {
                // SAFETY: a pointer with a zero high word is `GetProcAddress`'s ordinal form, and `kernel32` is live.
                (unsafe { kernel32::GetProcAddress(kernel32, ordinal) }) == real
            })
            .unwrap_or_else(|| {
                panic!(
                    "kernel32.dll exports LoadLibraryExW between ordinals {}..{}",
                    ordinals.start, ordinals.end
                )
            });

        // SAFETY: `ordinal` is the low-word ordinal found above.
        let ours = unsafe { get_proc_address_for(None, kernel32, ordinal) };
        assert_eq!(
            ours, LoadLibraryExW as *const () as *mut c_void,
            "the ordinal of an HLE-owned export is answered by its HLE entry"
        );
        assert_ne!(ours, real, "the ordinal must not leave as the raw export");
    }

    #[test]
    fn get_proc_address_refuses_the_ordinal_of_a_deny_only_export() {
        let name = wide("ntdll.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
        let ntdll = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!ntdll.is_null());
        let denied = CString::new("LdrLoadDll").expect("the name has no NUL");
        // SAFETY: `ntdll` is live and `denied` is a NUL-terminated ANSI string.
        let real = unsafe { kernel32::GetProcAddress(ntdll, denied.as_ptr().cast()) };
        assert!(!real.is_null(), "the named export exists");
        assert!(
            imports::hle_owner("LdrLoadDll").is_none(),
            "the premise: LdrLoadDll has no HLE owner"
        );

        // ntdll exports `LdrLoadDll` at ordinal 149; search its own export range rather than hard-coding it.
        let ordinals = export_ordinal_range(ntdll);
        let ordinal = (ordinals.start..ordinals.end)
            .map(|ordinal| ordinal as usize as *const u8)
            .find(|&ordinal| {
                // SAFETY: a pointer with a zero high word is `GetProcAddress`'s ordinal form, and `ntdll` is live.
                (unsafe { kernel32::GetProcAddress(ntdll, ordinal) }) == real
            })
            .unwrap_or_else(|| {
                panic!(
                    "ntdll.dll exports LdrLoadDll between ordinals {}..{}",
                    ordinals.start, ordinals.end
                )
            });

        // SAFETY: `ordinal` is the low-word ordinal found above.
        let ours = unsafe { get_proc_address_for(None, ntdll, ordinal) };
        assert!(
            ours.is_null(),
            "the ordinal of a deny-only export is refused"
        );
        assert_eq!(last_error(), ERROR_PROC_NOT_FOUND);
    }

    #[test]
    fn get_module_handle_answers_the_title_name_and_null() {
        let title = title();
        let base = base(&title);

        // SAFETY: a null name is Win32's own-process query, which the title answers for.
        assert_eq!(
            unsafe { get_module_handle_w_for(Some(&title), ptr::null()) },
            base
        );
        for name in ["game.exe", "GAME", "Game.EXE", r"C:\t\game.exe"] {
            let name = wide(name);
            // SAFETY: `name` is NUL-terminated and outlives the call.
            assert_eq!(
                unsafe { get_module_handle_w_for(Some(&title), name.as_ptr()) },
                base,
                "{name:?}"
            );
        }

        let other = wide("kernel32.dll");
        // SAFETY: `other` is NUL-terminated and outlives the call; a foreign host module still forwards.
        let forwarded = unsafe { get_module_handle_w_for(Some(&title), other.as_ptr()) };
        assert!(!forwarded.is_null());
        assert_ne!(forwarded, base);

        let ansi = CString::new("game.exe").expect("the name has no NUL");
        // SAFETY: `ansi` is a NUL-terminated ANSI string that outlives the call.
        assert_eq!(
            unsafe { get_module_handle_a_for(Some(&title), ansi.as_ptr().cast()) },
            base
        );
    }

    #[test]
    fn get_module_file_name_w_copies_the_title_path_with_truncation() {
        let title = title();
        let base = base(&title);
        let path: Vec<u16> = title.path().as_os_str().encode_wide().collect();
        let length = path.len();

        let mut roomy = vec![0xffffu16; length + 1];
        // SAFETY: `roomy` is writable for its whole length, which is what the call is told.
        let written = unsafe {
            get_module_file_name_w_for(Some(&title), base, roomy.as_mut_ptr(), roomy.len() as u32)
        };
        assert_eq!(written as usize, length);
        assert_eq!(&roomy[..length], &path[..]);
        assert_eq!(roomy[length], 0);

        let mut exact = vec![0xffffu16; length];
        // SAFETY: as above.
        let written = unsafe {
            get_module_file_name_w_for(Some(&title), base, exact.as_mut_ptr(), exact.len() as u32)
        };
        assert_eq!(written as usize, length);
        assert_eq!(&exact[..length - 1], &path[..length - 1]);
        assert_eq!(exact[length - 1], 0);
        assert_eq!(last_error(), ERROR_INSUFFICIENT_BUFFER);

        // SAFETY: a null buffer with size 0 is Win32's size query.
        let written = unsafe { get_module_file_name_w_for(Some(&title), base, ptr::null_mut(), 0) };
        assert_eq!(written, 0);
        assert_eq!(last_error(), ERROR_INSUFFICIENT_BUFFER);

        // SAFETY: a null module is Win32's "this executable", which the title answers for.
        let written = unsafe {
            get_module_file_name_w_for(
                Some(&title),
                ptr::null_mut(),
                roomy.as_mut_ptr(),
                roomy.len() as u32,
            )
        };
        assert_eq!(written as usize, length);
    }

    #[test]
    fn get_module_file_name_a_copies_the_title_path_with_truncation() {
        let title = title();
        let base = base(&title);
        let path: Vec<u16> = title.path().as_os_str().encode_wide().collect();
        let narrow = narrow_path(&path).expect("the title path fits the ANSI code page");
        assert_eq!(narrow, title.path().to_string_lossy().as_bytes());
        let length = narrow.len();

        let mut roomy = vec![0xffu8; length + 1];
        // SAFETY: `roomy` is writable for its whole length, which is what the call is told.
        let written = unsafe {
            get_module_file_name_a_for(Some(&title), base, roomy.as_mut_ptr(), roomy.len() as u32)
        };
        assert_eq!(written as usize, length);
        assert_eq!(&roomy[..length], &narrow[..]);
        assert_eq!(roomy[length], 0);

        let mut exact = vec![0xffu8; length];
        // SAFETY: as above.
        let written = unsafe {
            get_module_file_name_a_for(Some(&title), base, exact.as_mut_ptr(), exact.len() as u32)
        };
        assert_eq!(written as usize, length);
        assert_eq!(&exact[..length - 1], &narrow[..length - 1]);
        assert_eq!(exact[length - 1], 0);
        assert_eq!(last_error(), ERROR_INSUFFICIENT_BUFFER);

        // SAFETY: a null buffer with size 0 is Win32's size query.
        let written = unsafe { get_module_file_name_a_for(Some(&title), base, ptr::null_mut(), 0) };
        assert_eq!(written, 0);
        assert_eq!(last_error(), ERROR_INSUFFICIENT_BUFFER);
    }

    #[test]
    fn get_proc_address_on_the_title_does_not_read_the_name() {
        let title = title();
        let base = base(&title);

        for pointer in [1usize, 0x10, 0x4242] {
            // SAFETY: the HLE must not dereference the pointer for the title's base; a low invalid pointer would
            // fault if it did.
            let result = unsafe { get_proc_address_for(Some(&title), base, pointer as *const u8) };
            assert!(result.is_null(), "{pointer:#x}");
            assert_eq!(last_error(), ERROR_PROC_NOT_FOUND);
        }

        let name = CString::new("GetCurrentProcessId").expect("the name has no NUL");
        // SAFETY: the string is valid, but the title exposes no exports, so it must not be looked up.
        let result = unsafe { get_proc_address_for(Some(&title), base, name.as_ptr().cast()) };
        assert!(result.is_null());
        assert_eq!(last_error(), ERROR_PROC_NOT_FOUND);
    }

    #[test]
    fn free_library_on_the_title_releases_nothing() {
        let title = title();
        let base = base(&title);

        // SAFETY: the title's base is a module handle the title itself named.
        assert_eq!(unsafe { free_library_for(Some(&title), base) }, 1);
        // SAFETY: as above; a second free must still answer without touching a reference count.
        assert_eq!(unsafe { free_library_for(Some(&title), base) }, 1);
        // SAFETY: a null name is Win32's own-process query, which the title answers for.
        assert_eq!(
            unsafe { get_module_handle_w_for(Some(&title), ptr::null()) },
            base
        );
    }

    #[test]
    fn load_library_answers_the_published_title_without_issuing() {
        let title = title();
        let base = base(&title);

        let name = wide("game.exe");
        // SAFETY: `name` is NUL-terminated and outlives the call.
        let loaded = unsafe { load_library_w_for(Some(&title), name.as_ptr()) };
        assert_eq!(loaded, base, "the title's file name maps to its base");

        let path = wide(r"C:\t\game.exe");
        // SAFETY: `path` is NUL-terminated and outlives the call.
        let loaded =
            unsafe { load_library_ex_w_for(Some(&title), path.as_ptr(), ptr::null_mut(), 0) };
        assert_eq!(loaded, base, "the title's absolute path maps to its base");

        let ansi = CString::new(r"C:\t\game.exe").expect("the path has no NUL");
        // SAFETY: `ansi` is a NUL-terminated ANSI string that outlives the call.
        let loaded = unsafe {
            load_library_ex_a_for(Some(&title), ansi.as_ptr().cast(), ptr::null_mut(), 0)
        };
        assert_eq!(loaded, base, "the A form answers the title too");

        assert!(
            !lock_loaded().release(base as usize),
            "answering the title issues no reference"
        );
        // SAFETY: the title's base is the handle a title call names.
        assert_eq!(
            unsafe { free_library_for(Some(&title), base) },
            1,
            "freeing the title's base still answers TRUE"
        );
        assert!(
            !lock_loaded().release(base as usize),
            "FreeLibrary released nothing either"
        );
    }

    #[test]
    fn load_library_ex_a_refuses_a_relative_path() {
        let path = CString::new(r"..\version.dll").expect("the path has no NUL");
        // SAFETY: `path` is a NUL-terminated ANSI string that outlives the call; no title is published.
        let loaded =
            unsafe { load_library_ex_a_for(None, path.as_ptr().cast(), ptr::null_mut(), 0) };
        assert!(loaded.is_null(), "a path-qualified name is refused");
        assert_eq!(last_error(), ERROR_MOD_NOT_FOUND);

        let name = CString::new("version.dll").expect("the name has no NUL");
        // SAFETY: `name` is a NUL-terminated ANSI string that outlives the call.
        let loaded =
            unsafe { load_library_ex_a_for(None, name.as_ptr().cast(), ptr::null_mut(), 0) };
        assert!(!loaded.is_null(), "a System32 name still loads");
        // SAFETY: `loaded` is the non-null handle just returned by the HLE, which counted it.
        assert_ne!(unsafe { free_library_for(None, loaded) }, 0);
    }

    #[test]
    fn get_module_file_name_for_a_foreign_module_forwards_both_forms() {
        let name = wide("kernel32.dll");
        // SAFETY: `name` is NUL-terminated and outlives the call; no title is published.
        let host_kernel32 = unsafe { get_module_handle_w_for(None, name.as_ptr()) };
        assert!(!host_kernel32.is_null());

        let mut ours_w = vec![0xffffu16; 1024];
        // SAFETY: `ours_w` is writable for its whole length, which is what the call is told.
        let ours_written = unsafe {
            get_module_file_name_w_for(
                None,
                host_kernel32,
                ours_w.as_mut_ptr(),
                ours_w.len() as u32,
            )
        };
        let mut theirs_w = vec![0xffffu16; 1024];
        // SAFETY: `theirs_w` is writable for its whole length, which is what the call is told.
        let theirs_written = unsafe {
            kernel32::GetModuleFileNameW(
                host_kernel32,
                theirs_w.as_mut_ptr(),
                theirs_w.len() as u32,
            )
        };
        assert!(ours_written > 0, "the host module has a file name");
        assert_eq!(ours_written, theirs_written);
        assert_eq!(ours_w, theirs_w);

        let mut ours_a = vec![0xffu8; 1024];
        // SAFETY: `ours_a` is writable for its whole length, which is what the call is told.
        let ours_written = unsafe {
            get_module_file_name_a_for(
                None,
                host_kernel32,
                ours_a.as_mut_ptr(),
                ours_a.len() as u32,
            )
        };
        let mut theirs_a = vec![0xffu8; 1024];
        // SAFETY: `theirs_a` is writable for its whole length, which is what the call is told.
        let theirs_written = unsafe {
            kernel32::GetModuleFileNameA(
                host_kernel32,
                theirs_a.as_mut_ptr(),
                theirs_a.len() as u32,
            )
        };
        assert!(ours_written > 0, "the host module has a file name");
        assert_eq!(ours_written, theirs_written);
        assert_eq!(ours_a, theirs_a);
    }

    #[test]
    fn free_library_of_null_returns_true_without_releasing() {
        // SAFETY: a null module is not a handle the HLE issued.
        assert_eq!(unsafe { free_library_for(None, ptr::null_mut()) }, 1);
        assert!(!lock_loaded().release(0), "a null module is never counted");

        let title = title();
        // SAFETY: as above; the published title does not change the null answer.
        assert_eq!(
            unsafe { free_library_for(Some(&title), ptr::null_mut()) },
            1
        );
        assert!(!lock_loaded().release(0), "still never counted");
    }
}
