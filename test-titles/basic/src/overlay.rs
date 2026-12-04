//! The file-hook workload: three modes that drive every file operation through the
//! `KERNELBASE` imports the loader binds to its file hooks.
//!
//! Compiled only with the `overlay-fixture` feature and built by `cargo xtask gen-test-title`
//! into `target/test-titles/overlay`, so the baseline artifact keeps its current import table.
//!
//! `--emax-mode=overlay-write` reads an untouched base file, updates a base file through its
//! copy-up, creates a file and deletes a base-only file. `--emax-mode=overlay-reopen` reopens
//! the same profile and checks the updated bytes, the created file and the whiteout. Each
//! returns `0x45` only after every stage passed and a distinct code naming the failing stage
//! otherwise. Every path is title-relative and every call goes through the import table: no
//! `std::fs` and no native kernel32 path is reachable from this module.
//!
//! `--emax-mode=read-only` drives the same image in a boot without an overlay: reads succeed
//! natively, including through the `G:\` console-drive mapping, every write, create and delete
//! is refused with `ERROR_ACCESS_DENIED`, and a traversal name is refused with
//! `ERROR_PATH_NOT_FOUND`.

use core::ffi::c_void;
use core::ptr::{null, null_mut};

use crate::{EXIT_CODE, mode_is};

/// `GENERIC_READ`, `GENERIC_WRITE` (public Win32 docs, `winnt.h`).
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
/// `FILE_SHARE_READ`.
const FILE_SHARE_READ: u32 = 0x0000_0001;
/// `CreateFileW` dispositions.
const CREATE_NEW: u32 = 1;
const OPEN_EXISTING: u32 = 3;
/// `FILE_ATTRIBUTE_NORMAL`.
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
/// The errors this workload asserts (`GetLastError` values, public Win32 docs).
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_NOT_SUPPORTED: u32 = 50;

/// The three modes this feature adds.
const WRITE_MODE: &[u8] = b"--emax-mode=overlay-write";
const REOPEN_MODE: &[u8] = b"--emax-mode=overlay-reopen";
const READ_ONLY_MODE: &[u8] = b"--emax-mode=read-only";

/// First-run failure codes, one per stage, all clear of the baseline modes' codes.
const READ_UNTOUCHED_BROKEN: u32 = 0x60;
const UPDATE_INPUT_BROKEN: u32 = 0x61;
const CREATE_NEW_BROKEN: u32 = 0x62;
const DELETE_RETIRE_BROKEN: u32 = 0x63;
const UNSUPPORTED_TUPLE_ACCEPTED: u32 = 0x64;
const REJECTED_PATH_ACCEPTED: u32 = 0x65;
/// Reopen-run failure codes, one per stage.
const REOPEN_INPUT_BROKEN: u32 = 0x70;
const REOPEN_UNTOUCHED_BROKEN: u32 = 0x71;
const REOPEN_NEW_BROKEN: u32 = 0x72;
const RETIRE_NOT_WHITEOUTED: u32 = 0x73;
/// Read-only-run failure codes, one per stage.
const READ_ONLY_UNTOUCHED_BROKEN: u32 = 0x80;
const READ_ONLY_CONSOLE_DRIVE_BROKEN: u32 = 0x81;
const READ_ONLY_WRITE_OPEN_ACCEPTED: u32 = 0x82;
const READ_ONLY_CREATE_NEW_ACCEPTED: u32 = 0x83;
const READ_ONLY_DELETE_ACCEPTED: u32 = 0x84;
const READ_ONLY_ESCAPE_ACCEPTED: u32 = 0x85;

/// The widest title-relative name this workload uses, with its terminator.
const NAME_UNITS: usize = 24;
/// The read buffer: larger than every file this workload reads.
const READ_UNITS: usize = 16;

// The six imports the loader resolves to its file hooks in every boot. They are declared here,
// not in `imports.rs`, so only the `overlay-fixture` artifact carries them.
#[link(name = "KERNELBASE", kind = "raw-dylib")]
unsafe extern "system" {
    // source: public Win32 docs, CreateFileW (learn.microsoft.com)
    fn CreateFileW(
        name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security: *const c_void,
        disposition: u32,
        flags: u32,
        template: *mut c_void,
    ) -> *mut c_void;

    // source: public Win32 docs, ReadFile (learn.microsoft.com); the synchronous form.
    fn ReadFile(
        handle: *mut c_void,
        buffer: *mut u8,
        length: u32,
        count: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;

    // source: public Win32 docs, WriteFile (learn.microsoft.com); the synchronous form.
    fn WriteFile(
        handle: *mut c_void,
        buffer: *const u8,
        length: u32,
        count: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;

    // source: public Win32 docs, CloseHandle (learn.microsoft.com)
    fn CloseHandle(handle: *mut c_void) -> i32;

    // source: public Win32 docs, DeleteFileW (learn.microsoft.com)
    fn DeleteFileW(name: *const u16) -> i32;

    // source: public Win32 docs, GetLastError (learn.microsoft.com)
    fn GetLastError() -> u32;
}

/// Runs the mode this title argument selects, or `None` when no file-hook mode is named.
pub(crate) fn selected_mode() -> Option<u32> {
    if mode_is(WRITE_MODE) {
        Some(write_run())
    } else if mode_is(REOPEN_MODE) {
        Some(reopen_run())
    } else if mode_is(READ_ONLY_MODE) {
        Some(read_only_run())
    } else {
        None
    }
}

/// The first run: every base read, copy-up, create and whiteout the overlay contract supports.
fn write_run() -> u32 {
    if !read_expect(b"untouched.dat", b"READ") {
        return READ_UNTOUCHED_BROKEN;
    }
    if !update_input() {
        return UPDATE_INPUT_BROKEN;
    }
    if !create_new() {
        return CREATE_NEW_BROKEN;
    }
    let retire = wide(b"retire.dat");
    if !delete(&retire) {
        return DELETE_RETIRE_BROKEN;
    }
    // The read tuple is supported; the same call with share mode zero is not, and must be refused
    // before any core state is touched. Its own last error is the proof it was the hook's refusal.
    let input = wide(b"input.dat");
    let handle = open(&input, GENERIC_READ, 0, OPEN_EXISTING);
    let tuple_error = last_error();
    if !invalid(handle) {
        close(handle);
        return UNSUPPORTED_TUPLE_ACCEPTED;
    }
    if tuple_error != ERROR_NOT_SUPPORTED {
        return UNSUPPORTED_TUPLE_ACCEPTED;
    }
    // A traversal name is refused by the translator before the core's path parser sees it.
    let escape = wide(b"..\\escape.dat");
    let handle = open(&escape, GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING);
    let path_error = last_error();
    if !invalid(handle) {
        close(handle);
        return REJECTED_PATH_ACCEPTED;
    }
    if path_error != ERROR_PATH_NOT_FOUND {
        return REJECTED_PATH_ACCEPTED;
    }
    EXIT_CODE
}

/// The second run: the same profile reopens with the first run's writes and whiteout visible.
fn reopen_run() -> u32 {
    if !read_expect(b"input.dat", b"XYCD") {
        return REOPEN_INPUT_BROKEN;
    }
    if !read_expect(b"untouched.dat", b"READ") {
        return REOPEN_UNTOUCHED_BROKEN;
    }
    if !read_expect(b"new.dat", b"NEW") {
        return REOPEN_NEW_BROKEN;
    }
    let retire = wide(b"retire.dat");
    let handle = open(&retire, GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING);
    let error = last_error();
    if !invalid(handle) {
        close(handle);
        return RETIRE_NOT_WHITEOUTED;
    }
    if error != ERROR_FILE_NOT_FOUND {
        return RETIRE_NOT_WHITEOUTED;
    }
    EXIT_CODE
}

/// The read-only run: native reads under both spellings, and every write-class call refused.
fn read_only_run() -> u32 {
    if !read_expect(b"untouched.dat", b"READ") {
        return READ_ONLY_UNTOUCHED_BROKEN;
    }
    if !read_expect(b"G:\\untouched.dat", b"READ") {
        return READ_ONLY_CONSOLE_DRIVE_BROKEN;
    }
    // Both existing-file write tuples are refused before the filesystem sees them; no handle opens.
    let input = wide(b"input.dat");
    if !refused(&input, GENERIC_WRITE, 0, OPEN_EXISTING) {
        return READ_ONLY_WRITE_OPEN_ACCEPTED;
    }
    if !refused(&input, GENERIC_READ | GENERIC_WRITE, 0, OPEN_EXISTING) {
        return READ_ONLY_WRITE_OPEN_ACCEPTED;
    }
    let created = wide(b"new.dat");
    if !refused(&created, GENERIC_READ | GENERIC_WRITE, 0, CREATE_NEW) {
        return READ_ONLY_CREATE_NEW_ACCEPTED;
    }
    let retire = wide(b"retire.dat");
    let deleted = delete(&retire);
    let delete_error = last_error();
    if deleted || delete_error != ERROR_ACCESS_DENIED {
        return READ_ONLY_DELETE_ACCEPTED;
    }
    // The translator refuses a traversal name before the read-only open can see it.
    let escape = wide(b"..\\escape.dat");
    let handle = open(&escape, GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING);
    let path_error = last_error();
    if !invalid(handle) {
        close(handle);
        return READ_ONLY_ESCAPE_ACCEPTED;
    }
    if path_error != ERROR_PATH_NOT_FOUND {
        return READ_ONLY_ESCAPE_ACCEPTED;
    }
    EXIT_CODE
}

/// Runs one write-class open that must fail with `INVALID_HANDLE_VALUE` and `ERROR_ACCESS_DENIED`.
fn refused(name: &[u16], access: u32, share: u32, disposition: u32) -> bool {
    let handle = open(name, access, share, disposition);
    let error = last_error();
    if !invalid(handle) {
        close(handle);
        return false;
    }
    error == ERROR_ACCESS_DENIED
}

/// Opens `input.dat` for update and writes `XY` at offset zero, so the copy-up reads back `XYCD`.
fn update_input() -> bool {
    let input = wide(b"input.dat");
    let handle = open(&input, GENERIC_READ | GENERIC_WRITE, 0, OPEN_EXISTING);
    if invalid(handle) {
        return false;
    }
    let wrote = write_all(handle, b"XY");
    wrote && close(handle)
}

/// Creates `new.dat` with `NEW` through the one supported create-new tuple.
fn create_new() -> bool {
    let name = wide(b"new.dat");
    let handle = open(&name, GENERIC_READ | GENERIC_WRITE, 0, CREATE_NEW);
    if invalid(handle) {
        return false;
    }
    let wrote = write_all(handle, b"NEW");
    wrote && close(handle)
}

/// Opens `name` with the supported read tuple, reads it completely, closes it and compares the bytes.
fn read_expect(name: &[u8], expected: &[u8]) -> bool {
    if expected.len() > READ_UNITS {
        return false;
    }
    let units = wide(name);
    let handle = open(&units, GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING);
    if invalid(handle) {
        return false;
    }
    let mut buffer = [0u8; READ_UNITS];
    let read = read_into(handle, &mut buffer);
    let closed = close(handle);
    closed && read == Some(expected.len()) && &buffer[..expected.len()] == expected
}

/// A title-relative name as a NUL-terminated UTF-16 buffer on the stack. Every name this workload uses is far shorter
/// than the buffer, so the copy always ends with its terminator.
fn wide(name: &[u8]) -> [u16; NAME_UNITS] {
    let mut units = [0u16; NAME_UNITS];
    let mut index = 0usize;
    while index < name.len() && index + 1 < NAME_UNITS {
        units[index] = u16::from(name[index]);
        index += 1;
    }
    units
}

/// True when a `CreateFileW` result is `INVALID_HANDLE_VALUE`, the all-ones handle.
fn invalid(handle: *mut c_void) -> bool {
    handle as isize == -1
}

/// `CreateFileW` with a null security and template argument and `FILE_ATTRIBUTE_NORMAL` flags.
fn open(name: &[u16], access: u32, share: u32, disposition: u32) -> *mut c_void {
    // SAFETY: `name` is a NUL-terminated UTF-16 buffer that outlives this call; the security and template arguments
    // are null, which the hook requires, and the remaining arguments are scalars.
    unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            share,
            null(),
            disposition,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    }
}

/// One synchronous `ReadFile`, returning the byte count or `None` on failure.
fn read_into(handle: *mut c_void, buffer: &mut [u8]) -> Option<usize> {
    let mut count = 0u32;
    let length = u32::try_from(buffer.len()).ok()?;
    // SAFETY: `buffer` is a live writable slice of `length` bytes, `count` is a live local, the `OVERLAPPED` argument
    // is null (the only supported shape), and `handle` is a registered handle this workload still holds open.
    let ok = unsafe { ReadFile(handle, buffer.as_mut_ptr(), length, &mut count, null_mut()) };
    (ok != 0).then_some(count as usize)
}

/// One synchronous `WriteFile` with the whole slice, true only when every byte was written.
fn write_all(handle: *mut c_void, bytes: &[u8]) -> bool {
    let mut count = 0u32;
    let Ok(length) = u32::try_from(bytes.len()) else {
        return false;
    };
    // SAFETY: `bytes` is a live readable slice of `length` bytes, `count` is a live local, the `OVERLAPPED` argument
    // is null, and `handle` is a registered handle this workload still holds open for writing.
    let ok = unsafe { WriteFile(handle, bytes.as_ptr(), length, &mut count, null_mut()) };
    ok != 0 && count as usize == bytes.len()
}

/// Closes a handle this workload opened; a `CloseHandle` on a registered handle releases it.
fn close(handle: *mut c_void) -> bool {
    // SAFETY: `handle` came from this workload's `CreateFileW` and is closed exactly once; no other call may use it
    // after this returns.
    unsafe { CloseHandle(handle) != 0 }
}

/// `DeleteFileW` on a title-relative name; only the overlay publishes a whiteout.
fn delete(name: &[u16]) -> bool {
    // SAFETY: `name` is a NUL-terminated UTF-16 buffer that outlives this call.
    unsafe { DeleteFileW(name.as_ptr()) != 0 }
}

/// The calling thread's last error, which the hook sets immediately before it returns a failure.
fn last_error() -> u32 {
    // SAFETY: `GetLastError` takes no pointer argument and reads only the calling thread's error code.
    unsafe { GetLastError() }
}
