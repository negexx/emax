//! Synthetic console-shaped test title. It cannot run on a PC: its imports name
//! console libraries. It exists so the parser, `inspect` and the loader have a real
//! image to chew on without any game data.
//!
//! `start` creates a worker thread, waits for it with `kernelx!WaitForSingleObject`,
//! and returns `0x45` when the worker saw the TLS template in its own TLS block and
//! `0x46` when it did not — so the exit code is the loader's TLS check.
#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

mod imports;
mod tls;

use core::hint::black_box;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicU32, Ordering};

const MEM_COMMIT_RESERVE: u32 = 0x3000;
const PAGE_READWRITE: u32 = 0x04;
/// `INFINITE` (public Win32 docs): wait until the object is signalled.
const INFINITE: u32 = 0xFFFF_FFFF;
const EXIT_CODE: u32 = 0x45;
/// The title's own "TLS broken": the worker did not see the template.
const TLS_BROKEN: u32 = 0x46;

/// What the worker found in its TLS block: 2 = not run yet, 1 = matches the template, 0 = does not.
static TLS_CHECK: AtomicU32 = AtomicU32::new(2);

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

unsafe extern "system" fn worker(parameter: *mut core::ffi::c_void) -> u32 {
    // The parameter is unused, but reading it keeps it a live input of this frame, which is what the
    // thread ABI passes.
    black_box(parameter);
    // The worker's own TLS block: `TEB->ThreadLocalStoragePointer[index]`, the pointer the loader
    // assigns for this title's static TLS slot, which the generated carrier DLL holds.
    // SAFETY: on x64 a user-mode thread's TEB is always mapped and `gs:[0x58]` is its
    // `ThreadLocalStoragePointer`, an array with one entry per TLS slot; the loader has written
    // this title's own slot index into `TLS_INDEX` before any thread but the host's existed.
    let slot = unsafe { tls::thread_storage_pointer().add(tls::index() as usize) };
    // SAFETY: the entry at this title's own slot was assigned by the loader for every thread,
    // including this one, and points at a block that starts with the 16-byte template.
    let block = unsafe { *slot };
    // SAFETY: as above: the block was allocated from this title's template, so reading its first
    // 16 bytes takes nothing more than running on the thread that owns it.
    let matches = unsafe { *block.cast::<[u8; tls::TEMPLATE_LEN]>() } == tls::template();
    TLS_CHECK.store(u32::from(matches), Ordering::SeqCst);
    0
}

#[unsafe(no_mangle)]
pub extern "system" fn start() -> u32 {
    let mut queue = null_mut();
    let mut audio = null_mut();
    // SAFETY: the declared signatures match the callees' ABIs and every pointer argument is null
    // or points to a live local. The imports only exist on a console, so nothing here runs on a PC.
    let thread = unsafe {
        black_box(imports::VirtualAlloc(
            null_mut(),
            0x1_0000,
            MEM_COMMIT_RESERVE,
            PAGE_READWRITE,
        ));
        let thread = imports::CreateThread(null_mut(), 0, Some(worker), null_mut(), 0, null_mut());
        black_box(imports::XGameRuntimeInitialize());
        black_box(imports::XTaskQueueCreate(0, 0, &mut queue));
        black_box(imports::XAudio2Create(&mut audio, 0, 1));
        let first = imports::synthetic_ordinal_1();
        black_box(imports::synthetic_ordinal_7(first));
        thread
    };
    // SAFETY: `thread` is the handle `CreateThread` just returned; waiting on it with INFINITE
    // returns once the worker has returned, so the read below sees the worker's final value.
    unsafe {
        black_box(imports::WaitForSingleObject(thread, INFINITE));
    }
    if TLS_CHECK.load(Ordering::SeqCst) == 1 {
        EXIT_CODE
    } else {
        TLS_BROKEN
    }
}
