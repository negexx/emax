//! A process that published no file API keeps today's behaviour: `GetProcAddress(kernel32, "CloseHandle")` forwards to
//! kernel32's own export.
//!
//! This is the one state that must not publish the set-once table, so it owns its process.

#![allow(clippy::expect_used)]

use std::ffi::CString;

use emax_hle::kernelx::module;
use emax_hle::title;

mod real {
    use std::ffi::c_void;

    windows::core::link!("kernel32.dll" "system" fn GetProcAddress(
        hmodule: *mut c_void,
        lpprocname: *const u8,
    ) -> *mut c_void);
}

#[test]
fn get_proc_address_close_handle_without_a_table_forwards() {
    assert!(
        title::file_api().is_none(),
        "this test process must not publish a file API"
    );

    let name: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
    // SAFETY: the name is NUL-terminated and outlives the call; no title is published in this process.
    let kernel32 = unsafe { module::GetModuleHandleW(name.as_ptr()) };
    assert!(!kernel32.is_null(), "kernel32.dll is loaded");
    let proc = CString::new("CloseHandle").expect("the symbol has no NUL");

    // SAFETY: `kernel32` is a live module handle and `proc` is a NUL-terminated ANSI string.
    let answer = unsafe { module::GetProcAddress(kernel32, proc.as_ptr().cast()) };
    // SAFETY: as above; this is the call the HLE forwards to.
    let forwarded = unsafe { real::GetProcAddress(kernel32, proc.as_ptr().cast()) };

    assert!(!answer.is_null(), "kernel32 exports CloseHandle");
    assert_eq!(
        answer, forwarded,
        "without a published table the answer is kernel32's own export"
    );
}
