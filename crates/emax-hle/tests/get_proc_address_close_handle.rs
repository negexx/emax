//! `GetProcAddress(kernel32, "CloseHandle")` answers the file hooks' close entry point once an overlay boot publishes
//! them.
//!
//! Every test here publishes the same overlay table, so the set-once slot holds one value whichever test runs first.
//! The read-only table and the unpublished process live in their own files, because they need different slot values.

#![allow(clippy::expect_used)]

use std::ffi::{CString, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use emax_hle::kernelx::module;
use emax_hle::title::{self, FileApi};
use windows::Win32::Foundation::{GetLastError, SetLastError, WIN32_ERROR};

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

mod real {
    use std::ffi::c_void;

    windows::core::link!("kernel32.dll" "system" fn GetProcAddress(
        hmodule: *mut c_void,
        lpprocname: *const u8,
    ) -> *mut c_void);
}

/// The value the subscriber writes into the calling thread's error slot, and the starting value each lookup sees.
const SCRIBBLED: u32 = 0xDEAD;
const START: u32 = 0x5EED;

/// Writes the calling thread's last error slot from `event`, so the HLE's capture and restore around its event is
/// observable. It must not panic: a panic here unwinds through the `extern "system"` entry point.
struct LastErrorScribbler {
    writes: Arc<AtomicUsize>,
}

impl tracing::Subscriber for LastErrorScribbler {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, _event: &tracing::Event<'_>) {
        // SAFETY: `SetLastError` only writes the calling thread's error slot, and the subscriber runs on the thread
        // that dispatched the event.
        unsafe { SetLastError(WIN32_ERROR(SCRIBBLED)) };
        self.writes.fetch_add(1, Ordering::SeqCst);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[test]
fn get_proc_address_close_handle_keeps_the_forwarded_last_error() {
    let api = published_overlay_api();
    let kernel32 = kernel32();
    let name = CString::new("CloseHandle").expect("the symbol has no NUL");

    // The HLE forwards the lookup before it answers, so the error that call leaves is the oracle: the same call from
    // the same starting slot is what the caller must observe.
    // SAFETY: `SetLastError` only writes the calling thread's error slot.
    unsafe { SetLastError(WIN32_ERROR(START)) };
    // SAFETY: `kernel32` is a live module handle and `name` is a NUL-terminated ANSI string.
    let forwarded = unsafe { real::GetProcAddress(kernel32, name.as_ptr().cast()) };
    assert!(!forwarded.is_null(), "kernel32 exports CloseHandle");
    // SAFETY: `GetLastError` only reads the calling thread's error slot.
    let expected = unsafe { GetLastError() }.0;

    let writes = Arc::new(AtomicUsize::new(0));
    let subscriber = LastErrorScribbler {
        writes: Arc::clone(&writes),
    };
    let answer = tracing::subscriber::with_default(subscriber, || {
        // SAFETY: `SetLastError` only writes the calling thread's error slot.
        unsafe { SetLastError(WIN32_ERROR(START)) };
        // SAFETY: `kernel32` is a live module handle and `name` is a NUL-terminated ANSI string.
        unsafe { module::GetProcAddress(kernel32, name.as_ptr().cast()) }
    });
    // SAFETY: `GetLastError` only reads the calling thread's error slot.
    let observed = unsafe { GetLastError() }.0;

    assert_eq!(
        answer, api.close_handle as usize as *mut c_void,
        "an overlay boot still answers GetProcAddress with the published close hook"
    );
    assert!(
        writes.load(Ordering::SeqCst) > 0,
        "the installed subscriber wrote the error slot during the call"
    );
    assert_ne!(
        observed, SCRIBBLED,
        "the subscriber's write must not reach the caller"
    );
    assert_eq!(
        observed, expected,
        "the caller observes the error the forwarded lookup left"
    );
}
