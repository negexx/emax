//! A real static TLS directory on stable Rust: initialised template data, an index
//! slot and one callback, found by the linker through the `_tls_used` symbol.
//!
//! The template lives in `.tls`, the callback table in `.CRT$XLB` and the directory
//! in `.rdata$T`, the same section names the MSVC CRT uses.

use core::ffi::c_void;

pub type TlsCallback = unsafe extern "system" fn(*mut c_void, u32, *mut c_void);

/// The template's length, so the worker reads exactly as many bytes as the title declared.
pub const TEMPLATE_LEN: usize = 16;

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
static TLS_TEMPLATE: [u8; TEMPLATE_LEN] = *b"emax-tls-templ!!";

#[used]
static mut TLS_INDEX: u32 = 0;

unsafe extern "system" fn on_thread_event(
    _module: *mut c_void,
    _reason: u32,
    _reserved: *mut c_void,
) {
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
    zero_fill: 0,
    // Zero on purpose: link.exe fills in the alignment bits itself.
    characteristics: 0,
};

/// The template the worker compares its TLS block against.
pub fn template() -> [u8; TEMPLATE_LEN] {
    // SAFETY: `TLS_TEMPLATE` is this module's own read-only static, live for the whole process,
    // and `[u8; 16]` is a plain copy of the 16 bytes it holds.
    unsafe { *(&raw const TLS_TEMPLATE).cast::<[u8; TEMPLATE_LEN]>() }
}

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
