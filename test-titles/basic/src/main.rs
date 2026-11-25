//! Synthetic console-shaped test title. It cannot run on a PC: its imports name
//! console libraries. It exists so the parser, `inspect` and (later) the loader have
//! a real image to chew on without any game data.
#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

mod imports;
mod tls;

use core::hint::black_box;
use core::ptr::null_mut;

const MEM_COMMIT_RESERVE: u32 = 0x3000;
const PAGE_READWRITE: u32 = 0x04;
const EXIT_CODE: u32 = 0x45;

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

unsafe extern "system" fn worker(parameter: *mut core::ffi::c_void) -> u32 {
    black_box(parameter) as usize as u32
}

#[unsafe(no_mangle)]
pub extern "system" fn start() -> u32 {
    let mut queue = null_mut();
    let mut audio = null_mut();
    // SAFETY: the declared signatures match the callees' ABIs and every pointer argument
    // is null or points to a live local. The imports only exist on a console, so this
    // code never executes on the PC.
    unsafe {
        black_box(imports::VirtualAlloc(
            null_mut(),
            0x1_0000,
            MEM_COMMIT_RESERVE,
            PAGE_READWRITE,
        ));
        black_box(imports::CreateThread(
            null_mut(),
            0,
            Some(worker),
            null_mut(),
            0,
            null_mut(),
        ));
        black_box(imports::XGameRuntimeInitialize());
        black_box(imports::XTaskQueueCreate(0, 0, &mut queue));
        black_box(imports::XAudio2Create(&mut audio, 0, 1));
        let first = imports::synthetic_ordinal_1();
        black_box(imports::synthetic_ordinal_7(first));
    }
    EXIT_CODE
}
