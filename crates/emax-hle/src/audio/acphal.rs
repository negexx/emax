//! The nine `acphal` exports: the APU coprocessor interface and the heap entry points.
//!
//! Every entry point currently answers as a counted stub: it reports its first call and returns `E_NOTIMPL`, except
//! the address helpers, which answer 0 or null. The heap and the interface object share [`super::apu`]'s address space.

use std::ffi::c_void;

use super::{E_NOTIMPL, first_call};

/// Creates the coprocessor interface object and writes it to `out`.
///
/// # Safety
/// The `AcpHalCreate` ABI: `out` is null or points to a writable interface slot. The stub reads and writes nothing.
pub unsafe extern "system" fn AcpHalCreate(out: *mut *mut c_void) -> i32 {
    let _ = out;
    first_call("AcpHalCreate");
    E_NOTIMPL
}

/// Allocates one zeroed array per non-zero count in the 0x60-byte SHAPE contexts struct.
///
/// # Safety
/// The `AcpHalAllocateShapeContexts` ABI: `contexts` is null or points to the 0x60-byte contexts struct. The stub
/// reads and writes nothing.
pub unsafe extern "system" fn AcpHalAllocateShapeContexts(contexts: *mut c_void) -> i32 {
    let _ = contexts;
    first_call("AcpHalAllocateShapeContexts");
    E_NOTIMPL
}

/// Releases the arrays `AcpHalAllocateShapeContexts` allocated.
///
/// # Safety
/// The `AcpHalReleaseShapeContexts` ABI: the function takes no arguments. The stub touches no memory.
pub unsafe extern "system" fn AcpHalReleaseShapeContexts() -> i32 {
    first_call("AcpHalReleaseShapeContexts");
    E_NOTIMPL
}

/// Reserves and commits the cached and non-cached parts of the APU heap.
///
/// # Safety
/// The `ApuCreateHeap` ABI: `cached` and `noncached` are the requested part sizes in bytes. The stub reads and writes
/// nothing.
pub unsafe extern "system" fn ApuCreateHeap(cached: u32, noncached: u32) -> i32 {
    let _ = (cached, noncached);
    first_call("ApuCreateHeap");
    E_NOTIMPL
}

/// Allocates a zeroed, aligned APU block and optionally reports its virtual and APU addresses.
///
/// # Safety
/// The `ApuAlloc` ABI: `va` is null or a writable pointer, `apu` is null or a writable `u32`, and the remaining
/// arguments are integers. The stub reads and writes nothing.
pub unsafe extern "system" fn ApuAlloc(
    va: *mut *mut c_void,
    apu: *mut u32,
    size: u32,
    align: u32,
    flags: u32,
) -> i32 {
    let _ = (va, apu, size, align, flags);
    first_call("ApuAlloc");
    E_NOTIMPL
}

/// Returns an APU block to the heap.
///
/// # Safety
/// The `ApuFree` ABI: `va` is null or a pointer previously returned by `ApuAlloc`. The stub reads and writes nothing.
pub unsafe extern "system" fn ApuFree(va: *mut c_void) {
    let _ = va;
    first_call("ApuFree");
}

/// Reports whether `va` names the start of a live APU block and is aligned.
///
/// # Safety
/// The `ApuIsVirtualAddressValid` ABI: `va` is null or an address the title believes is APU memory. The stub reads and
/// writes nothing.
pub unsafe extern "system" fn ApuIsVirtualAddressValid(va: *const c_void, align: u32) -> i32 {
    let _ = (va, align);
    first_call("ApuIsVirtualAddressValid");
    0
}

/// Translates an APU virtual address to its 32-bit APU address.
///
/// # Safety
/// The `ApuMapVirtualAddress` ABI: `va` is null or an APU virtual address. The stub reads and writes nothing.
pub unsafe extern "system" fn ApuMapVirtualAddress(va: *const c_void) -> u32 {
    let _ = va;
    first_call("ApuMapVirtualAddress");
    0
}

/// Translates a 32-bit APU address back to its APU virtual address.
///
/// # Safety
/// The `ApuMapApuAddress` ABI: `apu` is the 32-bit address the title holds. The stub reads and writes nothing.
pub unsafe extern "system" fn ApuMapApuAddress(apu: u32) -> *mut c_void {
    let _ = apu;
    first_call("ApuMapApuAddress");
    std::ptr::null_mut()
}
