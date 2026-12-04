//! The nine response getters, as part of the offline libHttpClient HLE.
//!
//! Every call answers the same fixed offline response. This slice arrives with the entry-point skeleton only: every
//! function carries its final ABI and a stub body, and the fixed response follows.

use std::ffi::{c_char, c_void};

use super::HcError;

/// Writes the value of the response header `name`, or null when the response has no such header.
///
/// # Safety
/// The `HCHttpCallResponseGetHeader` ABI: `call` is a handle the library wrote, or null; `name` is null or a
/// NUL-terminated string the function only reads; `value` is null or points to a writable string-pointer slot.
pub unsafe extern "system" fn HCHttpCallResponseGetHeader(
    _call: *mut c_void,
    _name: *const c_char,
    _value: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallResponseGetHeader");
    HcError::Fail.hresult()
}

/// Writes the name and value of the response header at `index`, which the offline response never has.
///
/// # Safety
/// The `HCHttpCallResponseGetHeaderAtIndex` ABI: `call` is a handle the library wrote, or null; `name` and `value` are
/// null or point to writable string-pointer slots.
pub unsafe extern "system" fn HCHttpCallResponseGetHeaderAtIndex(
    _call: *mut c_void,
    _index: u32,
    _name: *mut *const c_char,
    _value: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallResponseGetHeaderAtIndex");
    HcError::Fail.hresult()
}

/// Writes the network error the perform ended with, and the platform-specific error number.
///
/// # Safety
/// The `HCHttpCallResponseGetNetworkErrorCode` ABI: `call` is a handle the library wrote, or null; `error` and
/// `platform_error` are null or point to writable slots.
pub unsafe extern "system" fn HCHttpCallResponseGetNetworkErrorCode(
    _call: *mut c_void,
    _error: *mut i32,
    _platform_error: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallResponseGetNetworkErrorCode");
    HcError::Fail.hresult()
}

/// Writes the platform-specific network error message.
///
/// # Safety
/// The `HCHttpCallResponseGetPlatformNetworkErrorMessage` ABI: `call` is a handle the library wrote, or null;
/// `message` is null or points to a writable string-pointer slot.
pub unsafe extern "system" fn HCHttpCallResponseGetPlatformNetworkErrorMessage(
    _call: *mut c_void,
    _message: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallResponseGetPlatformNetworkErrorMessage");
    HcError::Fail.hresult()
}

/// Writes at most `buffer_size` response body bytes and the count actually written.
///
/// # Safety
/// The `HCHttpCallResponseGetResponseBodyBytes` ABI: `call` is a handle the library wrote, or null; `buffer` is null
/// or points to `buffer_size` writable bytes; `buffer_used` is null or points to a writable `usize`.
pub unsafe extern "system" fn HCHttpCallResponseGetResponseBodyBytes(
    _call: *mut c_void,
    _buffer_size: usize,
    _buffer: *mut u8,
    _buffer_used: *mut usize,
) -> i32 {
    super::first_call("HCHttpCallResponseGetResponseBodyBytes");
    HcError::Fail.hresult()
}

/// Writes the response body's size in bytes.
///
/// # Safety
/// The `HCHttpCallResponseGetResponseBodyBytesSize` ABI: `call` is a handle the library wrote, or null; `size` is
/// null or points to a writable `usize`.
pub unsafe extern "system" fn HCHttpCallResponseGetResponseBodyBytesSize(
    _call: *mut c_void,
    _size: *mut usize,
) -> i32 {
    super::first_call("HCHttpCallResponseGetResponseBodyBytesSize");
    HcError::Fail.hresult()
}

/// Writes the response body as a NUL-terminated string.
///
/// # Safety
/// The `HCHttpCallResponseGetResponseString` ABI: `call` is a handle the library wrote, or null; `response` is null
/// or points to a writable string-pointer slot.
pub unsafe extern "system" fn HCHttpCallResponseGetResponseString(
    _call: *mut c_void,
    _response: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallResponseGetResponseString");
    HcError::Fail.hresult()
}

/// Writes the response's HTTP status code.
///
/// # Safety
/// The `HCHttpCallResponseGetStatusCode` ABI: `call` is a handle the library wrote, or null; `status` is null or
/// points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallResponseGetStatusCode(
    _call: *mut c_void,
    _status: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallResponseGetStatusCode");
    HcError::Fail.hresult()
}

/// Writes the number of response headers the call holds.
///
/// # Safety
/// The `HCHttpCallResponseGetNumHeaders` ABI: `call` is a handle the library wrote, or null; `count` is null or
/// points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallResponseGetNumHeaders(
    _call: *mut c_void,
    _count: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallResponseGetNumHeaders");
    HcError::Fail.hresult()
}
