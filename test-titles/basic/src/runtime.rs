//! The opt-in argv workload: one mode that drives the title-owned CRT argv through the mapped import table.
//!
//! Compiled only with the `runtime-fixture` feature and built by `cargo xtask gen-test-title` into
//! `target/test-titles/runtime`, so the baseline, overlay, graphics and startup artifacts keep their import tables.
//!
//! `--emax-mode=argv` configures the process's narrow argv and then checks that it holds the title's own arguments:
//! `argc == 2`, `argv[0]` is this image's path and `argv[1]` is the mode token itself. It returns `0x45` only when
//! every check passed, so a host-owned argv cannot pass vacuously.

use crate::{EXIT_CODE, mode_is};

// The three entry points the loader binds to `emax_hle::crt`: `_configure_narrow_argv` replaces the process's narrow
// argv with the title's and returns zero; the accessors return the addresses of the process-lifetime `argc` and
// `argv` cells. All are `__cdecl`; on x64 that is the same convention as `system`.
#[link(name = "api-ms-win-crt-runtime-l1-1-0", kind = "raw-dylib")]
unsafe extern "C" {
    // source: Microsoft Learn, _configure_narrow_argv; `_crt_argv_mode` values 0..2.
    fn _configure_narrow_argv(mode: i32) -> i32;

    // source: Microsoft Learn, __p___argc: the address of the CRT's `argc`.
    fn __p___argc() -> *mut i32;

    // source: Microsoft Learn, __p___argv: the address of the CRT's `argv`.
    fn __p___argv() -> *mut *mut *mut u8;
}

/// The mode this feature adds.
const ARGV_MODE: &[u8] = b"--emax-mode=argv";
/// The suffix `argv[0]` must carry: the generated artifact's own name, so the host executable cannot stand in.
const TITLE_EXE_SUFFIX: &[u8] = b"\\basic.exe";
/// The value `argv[1]` must carry.
const ARGV_ONE: &[u8] = b"--emax-mode=argv";
/// `argc` was not the title's own count.
const ARGC_BROKEN: u32 = 0x68;
/// `argv[0]` was not this image's path.
const ARGV_ZERO_BROKEN: u32 = 0x69;
/// `argv[1]` was not the mode token.
const ARGV_ONE_BROKEN: u32 = 0x6A;
/// `_configure_narrow_argv` returned a non-zero status.
const CONFIGURE_FAILED: u32 = 0x6B;

/// Runs the argv mode when the title argument names it.
pub(crate) fn selected_mode() -> Option<u32> {
    mode_is(ARGV_MODE).then(argv_run)
}

fn argv_run() -> u32 {
    // SAFETY: `_configure_narrow_argv` is the HLE entry point the loader bound through this image's mapped IAT. It
    // reads the process command line and the published title, writes only its own process-lifetime state, and returns
    // its status.
    if unsafe { _configure_narrow_argv(1) } != 0 {
        return CONFIGURE_FAILED;
    }
    // SAFETY: `__p___argc` returns the address of the HLE module's process-lifetime `argc` cell, which is never null.
    let argc = unsafe { *__p___argc() };
    if argc != 2 {
        return ARGC_BROKEN;
    }
    // SAFETY: `__p___argv` returns the address of the HLE module's process-lifetime `argv` cell, which is never null;
    // the configure above published a non-null, null-terminated array of `argc` strings.
    let argv = unsafe { *__p___argv() };
    // SAFETY: `argc == 2`, so both array slots are live; each is a NUL-terminated string the HLE module owns for the
    // process's lifetime.
    let argv_zero = unsafe { *argv };
    // SAFETY: as above: `argv[1]` is the other live slot.
    let argv_one = unsafe { *argv.add(1) };
    // SAFETY: as above: `argv[0]` is a live NUL-terminated string for the process's lifetime.
    if !unsafe { ends_with(argv_zero, TITLE_EXE_SUFFIX) } {
        return ARGV_ZERO_BROKEN;
    }
    // SAFETY: as above: `argv[1]` is a live NUL-terminated string for the process's lifetime.
    if !unsafe { equals(argv_one, ARGV_ONE) } {
        return ARGV_ONE_BROKEN;
    }
    EXIT_CODE
}

/// The byte length of the NUL-terminated narrow string `text`.
///
/// # Safety
/// `text` must point at a live NUL-terminated string readable for its whole length.
unsafe fn narrow_len(text: *const u8) -> usize {
    let mut len = 0usize;
    // SAFETY: the caller guarantees `text` is NUL-terminated, so the scan stops at or before its terminator. A
    // volatile read keeps the compiler from recognising this loop and calling `strlen`, which this no-CRT image does
    // not link.
    while unsafe { core::ptr::read_volatile(text.add(len)) } != 0 {
        len += 1;
    }
    len
}

/// True when the NUL-terminated narrow string `text` ends with `suffix`.
///
/// # Safety
/// `text` must point at a live NUL-terminated string readable for its whole length.
unsafe fn ends_with(text: *const u8, suffix: &[u8]) -> bool {
    // SAFETY: the caller guarantees `text` is a live NUL-terminated string.
    let len = unsafe { narrow_len(text) };
    if suffix.len() > len {
        return false;
    }
    let start = len - suffix.len();
    let mut index = 0usize;
    while index < suffix.len() {
        // SAFETY: `narrow_len` stopped at the string's terminator, so `start + index` is inside the first `len`
        // bytes and inside the same live string.
        let byte = unsafe { core::ptr::read_volatile(text.add(start + index)) };
        if byte != suffix[index] {
            return false;
        }
        index += 1;
    }
    true
}

/// True when the NUL-terminated narrow string `text` equals `expected`.
///
/// # Safety
/// `text` must point at a live NUL-terminated string readable for its whole length.
unsafe fn equals(text: *const u8, expected: &[u8]) -> bool {
    // SAFETY: the caller guarantees `text` is a live NUL-terminated string.
    if unsafe { narrow_len(text) } != expected.len() {
        return false;
    }
    let mut index = 0usize;
    while index < expected.len() {
        // SAFETY: the lengths are equal and `narrow_len` stopped at this string's terminator, so every index below
        // `expected.len()` is inside the same live string.
        let byte = unsafe { core::ptr::read_volatile(text.add(index)) };
        if byte != expected[index] {
            return false;
        }
        index += 1;
    }
    true
}
