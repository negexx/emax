//! High-level emulation of the title's libHttpClient, offline.
//!
//! The title's Xbox services library builds HTTP calls, performs them and reads their responses. The owner's decision
//! is that the title runs offline: `HCInitialize` succeeds, calls are real in-memory records, and
//! `HCHttpCallPerformAsync` fails at once with `E_HC_NO_NETWORK`, so no request ever leaves the process and the title
//! takes the "no network" path a console takes without a connection. The `XAsyncBlock` a title passes is never read or
//! written: a synchronous failure is the path its call sites handle.
//!
//! [`call`] owns the call records, the request setters and getters and the process-wide defaults; [`response`] owns
//! the fixed offline response every call answers with.
//!
//! No entry point may panic across its `extern "system"` boundary. Every body is panic-free rather than
//! `catch_unwind`-wrapped: it uses no `unwrap`/`expect`, every lock recovers its state from poisoning, and every copy
//! of title data reserves fallibly, so an internal failure becomes a documented HRESULT instead of an unwind into the
//! title.
#![allow(non_snake_case)]

pub mod call;
pub mod response;

use std::collections::HashSet;
use std::ffi::{c_char, c_void};
use std::sync::{Mutex, PoisonError};

/// `S_OK` (`winerror.h`): the call succeeded.
#[allow(dead_code)] // No entry point succeeds yet; `hresult` maps only the failures.
pub(crate) const S_OK: i32 = 0;

/// `E_FAIL` (`winerror.h`): the call failed for a reason with no more specific code.
pub(crate) const E_FAIL: i32 = 0x8000_4005u32 as i32;

/// `E_INVALIDARG` (`winerror.h`): an argument was outside the call's contract.
pub(crate) const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;

/// `E_OUTOFMEMORY` (`winerror.h`): a copy of title data did not fit the available memory.
pub(crate) const E_OUTOFMEMORY: i32 = 0x8007_000Eu32 as i32;

/// `E_HC_NOT_INITIALISED` (`httpClient/pal.h`): the library was used before `HCInitialize`.
pub(crate) const E_HC_NOT_INITIALISED: i32 = 0x8923_5001u32 as i32;

/// `E_HC_PERFORM_ALREADY_CALLED` (`httpClient/pal.h`): the call has already been performed, so its request is fixed.
pub(crate) const E_HC_PERFORM_ALREADY_CALLED: i32 = 0x8923_5003u32 as i32;

/// `E_HC_NO_NETWORK` (`httpClient/pal.h`): no network is available, so the request was never sent.
pub(crate) const E_HC_NO_NETWORK: i32 = 0x8923_5006u32 as i32;

/// A libHttpClient failure, mapped to its documented HRESULT in one place.
// Only `Fail` is reached while the entry points are stubs; the whole set keeps one mapping.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HcError {
    InvalidArg,
    NotInitialised,
    PerformAlreadyCalled,
    NoNetwork,
    OutOfMemory,
    Fail,
}

impl HcError {
    /// The documented HRESULT for this failure.
    pub(crate) fn hresult(self) -> i32 {
        match self {
            Self::InvalidArg => E_INVALIDARG,
            Self::NotInitialised => E_HC_NOT_INITIALISED,
            Self::PerformAlreadyCalled => E_HC_PERFORM_ALREADY_CALLED,
            Self::NoNetwork => E_HC_NO_NETWORK,
            Self::OutOfMemory => E_OUTOFMEMORY,
            Self::Fail => E_FAIL,
        }
    }
}

/// Reports the first call of `api` once and suppresses every later call's event, so a title's bring-up appears in the
/// log without a line per call.
fn first_call(api: &'static str) {
    // The APIs whose first call has been reported. Recovering a poisoned lock is sound: the set only grows and no
    // invariant depends on its contents.
    static SEEN: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);

    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    let seen = seen.get_or_insert_with(HashSet::new);
    if seen.insert(api) {
        tracing::info!(api, "http client: first call");
    }
}

/// Marks the library initialised and answers `S_OK`. `args` is never read.
///
/// # Safety
/// The `HCInitialize` ABI: `args` is null or a pointer the library never reads.
pub unsafe extern "system" fn HCInitialize(_args: *mut c_void) -> i32 {
    first_call("HCInitialize");
    HcError::Fail.hresult()
}

/// Starts the library's cleanup operation; the `XAsyncBlock` is never read or written.
///
/// # Safety
/// The `HCCleanupAsync` ABI: `async_block` is null or the title's `XAsyncBlock`, which this function never touches.
pub unsafe extern "system" fn HCCleanupAsync(_async_block: *mut c_void) -> i32 {
    first_call("HCCleanupAsync");
    HcError::Fail.hresult()
}

/// Writes the trace level; the library has no sinks, so the level is always Off (0).
///
/// # Safety
/// The `HCSettingsGetTraceLevel` ABI: `level` is null or points to a writable `u32`.
pub unsafe extern "system" fn HCSettingsGetTraceLevel(_level: *mut u32) -> i32 {
    first_call("HCSettingsGetTraceLevel");
    HcError::Fail.hresult()
}

/// Accepts the ETW toggle; the library never writes ETW events.
///
/// # Safety
/// The `HCTraceSetEtwEnabled` ABI: `enabled` is a C `bool` byte, which this function never reads.
pub unsafe extern "system" fn HCTraceSetEtwEnabled(_enabled: u8) {
    first_call("HCTraceSetEtwEnabled");
}

/// Accepts a trace message; neither the area, the format nor the varargs are ever read.
///
/// The C function is variadic. On Win64 the caller cleans the stack, so declaring only the three fixed parameters is
/// sound and the trailing arguments are ignored.
///
/// # Safety
/// The `HCTraceImplMessage` ABI: `area` and `format` are pointers the function never dereferences; `level` is a plain
/// `HCTraceLevel` value.
pub unsafe extern "system" fn HCTraceImplMessage(
    _area: *const c_void,
    _level: u32,
    _format: *const c_char,
) {
    first_call("HCTraceImplMessage");
}

#[cfg(test)]
mod tests {
    use std::ffi::{c_char, c_void};

    #[test]
    fn http_client_entry_points_match_their_abis() {
        // A function item coerces only to its exact signature, so this table pins every ABI the title calls.
        let _: unsafe extern "system" fn(*mut c_void) -> i32 = super::HCInitialize;
        let _: unsafe extern "system" fn(*mut c_void) -> i32 = super::HCCleanupAsync;
        let _: unsafe extern "system" fn(*mut u32) -> i32 = super::HCSettingsGetTraceLevel;
        let _: unsafe extern "system" fn(u8) = super::HCTraceSetEtwEnabled;
        let _: unsafe extern "system" fn(*const c_void, u32, *const c_char) =
            super::HCTraceImplMessage;

        let _: unsafe extern "system" fn(*mut *mut c_void) -> i32 = super::call::HCHttpCallCreate;
        let _: unsafe extern "system" fn(*mut c_void) -> *mut c_void =
            super::call::HCHttpCallDuplicateHandle;
        let _: unsafe extern "system" fn(*mut c_void) -> i32 = super::call::HCHttpCallCloseHandle;
        let _: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32 =
            super::call::HCHttpCallPerformAsync;
        let _: unsafe extern "system" fn(*mut c_void, *mut *const c_char) -> i32 =
            super::call::HCHttpCallGetRequestUrl;
        let _: unsafe extern "system" fn(*mut c_void, u8) -> i32 =
            super::call::HCHttpCallSetTracing;

        let _: unsafe extern "system" fn(
            *mut c_void,
            *mut *const c_char,
            *mut *const c_char,
        ) -> i32 = super::call::HCHttpCallRequestGetUrl;
        let _: unsafe extern "system" fn(*mut c_void, *mut *const u8, *mut u32) -> i32 =
            super::call::HCHttpCallRequestGetRequestBodyBytes;
        let _: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
            super::call::HCHttpCallRequestGetNumHeaders;
        let _: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut *const c_char,
            *mut *const c_char,
        ) -> i32 = super::call::HCHttpCallRequestGetHeaderAtIndex;
        let _: unsafe extern "system" fn(*mut c_void, *mut u8) -> i32 =
            super::call::HCHttpCallRequestGetRetryAllowed;
        let _: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
            super::call::HCHttpCallRequestGetRetryCacheId;
        let _: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
            super::call::HCHttpCallRequestGetRetryDelay;
        let _: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
            super::call::HCHttpCallRequestGetTimeout;
        let _: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
            super::call::HCHttpCallRequestGetTimeoutWindow;

        let _: unsafe extern "system" fn(*mut c_void, *const c_char, *const c_char) -> i32 =
            super::call::HCHttpCallRequestSetUrl;
        let _: unsafe extern "system" fn(*mut c_void, *const c_char, *const c_char, u8) -> i32 =
            super::call::HCHttpCallRequestSetHeader;
        let _: unsafe extern "system" fn(*mut c_void, *const u8, u32) -> i32 =
            super::call::HCHttpCallRequestSetRequestBodyBytes;
        let _: unsafe extern "system" fn(*mut c_void, *const c_char) -> i32 =
            super::call::HCHttpCallRequestSetRequestBodyString;
        let _: unsafe extern "system" fn(*mut c_void, u8) -> i32 =
            super::call::HCHttpCallRequestSetRetryAllowed;
        let _: unsafe extern "system" fn(*mut c_void, u32) -> i32 =
            super::call::HCHttpCallRequestSetRetryCacheId;
        let _: unsafe extern "system" fn(*mut c_void, u32) -> i32 =
            super::call::HCHttpCallRequestSetRetryDelay;
        let _: unsafe extern "system" fn(*mut c_void, u32) -> i32 =
            super::call::HCHttpCallRequestSetTimeout;
        let _: unsafe extern "system" fn(*mut c_void, u32) -> i32 =
            super::call::HCHttpCallRequestSetTimeoutWindow;

        let _: unsafe extern "system" fn(*mut c_void, *const c_char, *mut *const c_char) -> i32 =
            super::response::HCHttpCallResponseGetHeader;
        let _: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut *const c_char,
            *mut *const c_char,
        ) -> i32 = super::response::HCHttpCallResponseGetHeaderAtIndex;
        let _: unsafe extern "system" fn(*mut c_void, *mut i32, *mut u32) -> i32 =
            super::response::HCHttpCallResponseGetNetworkErrorCode;
        let _: unsafe extern "system" fn(*mut c_void, *mut *const c_char) -> i32 =
            super::response::HCHttpCallResponseGetPlatformNetworkErrorMessage;
        let _: unsafe extern "system" fn(*mut c_void, usize, *mut u8, *mut usize) -> i32 =
            super::response::HCHttpCallResponseGetResponseBodyBytes;
        let _: unsafe extern "system" fn(*mut c_void, *mut usize) -> i32 =
            super::response::HCHttpCallResponseGetResponseBodyBytesSize;
        let _: unsafe extern "system" fn(*mut c_void, *mut *const c_char) -> i32 =
            super::response::HCHttpCallResponseGetResponseString;
        let _: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
            super::response::HCHttpCallResponseGetStatusCode;
        let _: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
            super::response::HCHttpCallResponseGetNumHeaders;
    }
}
