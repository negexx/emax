//! The call records and their request setters and getters, as part of the offline libHttpClient HLE.
//!
//! A call is an emax-owned in-memory record reached through an opaque handle; the title's pointer is never
//! dereferenced. This slice arrives with the entry-point skeleton only: every function carries its final ABI and a stub
//! body, and the record, the registry and the process-wide defaults follow.

use std::ffi::{c_char, c_void};

use super::HcError;

/// One call record, owned by the library and reached through an opaque handle.
///
/// The fields that hold the request and the response arrive with the next slice; the record is declared here so the
/// library's registry has its element type from the start.
pub(crate) struct Call {}

/// Creates a call and writes its handle.
///
/// # Safety
/// The `HCHttpCallCreate` ABI: `call` is null or points to a writable handle slot.
pub unsafe extern "system" fn HCHttpCallCreate(_call: *mut *mut c_void) -> i32 {
    super::first_call("HCHttpCallCreate");
    HcError::Fail.hresult()
}

/// Adds a reference to a call and answers its handle, or null for an unknown handle.
///
/// # Safety
/// The `HCHttpCallDuplicateHandle` ABI: `call` is a handle the library wrote, or null; the value is never
/// dereferenced.
pub unsafe extern "system" fn HCHttpCallDuplicateHandle(_call: *mut c_void) -> *mut c_void {
    super::first_call("HCHttpCallDuplicateHandle");
    std::ptr::null_mut()
}

/// Drops one reference to a call, freeing the record with the last one.
///
/// # Safety
/// The `HCHttpCallCloseHandle` ABI: `call` is a handle the library wrote, or null; the value is never dereferenced.
pub unsafe extern "system" fn HCHttpCallCloseHandle(_call: *mut c_void) -> i32 {
    super::first_call("HCHttpCallCloseHandle");
    HcError::Fail.hresult()
}

/// Starts a call's perform operation; the `XAsyncBlock` is never read or written.
///
/// # Safety
/// The `HCHttpCallPerformAsync` ABI: `call` is a handle the library wrote, or null, and `async_block` is null or the
/// title's `XAsyncBlock`, which this function never touches.
pub unsafe extern "system" fn HCHttpCallPerformAsync(
    _call: *mut c_void,
    _async_block: *mut c_void,
) -> i32 {
    super::first_call("HCHttpCallPerformAsync");
    HcError::Fail.hresult()
}

/// Writes the call's stored request URL, or an empty string when none is set.
///
/// # Safety
/// The `HCHttpCallGetRequestUrl` ABI: `call` is a handle the library wrote, or null, and `url` is null or points to a
/// writable string-pointer slot.
pub unsafe extern "system" fn HCHttpCallGetRequestUrl(
    _call: *mut c_void,
    _url: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallGetRequestUrl");
    HcError::Fail.hresult()
}

/// Stores the call's tracing flag.
///
/// # Safety
/// The `HCHttpCallSetTracing` ABI: `call` is a handle the library wrote, or null, and `trace` is a C `bool` byte,
/// which this function never reads.
pub unsafe extern "system" fn HCHttpCallSetTracing(_call: *mut c_void, _trace: u8) -> i32 {
    super::first_call("HCHttpCallSetTracing");
    HcError::Fail.hresult()
}

/// Writes the call's stored request method and URL.
///
/// # Safety
/// The `HCHttpCallRequestGetUrl` ABI: `call` is a handle the library wrote, or null; `method` and `url` are null or
/// point to writable string-pointer slots.
pub unsafe extern "system" fn HCHttpCallRequestGetUrl(
    _call: *mut c_void,
    _method: *mut *const c_char,
    _url: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallRequestGetUrl");
    HcError::Fail.hresult()
}

/// Writes the call's stored request body and its size.
///
/// # Safety
/// The `HCHttpCallRequestGetRequestBodyBytes` ABI: `call` is a handle the library wrote, or null; `bytes` and `size`
/// are null or point to writable slots.
pub unsafe extern "system" fn HCHttpCallRequestGetRequestBodyBytes(
    _call: *mut c_void,
    _bytes: *mut *const u8,
    _size: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetRequestBodyBytes");
    HcError::Fail.hresult()
}

/// Writes the number of request headers the call holds.
///
/// # Safety
/// The `HCHttpCallRequestGetNumHeaders` ABI: `call` is a handle the library wrote, or null, and `count` is null or
/// points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallRequestGetNumHeaders(
    _call: *mut c_void,
    _count: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetNumHeaders");
    HcError::Fail.hresult()
}

/// Writes the name and value of the request header at `index`.
///
/// # Safety
/// The `HCHttpCallRequestGetHeaderAtIndex` ABI: `call` is a handle the library wrote, or null; `name` and `value` are
/// null or point to writable string-pointer slots.
pub unsafe extern "system" fn HCHttpCallRequestGetHeaderAtIndex(
    _call: *mut c_void,
    _index: u32,
    _name: *mut *const c_char,
    _value: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallRequestGetHeaderAtIndex");
    HcError::Fail.hresult()
}

/// Writes whether the call's request may be retried.
///
/// # Safety
/// The `HCHttpCallRequestGetRetryAllowed` ABI: `call` is a handle the library wrote, or is null for the process-wide
/// default; `allowed` is null or points to a writable C `bool` byte.
pub unsafe extern "system" fn HCHttpCallRequestGetRetryAllowed(
    _call: *mut c_void,
    _allowed: *mut u8,
) -> i32 {
    super::first_call("HCHttpCallRequestGetRetryAllowed");
    HcError::Fail.hresult()
}

/// Writes the call's retry cache id.
///
/// # Safety
/// The `HCHttpCallRequestGetRetryCacheId` ABI: `call` is a handle the library wrote, or null; `id` is null or points
/// to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallRequestGetRetryCacheId(
    _call: *mut c_void,
    _id: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetRetryCacheId");
    HcError::Fail.hresult()
}

/// Writes the call's retry delay in seconds.
///
/// # Safety
/// The `HCHttpCallRequestGetRetryDelay` ABI: `call` is a handle the library wrote, or is null for the process-wide
/// default; `delay` is null or points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallRequestGetRetryDelay(
    _call: *mut c_void,
    _delay: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetRetryDelay");
    HcError::Fail.hresult()
}

/// Writes the call's timeout in seconds.
///
/// # Safety
/// The `HCHttpCallRequestGetTimeout` ABI: `call` is a handle the library wrote, or is null for the process-wide
/// default; `timeout` is null or points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallRequestGetTimeout(
    _call: *mut c_void,
    _timeout: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetTimeout");
    HcError::Fail.hresult()
}

/// Writes the call's timeout window in seconds.
///
/// # Safety
/// The `HCHttpCallRequestGetTimeoutWindow` ABI: `call` is a handle the library wrote, or is null for the process-wide
/// default; `window` is null or points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallRequestGetTimeoutWindow(
    _call: *mut c_void,
    _window: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetTimeoutWindow");
    HcError::Fail.hresult()
}

/// Stores the call's request method and URL.
///
/// # Safety
/// The `HCHttpCallRequestSetUrl` ABI: `call` is a handle the library wrote, or null; `method` and `url` are null or
/// point to NUL-terminated strings the function only reads.
pub unsafe extern "system" fn HCHttpCallRequestSetUrl(
    _call: *mut c_void,
    _method: *const c_char,
    _url: *const c_char,
) -> i32 {
    super::first_call("HCHttpCallRequestSetUrl");
    HcError::Fail.hresult()
}

/// Stores a request header, replacing the value of an existing name that differs only in ASCII case.
///
/// # Safety
/// The `HCHttpCallRequestSetHeader` ABI: `call` is a handle the library wrote, or null; `name` and `value` are null or
/// point to NUL-terminated strings the function only reads; `allow_tracing` is a C `bool` byte.
pub unsafe extern "system" fn HCHttpCallRequestSetHeader(
    _call: *mut c_void,
    _name: *const c_char,
    _value: *const c_char,
    _allow_tracing: u8,
) -> i32 {
    super::first_call("HCHttpCallRequestSetHeader");
    HcError::Fail.hresult()
}

/// Stores the call's request body as exactly `size` bytes.
///
/// # Safety
/// The `HCHttpCallRequestSetRequestBodyBytes` ABI: `call` is a handle the library wrote, or null; `bytes` is null or
/// points to `size` readable bytes.
pub unsafe extern "system" fn HCHttpCallRequestSetRequestBodyBytes(
    _call: *mut c_void,
    _bytes: *const u8,
    _size: u32,
) -> i32 {
    super::first_call("HCHttpCallRequestSetRequestBodyBytes");
    HcError::Fail.hresult()
}

/// Stores the call's request body as the bytes of a string, without its NUL.
///
/// # Safety
/// The `HCHttpCallRequestSetRequestBodyString` ABI: `call` is a handle the library wrote, or null; `body` is null or a
/// NUL-terminated string the function only reads.
pub unsafe extern "system" fn HCHttpCallRequestSetRequestBodyString(
    _call: *mut c_void,
    _body: *const c_char,
) -> i32 {
    super::first_call("HCHttpCallRequestSetRequestBodyString");
    HcError::Fail.hresult()
}

/// Stores whether the call's request may be retried.
///
/// # Safety
/// The `HCHttpCallRequestSetRetryAllowed` ABI: `call` is a handle the library wrote, or is null to set the
/// process-wide default; `allowed` is a C `bool` byte, where any non-zero value means true.
pub unsafe extern "system" fn HCHttpCallRequestSetRetryAllowed(
    _call: *mut c_void,
    _allowed: u8,
) -> i32 {
    super::first_call("HCHttpCallRequestSetRetryAllowed");
    HcError::Fail.hresult()
}

/// Stores the call's retry cache id.
///
/// # Safety
/// The `HCHttpCallRequestSetRetryCacheId` ABI: `call` is a handle the library wrote, or null; `id` is a plain value.
pub unsafe extern "system" fn HCHttpCallRequestSetRetryCacheId(
    _call: *mut c_void,
    _id: u32,
) -> i32 {
    super::first_call("HCHttpCallRequestSetRetryCacheId");
    HcError::Fail.hresult()
}

/// Stores the call's retry delay in seconds.
///
/// # Safety
/// The `HCHttpCallRequestSetRetryDelay` ABI: `call` is a handle the library wrote, or is null to set the process-wide
/// default; `delay` is a plain value.
pub unsafe extern "system" fn HCHttpCallRequestSetRetryDelay(
    _call: *mut c_void,
    _delay: u32,
) -> i32 {
    super::first_call("HCHttpCallRequestSetRetryDelay");
    HcError::Fail.hresult()
}

/// Stores the call's timeout in seconds.
///
/// # Safety
/// The `HCHttpCallRequestSetTimeout` ABI: `call` is a handle the library wrote, or is null to set the process-wide
/// default; `timeout` is a plain value.
pub unsafe extern "system" fn HCHttpCallRequestSetTimeout(
    _call: *mut c_void,
    _timeout: u32,
) -> i32 {
    super::first_call("HCHttpCallRequestSetTimeout");
    HcError::Fail.hresult()
}

/// Stores the call's timeout window in seconds.
///
/// # Safety
/// The `HCHttpCallRequestSetTimeoutWindow` ABI: `call` is a handle the library wrote, or is null to set the
/// process-wide default; `window` is a plain value.
pub unsafe extern "system" fn HCHttpCallRequestSetTimeoutWindow(
    _call: *mut c_void,
    _window: u32,
) -> i32 {
    super::first_call("HCHttpCallRequestSetTimeoutWindow");
    HcError::Fail.hresult()
}
