//! Console-shaped import table, declared with `raw-dylib` so no `.lib` file or SDK
//! header is involved. Ordinals appear only on the synthetic DLL.

use core::ffi::c_void;

pub type ThreadStart = unsafe extern "system" fn(*mut c_void) -> u32;

// The DLL name `kernelx` comes from the project spec (audit: "kernelx memory and threads").
// The functions are illustrative Win32 prototypes from the public Win32 docs; the title
// does not claim they match the console's real kernelx exports.
#[link(name = "kernelx", kind = "raw-dylib")]
unsafe extern "system" {
    // source: public Win32 docs, VirtualAlloc (learn.microsoft.com)
    pub fn VirtualAlloc(
        address: *mut c_void,
        size: usize,
        allocation_type: u32,
        protect: u32,
    ) -> *mut c_void;

    // source: public Win32 docs, CreateThread (learn.microsoft.com)
    pub fn CreateThread(
        attributes: *mut c_void,
        stack_size: usize,
        start: Option<ThreadStart>,
        parameter: *mut c_void,
        flags: u32,
        thread_id: *mut u32,
    ) -> *mut c_void;

    // source: public Win32 docs, WaitForSingleObject (learn.microsoft.com); INFINITE is 0xFFFF_FFFF.
    pub fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;

    // source: public Win32 docs, GetCommandLineW (learn.microsoft.com); the string is the process's own,
    // NUL-terminated and valid for the process lifetime.
    pub fn GetCommandLineW() -> *mut u16;

    // source: public Win32 docs, GetCurrentDirectoryW (learn.microsoft.com); the buffer receives at most its length
    // in UTF-16 units and the return is the length written, or the required size when the buffer was too small.
    pub fn GetCurrentDirectoryW(buffer_length: u32, buffer: *mut u16) -> u32;

    // source: public Win32 docs, Sleep (learn.microsoft.com); a bounded wait in milliseconds.
    pub fn Sleep(milliseconds: u32);
}

// The audit lists XGameRuntime as passed through to the PC's own library.
#[link(name = "xgameruntime", kind = "raw-dylib")]
unsafe extern "system" {
    // source: public GDK docs, XGameRuntimeInitialize
    pub fn XGameRuntimeInitialize() -> i32;

    // source: public GDK docs, XTaskQueueCreate
    pub fn XTaskQueueCreate(
        work_dispatch_mode: u32,
        completion_dispatch_mode: u32,
        queue: *mut *mut c_void,
    ) -> i32;
}

// The audit lists console XAudio2 as passed through to the system XAudio2.9.
#[link(name = "xaudio2_9", kind = "raw-dylib")]
unsafe extern "system" {
    // source: public docs, XAudio2Create (learn.microsoft.com)
    pub fn XAudio2Create(xaudio2: *mut *mut c_void, flags: u32, processor: u32) -> i32;
}

// Synthetic DLL that exists only for this project's tests: the ordinals mean nothing
// outside it, so no real console DLL ever gets an invented ordinal.
#[link(name = "emax_synthetic_ordinals", kind = "raw-dylib")]
unsafe extern "system" {
    #[link_ordinal(1)]
    pub fn synthetic_ordinal_1() -> u32;

    // Deliberately missing from the rule table: the trap modes call one of these and the loader must end the
    // process with its unresolved-import status. #2 is called from the entry point, #3 from a forwarded thread
    // attach, so the two traps are distinguishable by the row the terminal word names.
    #[link_ordinal(2)]
    pub fn synthetic_ordinal_2() -> u32;

    #[link_ordinal(3)]
    pub fn synthetic_ordinal_3() -> u32;

    #[link_ordinal(7)]
    pub fn synthetic_ordinal_7(value: u32) -> u32;
}
