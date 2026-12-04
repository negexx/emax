//! Slice H's bring-up gate: the title's exact audio start and shutdown order, called through the production import
//! table.
//!
//! Every entry point is resolved with [`emax_hle::imports::lookup`] and invoked through its `Rule::Hle` address, never
//! through the Rust function directly. The inputs are the title's own derived constants: a 0x70-byte SHAPE contexts
//! buffer whose guard past +0x60 must survive, 350 XMA contexts, a 16 MiB cached heap part and the 0x226E00-byte
//! non-cached part, 700 voice buffers at 0x800 alignment, and one coprocessor Submit of command 2. Every HRESULT must
//! be non-negative, because any bring-up failure is the title's `int3`.

use std::ffi::c_void;
use std::ptr;

use emax_hle::imports::{ImportKey, Rule, lookup};

/// `S_OK` (`winerror.h`): the value every bring-up and shutdown call must return.
const S_OK: i32 = 0;

/// The byte the contexts guard is filled with, distinct from the struct's zeroed contents.
const GUARD: u8 = 0xA5;

/// The title's XMA context count.
const XMA_CONTEXTS: usize = 350;

/// The title's XMA context size: the array it reads back and zeroes is `350 * 64` bytes.
const XMA_CONTEXT_BYTES: usize = 64;

/// The per-voice buffer the title allocates first.
const VOICE_BYTES: usize = 0x1700;

/// The per-voice buffer the title allocates second.
const AUX_BYTES: usize = 0x200;

/// The alignment every voice allocation requests.
const BLOCK_ALIGN: u32 = 0x800;

/// The cached part of the heap the title asks for: 16 MiB.
const CACHED_BYTES: u32 = 16 << 20;

/// The non-cached part of the heap the title asks for.
const NONCACHED_BYTES: u32 = 0x226E00;

/// The synthetic contexts buffer's length: the 0x60-byte struct plus a 16-byte guard.
const CONTEXTS_LEN: usize = 0x70;

/// Where the contexts struct ends and the title's next global begins.
const CONTEXTS_WRITTEN: usize = 0x60;

/// The `AcpHalAllocateShapeContexts` ABI.
type AllocateShapeContextsFn = unsafe extern "system" fn(*mut c_void) -> i32;
/// The `AcpHalReleaseShapeContexts` ABI.
type ReleaseShapeContextsFn = unsafe extern "system" fn() -> i32;
/// The `AcpHalCreate` ABI.
type CreateFn = unsafe extern "system" fn(*mut *mut c_void) -> i32;
/// The `ApuCreateHeap` ABI.
type CreateHeapFn = unsafe extern "system" fn(u32, u32) -> i32;
/// The `ApuAlloc` ABI.
type AllocFn = unsafe extern "system" fn(*mut *mut c_void, *mut u32, u32, u32, u32) -> i32;
/// The `ApuFree` ABI.
type FreeFn = unsafe extern "system" fn(*mut c_void);
/// The `ApuMapVirtualAddress` ABI.
type MapVirtualAddressFn = unsafe extern "system" fn(*const c_void) -> u32;
/// The `ApuMapApuAddress` ABI.
type MapApuAddressFn = unsafe extern "system" fn(u32) -> *mut c_void;

/// The coprocessor's six-slot method table as the title sees it: a method pointer per slot, in slot order.
#[repr(C)]
#[allow(dead_code)] // Slots 3 and 4 are part of the layout but no title call site uses them.
struct Vtbl {
    connect: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32,
    disconnect: unsafe extern "system" fn(*mut c_void) -> i32,
    submit: unsafe extern "system" fn(*mut c_void, u32, u64, u32, *const c_void, u32) -> i32,
    slot3: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    slot4: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    release: unsafe extern "system" fn(*mut c_void) -> i32,
}

/// The address the production import table binds `acphal!name` to.
fn acphal(name: &str) -> *const () {
    match lookup("acphal", ImportKey::Name(name)) {
        Some(source) => match source.rule {
            Rule::Hle(address) => address,
            other => panic!("acphal!{name} must bind to own HLE, not {other:?}"),
        },
        None => panic!("acphal!{name} must have a rule"),
    }
}

/// A zeroed 0x70-byte contexts buffer: the XMA count 350 at +0x10, a count of 1 in the other five slots, zero
/// everywhere else in the struct, and the guard past +0x60.
fn contexts() -> [u8; CONTEXTS_LEN] {
    let mut buffer = [0u8; CONTEXTS_LEN];
    for index in 0..6 {
        let count: u32 = if index == 4 { XMA_CONTEXTS as u32 } else { 1 };
        buffer[index * 4..index * 4 + 4].copy_from_slice(&count.to_ne_bytes());
    }
    buffer[CONTEXTS_WRITTEN..].fill(GUARD);
    buffer
}

/// The pointer-sized value the contexts struct holds at `offset`.
fn read_pointer(buffer: &[u8], offset: usize) -> usize {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&buffer[offset..offset + 8]);
    usize::from_ne_bytes(bytes)
}

#[test]
fn bringup_and_shutdown_replay() {
    // SAFETY: each row binds the named `acphal` export to the HLE entry whose exact `extern "system"` signature is
    // pinned by `audio`'s ABI table test; a code address stays valid for the process's lifetime.
    let allocate_shape: AllocateShapeContextsFn =
        unsafe { std::mem::transmute(acphal("AcpHalAllocateShapeContexts")) };
    // SAFETY: as above.
    let release_shape: ReleaseShapeContextsFn =
        unsafe { std::mem::transmute(acphal("AcpHalReleaseShapeContexts")) };
    // SAFETY: as above.
    let create_heap: CreateHeapFn = unsafe { std::mem::transmute(acphal("ApuCreateHeap")) };
    // SAFETY: as above.
    let alloc: AllocFn = unsafe { std::mem::transmute(acphal("ApuAlloc")) };
    // SAFETY: as above.
    let free: FreeFn = unsafe { std::mem::transmute(acphal("ApuFree")) };
    // SAFETY: as above.
    let map_va: MapVirtualAddressFn =
        unsafe { std::mem::transmute(acphal("ApuMapVirtualAddress")) };
    // SAFETY: as above.
    let map_apu: MapApuAddressFn = unsafe { std::mem::transmute(acphal("ApuMapApuAddress")) };
    // SAFETY: as above.
    let create: CreateFn = unsafe { std::mem::transmute(acphal("AcpHalCreate")) };

    // Step 1: SHAPE contexts first, before any heap. The guard past +0x60 is the title's next global.
    let mut shapes = contexts();
    // SAFETY: the first 0x60 bytes of `shapes` are the writable contexts struct; the guard sits at 0x60..0x70.
    let result = unsafe { allocate_shape(shapes.as_mut_ptr().cast()) };
    assert_eq!(result, S_OK, "AcpHalAllocateShapeContexts must succeed");
    assert_eq!(
        &shapes[CONTEXTS_WRITTEN..],
        &[GUARD; 16],
        "nothing may be written at or past +0x60"
    );

    let xma = read_pointer(&shapes, 0x38) as *mut c_void;
    assert!(!xma.is_null(), "the XMA array pointer must be written");
    // SAFETY: the allocation wrote a live emax-owned array of `350 * 64` bytes at `xma`, and the title zeroes it.
    unsafe { ptr::write_bytes(xma.cast::<u8>(), 0, XMA_CONTEXTS * XMA_CONTEXT_BYTES) };

    // Step 2: the heap, with the title's cached and non-cached sizes.
    // SAFETY: `ApuCreateHeap` takes two sizes and touches no caller memory.
    let result = unsafe { create_heap(CACHED_BYTES, NONCACHED_BYTES) };
    assert_eq!(result, S_OK, "ApuCreateHeap must succeed");

    // Step 3: 350 voices, a 0x1700-byte and a 0x200-byte buffer each at 0x800 alignment, zeroed by the title.
    let mut voices = Vec::with_capacity(2 * XMA_CONTEXTS);
    for voice in 0..XMA_CONTEXTS {
        for bytes in [VOICE_BYTES, AUX_BYTES] {
            let mut va = ptr::null_mut();
            // SAFETY: `va` is a writable out-pointer, and the title passes a null `apu`, which the ABI allows.
            let result = unsafe { alloc(&mut va, ptr::null_mut(), bytes as u32, BLOCK_ALIGN, 0) };
            assert_eq!(result, S_OK, "ApuAlloc voice {voice}, {bytes:#x} bytes");
            assert!(!va.is_null(), "ApuAlloc voice {voice}, {bytes:#x} bytes");
            assert_eq!(
                va as usize % BLOCK_ALIGN as usize,
                0,
                "ApuAlloc voice {voice}, {bytes:#x} bytes"
            );
            // SAFETY: `va` is a live emax-owned block of `bytes` bytes; the write proves writability and the second
            // write is the zeroing the title performs.
            unsafe {
                ptr::write_bytes(va.cast::<u8>(), GUARD, bytes);
                assert!(
                    std::slice::from_raw_parts(va.cast::<u8>(), bytes)
                        .iter()
                        .all(|&byte| byte == GUARD),
                    "voice {voice}, {bytes:#x} bytes must be writable"
                );
                ptr::write_bytes(va.cast::<u8>(), 0, bytes);
                assert!(
                    std::slice::from_raw_parts(va.cast::<u8>(), bytes)
                        .iter()
                        .all(|&byte| byte == 0),
                    "voice {voice}, {bytes:#x} bytes must be zeroed"
                );
            }
            // SAFETY: `va` is a live APU block and `ApuMapVirtualAddress` only reads the address value.
            let apu = unsafe { map_va(va.cast_const()) };
            assert_ne!(
                apu, 0,
                "ApuMapVirtualAddress voice {voice}, {bytes:#x} bytes"
            );
            // SAFETY: `apu` is the value just translated from that live block; `ApuMapApuAddress` only reads it.
            assert_eq!(
                unsafe { map_apu(apu) },
                va,
                "ApuMapApuAddress voice {voice}, {bytes:#x} bytes"
            );
            voices.push(va);
        }
    }
    assert_eq!(
        voices.len(),
        2 * XMA_CONTEXTS,
        "350 voices, two buffers each"
    );

    // Steps 4-7: create the interface, connect, and submit command 2 with `data = 0xC0`.
    let mut iface = ptr::null_mut();
    // SAFETY: `iface` is a writable out-pointer.
    let result = unsafe { create(&mut iface) };
    assert_eq!(result, S_OK, "AcpHalCreate must succeed");
    assert!(
        !iface.is_null(),
        "AcpHalCreate must write the interface object"
    );
    // SAFETY: `iface` is the live object just written; its first field is a pointer to a six-slot vtable that lives
    // for the process.
    let vtbl = unsafe { &*(*iface.cast::<*const Vtbl>()) };

    // SAFETY: `iface` is the live object and slot 0 is Connect with this ABI.
    assert_eq!(
        unsafe { (vtbl.connect)(iface, 0x1000, 0x1000) },
        S_OK,
        "Connect must succeed"
    );

    let data = 0xC0u32;
    // SAFETY: `iface` is live and `data` is a readable dword; Submit never reads the data pointer.
    let result =
        unsafe { (vtbl.submit)(iface, 2, 0, 0xFFFF_FFFF, (&data as *const u32).cast(), 0) };
    assert_eq!(result, S_OK, "Submit of command 2 must succeed");

    // Shutdown: disconnect, release, release the contexts, then free all 700 blocks.
    // SAFETY: `iface` is the live object and slot 1 is Disconnect with this ABI.
    assert_eq!(
        unsafe { (vtbl.disconnect)(iface) },
        S_OK,
        "Disconnect must succeed"
    );
    // SAFETY: `iface` was created once and is released exactly once here; slot 5 frees it.
    assert_eq!(
        unsafe { (vtbl.release)(iface) },
        S_OK,
        "Release must succeed"
    );
    // SAFETY: `AcpHalReleaseShapeContexts` takes no arguments and touches no caller memory.
    assert_eq!(
        unsafe { release_shape() },
        S_OK,
        "AcpHalReleaseShapeContexts must succeed"
    );
    for &va in &voices {
        // SAFETY: every pointer came from one `ApuAlloc` above and is freed exactly once here.
        unsafe { free(va) };
    }

    let mut shapes = contexts();
    // SAFETY: the first 0x60 bytes of `shapes` are the writable contexts struct; the guard sits at 0x60..0x70.
    let result = unsafe { allocate_shape(shapes.as_mut_ptr().cast()) };
    assert_eq!(
        result, S_OK,
        "the contexts must allocate again after release"
    );
    assert_eq!(
        &shapes[CONTEXTS_WRITTEN..],
        &[GUARD; 16],
        "the second allocation must stay inside +0x60"
    );
    // SAFETY: `AcpHalReleaseShapeContexts` takes no arguments and touches no caller memory.
    assert_eq!(
        unsafe { release_shape() },
        S_OK,
        "the contexts must release again"
    );
}
