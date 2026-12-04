//! The five `xapu` exports: the shared audio buffer and the coprocessor result queue.
//!
//! Every entry point currently answers as a counted stub: it reports its first call and returns `E_NOTIMPL`, except
//! `XApuGetResultCount`, which reports an empty queue.

use std::ffi::c_void;

use super::{E_NOTIMPL, first_call};

/// Connects to the coprocessor and publishes the shared buffer's base and size.
///
/// # Safety
/// The `XApuConnect` ABI: `config` is null or a readable 24-byte block, `out` is null or a writable 16-byte block, and
/// `handle` is null or a writable handle slot. The stub reads and writes nothing.
pub unsafe extern "system" fn XApuConnect(
    config: *const c_void,
    out: *mut [u64; 2],
    handle: *mut *mut c_void,
) -> i32 {
    let _ = (config, out, handle);
    first_call("XApuConnect");
    E_NOTIMPL
}

/// Queues the result a command produces.
///
/// # Safety
/// The `XApuEnqueueCommand` ABI: `handle` is null or a live connection handle, `command` is null or a readable
/// command block, and `flags` is an integer. The stub reads and writes nothing.
pub unsafe extern "system" fn XApuEnqueueCommand(
    handle: *mut c_void,
    command: *const u32,
    flags: u32,
) -> i32 {
    let _ = (handle, command, flags);
    first_call("XApuEnqueueCommand");
    E_NOTIMPL
}

/// Reports how many results are waiting to be dequeued.
///
/// # Safety
/// The `XApuGetResultCount` ABI: `handle` is null or a live connection handle, and `flags` is an integer. The stub
/// reads and writes nothing.
pub unsafe extern "system" fn XApuGetResultCount(handle: *mut c_void, flags: u32) -> u32 {
    let _ = (handle, flags);
    first_call("XApuGetResultCount");
    E_NOTIMPL as u32
}

/// Dequeues one result into the first eight bytes of `out`.
///
/// # Safety
/// The `XApuDequeueResult` ABI: `handle` is null or a live connection handle, and `out` is null or a writable
/// 0x50-byte result buffer. The stub reads and writes nothing.
pub unsafe extern "system" fn XApuDequeueResult(handle: *mut c_void, out: *mut u32) -> i32 {
    let _ = (handle, out);
    first_call("XApuDequeueResult");
    E_NOTIMPL
}

/// Disconnects from the coprocessor and frees the shared buffer.
///
/// # Safety
/// The `XApuDisconnect` ABI: `handle` is null or a live connection handle. The stub reads and writes nothing.
pub unsafe extern "system" fn XApuDisconnect(handle: *mut c_void) -> i32 {
    let _ = handle;
    first_call("XApuDisconnect");
    E_NOTIMPL
}
