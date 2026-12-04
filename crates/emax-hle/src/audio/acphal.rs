//! The nine `acphal` exports: the APU coprocessor interface and the heap entry points.
//!
//! The heap and SHAPE context entry points are backed by [`super::apu`]'s process-wide address space. `AcpHalCreate`
//! boxes a [`Coprocessor`] whose first field points at the six-slot [`VTBL`]; the title calls Connect, Submit,
//! Disconnect and Release through it, and the two message slots no call site uses answer `E_NOTIMPL`.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use super::apu;
use super::{E_INVALIDARG, E_NOTIMPL, E_POINTER, S_OK, first_call, first_value};

/// The six-slot method table a [`Coprocessor`] points at, in the order the title calls it: Connect, Disconnect,
/// Submit, two message slots no call site uses, and Release.
#[repr(C)]
#[allow(dead_code)] // The title reads the slots through the ABI; Rust only builds the table.
struct Vtbl {
    connect: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32,
    disconnect: unsafe extern "system" fn(*mut c_void) -> i32,
    submit: unsafe extern "system" fn(*mut c_void, u32, u64, u32, *const c_void, u32) -> i32,
    slot3: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    slot4: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    release: unsafe extern "system" fn(*mut c_void) -> i32,
}

/// The coprocessor interface object: the vtable pointer first, then the connection flag the two connection slots
/// maintain. The title owns the box after `AcpHalCreate` and frees it through slot 5.
#[repr(C)]
struct Coprocessor {
    #[allow(dead_code)]
    // Read by the title through the ABI; the HLE only inspects the connection flag.
    vtbl: *const Vtbl,
    connected: AtomicBool,
}

/// The one method table every created interface points at. Code addresses live for the process.
static VTBL: Vtbl = Vtbl {
    connect,
    disconnect,
    submit,
    slot3,
    slot4,
    release,
};

#[cfg(test)]
static LIVE_COPROCESSORS: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Slot 0: records the connection and answers `S_OK`.
///
/// # Safety
/// The Connect ABI: `self_ptr` is null or the interface object `AcpHalCreate` wrote; the two sizes are integers.
unsafe extern "system" fn connect(self_ptr: *mut c_void, _buffer: u32, _size: u32) -> i32 {
    first_call("AcpCoprocessor::Connect");
    // SAFETY: `self_ptr` is null or the live object `AcpHalCreate` returned; `as_ref` reads only null-ness, and the
    // object stays alive until Release.
    let Some(coprocessor) = (unsafe { self_ptr.cast::<Coprocessor>().as_ref() }) else {
        return E_POINTER;
    };
    coprocessor.connected.store(true, Ordering::Relaxed);
    S_OK
}

/// Slot 1: records the disconnection and answers `S_OK`.
///
/// # Safety
/// The Disconnect ABI: `self_ptr` is null or the interface object `AcpHalCreate` wrote.
unsafe extern "system" fn disconnect(self_ptr: *mut c_void) -> i32 {
    first_call("AcpCoprocessor::Disconnect");
    // SAFETY: as in Connect.
    let Some(coprocessor) = (unsafe { self_ptr.cast::<Coprocessor>().as_ref() }) else {
        return E_POINTER;
    };
    coprocessor.connected.store(false, Ordering::Relaxed);
    S_OK
}

/// Slot 2: acknowledges a command and counts the first call of each command kind.
///
/// # Safety
/// The Submit ABI: `self_ptr` is null or the interface object `AcpHalCreate` wrote; `data` is null or a readable
/// block the HLE never dereferences.
unsafe extern "system" fn submit(
    self_ptr: *mut c_void,
    command: u32,
    _id: u64,
    _frame: u32,
    _data: *const c_void,
    _flags: u32,
) -> i32 {
    first_call("AcpCoprocessor::Submit");
    if self_ptr.is_null() {
        return E_POINTER;
    }
    first_value("AcpCoprocessor::Submit command", command);
    S_OK
}

/// Slot 3: a message slot no title call site uses; answers `E_NOTIMPL` and never touches its arguments.
///
/// # Safety
/// The slot ABI is not established by any call site; the pointer arguments are never read or written.
unsafe extern "system" fn slot3(_first: *mut c_void, _second: *mut c_void) -> i32 {
    first_call("AcpCoprocessor::Slot3");
    E_NOTIMPL
}

/// Slot 4: the second unused message slot; answers `E_NOTIMPL` and never touches its arguments.
///
/// # Safety
/// The slot ABI is not established by any call site; the pointer arguments are never read or written.
unsafe extern "system" fn slot4(_first: *mut c_void, _second: *mut c_void) -> i32 {
    first_call("AcpCoprocessor::Slot4");
    E_NOTIMPL
}

/// Slot 5: frees the interface object and answers `S_OK`.
///
/// # Safety
/// The Release ABI: `self_ptr` is null or the pointer `AcpHalCreate` returned, which is released exactly once; the
/// title never uses the object again.
unsafe extern "system" fn release(self_ptr: *mut c_void) -> i32 {
    first_call("AcpCoprocessor::Release");
    if self_ptr.is_null() {
        return E_POINTER;
    }
    // SAFETY: `self_ptr` came from `Box::into_raw` in `AcpHalCreate` and the title calls Release once per object.
    unsafe { drop(Box::from_raw(self_ptr.cast::<Coprocessor>())) };
    #[cfg(test)]
    LIVE_COPROCESSORS.fetch_sub(1, Ordering::Relaxed);
    S_OK
}

/// Creates the coprocessor interface object and writes it to `out`.
///
/// # Safety
/// The `AcpHalCreate` ABI: `out` is null or points to a writable interface slot. A null `out` gives `E_POINTER`;
/// otherwise the function writes the new boxed object's address.
pub unsafe extern "system" fn AcpHalCreate(out: *mut *mut c_void) -> i32 {
    first_call("AcpHalCreate");
    if out.is_null() {
        return E_POINTER;
    }
    let coprocessor = Box::new(Coprocessor {
        vtbl: &VTBL,
        connected: AtomicBool::new(false),
    });
    let coprocessor = Box::into_raw(coprocessor);
    #[cfg(test)]
    LIVE_COPROCESSORS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: `out` is non-null and writable for one interface pointer per the ABI; the null case returned above.
    unsafe { out.write(coprocessor.cast::<c_void>()) };
    S_OK
}

/// Allocates one zeroed array per non-zero count in the 0x60-byte SHAPE contexts struct.
///
/// # Safety
/// The `AcpHalAllocateShapeContexts` ABI: `contexts` is null or points to a writable 0x60-byte contexts struct. A null
/// pointer gives `E_POINTER`; otherwise the six counts at +0x00 are read and the pointer and APU slots are written.
pub unsafe extern "system" fn AcpHalAllocateShapeContexts(contexts: *mut c_void) -> i32 {
    first_call("AcpHalAllocateShapeContexts");
    if contexts.is_null() {
        return E_POINTER;
    }
    // SAFETY: the ABI guarantees `contexts` points to a writable 0x60-byte contexts struct; null was handled above.
    unsafe { apu::allocate_shape_contexts(contexts) }
}

/// Releases the arrays `AcpHalAllocateShapeContexts` allocated.
///
/// # Safety
/// The `AcpHalReleaseShapeContexts` ABI: the function takes no arguments and touches no caller memory.
pub unsafe extern "system" fn AcpHalReleaseShapeContexts() -> i32 {
    first_call("AcpHalReleaseShapeContexts");
    apu::release_shape_contexts()
}

/// Reserves and commits the cached and non-cached parts of the APU heap.
///
/// # Safety
/// The `ApuCreateHeap` ABI: `cached` and `noncached` are the requested part sizes in bytes. The function does not
/// touch caller memory.
pub unsafe extern "system" fn ApuCreateHeap(cached: u32, noncached: u32) -> i32 {
    first_call("ApuCreateHeap");
    apu::create_heap(cached, noncached)
}

/// Allocates a zeroed, aligned APU block and optionally reports its virtual and APU addresses.
///
/// # Safety
/// The `ApuAlloc` ABI: `va` is null or a writable pointer, `apu` is null or a writable `u32`, and the remaining
/// arguments are integers. A null `va` or an alignment that is zero or not a power of two gives `E_INVALIDARG`.
pub unsafe extern "system" fn ApuAlloc(
    va: *mut *mut c_void,
    apu: *mut u32,
    size: u32,
    align: u32,
    flags: u32,
) -> i32 {
    first_call("ApuAlloc");
    first_value("ApuAlloc flags", flags);
    if va.is_null() || align == 0 || !align.is_power_of_two() {
        return E_INVALIDARG;
    }
    match apu::alloc(size, align) {
        Ok((address, apu_address)) => {
            // SAFETY: the caller guarantees `va` is writable; `apu` is null or writable, and both are checked above
            // or explicitly null-tested before the write.
            unsafe {
                va.write(address as *mut c_void);
                if !apu.is_null() {
                    apu.write(apu_address);
                }
            }
            S_OK
        }
        Err(error) => error,
    }
}

/// Returns an APU block to the heap.
///
/// # Safety
/// The `ApuFree` ABI: `va` is null or a pointer previously returned by `ApuAlloc`. A pointer no allocation handed out
/// is ignored.
pub unsafe extern "system" fn ApuFree(va: *mut c_void) {
    first_call("ApuFree");
    if !apu::free(va as usize) {
        first_call("ApuFree unknown pointer");
    }
}

/// Reports whether `va` lies inside a live APU block and is aligned to a non-zero power of two.
///
/// # Safety
/// The `ApuIsVirtualAddressValid` ABI: `va` is null or an address the title believes is APU memory. The function only
/// reads the address value.
pub unsafe extern "system" fn ApuIsVirtualAddressValid(va: *const c_void, align: u32) -> i32 {
    first_call("ApuIsVirtualAddressValid");
    if apu::is_valid(va as usize, align) {
        1
    } else {
        0
    }
}

/// Translates an APU virtual address to its 32-bit APU address.
///
/// # Safety
/// The `ApuMapVirtualAddress` ABI: `va` is null or an APU virtual address. The function only reads the address value.
pub unsafe extern "system" fn ApuMapVirtualAddress(va: *const c_void) -> u32 {
    first_call("ApuMapVirtualAddress");
    apu::translate_va(va as usize).unwrap_or(0)
}

/// Translates a 32-bit APU address back to its APU virtual address.
///
/// # Safety
/// The `ApuMapApuAddress` ABI: `apu` is the 32-bit address the title holds. The function only reads the value.
pub unsafe extern "system" fn ApuMapApuAddress(apu: u32) -> *mut c_void {
    first_call("ApuMapApuAddress");
    apu::translate_apu(apu).map_or(ptr::null_mut(), |address| address as *mut c_void)
}

#[cfg(test)]
mod tests {
    // These tests share process-wide audio state (the heap, SHAPE, and the xapu and DSP registries); they need
    // nextest's process-per-test isolation, because plain `cargo test` interleaves them.
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::Ordering;

    use crate::audio::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_OK};

    use super::{
        AcpHalAllocateShapeContexts, AcpHalCreate, AcpHalReleaseShapeContexts, ApuAlloc,
        ApuCreateHeap, ApuFree, ApuIsVirtualAddressValid, ApuMapApuAddress, ApuMapVirtualAddress,
        Coprocessor, LIVE_COPROCESSORS, Vtbl,
    };

    const SHAPE_APU: u32 = 0x1000_0000;
    const SHAPE_LEN: usize = 16 * 1024 * 1024;
    const CACHED_APU: u32 = 0x4000_0000;
    const NONCACHED_APU: u32 = 0x4001_0000;
    const GUARD: u8 = 0xA5;

    fn create_heap(cached: u32, noncached: u32) -> i32 {
        // SAFETY: `ApuCreateHeap` takes two integer sizes and touches no caller memory.
        unsafe { ApuCreateHeap(cached, noncached) }
    }

    fn allocate(size: u32, align: u32) -> (i32, *mut c_void, u32) {
        let mut va = ptr::null_mut();
        let mut apu = 0u32;
        // SAFETY: both out-pointers are valid and writable for the duration of the call.
        let result = unsafe { ApuAlloc(&mut va, &mut apu, size, align, 0) };
        (result, va, apu)
    }

    fn free(va: *mut c_void) {
        // SAFETY: `ApuFree` accepts any pointer; null and unknown pointers are ignored.
        unsafe { ApuFree(va) };
    }

    fn map_va(va: *const c_void) -> u32 {
        // SAFETY: `ApuMapVirtualAddress` only reads the address value.
        unsafe { ApuMapVirtualAddress(va) }
    }

    fn map_apu(apu: u32) -> *mut c_void {
        // SAFETY: `ApuMapApuAddress` only reads the address value.
        unsafe { ApuMapApuAddress(apu) }
    }

    fn valid(va: *const c_void, align: u32) -> bool {
        // SAFETY: `ApuIsVirtualAddressValid` only reads the address and alignment.
        unsafe { ApuIsVirtualAddressValid(va, align) != 0 }
    }

    fn allocate_shape(counts: [u32; 6], buffer: &mut [u8; 0x70]) -> i32 {
        for (index, count) in counts.into_iter().enumerate() {
            // SAFETY: `buffer` is 0x70 bytes and the counts occupy +0x00..+0x18.
            unsafe {
                buffer
                    .as_mut_ptr()
                    .add(index * 4)
                    .cast::<u32>()
                    .write_unaligned(count);
            }
        }
        // SAFETY: `buffer` is a writable 0x60-byte contexts struct.
        unsafe { AcpHalAllocateShapeContexts(buffer.as_mut_ptr().cast()) }
    }

    fn read_u32(buffer: &[u8; 0x70], offset: usize) -> u32 {
        // SAFETY: every caller passes an offset inside the 0x70-byte buffer.
        unsafe { buffer.as_ptr().add(offset).cast::<u32>().read_unaligned() }
    }

    fn read_pointer(buffer: &[u8; 0x70], offset: usize) -> usize {
        // SAFETY: every caller passes an offset inside the 0x70-byte buffer.
        unsafe { buffer.as_ptr().add(offset).cast::<usize>().read_unaligned() }
    }

    fn write_bytes(va: *mut c_void, byte: u8, len: usize) {
        // SAFETY: every caller passes a live, writable emax-owned block of at least `len` bytes.
        unsafe { ptr::write_bytes(va.cast::<u8>(), byte, len) };
    }

    fn bytes<'a>(va: *const c_void, len: usize) -> &'a [u8] {
        // SAFETY: every caller passes a live emax-owned block of at least `len` bytes, and the APU regions live for
        // the process, so the borrow outlives the test that takes it.
        unsafe { std::slice::from_raw_parts(va.cast::<u8>(), len) }
    }

    #[test]
    fn heap_create_twice_fails() {
        assert_eq!(create_heap(0x10000, 0x10000), S_OK);
        assert_eq!(create_heap(0x10000, 0x10000), E_FAIL);
        let (result, va, apu) = allocate(0x100, 0x40);
        assert_eq!(result, S_OK);
        assert!(!va.is_null());
        assert_eq!(apu, map_va(va));
    }

    #[test]
    fn alloc_without_heap_fails() {
        let (result, va, apu) = allocate(0x100, 0x40);
        assert_eq!(result, E_FAIL);
        assert!(va.is_null());
        assert_eq!(apu, 0);
    }

    #[test]
    fn alloc_honours_alignment() {
        assert_eq!(create_heap(0x20000, 0x20000), S_OK);
        for align in [0x40u32, 0x80, 0x800, 0x10000] {
            let (result, va, apu) = allocate(0x30, align);
            assert_eq!(result, S_OK, "align {align:#x}");
            assert_eq!(va as usize % align as usize, 0, "align {align:#x}");
            assert_eq!(apu, map_va(va), "align {align:#x}");
            assert!(
                bytes(va, 0x30).iter().all(|&byte| byte == 0),
                "align {align:#x}"
            );
            write_bytes(va, 0x5A, 0x30);
            assert!(
                bytes(va, 0x30).iter().all(|&byte| byte == 0x5A),
                "align {align:#x}"
            );
        }
    }

    #[test]
    fn alloc_invalid_align_or_null_va() {
        assert_eq!(create_heap(0x10000, 0x10000), S_OK);
        let mut va = ptr::null_mut();
        // SAFETY: the null `va` is the invalid argument under test; the `apu` out-pointer is null, which the ABI
        // allows.
        assert_eq!(
            unsafe { ApuAlloc(ptr::null_mut(), ptr::null_mut(), 0x40, 0x40, 0) },
            E_INVALIDARG
        );
        for align in [0u32, 3, 0x30] {
            // SAFETY: as above; each alignment is zero or not a power of two.
            assert_eq!(
                unsafe { ApuAlloc(&mut va, ptr::null_mut(), 0x40, align, 0) },
                E_INVALIDARG
            );
            assert!(va.is_null());
        }
        let (result, va, _) = allocate(0x40, 0x40);
        assert_eq!(result, S_OK);
        assert!(!va.is_null());
    }

    #[test]
    fn alloc_with_null_apu_succeeds() {
        assert_eq!(create_heap(0x10000, 0x10000), S_OK);
        let mut va = ptr::null_mut();
        // SAFETY: `va` is a valid out-pointer; the null `apu` is the form the title calls with, which the ABI allows.
        assert_eq!(
            unsafe { ApuAlloc(&mut va, ptr::null_mut(), 0x1700, 0x800, 0) },
            S_OK
        );
        assert!(!va.is_null());
        assert_eq!(va as usize % 0x800, 0);
        let apu = map_va(va);
        assert_ne!(apu, 0);
        assert_eq!(map_apu(apu) as usize, va as usize);
        assert!(bytes(va, 0x1700).iter().all(|&byte| byte == 0));
        write_bytes(va, 0x5A, 0x1700);
        assert!(bytes(va, 0x1700).iter().all(|&byte| byte == 0x5A));
    }

    #[test]
    fn alloc_out_of_memory() {
        assert_eq!(create_heap(0x2000, 0x1000), S_OK);
        let (result, first_va, first_apu) = allocate(0x2000, 0x10);
        assert_eq!(result, S_OK);
        assert_eq!(first_apu, CACHED_APU);
        let (result, second_va, second_apu) = allocate(0x1000, 0x10);
        assert_eq!(result, S_OK);
        assert_eq!(second_apu, NONCACHED_APU);
        let mut va = ptr::null_mut();
        let mut apu = 0xDEAD_BEEFu32;
        // SAFETY: both out-pointers are valid and writable; a full heap must leave them untouched.
        assert_eq!(
            unsafe { ApuAlloc(&mut va, &mut apu, 1, 0x10, 0) },
            E_OUTOFMEMORY
        );
        assert!(va.is_null());
        assert_eq!(apu, 0xDEAD_BEEF);
        assert!(!first_va.is_null());
        assert!(!second_va.is_null());
    }

    #[test]
    fn alloc_spills_to_noncached() {
        assert_eq!(create_heap(0x3000, 0x4000), S_OK);
        let (result, _, cached_apu) = allocate(0x3000, 0x40);
        assert_eq!(result, S_OK);
        assert_eq!(cached_apu, CACHED_APU);
        let (result, spilled_va, spilled_apu) = allocate(0x40, 0x40);
        assert_eq!(result, S_OK);
        assert_eq!(spilled_apu, NONCACHED_APU);
        assert_eq!(map_va(spilled_va), spilled_apu);
    }

    #[test]
    fn free_then_realloc_reuses_space() {
        assert_eq!(create_heap(0x10000, 0x10000), S_OK);
        let (result, first_va, first_apu) = allocate(0x100, 0x40);
        assert_eq!(result, S_OK);
        assert_eq!(first_apu, CACHED_APU);
        assert_eq!(allocate(0x100, 0x40).2, CACHED_APU + 0x100);
        write_bytes(first_va, 0xAB, 0x100);
        free(first_va);
        let (result, reused_va, reused_apu) = allocate(0x80, 0x40);
        assert_eq!(result, S_OK);
        assert_eq!(reused_apu, CACHED_APU);
        assert!(!reused_va.is_null());
        assert!(bytes(reused_va, 0x80).iter().all(|&byte| byte == 0));
    }

    #[test]
    fn free_unknown_pointer_is_ignored() {
        assert_eq!(create_heap(0x10000, 0x10000), S_OK);
        free(ptr::null_mut());
        let (result, va, _) = allocate(0x100, 0x40);
        assert_eq!(result, S_OK);
        // SAFETY: the interior address is only passed as a value; `ApuFree` ignores pointers it did not hand out.
        free(unsafe { va.cast::<u8>().add(0x10) }.cast());
        let (result, second_va, second_apu) = allocate(0x100, 0x40);
        assert_eq!(result, S_OK);
        assert_eq!(second_apu, CACHED_APU + 0x100);
        assert!(!second_va.is_null());
        assert!(!va.is_null());
    }

    #[test]
    fn validity_checks_block_and_alignment() {
        assert_eq!(create_heap(0x10000, 0x10000), S_OK);
        let (result, va, _) = allocate(0x100, 0x40);
        assert_eq!(result, S_OK);
        assert!(valid(va, 0x40));
        assert!(valid(va, 0x80), "the block starts at a 64 KiB boundary");
        assert!(valid(va, 0x800), "the block starts at a 64 KiB boundary");
        assert!(!valid(ptr::null(), 0x40));
        assert!(!valid(va, 0));
        assert!(!valid(va, 3));
        assert!(!valid(0x10 as *const c_void, 0x10));
        // SAFETY: `va` names a live 0x100-byte block, so +0x40 and +0x100 are address values inside the region.
        let inside = unsafe { va.cast::<u8>().add(0x40) }.cast::<c_void>();
        assert!(valid(inside, 0x40));
        assert!(!valid(inside, 0x80));
        assert!(!valid(inside, 0x800));
        let past = unsafe { va.cast::<u8>().add(0x100) }.cast::<c_void>();
        assert!(!valid(past, 0x40));
        let (result, aligned_va, _) = allocate(0x100, 0x800);
        assert_eq!(result, S_OK);
        assert!(valid(aligned_va, 0x800), "a block start allocated at 0x800");
        // SAFETY: `aligned_va` names a live 0x100-byte block, so +0x40 is an address inside it.
        let inside_aligned = unsafe { aligned_va.cast::<u8>().add(0x40) }.cast::<c_void>();
        assert!(valid(inside_aligned, 0x40));
        assert!(
            !valid(inside_aligned, 0x800),
            "inside the block but not 0x800-aligned"
        );
        let (result, second_va, _) = allocate(0x100, 0x40);
        assert_eq!(result, S_OK);
        assert!(valid(second_va, 0x40));
        free(second_va);
        assert!(!valid(second_va, 0x40));
    }

    #[test]
    fn translation_edges() {
        let mut contexts = [0u8; 0x70];
        assert_eq!(allocate_shape([0, 0, 0, 0, 350, 0], &mut contexts), S_OK);

        let shape_base = map_apu(SHAPE_APU) as usize;
        assert_ne!(shape_base, 0);
        assert_eq!(map_va(shape_base as *const c_void), SHAPE_APU);
        assert_eq!(
            map_va((shape_base + SHAPE_LEN - 1) as *const c_void),
            SHAPE_APU + SHAPE_LEN as u32 - 1
        );
        assert_eq!(
            map_apu(SHAPE_APU + SHAPE_LEN as u32 - 1) as usize,
            shape_base + SHAPE_LEN - 1
        );
        assert_eq!(map_va((shape_base + SHAPE_LEN) as *const c_void), 0);
        assert!(map_apu(SHAPE_APU + SHAPE_LEN as u32).is_null());

        assert_eq!(create_heap(0x3000, 0x2000), S_OK);
        for (start, len) in [(CACHED_APU, 0x3000u32), (NONCACHED_APU, 0x2000u32)] {
            let va = map_apu(start) as usize;
            assert_ne!(va, 0, "APU {start:#x} must translate");
            assert_eq!(map_va(va as *const c_void), start);
            assert_eq!(
                map_va((va + len as usize - 1) as *const c_void),
                start + len - 1
            );
            assert_eq!(
                map_apu(start + len - 1) as usize,
                va + len as usize - 1,
                "last APU byte of {start:#x} must translate"
            );
            assert!(map_apu(start + len).is_null());
            assert_eq!(map_va((va + len as usize) as *const c_void), 0);
        }
        assert!(map_apu(0).is_null());
        assert_eq!(map_va(ptr::null()), 0);
    }

    #[test]
    fn shape_contexts_layout_and_guard() {
        let counts = [1u32, 0, 2, 1, 350, 1];
        let mut buffer = [GUARD; 0x70];
        assert_eq!(allocate_shape(counts, &mut buffer), S_OK);
        let guard_pointer = usize::from_ne_bytes([GUARD; 8]);
        let guard_apu = u32::from_ne_bytes([GUARD; 4]);
        for (index, count) in counts.iter().enumerate() {
            let pointer = read_pointer(&buffer, 0x18 + index * 8);
            let apu = read_u32(&buffer, 0x48 + index * 4);
            if *count == 0 {
                assert_eq!(pointer, guard_pointer, "slot {index}");
                assert_eq!(apu, guard_apu, "slot {index}");
                continue;
            }
            assert_ne!(pointer, 0, "slot {index}");
            assert_eq!(pointer % 256, 0, "slot {index}");
            assert_eq!(apu, map_va(pointer as *const c_void), "slot {index}");
            assert_eq!(map_apu(apu) as usize, pointer, "slot {index}");
            let element = if index == 4 { 64 } else { 256 };
            let len = *count as usize * element;
            assert!(
                bytes(pointer as *const c_void, len)
                    .iter()
                    .all(|&byte| byte == 0),
                "slot {index}"
            );
        }
        assert_eq!(read_u32(&buffer, 0x10), 350);
        assert_eq!(&buffer[0x60..0x70], &[GUARD; 16]);
    }

    #[test]
    fn shape_contexts_out_of_memory_leaves_struct_untouched() {
        // 65_537 * 256 bytes is 16 MiB + 256, one slot past the SHAPE region; the six `u32::MAX` counts overflow it
        // by far. Neither call may write a pointer or APU address, and neither may mark the contexts live.
        for counts in [[65_537u32, 0, 0, 0, 0, 0], [u32::MAX; 6]] {
            let mut buffer = [GUARD; 0x70];
            assert_eq!(
                allocate_shape(counts, &mut buffer),
                E_OUTOFMEMORY,
                "{counts:?}"
            );
            for (index, count) in counts.iter().enumerate() {
                assert_eq!(read_u32(&buffer, index * 4), *count, "count {index}");
            }
            assert_eq!(&buffer[0x18..], &[GUARD; 0x70 - 0x18], "{counts:?}");
        }

        let mut buffer = [GUARD; 0x70];
        assert_eq!(
            allocate_shape([0, 0, 0, 0, 350, 0], &mut buffer),
            S_OK,
            "a failed call must not leave the contexts live"
        );
    }

    #[test]
    fn shape_contexts_twice_fails() {
        let mut buffer = [0u8; 0x70];
        assert_eq!(allocate_shape([0, 0, 0, 0, 350, 0], &mut buffer), S_OK);
        let first_pointer = read_pointer(&buffer, 0x38);
        assert_ne!(first_pointer, 0);
        assert_eq!(allocate_shape([1, 0, 0, 0, 350, 0], &mut buffer), E_FAIL);
        assert_eq!(read_pointer(&buffer, 0x38), first_pointer);
    }

    #[test]
    fn shape_contexts_release_then_allocate() {
        // SAFETY: `AcpHalReleaseShapeContexts` takes no arguments and touches no caller memory.
        assert_eq!(unsafe { AcpHalReleaseShapeContexts() }, E_FAIL);

        let mut first = [0u8; 0x70];
        assert_eq!(allocate_shape([0, 0, 0, 0, 350, 0], &mut first), S_OK);
        let pointer = read_pointer(&first, 0x38);
        let apu = read_u32(&first, 0x58);
        let len = 350 * 64;
        write_bytes(pointer as *mut c_void, 0xEE, len);

        // SAFETY: `AcpHalReleaseShapeContexts` takes no arguments and touches no caller memory.
        assert_eq!(unsafe { AcpHalReleaseShapeContexts() }, S_OK);

        let mut second = [0x11u8; 0x70];
        assert_eq!(allocate_shape([0, 0, 0, 0, 350, 0], &mut second), S_OK);
        assert_eq!(read_pointer(&second, 0x38), pointer);
        assert_eq!(read_u32(&second, 0x58), apu);
        assert!(
            bytes(pointer as *const c_void, len)
                .iter()
                .all(|&byte| byte == 0)
        );
    }

    #[test]
    fn shape_contexts_null_is_pointer_error() {
        // SAFETY: a null contexts pointer is the invalid case under test.
        assert_eq!(
            unsafe { AcpHalAllocateShapeContexts(ptr::null_mut()) },
            E_POINTER
        );
    }

    fn create_coprocessor() -> *mut c_void {
        let mut iface = ptr::null_mut();
        // SAFETY: `iface` is a valid writable out-pointer.
        assert_eq!(unsafe { AcpHalCreate(&mut iface) }, S_OK);
        assert!(!iface.is_null(), "AcpHalCreate writes the object");
        iface
    }

    fn coprocessor_vtbl(iface: *mut c_void) -> &'static Vtbl {
        // SAFETY: `iface` is a live object from `AcpHalCreate`; its first field is a pointer to the static vtable.
        unsafe { &*(*iface.cast::<*const Vtbl>()) }
    }

    #[test]
    fn create_null_out_is_pointer_error() {
        // SAFETY: a null out-pointer is the invalid argument under test.
        assert_eq!(unsafe { AcpHalCreate(ptr::null_mut()) }, E_POINTER);
    }

    #[test]
    fn interface_slots() {
        let baseline = LIVE_COPROCESSORS.load(Ordering::Relaxed);
        let iface = create_coprocessor();
        let vtbl = coprocessor_vtbl(iface);

        // SAFETY: a null self pointer is the invalid case under test; Connect must answer without touching it.
        assert_eq!(unsafe { (vtbl.connect)(ptr::null_mut(), 0, 0) }, E_POINTER);
        // SAFETY: `iface` is the live object `AcpHalCreate` returned.
        assert_eq!(unsafe { (vtbl.connect)(iface, 0x1000, 0x1000) }, S_OK);
        // SAFETY: `iface` is live and points at a `Coprocessor`.
        assert!(unsafe {
            (*iface.cast::<Coprocessor>())
                .connected
                .load(Ordering::Relaxed)
        });

        let data = 0xC0u32;
        // SAFETY: `iface` is live and `data` is a readable dword; Submit ignores every argument but its own object
        // and the command number.
        assert_eq!(
            unsafe {
                (vtbl.submit)(
                    iface,
                    2,
                    0x1234_5678_9ABC_DEF0,
                    0xFFFF_FFFF,
                    (&data as *const u32).cast(),
                    0,
                )
            },
            S_OK
        );
        for command in [5u32, 7, 0x12] {
            // SAFETY: `iface` is live; the data pointer is null and Submit never reads it.
            assert_eq!(
                unsafe { (vtbl.submit)(iface, command, 0, 0xFFFF_FFFF, ptr::null(), 0) },
                S_OK,
                "command {command:#x}"
            );
        }
        // SAFETY: a null self pointer is the invalid case under test.
        assert_eq!(
            unsafe { (vtbl.submit)(ptr::null_mut(), 0, 0, 0, ptr::null(), 0) },
            E_POINTER
        );

        // SAFETY: a null self pointer is the invalid case under test.
        assert_eq!(unsafe { (vtbl.disconnect)(ptr::null_mut()) }, E_POINTER);
        // SAFETY: `iface` is live and points at a `Coprocessor`.
        assert_eq!(unsafe { (vtbl.disconnect)(iface) }, S_OK);
        // SAFETY: as above.
        assert!(!unsafe {
            (*iface.cast::<Coprocessor>())
                .connected
                .load(Ordering::Relaxed)
        });

        // SAFETY: a null self pointer is the invalid case under test; Release must not free it.
        assert_eq!(unsafe { (vtbl.release)(ptr::null_mut()) }, E_POINTER);
        // SAFETY: `iface` was created once and is released once here.
        assert_eq!(unsafe { (vtbl.release)(iface) }, S_OK);
        assert_eq!(
            LIVE_COPROCESSORS.load(Ordering::Relaxed),
            baseline,
            "Release frees exactly one object"
        );
    }

    #[test]
    fn unused_slots_are_not_implemented() {
        let iface = create_coprocessor();
        let vtbl = coprocessor_vtbl(iface);
        // SAFETY: `ptr::dangling_mut` is not null but names no object; the slots must never dereference either
        // argument, and a read would fault.
        assert_eq!(
            unsafe { (vtbl.slot3)(ptr::dangling_mut(), ptr::dangling_mut()) },
            E_NOTIMPL
        );
        // SAFETY: null is equally invalid and must not be dereferenced.
        assert_eq!(
            unsafe { (vtbl.slot4)(ptr::null_mut(), ptr::null_mut()) },
            E_NOTIMPL
        );
        // SAFETY: `iface` was created once and is released once here.
        assert_eq!(unsafe { (vtbl.release)(iface) }, S_OK);
    }
}
