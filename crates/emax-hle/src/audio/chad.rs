//! The five `chad` exports: the DSP connection the title opens beside the APU coprocessor.
//!
//! Every entry point currently answers as a counted stub: it reports its first call and returns `E_NOTIMPL`.

use std::ffi::c_void;

use super::{E_NOTIMPL, first_call};

/// Connects to the DSP with a maximum stream limit and writes the connection handle.
///
/// # Safety
/// The `XDspConnectWithMaximumStreamLimit` ABI: `buffer` and `handle` are null or writable pointers, and the remaining
/// arguments are integers. The stub reads and writes nothing.
pub unsafe extern "system" fn XDspConnectWithMaximumStreamLimit(
    buffer: *mut c_void,
    a: u32,
    b: u32,
    max_streams: u32,
    flags: u32,
    handle: *mut *mut c_void,
) -> i32 {
    let _ = (buffer, a, b, max_streams, flags, handle);
    first_call("XDspConnectWithMaximumStreamLimit");
    E_NOTIMPL
}

/// Activates the DSP and writes its three output objects.
///
/// # Safety
/// The `XDspActivate` ABI: `handle` is null or a live DSP handle, and `a`, `b` and `c` are null or writable pointer
/// slots. The stub reads and writes nothing.
pub unsafe extern "system" fn XDspActivate(
    handle: *mut c_void,
    a: *mut *mut c_void,
    b: *mut *mut c_void,
    c: *mut *mut c_void,
) -> i32 {
    let _ = (handle, a, b, c);
    first_call("XDspActivate");
    E_NOTIMPL
}

/// Submits one DSP command.
///
/// # Safety
/// The `XDspSubmitCommand` ABI: each argument is null or a pointer the caller owns for the duration of the call. The
/// stub reads and writes nothing.
pub unsafe extern "system" fn XDspSubmitCommand(
    a: *mut c_void,
    b: *mut c_void,
    c: *mut c_void,
    d: *mut c_void,
) -> i32 {
    let _ = (a, b, c, d);
    first_call("XDspSubmitCommand");
    E_NOTIMPL
}

/// Deactivates the DSP connection.
///
/// # Safety
/// The `XDspDeactivate` ABI: `handle` is null or a live DSP handle. The stub reads and writes nothing.
pub unsafe extern "system" fn XDspDeactivate(handle: *mut c_void) -> i32 {
    let _ = handle;
    first_call("XDspDeactivate");
    E_NOTIMPL
}

/// Disconnects from the DSP and frees the connection handle.
///
/// # Safety
/// The `XDspDisconnect` ABI: `handle` is null or a live DSP handle. The stub reads and writes nothing.
pub unsafe extern "system" fn XDspDisconnect(handle: *mut c_void) -> i32 {
    let _ = handle;
    first_call("XDspDisconnect");
    E_NOTIMPL
}
