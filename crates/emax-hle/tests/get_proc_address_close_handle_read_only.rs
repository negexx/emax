//! `GetProcAddress(kernel32, "CloseHandle")` answers the published close hook in a read-only boot too: a boot without
//! an overlay still owns the registry handles it opened.
//!
//! This binary publishes `overlay: false`, a different table from the overlay one, so it owns its own process.

#![allow(clippy::expect_used)]

use std::ffi::{CString, c_void};

use emax_hle::kernelx::module;
use emax_hle::title::{self, FileApi};

unsafe extern "system" fn create_file_w(
    _name: *const u16,
    _access: u32,
    _share: u32,
    _security: *const c_void,
    _disposition: u32,
    _flags: u32,
    _template: *mut c_void,
) -> *mut c_void {
    std::ptr::null_mut()
}

unsafe extern "system" fn close_handle(_handle: *mut c_void) -> i32 {
    1
}

unsafe extern "system" fn delete_file_w(_name: *const u16) -> i32 {
    0
}

unsafe extern "system" fn get_file_attributes_ex_w(
    _name: *const u16,
    _level: i32,
    _info: *mut c_void,
) -> i32 {
    0
}

#[test]
fn get_proc_address_close_handle_without_overlay_answers_the_hook_too() {
    assert!(
        title::publish_file_api(FileApi {
            create_file_w,
            close_handle,
            delete_file_w,
            get_file_attributes_ex_w,
            overlay: false,
        }),
        "this test process publishes the read-only table once"
    );
    let api = title::file_api().expect("the read-only table is published");

    let name: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
    // SAFETY: the name is NUL-terminated and outlives the call; no title is published in this process.
    let kernel32 = unsafe { module::GetModuleHandleW(name.as_ptr()) };
    assert!(!kernel32.is_null(), "kernel32.dll is loaded");
    let proc = CString::new("CloseHandle").expect("the symbol has no NUL");
    // SAFETY: `kernel32` is a live module handle and `proc` is a NUL-terminated ANSI string.
    let answer = unsafe { module::GetProcAddress(kernel32, proc.as_ptr().cast()) };

    assert_eq!(
        answer, api.close_handle as usize as *mut c_void,
        "a read-only boot answers GetProcAddress with the published close hook"
    );
}
