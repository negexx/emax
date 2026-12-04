//! The nine response getters, as part of the offline libHttpClient HLE.
//!
//! Every call answers the same fixed offline response: network error `E_HC_NO_NETWORK`, platform error 0, status 0,
//! no headers and an empty body. The response is the same whether or not the call was performed, so a getter can
//! never expose a half-built state.

use std::ffi::{CStr, c_char, c_void};
use std::ptr;

use super::{E_HC_NO_NETWORK, HcError, S_OK};

/// The empty string the fixed response's message and body point at.
static EMPTY: &CStr = c"";

/// Whether `handle` names a live call. The value is only ever used as a registry key.
fn known(handle: *mut c_void) -> bool {
    super::with_library(|library| library.calls.contains_key(&(handle as usize)))
}

/// Writes the value of the response header `name`, or null when the response has no such header.
///
/// # Safety
/// The `HCHttpCallResponseGetHeader` ABI: `call` is a handle the library wrote, or null; `name` is null or a
/// NUL-terminated string the function only reads; `value` is null or points to a writable string-pointer slot.
pub unsafe extern "system" fn HCHttpCallResponseGetHeader(
    call: *mut c_void,
    name: *const c_char,
    value: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallResponseGetHeader");
    if !known(call) {
        return HcError::InvalidArg.hresult();
    }
    if name.is_null() || value.is_null() {
        return HcError::InvalidArg.hresult();
    }
    // SAFETY: `value` is non-null and, by the ABI contract above, points to a writable string-pointer slot.
    unsafe { value.write(ptr::null()) };
    S_OK
}

/// Writes the name and value of the response header at `index`, which the offline response never has.
///
/// # Safety
/// The `HCHttpCallResponseGetHeaderAtIndex` ABI: `call` is a handle the library wrote, or null; `name` and `value` are
/// null or point to writable string-pointer slots.
pub unsafe extern "system" fn HCHttpCallResponseGetHeaderAtIndex(
    call: *mut c_void,
    _index: u32,
    name: *mut *const c_char,
    value: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallResponseGetHeaderAtIndex");
    if !known(call) {
        return HcError::InvalidArg.hresult();
    }
    if name.is_null() || value.is_null() {
        return HcError::InvalidArg.hresult();
    }
    // The offline response has no headers. This is the one getter that writes on failure: the documented "no such
    // header" result is a null name and a null value.
    // SAFETY: `name` and `value` are non-null and, by the ABI contract above, point to writable string-pointer slots.
    unsafe {
        name.write(ptr::null());
        value.write(ptr::null());
    }
    HcError::InvalidArg.hresult()
}

/// Writes the network error the perform ended with, and the platform-specific error number.
///
/// # Safety
/// The `HCHttpCallResponseGetNetworkErrorCode` ABI: `call` is a handle the library wrote, or null; `error` and
/// `platform_error` are null or point to writable slots.
pub unsafe extern "system" fn HCHttpCallResponseGetNetworkErrorCode(
    call: *mut c_void,
    error: *mut i32,
    platform_error: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallResponseGetNetworkErrorCode");
    if !known(call) {
        return HcError::InvalidArg.hresult();
    }
    if error.is_null() || platform_error.is_null() {
        return HcError::InvalidArg.hresult();
    }
    // SAFETY: `error` and `platform_error` are non-null and, by the ABI contract above, point to writable slots.
    unsafe {
        error.write(E_HC_NO_NETWORK);
        platform_error.write(0);
    }
    S_OK
}

/// Writes the platform-specific network error message; the offline response's is empty.
///
/// # Safety
/// The `HCHttpCallResponseGetPlatformNetworkErrorMessage` ABI: `call` is a handle the library wrote, or null;
/// `message` is null or points to a writable string-pointer slot.
pub unsafe extern "system" fn HCHttpCallResponseGetPlatformNetworkErrorMessage(
    call: *mut c_void,
    message: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallResponseGetPlatformNetworkErrorMessage");
    if !known(call) {
        return HcError::InvalidArg.hresult();
    }
    if message.is_null() {
        return HcError::InvalidArg.hresult();
    }
    // SAFETY: `message` is non-null and, by the ABI contract above, points to a writable string-pointer slot. The
    // string is a `'static` empty `CStr`, so the pointer stays readable for the process's lifetime.
    unsafe { message.write(EMPTY.as_ptr()) };
    S_OK
}

/// Writes at most `buffer_size` response body bytes and the count actually written; both are zero, and `buffer` is
/// never written.
///
/// # Safety
/// The `HCHttpCallResponseGetResponseBodyBytes` ABI: `call` is a handle the library wrote, or null; `buffer` is null
/// or points to `buffer_size` writable bytes; `buffer_used` is null or points to a writable `usize`.
pub unsafe extern "system" fn HCHttpCallResponseGetResponseBodyBytes(
    call: *mut c_void,
    _buffer_size: usize,
    _buffer: *mut u8,
    buffer_used: *mut usize,
) -> i32 {
    super::first_call("HCHttpCallResponseGetResponseBodyBytes");
    if !known(call) {
        return HcError::InvalidArg.hresult();
    }
    // The signature documents `buffer` as `_Out_writes_bytes_to_opt_` and `buffer_used` as optional, so neither is a
    // required output; the empty body writes no bytes, and a non-null count reads back 0.
    if !buffer_used.is_null() {
        // SAFETY: `buffer_used` is non-null and, by the ABI contract above, points to a writable `usize`.
        unsafe { buffer_used.write(0) };
    }
    S_OK
}

/// Writes the response body's size in bytes; the offline response's is zero.
///
/// # Safety
/// The `HCHttpCallResponseGetResponseBodyBytesSize` ABI: `call` is a handle the library wrote, or null; `size` is
/// null or points to a writable `usize`.
pub unsafe extern "system" fn HCHttpCallResponseGetResponseBodyBytesSize(
    call: *mut c_void,
    size: *mut usize,
) -> i32 {
    super::first_call("HCHttpCallResponseGetResponseBodyBytesSize");
    if !known(call) {
        return HcError::InvalidArg.hresult();
    }
    if size.is_null() {
        return HcError::InvalidArg.hresult();
    }
    // SAFETY: `size` is non-null and, by the ABI contract above, points to a writable `usize`.
    unsafe { size.write(0) };
    S_OK
}

/// Writes the response body as a NUL-terminated string; the offline response's is empty.
///
/// # Safety
/// The `HCHttpCallResponseGetResponseString` ABI: `call` is a handle the library wrote, or null; `response` is null
/// or points to a writable string-pointer slot.
pub unsafe extern "system" fn HCHttpCallResponseGetResponseString(
    call: *mut c_void,
    response: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallResponseGetResponseString");
    if !known(call) {
        return HcError::InvalidArg.hresult();
    }
    if response.is_null() {
        return HcError::InvalidArg.hresult();
    }
    // SAFETY: `response` is non-null and, by the ABI contract above, points to a writable string-pointer slot. The
    // string is a `'static` empty `CStr`, so the pointer stays readable for the process's lifetime.
    unsafe { response.write(EMPTY.as_ptr()) };
    S_OK
}

/// Writes the response's HTTP status code; the offline response's is zero.
///
/// # Safety
/// The `HCHttpCallResponseGetStatusCode` ABI: `call` is a handle the library wrote, or null; `status` is null or
/// points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallResponseGetStatusCode(
    call: *mut c_void,
    status: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallResponseGetStatusCode");
    if !known(call) {
        return HcError::InvalidArg.hresult();
    }
    if status.is_null() {
        return HcError::InvalidArg.hresult();
    }
    // SAFETY: `status` is non-null and, by the ABI contract above, points to a writable `u32`.
    unsafe { status.write(0) };
    S_OK
}

/// Writes the number of response headers the call holds; the offline response has none.
///
/// # Safety
/// The `HCHttpCallResponseGetNumHeaders` ABI: `call` is a handle the library wrote, or null; `count` is null or
/// points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallResponseGetNumHeaders(
    call: *mut c_void,
    count: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallResponseGetNumHeaders");
    if !known(call) {
        return HcError::InvalidArg.hresult();
    }
    if count.is_null() {
        return HcError::InvalidArg.hresult();
    }
    // SAFETY: `count` is non-null and, by the ABI contract above, points to a writable `u32`.
    unsafe { count.write(0) };
    S_OK
}

#[cfg(test)]
mod tests {
    // These tests share the process-wide http client state (the initialised flag and the call registry); they need
    // nextest's process-per-test isolation, because plain `cargo test` interleaves them.
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr;

    use crate::http_client::call::{
        HCHttpCallCloseHandle, HCHttpCallCreate, HCHttpCallPerformAsync,
    };
    use crate::http_client::{E_HC_NO_NETWORK, E_INVALIDARG, HCInitialize, S_OK};

    use super::*;

    fn create() -> *mut c_void {
        // SAFETY: `HCInitialize` never reads its argument.
        assert_eq!(unsafe { HCInitialize(ptr::null_mut()) }, S_OK);
        let mut handle = ptr::null_mut();
        // SAFETY: `handle` is a writable handle slot.
        assert_eq!(unsafe { HCHttpCallCreate(&mut handle) }, S_OK, "create");
        assert!(!handle.is_null(), "create writes a handle");
        handle
    }

    fn perform(handle: *mut c_void) {
        let mut block = [0xA5u8; 0x38];
        // SAFETY: `block` is a writable 0x38-byte block the function never touches.
        assert_eq!(
            unsafe { HCHttpCallPerformAsync(handle, block.as_mut_ptr().cast()) },
            E_HC_NO_NETWORK
        );
        assert_eq!(block, [0xA5u8; 0x38], "perform never writes its block");
    }

    fn close(handle: *mut c_void) {
        // SAFETY: `handle` is a live call handle the tests opened.
        assert_eq!(unsafe { HCHttpCallCloseHandle(handle) }, S_OK);
    }

    fn read_c(pointer: *const c_char) -> Vec<u8> {
        assert!(!pointer.is_null(), "a successful getter writes a string");
        // SAFETY: the response getters return a static NUL-terminated string.
        unsafe { CStr::from_ptr(pointer) }.to_bytes().to_vec()
    }

    /// Asserts the fixed offline response on one call, before or after perform.
    fn assert_fixed_response(handle: *mut c_void) {
        let mut error = -1i32;
        let mut platform_error = u32::MAX;
        // SAFETY: both slots are writable; the handle is a live call.
        assert_eq!(
            unsafe {
                HCHttpCallResponseGetNetworkErrorCode(handle, &mut error, &mut platform_error)
            },
            S_OK
        );
        assert_eq!(error, E_HC_NO_NETWORK, "network error");
        assert_eq!(platform_error, 0, "platform error");

        let mut status = u32::MAX;
        // SAFETY: `status` is a writable u32; the handle is a live call.
        assert_eq!(
            unsafe { HCHttpCallResponseGetStatusCode(handle, &mut status) },
            S_OK
        );
        assert_eq!(status, 0);

        let mut headers = u32::MAX;
        // SAFETY: `headers` is a writable u32; the handle is a live call.
        assert_eq!(
            unsafe { HCHttpCallResponseGetNumHeaders(handle, &mut headers) },
            S_OK
        );
        assert_eq!(headers, 0, "the offline response has no headers");

        let mut size = usize::MAX;
        // SAFETY: `size` is a writable usize; the handle is a live call.
        assert_eq!(
            unsafe { HCHttpCallResponseGetResponseBodyBytesSize(handle, &mut size) },
            S_OK
        );
        assert_eq!(size, 0, "the offline response has an empty body");

        let mut message = ptr::null();
        // SAFETY: `message` is a writable string-pointer slot; the handle is a live call.
        assert_eq!(
            unsafe { HCHttpCallResponseGetPlatformNetworkErrorMessage(handle, &mut message) },
            S_OK
        );
        assert!(
            read_c(message).is_empty(),
            "the platform message is an empty string"
        );

        let mut response = ptr::null();
        // SAFETY: `response` is a writable string-pointer slot; the handle is a live call.
        assert_eq!(
            unsafe { HCHttpCallResponseGetResponseString(handle, &mut response) },
            S_OK
        );
        assert!(
            read_c(response).is_empty(),
            "the response string is an empty string"
        );

        let sentinel = ptr::dangling::<c_char>();
        let mut value = sentinel;
        // SAFETY: `value` is a writable string-pointer slot; the name is a readable NUL-terminated string.
        assert_eq!(
            unsafe { HCHttpCallResponseGetHeader(handle, c"x".as_ptr(), &mut value) },
            S_OK
        );
        assert!(value.is_null(), "a missing response header reads as null");

        let mut name = sentinel;
        let mut header_value = sentinel;
        // SAFETY: both slots are writable string-pointer slots; the handle is a live call.
        assert_eq!(
            unsafe { HCHttpCallResponseGetHeaderAtIndex(handle, 0, &mut name, &mut header_value) },
            E_INVALIDARG
        );
        assert!(name.is_null(), "the offline response has no header names");
        assert!(
            header_value.is_null(),
            "the offline response has no header values"
        );

        let mut used = usize::MAX;
        // SAFETY: a null buffer is allowed; `used` is a writable usize.
        assert_eq!(
            unsafe {
                HCHttpCallResponseGetResponseBodyBytes(handle, 0, ptr::null_mut(), &mut used)
            },
            S_OK
        );
        assert_eq!(used, 0);

        let mut buffer = [0x5Au8; 4];
        // SAFETY: `buffer` is a writable 4-byte buffer the function must not write, and the used count is null.
        assert_eq!(
            unsafe {
                HCHttpCallResponseGetResponseBodyBytes(
                    handle,
                    buffer.len(),
                    buffer.as_mut_ptr(),
                    ptr::null_mut(),
                )
            },
            S_OK
        );
        assert_eq!(buffer, [0x5Au8; 4], "an empty body writes no bytes");
    }

    #[test]
    fn response_is_the_fixed_offline_response() {
        let handle = create();
        assert_fixed_response(handle);
        perform(handle);
        assert_fixed_response(handle);
        close(handle);
    }

    #[test]
    fn response_getters_reject_an_unknown_call() {
        // SAFETY: `HCInitialize` never reads its argument.
        assert_eq!(unsafe { HCInitialize(ptr::null_mut()) }, S_OK);
        let unknown = ptr::without_provenance_mut::<c_void>(0x1000);
        let mut text = ptr::dangling::<c_char>();
        let mut header_value = ptr::dangling::<c_char>();
        let mut error = -1i32;
        let mut platform_error = u32::MAX;
        let mut size = usize::MAX;
        let mut used = usize::MAX;
        // SAFETY: the handle is fabricated and only ever used as a registry key, never dereferenced; every
        // out-pointer is a valid writable slot and every string argument is NUL-terminated.
        unsafe {
            assert_eq!(
                HCHttpCallResponseGetNetworkErrorCode(unknown, &mut error, &mut platform_error),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetPlatformNetworkErrorMessage(unknown, &mut text),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetStatusCode(unknown, &mut platform_error),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetNumHeaders(unknown, &mut platform_error),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetHeaderAtIndex(unknown, 0, &mut text, &mut header_value),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetHeader(unknown, c"x".as_ptr(), &mut text),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetResponseBodyBytesSize(unknown, &mut size),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetResponseBodyBytes(unknown, 0, ptr::null_mut(), &mut used,),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetResponseString(unknown, &mut text),
                E_INVALIDARG
            );
        }
    }

    #[test]
    fn response_getters_reject_null_required_outputs() {
        let handle = create();
        let sentinel = ptr::dangling::<c_char>();
        let mut text = sentinel;
        let mut error = 9i32;
        let mut platform_error = 9u32;
        // SAFETY: each call passes one valid slot and one null required out-pointer, which is the case under
        // test; the handle is a live call.
        unsafe {
            assert_eq!(
                HCHttpCallResponseGetNetworkErrorCode(handle, ptr::null_mut(), &mut platform_error),
                E_INVALIDARG
            );
            assert_eq!(platform_error, 9, "a null required output writes nothing");
            assert_eq!(
                HCHttpCallResponseGetNetworkErrorCode(handle, &mut error, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(error, 9, "a null required output writes nothing");
            assert_eq!(
                HCHttpCallResponseGetPlatformNetworkErrorMessage(handle, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetStatusCode(handle, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetNumHeaders(handle, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetResponseBodyBytesSize(handle, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetResponseBodyBytes(handle, 0, ptr::null_mut(), ptr::null_mut(),),
                S_OK,
                "the buffer and used count are never required"
            );
            assert_eq!(
                HCHttpCallResponseGetHeader(handle, ptr::null(), &mut text),
                E_INVALIDARG,
                "the header name is required"
            );
            assert_eq!(text, sentinel, "a null name writes nothing");
            assert_eq!(
                HCHttpCallResponseGetHeader(handle, c"x".as_ptr(), ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallResponseGetHeaderAtIndex(handle, 0, ptr::null_mut(), &mut text),
                E_INVALIDARG
            );
            assert_eq!(text, sentinel, "a null name writes nothing");
            assert_eq!(
                HCHttpCallResponseGetHeaderAtIndex(handle, 0, &mut text, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(text, sentinel, "a null value writes nothing");
            assert_eq!(
                HCHttpCallResponseGetResponseString(handle, ptr::null_mut()),
                E_INVALIDARG,
                "the title passes a null response pointer at one site"
            );
        }
        close(handle);
    }
}
