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

use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_void};
use std::sync::{Mutex, MutexGuard, PoisonError};

use call::Call;

/// `S_OK` (`winerror.h`): the call succeeded.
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

/// The longest method, URL, header name or header value the library stores, its NUL included.
pub(crate) const STRING_CAP: usize = 64 * 1024;

/// The largest request body the library stores, in bytes (or in bytes plus NUL for a body string).
pub(crate) const BODY_CAP: usize = 16 * 1024 * 1024;

/// A libHttpClient failure, mapped to its documented HRESULT in one place.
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

/// The process-wide defaults `HCHttpCallCreate` copies into each new call, and that a null-call setter and getter
/// read and write.
struct Defaults {
    retry_allowed: bool,
    retry_delay: u32,
    timeout: u32,
    timeout_window: u32,
}

impl Defaults {
    /// The documented defaults: retries allowed, a 2-second delay, a 30-second timeout and a 20-second window.
    const fn new() -> Self {
        Self {
            retry_allowed: true,
            retry_delay: 2,
            timeout: 30,
            timeout_window: 20,
        }
    }
}

/// The library's process-wide state. One lock covers the lifecycle flag, the defaults and the call registry: the
/// title's call rate is low and a single lock keeps every entry point's view consistent.
struct Library {
    initialised: bool,
    defaults: Defaults,
    calls: HashMap<usize, Box<Call>>,
}

/// The process-wide http client state. `Option` exists only so the static can be `const`-initialised; the library is
/// created on the first lock and lives for the process after that.
static LIBRARY: Mutex<Option<Library>> = Mutex::new(None);

fn lock() -> MutexGuard<'static, Option<Library>> {
    // Recovering a poisoned lock is sound: every field is plain state, and each entry point reads or writes only the
    // field its contract names.
    LIBRARY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `f` on the library state, creating it on the first call.
fn with_library<T>(f: impl FnOnce(&mut Library) -> T) -> T {
    let mut state = lock();
    let library = state.get_or_insert_with(|| Library {
        initialised: false,
        defaults: Defaults::new(),
        calls: HashMap::new(),
    });
    f(library)
}

/// Reads the NUL-terminated string at `ptr`, up to `cap` bytes including its NUL, and returns the bytes with the NUL.
///
/// # Safety
/// `ptr` is null or points to at least `cap` readable bytes, or to a NUL-terminated string shorter than `cap`.
pub(crate) unsafe fn read_c_string(ptr: *const c_char, cap: usize) -> Result<Vec<u8>, HcError> {
    if ptr.is_null() {
        return Err(HcError::InvalidArg);
    }

    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(cap)
        .map_err(|_| HcError::OutOfMemory)?;
    // SAFETY: the loop stops at `cap`, so every `add` stays inside the range the `# Safety` contract allows
    // reading.
    for index in 0..cap {
        let byte = unsafe { *ptr.add(index) } as u8;
        bytes.push(byte);
        if byte == 0 {
            // The reserve keeps the loop allocation-free; shrinking stops a stored string from holding the whole
            // cap until close.
            bytes.shrink_to_fit();
            return Ok(bytes);
        }
    }
    Err(HcError::InvalidArg)
}

/// Reports the first `HCTraceImplMessage` call at `level` once, so a title's distinct trace levels each appear in the
/// log without a line per message.
fn first_level(level: u32) {
    // The levels reported so far. Recovering a poisoned lock is sound: the set only grows and no invariant depends
    // on its contents.
    static SEEN: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    let seen = seen.get_or_insert_with(HashSet::new);
    if seen.insert(level) {
        tracing::info!(level, "http client: first trace level");
    }
}

/// Marks the library initialised and answers `S_OK`. `args` is never read.
///
/// # Safety
/// The `HCInitialize` ABI: `args` is null or a pointer the library never reads.
pub unsafe extern "system" fn HCInitialize(_args: *mut c_void) -> i32 {
    first_call("HCInitialize");
    with_library(|library| library.initialised = true);
    S_OK
}

/// Marks the library uninitialised and answers `E_FAIL`; the `XAsyncBlock` is never read or written.
///
/// Live call records, the defaults and the call registry survive a cleanup, so a later `HCInitialize` starts a
/// usable library again.
///
/// # Safety
/// The `HCCleanupAsync` ABI: `async_block` is null or the title's `XAsyncBlock`, which this function never touches.
pub unsafe extern "system" fn HCCleanupAsync(async_block: *mut c_void) -> i32 {
    first_call("HCCleanupAsync");
    if async_block.is_null() {
        return HcError::InvalidArg.hresult();
    }
    with_library(|library| {
        if !library.initialised {
            return HcError::NotInitialised.hresult();
        }
        library.initialised = false;
        // A synchronous failure lets the title finish its own cleanup operation; a success that never completed the
        // block would leave that operation pending forever.
        HcError::Fail.hresult()
    })
}

/// Writes the trace level; the library has no sinks, so the level is always Off (0).
///
/// # Safety
/// The `HCSettingsGetTraceLevel` ABI: `level` is null or points to a writable `u32`.
pub unsafe extern "system" fn HCSettingsGetTraceLevel(level: *mut u32) -> i32 {
    first_call("HCSettingsGetTraceLevel");
    if level.is_null() {
        return HcError::InvalidArg.hresult();
    }
    // SAFETY: `level` is non-null and, by the ABI contract above, points to a writable `u32`.
    unsafe { level.write(0) };
    S_OK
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
    level: u32,
    _format: *const c_char,
) {
    first_call("HCTraceImplMessage");
    first_level(level);
}

#[cfg(test)]
mod tests {
    // These tests share the process-wide http client state (the initialised flag and the call registry); they need
    // nextest's process-per-test isolation, because plain `cargo test` interleaves them.
    use std::ffi::{c_char, c_void};
    use std::fmt::Write as _;
    use std::ptr;
    use std::sync::{Arc, Mutex, PoisonError};

    use super::call::{
        HCHttpCallCloseHandle, HCHttpCallCreate, HCHttpCallRequestSetRequestBodyBytes,
    };
    use super::{
        BODY_CAP, E_FAIL, E_HC_NOT_INITIALISED, E_INVALIDARG, E_OUTOFMEMORY, HCCleanupAsync,
        HCInitialize, HCSettingsGetTraceLevel, HCTraceImplMessage, HCTraceSetEtwEnabled, HcError,
        S_OK, STRING_CAP, read_c_string,
    };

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

    #[test]
    fn read_c_string_accepts_a_string_that_fits() {
        let source = b"abcdefg\0";
        // SAFETY: `source` is a readable, NUL-terminated 8-byte buffer, and the cap covers it.
        let read = unsafe { read_c_string(source.as_ptr().cast(), 8) };
        assert_eq!(read, Ok(b"abcdefg\0".to_vec()));
    }

    #[test]
    fn read_c_string_returns_no_more_capacity_than_the_string_needs() {
        let source = b"abc\0";
        // SAFETY: `source` is a readable, NUL-terminated 4-byte buffer, shorter than the cap.
        let read = unsafe { read_c_string(source.as_ptr().cast(), 4096) };
        assert_eq!(read, Ok(b"abc\0".to_vec()));
        let capacity = match &read {
            Ok(bytes) => bytes.capacity(),
            Err(_) => 0,
        };
        assert!(
            capacity < 4096,
            "a stored string must not keep the whole cap as capacity"
        );
    }

    #[test]
    fn read_c_string_rejects_a_missing_nul_within_cap() {
        let source = [b'x'; 16];
        // SAFETY: `source` is a readable 16-byte buffer, and the read stops at the cap.
        let read = unsafe { read_c_string(source.as_ptr().cast(), 8) };
        assert_eq!(read, Err(HcError::InvalidArg));
    }

    #[test]
    fn read_c_string_rejects_null() {
        // SAFETY: a null pointer is the documented rejection case, never dereferenced.
        let read = unsafe { read_c_string(ptr::null(), 8) };
        assert_eq!(read, Err(HcError::InvalidArg));
    }

    #[test]
    fn hc_error_maps_to_documented_hresults() {
        let documented = [
            (HcError::InvalidArg, 0x8007_0057u32 as i32),
            (HcError::NotInitialised, 0x8923_5001u32 as i32),
            (HcError::PerformAlreadyCalled, 0x8923_5003u32 as i32),
            (HcError::NoNetwork, 0x8923_5006u32 as i32),
            (HcError::OutOfMemory, 0x8007_000Eu32 as i32),
            (HcError::Fail, 0x8000_4005u32 as i32),
        ];
        for (error, hresult) in documented {
            assert_eq!(error.hresult(), hresult, "{error:?}");
        }
    }

    #[test]
    fn initialize_twice_succeeds() {
        // SAFETY: `HCInitialize` never reads its argument.
        let first = unsafe { HCInitialize(ptr::null_mut()) };
        assert_eq!(first, S_OK);
        // SAFETY: as above.
        let second = unsafe { HCInitialize(ptr::null_mut()) };
        assert_eq!(second, S_OK);
    }

    #[test]
    fn cleanup_rejects_a_null_block() {
        // SAFETY: `HCInitialize` never reads its argument.
        assert_eq!(unsafe { HCInitialize(ptr::null_mut()) }, S_OK);
        // SAFETY: a null block is the documented rejection case, never dereferenced.
        assert_eq!(unsafe { HCCleanupAsync(ptr::null_mut()) }, E_INVALIDARG);
    }

    #[test]
    fn cleanup_before_initialize_is_not_initialised() {
        let mut block = [0xA5u8; 0x38];
        // SAFETY: `block` is a writable 0x38-byte block the function never touches.
        let result = unsafe { HCCleanupAsync(block.as_mut_ptr().cast()) };
        assert_eq!(result, E_HC_NOT_INITIALISED);
        assert_eq!(block, [0xA5u8; 0x38], "cleanup never writes its block");
    }

    #[test]
    fn cleanup_fails_without_touching_its_block() {
        // SAFETY: `HCInitialize` never reads its argument.
        assert_eq!(unsafe { HCInitialize(ptr::null_mut()) }, S_OK);

        let mut block = [0xA5u8; 0x38];
        // SAFETY: `block` is a writable 0x38-byte block the function never touches.
        let first = unsafe { HCCleanupAsync(block.as_mut_ptr().cast()) };
        assert_eq!(first, E_FAIL);
        assert_eq!(block, [0xA5u8; 0x38], "cleanup never writes its block");

        // SAFETY: `block` is a writable 0x38-byte block the function never touches.
        let second = unsafe { HCCleanupAsync(block.as_mut_ptr().cast()) };
        assert_eq!(second, E_HC_NOT_INITIALISED);

        // SAFETY: `HCInitialize` never reads its argument.
        assert_eq!(unsafe { HCInitialize(ptr::null_mut()) }, S_OK);
    }

    #[test]
    fn trace_level_is_off() {
        let mut level = 7u32;
        // SAFETY: `level` is a writable `u32`.
        let result = unsafe { HCSettingsGetTraceLevel(&mut level) };
        assert_eq!(result, S_OK);
        assert_eq!(level, 0);

        // SAFETY: a null out-pointer is the documented rejection case, never written.
        let null_result = unsafe { HCSettingsGetTraceLevel(ptr::null_mut()) };
        assert_eq!(null_result, E_INVALIDARG);
    }

    #[test]
    fn trace_message_never_reads_its_format() {
        // `ptr::dangling()` yields the same 0x1 a title-shaped cast does; a read of it would crash.
        // SAFETY: the dangling pointers are only passed through; the function dereferences neither.
        unsafe {
            HCTraceImplMessage(ptr::dangling(), 5, ptr::dangling());
        }
    }

    #[test]
    fn etw_toggle_returns() {
        // SAFETY: the flag is a plain C `bool` byte the function never reads.
        unsafe { HCTraceSetEtwEnabled(1) };
        // SAFETY: as above.
        unsafe { HCTraceSetEtwEnabled(0) };
    }

    #[test]
    fn caps_are_the_documented_values() {
        // The spec's numbers, written as the spec writes them: 64 KiB for the method, URL, header names and
        // header values, and 16 MiB for a body string.
        assert_eq!(STRING_CAP, 64 * 1024);
        assert_eq!(BODY_CAP, 16 * 1024 * 1024);
    }

    #[test]
    fn body_bytes_above_the_cap_is_out_of_memory_at_the_boundary() {
        // SAFETY: `HCInitialize` never reads its argument.
        assert_eq!(unsafe { HCInitialize(ptr::null_mut()) }, S_OK);
        let mut call = ptr::null_mut();
        // SAFETY: `call` is a writable handle slot.
        assert_eq!(unsafe { HCHttpCallCreate(&mut call) }, S_OK, "create");

        // `BODY_CAP` is 16 MiB, so the boundary size is far below `u32::MAX`; the cast cannot truncate.
        let over_cap = BODY_CAP + 1;
        assert!(over_cap <= u32::MAX as usize, "BODY_CAP + 1 fits a u32");
        let over_cap = over_cap as u32;

        // The reader rejects a size over the cap before it reads `bytes`, so this pointer only has to be
        // non-null; it is never dereferenced.
        let never_read = ptr::without_provenance::<u8>(1);
        // SAFETY: `never_read` is non-null and never read: the over-cap branch returns before the slice is
        // formed, and `size` is over `BODY_CAP` by construction.
        let result = unsafe { HCHttpCallRequestSetRequestBodyBytes(call, never_read, over_cap) };
        assert_eq!(result, E_OUTOFMEMORY, "a body over the cap");

        // SAFETY: `call` is a live call handle the test opened.
        assert_eq!(unsafe { HCHttpCallCloseHandle(call) }, S_OK, "close");
    }

    #[test]
    fn first_trace_level_emits_one_event_per_level() {
        // Under nextest each test runs in its own process, so `first_level`'s set starts empty and the two
        // level-5 messages below count as the first level-5 call.
        let captured = Arc::new(Mutex::new(String::new()));
        let subscriber = Capture(Arc::clone(&captured));
        tracing::subscriber::with_default(subscriber, || {
            // SAFETY: the dangling `area` and `format` pointers are only passed through and never read; each
            // level is a plain `HCTraceLevel` value.
            unsafe {
                HCTraceImplMessage(ptr::dangling(), 5, ptr::dangling());
                HCTraceImplMessage(ptr::dangling(), 5, ptr::dangling());
                HCTraceImplMessage(ptr::dangling(), 1, ptr::dangling());
            }
        });

        let captured = captured.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            captured.contains("first trace level"),
            "the first level of each value emits its event"
        );
        assert_eq!(
            captured.matches("level=5").count(),
            1,
            "two level-5 messages count as one event"
        );
        assert_eq!(
            captured.matches("level=1").count(),
            1,
            "the first level-1 message counts as one event"
        );
    }

    #[test]
    fn first_call_emits_once_per_api() {
        // Under nextest each test runs in its own process, so `first_call`'s set starts empty and each API's first
        // call below is its first.
        let captured = Arc::new(Mutex::new(String::new()));
        let subscriber = Capture(Arc::clone(&captured));
        let mut level = 7u32;
        tracing::subscriber::with_default(subscriber, || {
            // SAFETY: `level` is a writable `u32` the getter writes zero to; the ETW toggle never reads its
            // argument.
            unsafe {
                assert_eq!(HCSettingsGetTraceLevel(&mut level), S_OK, "first get");
                assert_eq!(HCSettingsGetTraceLevel(&mut level), S_OK, "second get");
                HCTraceSetEtwEnabled(1);
            }
        });

        // `first_call` reports once per API, and each event carries the API name as the `api` field's value, which
        // the capture renders verbatim; no other event in this test emits either name. Counting the name's
        // occurrences therefore counts the events: the two calls of `HCSettingsGetTraceLevel` must leave one
        // occurrence and the single call of `HCTraceSetEtwEnabled` one more.
        let captured = captured.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            captured.matches("HCSettingsGetTraceLevel").count(),
            1,
            "the same API is reported once, not once per call"
        );
        assert_eq!(
            captured.matches("HCTraceSetEtwEnabled").count(),
            1,
            "a different API is reported once"
        );
    }

    /// A minimal subscriber that appends every event field's debug rendering to one shared string.
    struct Capture(Arc<Mutex<String>>);

    impl tracing::Subscriber for Capture {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut text = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let mut visitor = Fields(&mut text);
            event.record(&mut visitor);
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// Appends every field an event carries, through `record_debug`'s rendering.
    struct Fields<'a>(&'a mut String);

    impl tracing::field::Visit for Fields<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            let _ = write!(self.0, "{}={value:?};", field.name());
        }
    }
}
