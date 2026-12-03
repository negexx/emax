//! Synthetic console-shaped test title. It cannot run on a PC: its imports name
//! console libraries. It exists so the parser, `inspect` and the loader have a real
//! image to chew on without any game data.
//!
//! Without arguments (or with `--emax-mode=happy`) `start` runs the full happy path: it checks the loading thread's
//! TLS block (template then zero fill), creates a worker whose TLS block it checks the same way, calls the delay-load
//! import the generator patched into the image, and — when the launcher test passes `--emax-cwd=<path>` — compares that
//! path with the process's working directory. It returns `0x45` only when every check passed, and a distinct code
//! naming the failing check otherwise.
//!
//! Other modes, selected by a title argument the launcher passes after `--`:
//!
//! - `--emax-mode=stub1` / `--emax-mode=stub100k`: the same path, with the delay stub called exactly 1 or 100,000
//!   times, so the report's count is deterministic traffic rather than manifest growth.
//! - `--emax-mode=trap-entry`: the entry point calls ordinal 2, which has no rule, so the loader's trap thunk ends the
//!   process with the unresolved-import status.
//! - `--emax-mode=trap-attach`: the TLS callback calls ordinal 3 on the worker's forwarded thread attach. The callback
//!   also calls the delay stub on `DLL_PROCESS_DETACH`, so a report with a zero count there proves the fatal path ran
//!   no process detach.
//! - `--emax-mode=detach-probe`: the happy path with the same `DLL_PROCESS_DETACH` call armed. It is the positive
//!   control: a normal exit's report counts the extra call, so the trap-attach zero cannot pass vacuously.
//! - `--emax-mode=hang`: sleep in one-second steps for a bounded minute; the launcher's deadline ends it first.
//! - `--emax-mode=tls-loading-template|tls-loading-zero|tls-worker-template|tls-worker-zero`: negative controls that
//!   poison the calling thread's own block first, so each TLS check must report its documented non-`0x45` code.
//! - `--emax-mode=guard-marker`: call the delay stub from the process-attach callback. A run whose report has no stub
//!   call proves the host never ran a title callback.
//!
//! When the image carries a load config directory (the `cargo xtask gen-test-title` guarded artifacts), `guard::probe`
//! runs first and checks the rebased guard metadata; the plain control has no directory, so its path is unchanged.
//!
//! Built with the `overlay-fixture` feature — `cargo xtask gen-test-title` writes that variant to
//! `target/test-titles/overlay` — the title also declares the six `KERNELBASE` file imports and adds two modes:
//!
//! - `--emax-mode=overlay-write`: read `untouched.dat`, update `input.dat` through its copy-up, create `new.dat`,
//!   delete `retire.dat`, and prove an unsupported open tuple and a traversal name are refused.
//! - `--emax-mode=overlay-reopen`: check the updated `XYCD`, the untouched `READ`, the created `NEW` and the retired
//!   name's `ERROR_FILE_NOT_FOUND`. Both modes return `0x45` only after every stage passed.
//!
//! Built with the `graphics-fixture` feature — `cargo xtask gen-test-title` writes that variant to
//! `target/test-titles/graphics` — the title declares the two `d3d12_xs` graphics imports and adds:
//!
//! - `--emax-mode=graphics-entry`: call `D3D12XboxCreateDevice` once through the loader's returning stub and return
//!   `0x55` only when the refusal HRESULT and the output-slot canary match.
//! - `--emax-mode=graphics-unknown`: call the intentionally unbound `EmaxSyntheticUnknownGraphicsImport`, so the
//!   loader's trap ends the process instead of this mode returning `0x58`.
//!
//! Built with the `startup-fixture` feature — `cargo xtask gen-test-title` writes that variant to
//! `target/test-titles/startup` — the title declares the two `api-ms-win-crt-runtime-l1-1-0` startup imports and adds:
//!
//! - `--emax-mode=startup-entry`: walk a project-owned one-entry initializer table with the real `_initterm_e`
//!   passthrough and register one callback through the counted `_crt_atexit` stub; return `0x45` only when both
//!   succeeded.
//!
//! Built with the `runtime-fixture` feature — `cargo xtask gen-test-title` writes that variant to
//! `target/test-titles/runtime` — the title declares the three `api-ms-win-crt-runtime-l1-1-0` argv imports and adds:
//!
//! - `--emax-mode=argv`: configure the process's narrow argv and require it to hold the title's own arguments —
//!   `argc == 2`, this image's path as `argv[0]`, and the mode token as `argv[1]`; return `0x45` only when all
//!   three checks passed.
#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(feature = "graphics-fixture")]
mod graphics;
mod guard;
mod imports;
#[cfg(feature = "overlay-fixture")]
mod overlay;
#[cfg(feature = "runtime-fixture")]
mod runtime;
#[cfg(feature = "startup-fixture")]
mod startup;
mod tls;

use core::hint::black_box;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use tls::TlsCheck;

const MEM_COMMIT_RESERVE: u32 = 0x3000;
const PAGE_READWRITE: u32 = 0x04;
/// `INFINITE` (public Win32 docs): wait until the object is signalled.
const INFINITE: u32 = 0xFFFF_FFFF;
/// `DLL_PROCESS_ATTACH` (`winnt.h`): the title's own process attach, called by the loader before entry.
pub const DLL_PROCESS_ATTACH: u32 = 1;
/// `DLL_THREAD_ATTACH` (`winnt.h`): a thread attach, which the host's TLS callback forwards to the title.
pub const DLL_THREAD_ATTACH: u32 = 2;
/// `DLL_PROCESS_DETACH` (`winnt.h`): the process-detach notification the loader sends when the entry point returns.
pub const DLL_PROCESS_DETACH: u32 = 0;

/// The happy-path exit code.
pub(crate) const EXIT_CODE: u32 = 0x45;
/// The worker did not see the template (`test-titles/basic`'s documented code).
const TLS_BROKEN: u32 = 0x46;
/// The loading thread did not see the template, or had no block at all.
const LOADING_TLS_BROKEN: u32 = 0x47;
/// The loading thread's zero-filled tail was not zero.
const LOADING_TLS_ZERO_FILL: u32 = 0x48;
/// The worker's zero-filled tail was not zero.
const WORKER_TLS_ZERO_FILL: u32 = 0x49;
/// The process's working directory was not the scratch directory the launcher named.
const CWD_BROKEN: u32 = 0x4B;
/// `GetCurrentDirectoryW` failed or did not fit the fixture's buffer.
const CWD_QUERY_FAILED: u32 = 0x50;
/// The delay-load import was not bound, or returned the wrong value.
const DELAY_STUB_BROKEN: u32 = 0x4C;
/// `CreateThread` returned no thread handle.
const THREAD_BROKEN: u32 = 0x4D;
/// The trap mode returned from its call, so the import was not a trap.
const TRAP_NOT_TAKEN: u32 = 0x4E;
/// A trap-attach run's worker returned, so no thread attach reached the title's callback.
const ATTACH_NOT_FORWARDED: u32 = 0x4F;
/// The value the delay-load import's stub returns (`emax-hle`'s rule for it).
const DELAY_STUB_RETURN: u32 = 0x7B;
/// The unpatched value of [`DELAY_IAT_RVA`]. `cargo xtask gen-test-title` replaces it with the delay IAT slot's RVA;
/// a run that still sees this value has an unpatched image and cannot make the call.
const DELAY_IAT_SENTINEL: u64 = 0xE3A5_11C7_9D2F_468B;

/// The title arguments that select a mode. Each must appear after the host's own `--` separator.
pub const TRAP_ATTACH_MODE: &[u8] = b"--emax-mode=trap-attach";
/// The detach-probe mode: the happy path with the TLS callback's `DLL_PROCESS_DETACH` call armed.
const DETACH_PROBE_MODE: &[u8] = b"--emax-mode=detach-probe";
const TRAP_ENTRY_MODE: &[u8] = b"--emax-mode=trap-entry";
const HANG_MODE: &[u8] = b"--emax-mode=hang";
const STUB_ONE_MODE: &[u8] = b"--emax-mode=stub1";
const STUB_100K_MODE: &[u8] = b"--emax-mode=stub100k";
/// Negative controls for the two TLS checks: poison the calling thread's own block, then let the check report it. The
/// injected byte is the same value a loader bug would produce, so each mode proves its check runs.
const TLS_LOADING_TEMPLATE_MODE: &[u8] = b"--emax-mode=tls-loading-template";
const TLS_LOADING_ZERO_MODE: &[u8] = b"--emax-mode=tls-loading-zero";
const TLS_WORKER_TEMPLATE_MODE: &[u8] = b"--emax-mode=tls-worker-template";
const TLS_WORKER_ZERO_MODE: &[u8] = b"--emax-mode=tls-worker-zero";
/// The pre-entry-refusal control: call the delay stub from the process-attach callback. The call is counted in the
/// report, so an empty count proves the host ran no title callback.
pub(crate) const GUARD_MARKER_MODE: &[u8] = b"--emax-mode=guard-marker";
/// The byte a TLS poison mode writes; not the template's first byte and not zero.
const TLS_POISON: u8 = 0xAA;
/// The command-line value the launcher test passes; absent from the CLI's own runs.
const EXPECT_CWD: &[u8] = b"--emax-cwd=";

/// The title's mapped base, which its process-attach TLS callback receives as the module handle. The delay IAT's
/// slot is addressed as `base + DELAY_IAT_RVA`.
static TITLE_BASE: AtomicUsize = AtomicUsize::new(0);
/// The delay IAT slot's RVA, patched into the image by `cargo xtask gen-test-title`. It carries a sentinel rather
/// than sharing an RVA constant with the generator, so the two cannot silently disagree about the image layout.
/// `#[used]` keeps it in `.data` and the volatile read keeps the compiler from folding the initial value in: the
/// generator rewrites the file, which no compiler can see.
#[used]
static mut DELAY_IAT_RVA: u64 = DELAY_IAT_SENTINEL;
/// What the worker found in its TLS block, as a [`TlsCheck`] discriminant: 3 = checked and correct.
static TLS_CHECK: AtomicU32 = AtomicU32::new(TlsCheck::Missing as u32);

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

// A no-CRT title links no `libcmt`, but the prebuilt `core` object still names the compiler's memory intrinsics and
// MSVC's floating-point marker. These are the minimal definitions a CRT would supply; they are ordinary code in the
// title's own image and are never exported.

/// The memory copy the compiler emits for slice moves.
///
/// # Safety
/// `destination` must be writable and `source` readable for `length` bytes, and the two ranges must not overlap.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcpy(
    destination: *mut core::ffi::c_void,
    source: *const core::ffi::c_void,
    length: usize,
) -> *mut core::ffi::c_void {
    let destination = destination.cast::<u8>();
    let source = source.cast::<u8>();
    let mut index = 0usize;
    while index < length {
        // SAFETY: the caller guarantees both ranges are valid for `length` bytes and do not overlap.
        unsafe { *destination.add(index) = *source.add(index) };
        index += 1;
    }
    destination.cast()
}

/// The memory fill the compiler emits for slice initialisation.
///
/// # Safety
/// `destination` must be writable for `length` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memset(
    destination: *mut core::ffi::c_void,
    value: i32,
    length: usize,
) -> *mut core::ffi::c_void {
    let destination = destination.cast::<u8>();
    let mut index = 0usize;
    while index < length {
        // SAFETY: the caller guarantees the range is writable for `length` bytes.
        unsafe { *destination.add(index) = value as u8 };
        index += 1;
    }
    destination.cast()
}

/// The byte comparison the compiler emits for slice equality.
///
/// # Safety
/// `first` and `second` must be readable for `length` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcmp(
    first: *const core::ffi::c_void,
    second: *const core::ffi::c_void,
    length: usize,
) -> i32 {
    let first = first.cast::<u8>();
    let second = second.cast::<u8>();
    let mut index = 0usize;
    while index < length {
        // SAFETY: the caller guarantees both ranges are readable for `length` bytes.
        let (left, right) = unsafe { (*first.add(index), *second.add(index)) };
        if left != right {
            return i32::from(left) - i32::from(right);
        }
        index += 1;
    }
    0
}

/// The wide-string length the compiler emits when it folds [`command_line`]'s scan. The title links no CRT, so the
/// no-CRT image must supply the symbol it calls.
///
/// # Safety
/// `text` must point at a NUL-terminated UTF-16 string readable for its whole length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wcslen(text: *const u16) -> usize {
    let mut length = 0usize;
    // A volatile read keeps the compiler from recognising this loop as `wcslen` and calling it recursively.
    while unsafe { core::ptr::read_volatile(text.add(length)) } != 0 {
        length += 1;
    }
    length
}

/// MSVC's marker that the image uses floating point; `compiler_builtins` references it even when this title never
/// computes with floats, and a real no-CRT image defines it for the same reason.
#[unsafe(no_mangle)]
#[used]
pub static _fltused: i32 = 0;

/// The C++ exception personality the prebuilt `core` object names. This title is `panic = "abort"` and links no CRT,
/// so no C++ exception can reach it; the symbol exists only to satisfy the link.
#[unsafe(no_mangle)]
pub extern "system" fn __CxxFrameHandler3() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Remembers the base the loader mapped the title at, from the process-attach callback's module handle.
pub fn remember_title_base(module: *mut core::ffi::c_void) {
    TITLE_BASE.store(module as usize, Ordering::Release);
}

/// The base the process-attach callback recorded, or zero when it has not run.
pub(crate) fn title_base() -> usize {
    TITLE_BASE.load(Ordering::Acquire)
}

/// The process's command line as UTF-16, without its NUL.
pub(crate) fn command_line() -> &'static [u16] {
    // SAFETY: `GetCommandLineW` returns the process's own NUL-terminated command line, valid for the process lifetime
    // and never written; walking to its NUL and borrowing the preceding units stays inside that string.
    unsafe {
        let start = imports::GetCommandLineW().cast_const();
        if start.is_null() {
            return &[];
        }
        let mut len = 0usize;
        while *start.add(len) != 0 {
            len += 1;
        }
        core::slice::from_raw_parts(start, len)
    }
}

/// True when `needle` starts exactly at `at` in `haystack`.
pub(crate) fn matches_at(haystack: &[u16], at: usize, needle: &[u8]) -> bool {
    if at + needle.len() > haystack.len() {
        return false;
    }
    let mut index = 0usize;
    while index < needle.len() {
        if haystack[at + index] != u16::from(needle[index]) {
            return false;
        }
        index += 1;
    }
    true
}

/// True when `needle` occurs in `haystack`.
fn contains(haystack: &[u16], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let mut at = 0usize;
    while at + needle.len() <= haystack.len() {
        if matches_at(haystack, at, needle) {
            return true;
        }
        at += 1;
    }
    false
}

/// The position of the host's ` -- ` separator, when it occurs.
fn separator_at(line: &[u16]) -> Option<usize> {
    const SEPARATOR: &[u8] = b" -- ";
    let mut at = 0usize;
    while at + SEPARATOR.len() <= line.len() {
        if matches_at(line, at, SEPARATOR) {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// True when a title argument appears after the host's `--` separator, which is where the launcher puts every title
/// argument. The marker is never part of the host's own path or configuration, so finding it there is what proves
/// the argument crossed as a title argument.
pub(crate) fn mode_is(mode: &[u8]) -> bool {
    let line = command_line();
    let Some(at) = separator_at(line) else {
        return false;
    };
    contains(&line[at + b" -- ".len()..], mode)
}

/// True when the TLS callback's `DLL_PROCESS_DETACH` branch calls the delay stub: the trap-attach run must never reach
/// it (a fatal trap ends the process without detach), and the detach-probe run is its positive control.
pub(crate) fn detach_probe_armed() -> bool {
    mode_is(TRAP_ATTACH_MODE) || mode_is(DETACH_PROBE_MODE)
}

/// Copies one UTF-16 unit into `out` at `len`, or returns `false` when the buffer is full.
fn push_unit(out: &mut [u16], len: &mut usize, unit: u16) -> bool {
    if *len == out.len() {
        return false;
    }
    out[*len] = unit;
    *len += 1;
    true
}

/// Copies the next Win32 command-line argument from `line` starting at `*at` into `out`, following the same quoting
/// rules `emax_launcher::spawn::quote_command_line` writes: whitespace separates arguments, a double quote toggles
/// quoting, a run of `2n` backslashes before a quote becomes `n` backslashes and toggles the quote, and `2n+1` becomes
/// `n` backslashes followed by a literal quote. Returns the argument's length, or `None` at the end of the line or
/// when the argument does not fit `out`.
pub(crate) fn next_argument(line: &[u16], at: &mut usize, out: &mut [u16]) -> Option<usize> {
    let space = u16::from(b' ');
    let tab = u16::from(b'\t');
    let quote = u16::from(b'"');
    let backslash = u16::from(b'\\');
    while *at < line.len() && (line[*at] == space || line[*at] == tab) {
        *at += 1;
    }
    if *at == line.len() {
        return None;
    }
    let mut len = 0usize;
    let mut quoted = false;
    let mut pending_backslashes = 0usize;
    while *at < line.len() {
        let unit = line[*at];
        if quoted {
            if unit == backslash {
                pending_backslashes += 1;
                *at += 1;
                continue;
            }
            if unit == quote {
                while pending_backslashes >= 2 {
                    if !push_unit(out, &mut len, backslash) {
                        return None;
                    }
                    pending_backslashes -= 2;
                }
                if pending_backslashes == 1 {
                    if !push_unit(out, &mut len, quote) {
                        return None;
                    }
                } else {
                    quoted = false;
                }
                pending_backslashes = 0;
                *at += 1;
                continue;
            }
            while pending_backslashes > 0 {
                if !push_unit(out, &mut len, backslash) {
                    return None;
                }
                pending_backslashes -= 1;
            }
            if !push_unit(out, &mut len, unit) {
                return None;
            }
            *at += 1;
        } else {
            if unit == space || unit == tab {
                break;
            }
            if unit == quote {
                quoted = true;
                *at += 1;
                continue;
            }
            if !push_unit(out, &mut len, unit) {
                return None;
            }
            *at += 1;
        }
    }
    while pending_backslashes > 0 {
        if !push_unit(out, &mut len, backslash) {
            return None;
        }
        pending_backslashes -= 1;
    }
    Some(len)
}

/// The value of the first `--emax-cwd=` argument among the title's own arguments, which follow the host's ` -- `
/// separator. The whole argument is tokenized, so a quoted path with spaces is returned without its quotes and with
/// the launcher's backslash escaping undone. `None` when the argument is absent, comes before the separator, or does
/// not fit `out`.
fn cwd_argument(out: &mut [u16]) -> Option<usize> {
    let line = command_line();
    let mut at = separator_at(line)? + b" -- ".len();
    let mut token = [0u16; 512];
    while let Some(len) = next_argument(line, &mut at, &mut token) {
        if len >= EXPECT_CWD.len() && matches_at(&token[..len], 0, EXPECT_CWD) {
            let value = &token[EXPECT_CWD.len()..len];
            if value.len() > out.len() {
                return None;
            }
            out[..value.len()].copy_from_slice(value);
            return Some(value.len());
        }
    }
    None
}

/// Drops the `\\?\` verbatim prefix `std::fs::canonicalize` puts on a Windows path, so the launcher's argument and
/// the process's own directory can be compared.
fn strip_verbatim(path: &[u16]) -> &[u16] {
    const PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    if path.len() >= PREFIX.len()
        && path[0] == PREFIX[0]
        && path[1] == PREFIX[1]
        && path[2] == PREFIX[2]
        && path[3] == PREFIX[3]
    {
        &path[PREFIX.len()..]
    } else {
        path
    }
}

/// True when the process's working directory is `expected`, ignoring ASCII case and a verbatim prefix on either side.
/// A failed query returns [`CWD_QUERY_FAILED`]; any difference is [`CWD_BROKEN`].
fn cwd_check(expected: &[u16]) -> Option<u32> {
    let mut buffer = [0u16; 512];
    // SAFETY: `buffer` is a writable array of `buffer.len()` UTF-16 units. `GetCurrentDirectoryW` writes at most that
    // many units and returns the characters written, or the buffer size required when it did not fit.
    let written =
        unsafe { imports::GetCurrentDirectoryW(buffer.len() as u32, buffer.as_mut_ptr()) };
    if written == 0 || written as usize >= buffer.len() {
        return Some(CWD_QUERY_FAILED);
    }
    let actual = strip_verbatim(&buffer[..written as usize]);
    let expected = strip_verbatim(expected);
    if actual.len() != expected.len() {
        return Some(CWD_BROKEN);
    }
    let mut index = 0usize;
    while index < actual.len() {
        if upper_ascii(actual[index]) != upper_ascii(expected[index]) {
            return Some(CWD_BROKEN);
        }
        index += 1;
    }
    None
}

/// ASCII upper case of one UTF-16 unit, so two spellings of the same path compare equal.
fn upper_ascii(unit: u16) -> u16 {
    if unit >= u16::from(b'a') && unit <= u16::from(b'z') {
        unit - 32
    } else {
        unit
    }
}

/// Calls the delay-load import through the address-table slot the generator patched into the image. The TLS callback
/// calls it too, on `DLL_PROCESS_DETACH`, in the modes [`detach_probe_armed`] selects.
pub(crate) fn call_delay_import() -> bool {
    // SAFETY: `DELAY_IAT_RVA` is this process's own static, live for the whole process; the generator patched the
    // file's initial value before this image was loaded, and no other code writes it. The volatile read is what keeps
    // the compiler from folding in the sentinel it can see.
    let rva = unsafe { core::ptr::read_volatile(&raw const DELAY_IAT_RVA) };
    let base = TITLE_BASE.load(Ordering::Acquire);
    // A small RVA inside the image, and a base the process-attach callback recorded. Anything else is an unpatched
    // image or a mode that ran before the callback, and is reported rather than dereferenced.
    if base == 0 || rva == DELAY_IAT_SENTINEL || rva >= 0x1000_0000 {
        return false;
    }
    let slot = (base.wrapping_add(rva as usize)) as *const usize;
    // SAFETY: the generator put the delay IAT at this RVA inside a mapped section, and the loader bound its slot
    // before entry. The 8-byte slot is inside the image's committed bytes.
    let target = unsafe { core::ptr::read(slot) };
    if target < 0x1_0000 {
        return false;
    }
    // SAFETY: the slot holds the address of this import's bound thunk, an `extern "system" fn() -> u32` that takes no
    // arguments and returns the rule's value; binding wrote it before the entry ran.
    let probe: unsafe extern "system" fn() -> u32 = unsafe { core::mem::transmute(target) };
    // SAFETY: as above: the thunk stays executable for the process's lifetime and returns a value.
    let value = unsafe { black_box(probe()) };
    value == DELAY_STUB_RETURN
}

/// A bounded hang: one second at a time for a minute. The launcher's deadline ends the run first; the cap keeps a
/// host whose launcher never returns from running forever.
fn hang() -> u32 {
    for _ in 0..60 {
        // SAFETY: `Sleep` only reads its interval and returns; no pointer or handle crosses.
        unsafe { imports::Sleep(1000) };
    }
    TRAP_NOT_TAKEN
}

/// The byte offset a TLS poison mode corrupts: the template's first byte, or the block's last zero-fill byte.
fn poison_offset(template: bool) -> usize {
    if template { 0 } else { tls::BLOCK_LEN - 1 }
}

unsafe extern "system" fn worker(parameter: *mut core::ffi::c_void) -> u32 {
    // The parameter is unused, but reading it keeps it a live input of this frame, which is what the
    // thread ABI passes.
    black_box(parameter);
    if mode_is(TLS_WORKER_TEMPLATE_MODE) || mode_is(TLS_WORKER_ZERO_MODE) {
        // SAFETY: the loader installed the carrier before `start` created this thread, so this thread's block exists
        // and belongs to it; the offset is below the block length.
        unsafe {
            tls::poison_current_thread(
                poison_offset(mode_is(TLS_WORKER_TEMPLATE_MODE)),
                TLS_POISON,
            );
        }
    }
    // SAFETY: the loader installed the carrier before `start` could create this thread, so the title's slot names a
    // block allocated from its template for this thread.
    let check = unsafe { tls::check_current_thread() };
    TLS_CHECK.store(check as u32, Ordering::SeqCst);
    0
}

#[unsafe(no_mangle)]
pub extern "system" fn start() -> u32 {
    // The guarded artifacts carry a load config directory; the plain control does not and skips this. A failing guard
    // check returns its own code before the happy path can mask it.
    if let Some(code) = guard::probe() {
        return code;
    }
    #[cfg(feature = "overlay-fixture")]
    if let Some(code) = overlay::selected_mode() {
        return code;
    }
    #[cfg(feature = "graphics-fixture")]
    if let Some(code) = graphics::selected_mode() {
        return code;
    }
    #[cfg(feature = "startup-fixture")]
    if let Some(code) = startup::selected_mode() {
        return code;
    }
    #[cfg(feature = "runtime-fixture")]
    if let Some(code) = runtime::selected_mode() {
        return code;
    }
    if mode_is(HANG_MODE) {
        return hang();
    }
    if mode_is(TRAP_ENTRY_MODE) {
        // SAFETY: the loader binds ordinal 2 to a trap thunk before entry, and that thunk ends the process with the
        // unresolved-import status instead of returning. Reaching the next line is impossible.
        unsafe {
            black_box(imports::synthetic_ordinal_2());
        }
        return TRAP_NOT_TAKEN;
    }

    if mode_is(TLS_LOADING_TEMPLATE_MODE) || mode_is(TLS_LOADING_ZERO_MODE) {
        // SAFETY: as above, the loading thread's block exists after install; the offset is below the block length.
        unsafe {
            tls::poison_current_thread(
                poison_offset(mode_is(TLS_LOADING_TEMPLATE_MODE)),
                TLS_POISON,
            );
        }
    }
    // SAFETY: the loader ran the title's install before its entry, so the calling (loading) thread has a block for
    // this title's own slot and the read belongs to the thread running it.
    match unsafe { tls::check_current_thread() } {
        TlsCheck::Ok => {}
        TlsCheck::ZeroFill => return LOADING_TLS_ZERO_FILL,
        TlsCheck::Template | TlsCheck::Missing => return LOADING_TLS_BROKEN,
    }

    let mut queue = null_mut();
    let mut audio = null_mut();
    // SAFETY: the declared signatures match the callees' ABIs and every pointer argument is null or points to a live
    // local. The imports only exist on a console, so nothing here runs on a PC.
    let thread = unsafe {
        black_box(imports::VirtualAlloc(
            null_mut(),
            0x1_0000,
            MEM_COMMIT_RESERVE,
            PAGE_READWRITE,
        ));
        let thread = imports::CreateThread(null_mut(), 0, Some(worker), null_mut(), 0, null_mut());
        // The attach trap runs on the new thread before this one can wait on it; a return here means the host's
        // TLS callback did not forward the attach to the title.
        if thread.is_null() {
            return THREAD_BROKEN;
        }
        black_box(imports::XGameRuntimeInitialize());
        black_box(imports::XTaskQueueCreate(0, 0, &mut queue));
        black_box(imports::XAudio2Create(&mut audio, 0, 1));
        let first = imports::synthetic_ordinal_1();
        black_box(imports::synthetic_ordinal_7(first));
        thread
    };

    if mode_is(TRAP_ATTACH_MODE) {
        // SAFETY: `thread` is the handle `CreateThread` just returned; waiting with INFINITE returns once the worker
        // (or the trap it took) has finished.
        unsafe {
            black_box(imports::WaitForSingleObject(thread, INFINITE));
        }
        return ATTACH_NOT_FORWARDED;
    }

    // The delay stub's calls are the deterministic traffic: exactly one in a happy run, exactly the count the mode
    // names otherwise. The manifest does not carry counts, so the two workloads share every startup byte.
    let hot = if mode_is(STUB_100K_MODE) {
        100_000
    } else if mode_is(STUB_ONE_MODE) {
        1
    } else {
        0
    };
    for _ in 0..hot.max(1) {
        if !call_delay_import() {
            return DELAY_STUB_BROKEN;
        }
    }

    // The launcher sets the process's working directory and passes the expected path as a title argument. A run that
    // carries the argument compares them; the launch-contract test supplies a deliberately wrong one as a negative
    // control, so this check can never silently pass because the argument was lost.
    let mut expected_cwd = [0u16; 512];
    if let Some(len) = cwd_argument(&mut expected_cwd)
        && let Some(failure) = cwd_check(&expected_cwd[..len])
    {
        return failure;
    }

    // SAFETY: `thread` is the handle `CreateThread` just returned; waiting on it with INFINITE returns once the
    // worker has returned, so the read below sees the worker's final value.
    unsafe {
        black_box(imports::WaitForSingleObject(thread, INFINITE));
    }
    match TLS_CHECK.load(Ordering::SeqCst) {
        value if value == TlsCheck::Ok as u32 => EXIT_CODE,
        value if value == TlsCheck::ZeroFill as u32 => WORKER_TLS_ZERO_FILL,
        _ => TLS_BROKEN,
    }
}
