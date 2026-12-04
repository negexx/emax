//! `GetProcAddress(kernel32, "CloseHandle")` answers the file hooks' close entry point once an overlay boot publishes
//! them.
//!
//! Every test here publishes the same overlay table, so the set-once slot holds one value whichever test runs first.
//! The read-only table and the unpublished process live in their own files, because they need different slot values.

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

/// The one overlay table this binary publishes; a second publication keeps the identical first one.
fn published_overlay_api() -> &'static FileApi {
    let _ = title::publish_file_api(FileApi {
        create_file_w,
        close_handle,
        delete_file_w,
        get_file_attributes_ex_w,
        overlay: true,
    });
    title::file_api().expect("the overlay table is published")
}

fn kernel32() -> *mut c_void {
    let name: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
    // SAFETY: the name is NUL-terminated and outlives the call; no title is published in this process.
    let kernel32 = unsafe { module::GetModuleHandleW(name.as_ptr()) };
    assert!(!kernel32.is_null(), "kernel32.dll is loaded");
    kernel32
}

fn get_proc_address(symbol: &str) -> *mut c_void {
    let kernel32 = kernel32();
    let name = CString::new(symbol).expect("the symbol has no NUL");
    // SAFETY: `kernel32` is a live module handle and `name` is a NUL-terminated ANSI string.
    unsafe { module::GetProcAddress(kernel32, name.as_ptr().cast()) }
}

#[test]
fn get_proc_address_close_handle_under_overlay_is_the_hook() {
    let api = published_overlay_api();

    let answer = get_proc_address("CloseHandle");

    assert_eq!(
        answer, api.close_handle as usize as *mut c_void,
        "an overlay boot answers GetProcAddress with the published close hook"
    );
}

#[test]
fn get_proc_address_never_hands_out_another_file_hook() {
    let api = published_overlay_api();

    // `CloseHandle` is the only file hook `GetProcAddress` hands out. `CreateFileW` is deny-only here, and a file name
    // the deny set does not name forwards to kernel32's own export; neither answer may be the published hook.
    for (symbol, hook) in [
        ("CreateFileW", api.create_file_w as *const ()),
        ("DeleteFileW", api.delete_file_w as *const ()),
        (
            "GetFileAttributesExW",
            api.get_file_attributes_ex_w as *const (),
        ),
    ] {
        assert_ne!(
            get_proc_address(symbol),
            hook as *mut c_void,
            "{symbol} must not be answered with the file hook"
        );
    }
}
