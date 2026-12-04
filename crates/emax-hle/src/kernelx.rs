//! kernelx forwards for slices A1 and A2: the imports the rule table binds to own HLE.
//!
//! A1 forwards each to the Win32 function of the same name, with Win32's x64 signature, so a title calling through its
//! import address table gets the real Win32 behaviour. A2 routes the memory mutations through the process title-memory
//! registry, which refuses a call that would invalidate a live whole-allocation pin while preserving ordinary Win32
//! behaviour for unpinned and untracked memory. This crate never calls into the loader: the dependency runs
//! loader → hle, because the rule table lives here.
#![allow(non_snake_case)]

mod appnotify;
pub mod module;
mod title_memory;
pub(crate) mod xmem;

pub use appnotify::{
    RegisterAppConstrainedChangeNotification, RegisterAppStateChangeNotification,
    UnregisterAppConstrainedChangeNotification, UnregisterAppStateChangeNotification,
};

use std::ffi::c_void;
use std::sync::Arc;

use emax_gpu::memory::TitleMemory;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::WaitForSingleObject as win32_wait_for_single_object;

/// The thread entry a title declares: the shape of `LPTHREAD_START_ROUTINE`.
pub type ThreadStart = unsafe extern "system" fn(parameter: *mut c_void) -> u32;

/// `kernel32.dll`'s `CreateThread`, declared through `link!` rather than taken from the `windows` crate: that
/// declaration needs the `Win32_Security` feature for `SECURITY_ATTRIBUTES`, a namespace this crate does not
/// otherwise call, and A1 enables only `Win32_Foundation`, `Win32_System_Memory` and `Win32_System_Threading`. Same
/// DLL, same x64 signature, with the attribute pointer left untyped.
mod kernel32 {
    use std::ffi::c_void;

    use super::ThreadStart;

    windows::core::link!("kernel32.dll" "system" fn CreateThread(
        lpthreadattributes: *const c_void,
        dwstacksize: usize,
        lpstartaddress: Option<ThreadStart>,
        lpparameter: *const c_void,
        dwcreationflags: u32,
        lpthreadid: *mut u32,
    ) -> *mut c_void);

    windows::core::link!("kernel32.dll" "system" fn GetCommandLineW() -> windows::core::PCWSTR);
    windows::core::link!("kernel32.dll" "system" fn GetCurrentDirectoryW(
        nbufferlength: u32,
        lpbuffer: *mut u16,
    ) -> u32);
    windows::core::link!("kernel32.dll" "system" fn Sleep(dwmilliseconds: u32));

    windows::core::link!("kernel32.dll" "system" fn GetModuleHandleW(
        lpmodulename: *const u16,
    ) -> *mut c_void);
    windows::core::link!("kernel32.dll" "system" fn GetModuleFileNameW(
        hmodule: *mut c_void,
        lpfilename: *mut u16,
        nsize: u32,
    ) -> u32);
    windows::core::link!("kernel32.dll" "system" fn GetModuleFileNameA(
        hmodule: *mut c_void,
        lpfilename: *mut u8,
        nsize: u32,
    ) -> u32);
    windows::core::link!("kernel32.dll" "system" fn LoadLibraryExW(
        lplibfilename: *const u16,
        hfile: *mut c_void,
        dwflags: u32,
    ) -> *mut c_void);
    windows::core::link!("kernel32.dll" "system" fn GetProcAddress(
        hmodule: *mut c_void,
        lpprocname: *const u8,
    ) -> *mut c_void);
    windows::core::link!("kernel32.dll" "system" fn FreeLibrary(hlibmodule: *mut c_void) -> i32);
    windows::core::link!("kernel32.dll" "system" fn GetACP() -> u32);
    windows::core::link!("kernel32.dll" "system" fn GetLastError() -> u32);
    windows::core::link!("kernel32.dll" "system" fn SetLastError(dwerrcode: u32));
    windows::core::link!("kernel32.dll" "system" fn MultiByteToWideChar(
        codepage: u32,
        dwflags: u32,
        lpmultibytestring: *const u8,
        cbmultibyte: i32,
        lpwidecharstring: *mut u16,
        cchwidechar: i32,
    ) -> i32);
    windows::core::link!("kernel32.dll" "system" fn WideCharToMultiByte(
        codepage: u32,
        dwflags: u32,
        lpwidecharstring: *const u16,
        cchwidechar: i32,
        lpmultibytestring: *mut u8,
        cbmultibyte: i32,
        lpdefaultchar: *const u8,
        lpuseddefaultchar: *mut i32,
    ) -> i32);
}

/// The one process-wide title-memory provider every bound kernelx memory entry point consults.
///
/// The child host process runs one title, so the registry lives as long as the process does. Every wrapper and every
/// held range sees this same instance.
pub fn title_memory() -> Arc<dyn TitleMemory> {
    title_memory::process_registry()
}

/// Forwards to `VirtualAlloc` (public Win32 docs), including its null-address "let Windows choose" case, and registers
/// a successful whole private read-write allocation with the process title-memory registry.
///
/// The loader writes this function's address into the title's import slot, so the `extern "system"` signature is the
/// ABI: the allocation type and protection cross as the `u32` values the title's import declares.
///
/// # Safety
/// As `VirtualAlloc`: `address` is null or an address in this process, `size` a region size, and the allocation type
/// and protection are the documented flags.
pub unsafe extern "system" fn VirtualAlloc(
    address: *mut c_void,
    size: usize,
    allocation_type: u32,
    protect: u32,
) -> *mut c_void {
    // SAFETY: the caller upholds `VirtualAlloc`'s contract; the registry forwards the same arguments and publishes
    // only the registry metadata for the returned allocation.
    unsafe { title_memory::registry().virtual_alloc(address, size, allocation_type, protect) }
}

/// Forwards to `VirtualFree` (public Win32 docs), refusing a free that would invalidate a live title-memory pin.
///
/// The loader writes this function's address into the title's import slot, so the `extern "system"` signature is the
/// ABI: `i32` is the Win32 `BOOL` the title's import declares. A refused call returns 0 and sets `ERROR_BUSY`.
///
/// # Safety
/// As `VirtualFree`: `address` is a valid allocation address or null, `size` follows the `free_type` rules, and
/// `free_type` is `MEM_DECOMMIT` or `MEM_RELEASE`.
pub unsafe extern "system" fn VirtualFree(
    address: *mut c_void,
    size: usize,
    free_type: u32,
) -> i32 {
    // SAFETY: the caller upholds `VirtualFree`'s contract; the registry refuses a mutation that would invalidate a
    // pin and otherwise forwards the arguments unchanged.
    unsafe { title_memory::registry().virtual_free(address, size, free_type) }
}

/// Forwards to `VirtualProtect` (public Win32 docs), refusing a protection change that would invalidate a live
/// title-memory pin. A refusal leaves `*old_protect` unchanged.
///
/// The loader writes this function's address into the title's import slot, so the `extern "system"` signature is the
/// ABI: `i32` is the Win32 `BOOL` the title's import declares.
///
/// # Safety
/// As `VirtualProtect`: `address` is an address in this process, `size` a region size, `new_protect` documented flags
/// and `old_protect` a valid writable pointer.
pub unsafe extern "system" fn VirtualProtect(
    address: *mut c_void,
    size: usize,
    new_protect: u32,
    old_protect: *mut u32,
) -> i32 {
    // SAFETY: the caller upholds `VirtualProtect`'s contract; the registry refuses a mutation that would invalidate a
    // pin and otherwise forwards the arguments unchanged.
    unsafe { title_memory::registry().virtual_protect(address, size, new_protect, old_protect) }
}

/// Forwards to `CreateThread` (public Win32 docs).
///
/// A1 does nothing else here: the TLS carrier already gives every thread its slot and the host's own TLS callback
/// already forwards thread attach and detach, so running the title's callbacks again from this forward would run them
/// twice. A2 hooks thread creation here instead.
///
/// # Safety
/// As `CreateThread`: `start` must be an entry point valid for the new thread and `parameter` whatever it expects.
pub unsafe extern "system" fn CreateThread(
    attributes: *mut c_void,
    stack_size: usize,
    start: Option<ThreadStart>,
    parameter: *mut c_void,
    flags: u32,
    thread_id: *mut u32,
) -> *mut c_void {
    // SAFETY: the caller upholds `CreateThread`'s contract; every argument is passed through unchanged, and a null
    // attribute pointer stays null, which Win32 reads as "default security".
    unsafe {
        kernel32::CreateThread(
            attributes.cast_const(),
            stack_size,
            start,
            parameter.cast_const(),
            flags,
            thread_id,
        )
    }
}

/// Forwards to `WaitForSingleObject` (public Win32 docs) and returns its `WAIT_EVENT` value.
///
/// A title's thread handle is the opaque value [`CreateThread`] returned, so it crosses as a pointer; a null handle
/// is passed through, and Win32 reports `WAIT_FAILED` for it.
///
/// # Safety
/// As `WaitForSingleObject`: `handle` must be a waitable handle that stays valid for the call.
pub unsafe extern "system" fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32 {
    // SAFETY: the caller upholds `WaitForSingleObject`'s contract; the handle is passed through unchanged.
    unsafe { win32_wait_for_single_object(HANDLE(handle), milliseconds) }.0
}

/// Forwards to `GetCommandLineW` (public Win32 docs), which returns the process's own NUL-terminated command line.
///
/// A title shares the host's process, so it sees the host's command line — the launcher starts the host as
/// `<host> -- <title args>` — and this forward is what lets it read the title arguments the launcher appended.
///
/// # Safety
/// As `GetCommandLineW`: it takes no arguments. The returned pointer belongs to the process and is valid for its
/// lifetime; it must not be written or freed.
pub unsafe extern "system" fn GetCommandLineW() -> *const u16 {
    // SAFETY: `GetCommandLineW` takes no arguments; the pointer it returns is the process's immutable command line.
    unsafe { kernel32::GetCommandLineW() }.0
}

/// Forwards to `GetCurrentDirectoryW` (public Win32 docs).
///
/// # Safety
/// As `GetCurrentDirectoryW`: `buffer` is null or writable for `buffer_length` UTF-16 units, and `buffer_length` is
/// that length.
pub unsafe extern "system" fn GetCurrentDirectoryW(buffer_length: u32, buffer: *mut u16) -> u32 {
    // SAFETY: the caller upholds the buffer's contract; both values are passed through unchanged.
    unsafe { kernel32::GetCurrentDirectoryW(buffer_length, buffer) }
}

/// Forwards to `Sleep` (public Win32 docs).
///
/// # Safety
/// As `Sleep`: it takes only a millisecond interval and touches no memory.
pub unsafe extern "system" fn Sleep(milliseconds: u32) {
    // SAFETY: the caller upholds nothing beyond the documented argument; the call only waits.
    unsafe { kernel32::Sleep(milliseconds) }
}

#[cfg(test)]
mod tests {
    use super::*;

    use windows::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE};
    use windows::Win32::System::Threading::{GetCurrentThread, INFINITE};

    /// `WAIT_OBJECT_0`: the wait was satisfied by the object.
    const WAIT_OBJECT_0: u32 = 0;
    /// `WAIT_TIMEOUT`: the interval elapsed with the object still unsignaled.
    const WAIT_TIMEOUT: u32 = 258;

    unsafe extern "system" fn thread_main(_parameter: *mut c_void) -> u32 {
        0
    }

    #[test]
    fn virtual_alloc_forwards_both_directions_of_the_allocation() {
        // SAFETY: a null address lets Windows choose a fresh region, released below; the flags are the documented
        // reserve-and-commit pair.
        let region = unsafe {
            VirtualAlloc(
                std::ptr::null_mut(),
                0x1000,
                (MEM_RESERVE | MEM_COMMIT).0,
                PAGE_READWRITE.0,
            )
        };
        assert!(!region.is_null(), "the forward reserves and commits");

        // SAFETY: `region` is the allocation just made here and this is its only release; MEM_RELEASE takes the base
        // of the allocation and a size of 0.
        let released = unsafe { VirtualFree(region, 0, MEM_RELEASE.0) };
        assert_ne!(released, 0, "the region is released");
    }

    #[test]
    fn create_thread_and_wait_for_single_object_forward_to_win32() {
        // SAFETY: the start routine takes a null parameter and returns at once; no attributes, default stack size,
        // no creation flags, no thread id requested. The handle is closed below.
        let thread = unsafe {
            CreateThread(
                std::ptr::null_mut(),
                0,
                Some(thread_main),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
            )
        };
        assert!(!thread.is_null(), "the forward creates a thread");

        // SAFETY: `thread` is the handle just returned; waiting with INFINITE returns once the routine has returned.
        let waited = unsafe { WaitForSingleObject(thread, INFINITE) };
        assert_eq!(waited, WAIT_OBJECT_0, "the thread ran to its return");

        // SAFETY: `thread` is the handle just waited on and this is its only close.
        let closed = unsafe { windows::Win32::Foundation::CloseHandle(HANDLE(thread)) };
        assert!(closed.is_ok(), "the handle is closed");
    }

    #[test]
    fn wait_for_single_object_forwards_an_unsignaled_result() {
        // GetCurrentThread returns a pseudo-handle for the running thread, which cannot be signaled while this test
        // runs, so a zero-millisecond wait reports the timeout rather than failing.
        // SAFETY: waiting zero milliseconds on the current thread's pseudo-handle only inspects its state.
        let waited = unsafe { WaitForSingleObject(GetCurrentThread().0, 0) };
        assert_eq!(waited, WAIT_TIMEOUT);
    }

    #[test]
    fn get_command_line_returns_the_process_line() {
        // SAFETY: the forward takes no arguments; the returned pointer is the process's own immutable command line.
        let line = unsafe { GetCommandLineW() };

        assert!(!line.is_null(), "the process has a command line");
        let mut length = 0usize;
        // SAFETY: a process command line is NUL-terminated and bounded by the system; the scan stops at the NUL and
        // caps itself so a broken return cannot run away.
        while length < 64 * 1024 && unsafe { *line.add(length) } != 0 {
            length += 1;
        }
        assert!(length > 0, "the command line is not empty");
        // SAFETY: as above: the scan stopped at or before the string's NUL, so the unit at `length` is addressable.
        assert_eq!(
            unsafe { *line.add(length) },
            0,
            "the command line is NUL-terminated"
        );
    }

    #[test]
    fn get_current_directory_forwards_a_buffer_and_its_required_size() {
        // A zero-length query reports the required size, terminator included: use it to size the buffer so a long
        // path cannot fail the test for lack of room.
        // SAFETY: a null buffer with a zero length is Win32's size query.
        let required = unsafe { GetCurrentDirectoryW(0, std::ptr::null_mut()) };
        assert!(required > 1, "the process has a current directory");
        let mut buffer = vec![0u16; required as usize];
        // SAFETY: the buffer is writable for its whole length, which is what the forward is told.
        let written = unsafe { GetCurrentDirectoryW(buffer.len() as u32, buffer.as_mut_ptr()) };
        assert!(
            written > 0,
            "the current directory fits the requested buffer"
        );
        assert!(
            (written as usize) < buffer.len(),
            "the returned length excludes the terminator"
        );
    }

    #[test]
    fn sleep_returns_after_a_bounded_interval() {
        // SAFETY: Sleep takes only a millisecond interval and touches no memory.
        unsafe { Sleep(1) };
    }
}
