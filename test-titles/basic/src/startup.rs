//! The opt-in startup-imports workload: one mode that drives the MSVC runtime's initializer walk and a counted
//! registration through the mapped import table.
//!
//! Compiled only with the `startup-fixture` feature and built by `cargo xtask gen-test-title` into
//! `target/test-titles/startup`, so the baseline, overlay and graphics artifacts keep their import tables.
//!
//! `--emax-mode=startup-entry` walks a project-owned one-entry initializer table with the real
//! `api-ms-win-crt-runtime-l1-1-0` `_initterm_e` export (a required passthrough to `ucrtbase.dll`) and registers one
//! callback through the counted `_crt_atexit` stub. It returns `0x45` only when the initializer ran and the
//! registration returned zero.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::{EXIT_CODE, mode_is};

// The exact runtime contract from the startup roster. `_initterm_e` walks the caller's table and returns the first
// non-zero initializer result; `_crt_atexit` registers a callback and returns zero. Both are `__cdecl`; on x64 that is
// the same convention as `system`.
#[link(name = "api-ms-win-crt-runtime-l1-1-0", kind = "raw-dylib")]
unsafe extern "C" {
    // source: Microsoft Learn, _initterm, _initterm_e; _PIFV is `int (__cdecl *)(void)`.
    fn _initterm_e(first: *const Option<Initializer>, last: *const Option<Initializer>) -> i32;

    // source: Microsoft Learn, _crt_atexit; _PVFV is `void (__cdecl *)(void)`.
    fn _crt_atexit(callback: Option<Callback>) -> i32;
}

/// `_PIFV`: an initializer the runtime walk calls with no arguments and reads an `int` result from.
type Initializer = unsafe extern "C" fn() -> i32;
/// `_PVFV`: a callback the registration stub records and never calls while `exit` traps.
type Callback = unsafe extern "C" fn();

/// The mode this feature adds.
const STARTUP_MODE: &[u8] = b"--emax-mode=startup-entry";
/// The initializer's marker, read after the runtime walk returns.
static INITIALIZER_RAN: AtomicU32 = AtomicU32::new(0);
/// The initializer did not run, or `_initterm_e` reported a failure.
const INITIALIZER_NOT_RUN: u32 = 0x66;
/// The counted registration stub did not return zero.
const REGISTRATION_BROKEN: u32 = 0x67;

/// Runs the startup mode when the title argument names it.
pub(crate) fn selected_mode() -> Option<u32> {
    mode_is(STARTUP_MODE).then(startup_run)
}

/// One runtime initializer walk over a project-owned one-entry table, then one counted registration.
fn startup_run() -> u32 {
    let table: [Option<Initializer>; 1] = [Some(initializer)];
    // SAFETY: `table` is a live one-entry array in this frame. `_initterm_e` is the real UCRT export the loader bound
    // through this image's mapped IAT, and it reads exactly the half-open range `[first, last)`.
    let walked = unsafe { _initterm_e(table.as_ptr(), table.as_ptr().add(1)) };
    // SAFETY: `callback` is an ordinary function in this image with the documented `void(void)` shape. The loader
    // binds `_crt_atexit` to its counted stub, which records the call and returns zero without calling the pointer.
    let registered = unsafe { _crt_atexit(Some(callback)) };
    if walked != 0 || INITIALIZER_RAN.load(Ordering::SeqCst) != 1 {
        return INITIALIZER_NOT_RUN;
    }
    if registered != 0 {
        return REGISTRATION_BROKEN;
    }
    EXIT_CODE
}

/// The project-owned initializer: mark that the runtime walk reached it, then report success.
unsafe extern "C" fn initializer() -> i32 {
    INITIALIZER_RAN.store(1, Ordering::SeqCst);
    0
}

/// The harmless callback the counted registration records; nothing ever calls it while `exit` traps.
unsafe extern "C" fn callback() {}
