//! A real static TLS directory on stable Rust: initialised template data with a zero-filled tail,
//! an index slot and one callback, found by the linker through the `_tls_used` symbol.
//!
//! The template lives in `.tls`, the callback table in `.CRT$XLB` and the directory
//! in `.rdata$T`, the same section names the MSVC CRT uses.

use core::ffi::c_void;

use crate::imports;

pub type TlsCallback = unsafe extern "system" fn(*mut c_void, u32, *mut c_void);

/// The template's length, so the worker reads exactly as many bytes as the title declared.
pub const TEMPLATE_LEN: usize = 16;
/// The zero-filled tail every thread's block carries after the template. The loader's carrier folds it into the
/// template it hands Windows, so a thread never sees stale bytes where this title's block should be zero.
pub const ZERO_FILL: u32 = 32;
/// The whole per-thread block: the template followed by its zero fill.
pub const BLOCK_LEN: usize = TEMPLATE_LEN + ZERO_FILL as usize;

const TEMPLATE: [u8; TEMPLATE_LEN] = *b"emax-tls-templ!!";

/// What the calling thread's TLS block holds.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsCheck {
    /// No block pointer was installed for this title's slot on this thread.
    Missing = 0,
    /// The template's bytes are not the title's.
    Template = 1,
    /// The template matched but the zero-filled tail held a non-zero byte.
    ZeroFill = 2,
    /// The template matched and the whole tail is zero.
    Ok = 3,
}

#[repr(C)]
pub struct TlsDirectory {
    start: *const u8,
    end: *const u8,
    index: *mut u32,
    callbacks: *const Option<TlsCallback>,
    zero_fill: u32,
    characteristics: u32,
}

// SAFETY: the directory is read-only data that only the loader reads; the raw
// pointers it holds are never dereferenced by Rust code.
unsafe impl Sync for TlsDirectory {}

#[unsafe(link_section = ".tls")]
#[used]
static TLS_TEMPLATE: [u8; TEMPLATE_LEN] = TEMPLATE;

#[used]
static mut TLS_INDEX: u32 = 0;

unsafe extern "system" fn on_thread_event(
    module: *mut c_void,
    reason: u32,
    _reserved: *mut c_void,
) {
    if reason == crate::DLL_PROCESS_ATTACH {
        crate::remember_title_base(module);
        if crate::mode_is(crate::GUARD_MARKER_MODE) {
            // The pre-entry-refusal control: the delay stub's call is counted in the report, so an empty count proves
            // the host ran no process-attach callback.
            let _ = crate::call_delay_import();
        }
    }
    if reason == crate::DLL_THREAD_ATTACH && crate::mode_is(crate::TRAP_ATTACH_MODE) {
        // SAFETY: the loader binds this import to a trap thunk before any callback can run, and the thunk ends the
        // process with the unresolved-import status instead of returning. Reaching the line below is impossible; the
        // value is discarded so the call is not optimised into nothing.
        unsafe {
            core::hint::black_box(imports::synthetic_ordinal_3());
        }
    }
    if reason == crate::DLL_PROCESS_DETACH && crate::detach_probe_armed() {
        // The loader sends this notification itself when the entry point returns, and never when a fatal trap or stub
        // panic wins the terminal word. The delay stub's counter is therefore the fixture's proof of which shutdown ran.
        let _ = crate::call_delay_import();
    }
}

// Pointing `AddressOfCallBacks` straight at a NULL-terminated array, without the
// `.CRT$XLA`/`.CRT$XLZ` bracket markers, is valid only because no CRT is linked.
#[unsafe(link_section = ".CRT$XLB")]
#[used]
static TLS_CALLBACKS: [Option<TlsCallback>; 2] = [Some(on_thread_event), None];

#[unsafe(no_mangle)]
#[unsafe(link_section = ".rdata$T")]
#[used]
static _tls_used: TlsDirectory = TlsDirectory {
    start: (&raw const TLS_TEMPLATE).cast::<u8>(),
    end: (&raw const TLS_TEMPLATE)
        .cast::<u8>()
        .wrapping_add(TEMPLATE_LEN),
    index: &raw mut TLS_INDEX,
    callbacks: (&raw const TLS_CALLBACKS).cast::<Option<TlsCallback>>(),
    zero_fill: ZERO_FILL,
    // Zero on purpose: link.exe fills in the alignment bits itself.
    characteristics: 0,
};

/// This title's static TLS slot, as the loader wrote it into the index its TLS directory names.
///
/// # Safety
/// Only meaningful once the loader has installed the carrier: before that the slot holds the
/// linker's zero, which indexes nothing.
pub unsafe fn index() -> u32 {
    // SAFETY: the caller upholds the condition above. `TLS_INDEX` is this process's own static; the loader writes it as
    // a plain `u32` through the address the directory reports, and a read of it takes a copy.
    unsafe { TLS_INDEX }
}

/// Reads `gs:[0x58]`, `TEB->ThreadLocalStoragePointer`.
///
/// # Safety
/// Any thread may call this: the TEB is mapped for the life of a user-mode thread, and the asm
/// reads one field of it and writes nothing but its output register.
pub unsafe fn thread_storage_pointer() -> *const *const u8 {
    let array: *const *const u8;
    // SAFETY: as the caller's: reading the calling thread's own TEB at its documented offset needs
    // nothing from the caller beyond running in user mode.
    unsafe {
        core::arch::asm!(
            "mov {}, qword ptr gs:[0x58]",
            out(reg) array,
            options(nostack, preserves_flags, readonly),
        )
    };
    array
}

/// Checks the calling thread's whole TLS block: the template, then its zero-filled tail.
///
/// # Safety
/// Only meaningful once the loader has installed the carrier and the thread has a block for this title's slot: before
/// that the slot holds zero, which indexes nothing. The block it reads is allocated by Windows from this title's
/// template, so `BLOCK_LEN` bytes at the block pointer are committed to this thread.
pub unsafe fn check_current_thread() -> TlsCheck {
    // SAFETY: the caller upholds the post-install condition above.
    let index = unsafe { index() };
    // SAFETY: as above: the TEB belongs to the calling thread and is mapped for its lifetime.
    let array = unsafe { thread_storage_pointer() };
    if array.is_null() {
        return TlsCheck::Missing;
    }
    // SAFETY: `array` holds one entry per TLS slot and `index` names this title's own slot, which the loader assigned
    // before this thread's block was allocated.
    let block = unsafe { *array.add(index as usize) };
    if block.is_null() {
        return TlsCheck::Missing;
    }
    // SAFETY: the loader allocated the thread's block for this title's template plus zero fill, so `BLOCK_LEN` bytes
    // are committed and belong to the calling thread.
    let bytes = unsafe { core::slice::from_raw_parts(block, BLOCK_LEN) };
    let mut index = 0usize;
    while index < TEMPLATE_LEN {
        if bytes[index] != TEMPLATE[index] {
            return TlsCheck::Template;
        }
        index += 1;
    }
    while index < BLOCK_LEN {
        if bytes[index] != 0 {
            return TlsCheck::ZeroFill;
        }
        index += 1;
    }
    TlsCheck::Ok
}

/// Writes one byte into the calling thread's own TLS block, so a test can prove [`check_current_thread`] notices a
/// template or tail that is not what the loader installed.
///
/// # Safety
/// Only meaningful after the loader installed the carrier. `offset` must be below [`BLOCK_LEN`], and the block is the
/// calling thread's own allocation, so writing it cannot affect another thread.
pub unsafe fn poison_current_thread(offset: usize, value: u8) {
    if offset >= BLOCK_LEN {
        return;
    }
    // SAFETY: the caller upholds the post-install condition above.
    let index = unsafe { index() };
    // SAFETY: as above: the TEB belongs to the calling thread and is mapped for its lifetime.
    let array = unsafe { thread_storage_pointer() };
    if array.is_null() {
        return;
    }
    // SAFETY: `array` holds one entry per slot and `index` names this title's own slot.
    let block = unsafe { *array.add(index as usize) };
    if block.is_null() {
        return;
    }
    // SAFETY: the loader allocated the block for `BLOCK_LEN` bytes; `offset` is below that, and the block belongs to
    // this thread, so the write cannot race another thread's block.
    unsafe { *(block as *mut u8).add(offset) = value };
}
