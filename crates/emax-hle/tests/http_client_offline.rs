//! Slice N's gate: the title's services call lifecycle, replayed through the production import table.
//!
//! Every entry point is resolved with [`emax_hle::imports::lookup`] and invoked through its `Rule::Hle` address, never
//! through the Rust function directly, so this file pins both the table's rows and the HLE behind them. The inputs are
//! synthetic: one `GET` whose URL and one header value carry a marker, three header sets where the third replaces the
//! first by ASCII case, and a binary body with an interior zero. Failure messages name an API, a length, an index or
//! an HRESULT and never a title string, so a failing run cannot leak the marker.
//!
//! The two tests share the library's process-wide state (the initialised flag and the call registry), and the
//! first-call events fire once per process, so this file needs nextest's process-per-test isolation.

use std::ffi::{CStr, c_char, c_void};
use std::fmt::Write as _;
use std::ptr;
use std::sync::{Arc, Mutex, PoisonError};

use emax_hle::imports::{ImportKey, Rule, lookup};

/// The DLL as the title's import table spells it.
const DLL: &str = "libHttpClient.GDK.dll";

/// `S_OK` (`winerror.h`): every lifecycle, create, getter, setter and close call must return it.
const S_OK: i32 = 0;

/// `E_FAIL` (`winerror.h`): the cleanup's documented result while the library is initialised.
const E_FAIL: i32 = 0x8000_4005u32 as i32;

/// `E_HC_NO_NETWORK` (`httpClient/pal.h`): the perform's documented offline result.
const E_HC_NO_NETWORK: i32 = 0x8923_5006u32 as i32;

/// The byte the `XAsyncBlock`-shaped guards are filled with.
const GUARD: u8 = 0xA5;

/// The title's `XAsyncBlock` size; perform and cleanup must leave every byte of it untouched.
const BLOCK_LEN: usize = 0x38;

/// The source request's method, with its NUL.
const METHOD: &[u8] = b"GET\0";

/// The source request's URL, with the marker and its NUL.
const URL: &[u8] = b"https://example.invalid/profile?id=MARKER\0";

/// The first header's name, with its NUL.
const HEADER_A: &[u8] = b"x-a\0";

/// The first header's first value: the marker, with its NUL.
const HEADER_A_VALUE: &[u8] = b"MARKER\0";

/// The second header's name, with its NUL.
const HEADER_B: &[u8] = b"x-b\0";

/// The second header's value, with its NUL.
const HEADER_B_VALUE: &[u8] = b"2\0";

/// The first header's name in another ASCII case, with its NUL.
const HEADER_A_OTHER_CASE: &[u8] = b"X-A\0";

/// The value that replaces the first header's, with its NUL.
const HEADER_A_REPLACEMENT: &[u8] = b"3\0";

/// The source request's binary body; its second byte is an interior zero.
const BODY: [u8; 3] = [0x4D, 0, 0x52];

/// The `HCInitialize` ABI.
type InitializeFn = unsafe extern "system" fn(*mut c_void) -> i32;
/// The `HCTraceSetEtwEnabled` ABI.
type EtwFn = unsafe extern "system" fn(u8);
/// The `HCSettingsGetTraceLevel` ABI.
type TraceLevelFn = unsafe extern "system" fn(*mut u32) -> i32;
/// The `HCHttpCallCreate` ABI.
type CreateFn = unsafe extern "system" fn(*mut *mut c_void) -> i32;
/// The `HCHttpCallCloseHandle` ABI.
type CloseFn = unsafe extern "system" fn(*mut c_void) -> i32;
/// The `HCHttpCallDuplicateHandle` ABI.
type DuplicateFn = unsafe extern "system" fn(*mut c_void) -> *mut c_void;
/// The `HCHttpCallPerformAsync` ABI.
type PerformFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
/// The `HCHttpCallGetRequestUrl` ABI.
type GetSingleUrlFn = unsafe extern "system" fn(*mut c_void, *mut *const c_char) -> i32;
/// The `HCHttpCallSetTracing` and `HCHttpCallRequestSetRetryAllowed` ABI: a C `bool` byte.
type SetFlagFn = unsafe extern "system" fn(*mut c_void, u8) -> i32;
/// The `HCHttpCallRequestSetUrl` ABI.
type SetUrlFn = unsafe extern "system" fn(*mut c_void, *const c_char, *const c_char) -> i32;
/// The `HCHttpCallRequestSetHeader` ABI; the trailing byte is `allowTracing`.
type SetHeaderFn = unsafe extern "system" fn(*mut c_void, *const c_char, *const c_char, u8) -> i32;
/// The `HCHttpCallRequestSetRequestBodyBytes` ABI.
type SetBodyBytesFn = unsafe extern "system" fn(*mut c_void, *const u8, u32) -> i32;
/// The `HCHttpCallRequestSetRetryCacheId`, `SetRetryDelay`, `SetTimeout` and `SetTimeoutWindow` ABI.
type SetNumberFn = unsafe extern "system" fn(*mut c_void, u32) -> i32;
/// The `HCHttpCallRequestGetUrl` ABI.
type GetUrlFn =
    unsafe extern "system" fn(*mut c_void, *mut *const c_char, *mut *const c_char) -> i32;
/// The `HCHttpCallRequestGetRetryAllowed` ABI.
type GetFlagFn = unsafe extern "system" fn(*mut c_void, *mut u8) -> i32;
/// The getters that write one `u32`: `GetRetryCacheId`, `GetRetryDelay`, `GetTimeout`, `GetTimeoutWindow` and
/// `GetNumHeaders`.
type GetNumberFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
/// The `HCHttpCallRequestGetHeaderAtIndex` ABI.
type GetHeaderAtFn =
    unsafe extern "system" fn(*mut c_void, u32, *mut *const c_char, *mut *const c_char) -> i32;
/// The `HCHttpCallRequestGetRequestBodyBytes` ABI.
type GetBodyFn = unsafe extern "system" fn(*mut c_void, *mut *const u8, *mut u32) -> i32;
/// The `HCHttpCallResponseGetNetworkErrorCode` ABI.
type GetNetworkErrorFn = unsafe extern "system" fn(*mut c_void, *mut i32, *mut u32) -> i32;
/// The `HCCleanupAsync` ABI.
type CleanupFn = unsafe extern "system" fn(*mut c_void) -> i32;

/// The production import table's rows the replay calls, each transmuted to its exact ABI.
struct Http {
    initialize: InitializeFn,
    etw: EtwFn,
    trace_level: TraceLevelFn,
    create: CreateFn,
    close: CloseFn,
    duplicate: DuplicateFn,
    perform: PerformFn,
    call_url: GetSingleUrlFn,
    set_tracing: SetFlagFn,
    set_url: SetUrlFn,
    set_header: SetHeaderFn,
    set_body: SetBodyBytesFn,
    set_retry_allowed: SetFlagFn,
    set_retry_cache_id: SetNumberFn,
    set_retry_delay: SetNumberFn,
    set_timeout: SetNumberFn,
    set_timeout_window: SetNumberFn,
    get_url: GetUrlFn,
    get_retry_allowed: GetFlagFn,
    get_retry_cache_id: GetNumberFn,
    get_retry_delay: GetNumberFn,
    get_timeout: GetNumberFn,
    get_timeout_window: GetNumberFn,
    get_num_headers: GetNumberFn,
    get_header_at: GetHeaderAtFn,
    get_body: GetBodyFn,
    get_network_error: GetNetworkErrorFn,
    cleanup: CleanupFn,
}

/// Resolves one row's HLE address and transmutes it to the exact ABI `$ty` names.
macro_rules! bind {
    ($ty:ty, $name:literal) => {
        // SAFETY: the row binds `$name` to the HLE entry point whose exact `unsafe extern "system"` signature `$ty`
        // names, and `http_client`'s ABI table test pins those signatures; a code address stays valid for the
        // process's lifetime, so the transmute yields a callable pointer.
        unsafe { std::mem::transmute::<*const (), $ty>(row($name)) }
    };
}

impl Http {
    /// Resolves every row the replay calls and transmutes it to the exact ABI its field names.
    fn resolve() -> Self {
        Self {
            initialize: bind!(InitializeFn, "HCInitialize"),
            etw: bind!(EtwFn, "HCTraceSetEtwEnabled"),
            trace_level: bind!(TraceLevelFn, "HCSettingsGetTraceLevel"),
            create: bind!(CreateFn, "HCHttpCallCreate"),
            close: bind!(CloseFn, "HCHttpCallCloseHandle"),
            duplicate: bind!(DuplicateFn, "HCHttpCallDuplicateHandle"),
            perform: bind!(PerformFn, "HCHttpCallPerformAsync"),
            call_url: bind!(GetSingleUrlFn, "HCHttpCallGetRequestUrl"),
            set_tracing: bind!(SetFlagFn, "HCHttpCallSetTracing"),
            set_url: bind!(SetUrlFn, "HCHttpCallRequestSetUrl"),
            set_header: bind!(SetHeaderFn, "HCHttpCallRequestSetHeader"),
            set_body: bind!(SetBodyBytesFn, "HCHttpCallRequestSetRequestBodyBytes"),
            set_retry_allowed: bind!(SetFlagFn, "HCHttpCallRequestSetRetryAllowed"),
            set_retry_cache_id: bind!(SetNumberFn, "HCHttpCallRequestSetRetryCacheId"),
            set_retry_delay: bind!(SetNumberFn, "HCHttpCallRequestSetRetryDelay"),
            set_timeout: bind!(SetNumberFn, "HCHttpCallRequestSetTimeout"),
            set_timeout_window: bind!(SetNumberFn, "HCHttpCallRequestSetTimeoutWindow"),
            get_url: bind!(GetUrlFn, "HCHttpCallRequestGetUrl"),
            get_retry_allowed: bind!(GetFlagFn, "HCHttpCallRequestGetRetryAllowed"),
            get_retry_cache_id: bind!(GetNumberFn, "HCHttpCallRequestGetRetryCacheId"),
            get_retry_delay: bind!(GetNumberFn, "HCHttpCallRequestGetRetryDelay"),
            get_timeout: bind!(GetNumberFn, "HCHttpCallRequestGetTimeout"),
            get_timeout_window: bind!(GetNumberFn, "HCHttpCallRequestGetTimeoutWindow"),
            get_num_headers: bind!(GetNumberFn, "HCHttpCallRequestGetNumHeaders"),
            get_header_at: bind!(GetHeaderAtFn, "HCHttpCallRequestGetHeaderAtIndex"),
            get_body: bind!(GetBodyFn, "HCHttpCallRequestGetRequestBodyBytes"),
            get_network_error: bind!(GetNetworkErrorFn, "HCHttpCallResponseGetNetworkErrorCode"),
            cleanup: bind!(CleanupFn, "HCCleanupAsync"),
        }
    }

    /// Creates one call and returns its handle.
    fn new_call(&self) -> *mut c_void {
        let mut call = ptr::null_mut();
        // SAFETY: `call` is a writable handle slot, and the row binds the `HCHttpCallCreate` ABI.
        let result = unsafe { (self.create)(&mut call) };
        assert_eq!(result, S_OK, "HCHttpCallCreate");
        assert!(!call.is_null(), "HCHttpCallCreate writes a handle");
        call
    }

    /// Drops one reference to `call`.
    fn close_call(&self, call: *mut c_void) -> i32 {
        // SAFETY: `call` is a live handle the replay created, and close only uses it as a registry key.
        unsafe { (self.close)(call) }
    }

    /// Performs `call` into a guard-filled `XAsyncBlock`-shaped buffer the entry point must not touch.
    fn perform_call(&self, call: *mut c_void, block: &mut [u8; BLOCK_LEN]) -> i32 {
        // SAFETY: `block` is a writable `BLOCK_LEN`-byte buffer, and the row binds the `HCHttpCallPerformAsync` ABI;
        // the entry point never reads or writes the block.
        unsafe { (self.perform)(call, block.as_mut_ptr().cast()) }
    }

    /// Reads every request getter, plus `HCHttpCallGetRequestUrl`, on one live call.
    fn snapshot(&self, call: *mut c_void) -> Snapshot {
        let mut method = ptr::null();
        let mut url = ptr::null();
        // SAFETY: both slots are writable string-pointer slots, and `call` is a live handle the getter only reads.
        let result = unsafe { (self.get_url)(call, &mut method, &mut url) };
        assert_eq!(result, S_OK, "HCHttpCallRequestGetUrl");

        let mut call_url = ptr::null();
        // SAFETY: `call_url` is a writable string-pointer slot, and `call` is a live handle.
        let result = unsafe { (self.call_url)(call, &mut call_url) };
        assert_eq!(result, S_OK, "HCHttpCallGetRequestUrl");

        let (result, retry_allowed) = get_flag(self.get_retry_allowed, call);
        assert_eq!(result, S_OK, "HCHttpCallRequestGetRetryAllowed");
        let (result, retry_cache_id) = get_number(self.get_retry_cache_id, call);
        assert_eq!(result, S_OK, "HCHttpCallRequestGetRetryCacheId");
        let (result, retry_delay) = get_number(self.get_retry_delay, call);
        assert_eq!(result, S_OK, "HCHttpCallRequestGetRetryDelay");
        let (result, timeout) = get_number(self.get_timeout, call);
        assert_eq!(result, S_OK, "HCHttpCallRequestGetTimeout");
        let (result, timeout_window) = get_number(self.get_timeout_window, call);
        assert_eq!(result, S_OK, "HCHttpCallRequestGetTimeoutWindow");

        let (result, count) = get_number(self.get_num_headers, call);
        assert_eq!(result, S_OK, "HCHttpCallRequestGetNumHeaders");
        let mut headers = Vec::new();
        for index in 0..count {
            let mut name = ptr::null();
            let mut value = ptr::null();
            // SAFETY: both slots are writable string-pointer slots, and `call` is a live handle.
            let result = unsafe { (self.get_header_at)(call, index, &mut name, &mut value) };
            assert_eq!(result, S_OK, "HCHttpCallRequestGetHeaderAtIndex");
            headers.push((c_bytes(name), c_bytes(value)));
        }

        let mut bytes = ptr::null();
        let mut size = 0u32;
        // SAFETY: both slots are writable, and `call` is a live handle.
        let result = unsafe { (self.get_body)(call, &mut bytes, &mut size) };
        assert_eq!(result, S_OK, "HCHttpCallRequestGetRequestBodyBytes");
        let body = if size == 0 {
            assert!(bytes.is_null(), "an empty body reads as null");
            Vec::new()
        } else {
            assert!(!bytes.is_null(), "a non-empty body reads as a pointer");
            // SAFETY: the getter wrote `size` readable body bytes into the live record, which this test has not
            // closed yet.
            unsafe { std::slice::from_raw_parts(bytes, size as usize) }.to_vec()
        };

        Snapshot {
            method: c_bytes(method),
            url: c_bytes(url),
            call_url: c_bytes(call_url),
            retry_allowed,
            retry_cache_id,
            retry_delay,
            timeout,
            timeout_window,
            headers,
            body,
        }
    }
}

/// Everything the request getters report for one call, as the title's copy reads it.
struct Snapshot {
    method: Vec<u8>,
    url: Vec<u8>,
    call_url: Vec<u8>,
    retry_allowed: u8,
    retry_cache_id: u32,
    retry_delay: u32,
    timeout: u32,
    timeout_window: u32,
    headers: Vec<(Vec<u8>, Vec<u8>)>,
    body: Vec<u8>,
}

/// The address the production import table binds `libHttpClient.GDK.dll!name` to.
fn row(name: &str) -> *const () {
    match lookup(DLL, ImportKey::Name(name)) {
        Some(source) => match source.rule {
            Rule::Hle(address) => address,
            other => panic!("libHttpClient.GDK.dll!{name} must bind to own HLE, not {other:?}"),
        },
        None => panic!("libHttpClient.GDK.dll!{name} must have a row"),
    }
}

/// The bytes of a NUL-terminated constant, without the NUL.
fn text(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(&[0u8]).unwrap_or(bytes)
}

/// The bytes of a NUL-terminated string a getter returned.
fn c_bytes(pointer: *const c_char) -> Vec<u8> {
    assert!(
        !pointer.is_null(),
        "a successful getter writes a string pointer"
    );
    // SAFETY: every request getter returns a NUL-terminated string that stays readable until the call is closed, and
    // every caller still holds its call open.
    unsafe { CStr::from_ptr(pointer) }.to_bytes().to_vec()
}

/// Asserts two byte strings are equal without echoing either, so a failure cannot carry a title string.
fn assert_bytes(actual: &[u8], expected: &[u8], what: &str) {
    assert_eq!(actual.len(), expected.len(), "{what} length");
    assert!(actual == expected, "{what} bytes differ");
}

/// Asserts every request getter of the copy matches the source, field by field.
fn assert_same(source: &Snapshot, copy: &Snapshot) {
    assert_bytes(&source.method, &copy.method, "method");
    assert_bytes(&source.url, &copy.url, "url");
    assert_eq!(source.retry_allowed, copy.retry_allowed, "retry allowed");
    assert_eq!(source.retry_cache_id, copy.retry_cache_id, "retry cache id");
    assert_eq!(source.retry_delay, copy.retry_delay, "retry delay");
    assert_eq!(source.timeout, copy.timeout, "timeout");
    assert_eq!(source.timeout_window, copy.timeout_window, "timeout window");
    assert_bytes(&source.call_url, &copy.call_url, "call url");
    assert_eq!(source.headers.len(), copy.headers.len(), "header count");
    for (index, (source_header, copy_header)) in
        source.headers.iter().zip(&copy.headers).enumerate()
    {
        assert_bytes(
            &source_header.0,
            &copy_header.0,
            &format!("header {index} name"),
        );
        assert_bytes(
            &source_header.1,
            &copy_header.1,
            &format!("header {index} value"),
        );
    }
    assert_bytes(&source.body, &copy.body, "body");
}

/// Calls one `(call, u32) -> HRESULT` setter row.
fn set_number(setter: SetNumberFn, call: *mut c_void, value: u32) -> i32 {
    // SAFETY: the row binds this exact signature, `call` is a live handle or null (the process-wide default), and
    // `value` is a plain number.
    unsafe { setter(call, value) }
}

/// Calls one `(call, *mut u32) -> HRESULT` getter row.
fn get_number(getter: GetNumberFn, call: *mut c_void) -> (i32, u32) {
    let mut value = u32::MAX;
    // SAFETY: `value` is a writable `u32`, and `call` is a live handle the getter only reads.
    let result = unsafe { getter(call, &mut value) };
    (result, value)
}

/// Calls one `(call, *mut u8) -> HRESULT` C `bool` getter row.
fn get_flag(getter: GetFlagFn, call: *mut c_void) -> (i32, u8) {
    let mut value = 7u8;
    // SAFETY: `value` is a writable C `bool` byte, and `call` is a live handle the getter only reads.
    let result = unsafe { getter(call, &mut value) };
    (result, value)
}

/// Calls one `(call, u8) -> HRESULT` C `bool` setter row.
fn set_flag(setter: SetFlagFn, call: *mut c_void, value: u8) -> i32 {
    // SAFETY: the row binds this exact signature, `call` is a live handle, and `value` is a C `bool` byte the entry
    // point reads as true when it is non-zero.
    unsafe { setter(call, value) }
}

/// Calls the `HCHttpCallRequestSetUrl` row on two NUL-terminated strings.
fn set_url(setter: SetUrlFn, call: *mut c_void, method: &[u8], url: &[u8]) -> i32 {
    // SAFETY: both slices are readable NUL-terminated strings, and `call` is a live handle the setter only uses as a
    // registry key.
    unsafe { setter(call, method.as_ptr().cast(), url.as_ptr().cast()) }
}

/// Calls the `HCHttpCallRequestSetHeader` row on two NUL-terminated strings.
fn set_header(setter: SetHeaderFn, call: *mut c_void, name: &[u8], value: &[u8]) -> i32 {
    // SAFETY: both slices are readable NUL-terminated strings, and `allowTracing` is a C `bool` byte the entry point
    // accepts and ignores.
    unsafe { setter(call, name.as_ptr().cast(), value.as_ptr().cast(), 0) }
}

/// Calls the `HCHttpCallRequestSetRequestBodyBytes` row on a readable slice.
fn set_body(setter: SetBodyBytesFn, call: *mut c_void, bytes: &[u8]) -> i32 {
    // SAFETY: `bytes` is a readable slice of exactly its own length, and `call` is a live handle.
    unsafe { setter(call, bytes.as_ptr(), bytes.len() as u32) }
}

/// Steps 1-13: the title's services call lifecycle, through the import table's addresses.
fn replay(http: &Http) {
    // Step 1: the services initialiser.
    // SAFETY: `HCInitialize` never reads its argument, and the row binds that exact signature.
    let result = unsafe { (http.initialize)(ptr::null_mut()) };
    assert_eq!(result, S_OK, "HCInitialize");

    // Step 2: the trace plumbing; the level always reads back Off.
    // SAFETY: the flag is a plain C `bool` byte the entry point never reads.
    unsafe { (http.etw)(1) };
    let mut level = 7u32;
    // SAFETY: `level` is a writable `u32`.
    let result = unsafe { (http.trace_level)(&mut level) };
    assert_eq!(result, S_OK, "HCSettingsGetTraceLevel");
    assert_eq!(level, 0, "the trace level is Off");

    // Step 3: the source call.
    let source = http.new_call();

    // Step 4: its URL.
    let result = set_url(http.set_url, source, METHOD, URL);
    assert_eq!(result, S_OK, "HCHttpCallRequestSetUrl(source)");

    // Step 5: three header sets; the differently cased third replaces the first in place.
    let result = set_header(http.set_header, source, HEADER_A, HEADER_A_VALUE);
    assert_eq!(result, S_OK, "HCHttpCallRequestSetHeader(x-a)");
    let result = set_header(http.set_header, source, HEADER_B, HEADER_B_VALUE);
    assert_eq!(result, S_OK, "HCHttpCallRequestSetHeader(x-b)");
    let result = set_header(
        http.set_header,
        source,
        HEADER_A_OTHER_CASE,
        HEADER_A_REPLACEMENT,
    );
    assert_eq!(result, S_OK, "HCHttpCallRequestSetHeader(X-A)");

    // Step 6: body bytes, retry settings and the tracing flag.
    let result = set_body(http.set_body, source, &BODY);
    assert_eq!(result, S_OK, "HCHttpCallRequestSetRequestBodyBytes");
    let result = set_flag(http.set_retry_allowed, source, 0);
    assert_eq!(result, S_OK, "HCHttpCallRequestSetRetryAllowed");
    let result = set_number(http.set_retry_cache_id, source, 0);
    assert_eq!(result, S_OK, "HCHttpCallRequestSetRetryCacheId");
    let result = set_number(http.set_retry_delay, source, 0);
    assert_eq!(result, S_OK, "HCHttpCallRequestSetRetryDelay");
    let result = set_number(http.set_timeout, source, 0);
    assert_eq!(result, S_OK, "HCHttpCallRequestSetTimeout");
    let result = set_number(http.set_timeout_window, source, 0);
    assert_eq!(result, S_OK, "HCHttpCallRequestSetTimeoutWindow");
    let result = set_flag(http.set_tracing, source, 1);
    assert_eq!(result, S_OK, "HCHttpCallSetTracing");

    // Step 7: the title's copy order into a second call; every get reads the source and every set writes the copy.
    let copy = http.new_call();

    let mut method = ptr::null();
    let mut url = ptr::null();
    // SAFETY: both slots are writable string-pointer slots, and `source` is a live handle the getter only reads.
    let result = unsafe { (http.get_url)(source, &mut method, &mut url) };
    assert_eq!(result, S_OK, "HCHttpCallRequestGetUrl");
    // SAFETY: the getter wrote two NUL-terminated pointers into the live source record, and the setter only reads
    // them.
    let result = unsafe { (http.set_url)(copy, method, url) };
    assert_eq!(result, S_OK, "HCHttpCallRequestSetUrl(copy)");

    let (result, allowed) = get_flag(http.get_retry_allowed, source);
    assert_eq!(result, S_OK, "HCHttpCallRequestGetRetryAllowed");
    let result = set_flag(http.set_retry_allowed, copy, allowed);
    assert_eq!(result, S_OK, "HCHttpCallRequestSetRetryAllowed(copy)");

    for (getter, setter, label) in [
        (http.get_retry_cache_id, http.set_retry_cache_id, "cache id"),
        (http.get_retry_delay, http.set_retry_delay, "delay"),
        (http.get_timeout, http.set_timeout, "timeout"),
        (http.get_timeout_window, http.set_timeout_window, "window"),
    ] {
        let (result, value) = get_number(getter, source);
        assert_eq!(result, S_OK, "get {label}");
        let result = set_number(setter, copy, value);
        assert_eq!(result, S_OK, "set {label}");
    }

    let (result, count) = get_number(http.get_num_headers, source);
    assert_eq!(result, S_OK, "HCHttpCallRequestGetNumHeaders");
    for index in 0..count {
        let mut name = ptr::null();
        let mut value = ptr::null();
        // SAFETY: both slots are writable string-pointer slots, and `source` is a live handle.
        let result = unsafe { (http.get_header_at)(source, index, &mut name, &mut value) };
        assert_eq!(result, S_OK, "HCHttpCallRequestGetHeaderAtIndex {index}");
        // SAFETY: the getter wrote two NUL-terminated pointers into the live source record, and the setter only reads
        // them.
        let result = unsafe { (http.set_header)(copy, name, value, 0) };
        assert_eq!(result, S_OK, "HCHttpCallRequestSetHeader(copy, {index})");
    }

    let mut bytes = ptr::null();
    let mut size = 0u32;
    // SAFETY: both slots are writable, and `source` is a live handle.
    let result = unsafe { (http.get_body)(source, &mut bytes, &mut size) };
    assert_eq!(result, S_OK, "HCHttpCallRequestGetRequestBodyBytes");
    // SAFETY: the getter wrote a readable `size`-byte body (or null with size 0) into the live source record, and the
    // setter only reads it.
    let result = unsafe { (http.set_body)(copy, bytes, size) };
    assert_eq!(result, S_OK, "HCHttpCallRequestSetRequestBodyBytes(copy)");

    // Step 8: every getter on both calls, byte for byte, and the copy against the title's inputs.
    let source_snapshot = http.snapshot(source);
    let copy_snapshot = http.snapshot(copy);
    assert_same(&source_snapshot, &copy_snapshot);

    assert_bytes(&copy_snapshot.method, text(METHOD), "the copy's method");
    assert_bytes(&copy_snapshot.url, text(URL), "the copy's URL");
    assert_bytes(&copy_snapshot.call_url, text(URL), "the copy's call URL");
    assert_eq!(copy_snapshot.retry_allowed, 0, "the copy's retry allowed");
    assert_eq!(copy_snapshot.retry_cache_id, 0, "the copy's retry cache id");
    assert_eq!(copy_snapshot.retry_delay, 0, "the copy's retry delay");
    assert_eq!(copy_snapshot.timeout, 0, "the copy's timeout");
    assert_eq!(copy_snapshot.timeout_window, 0, "the copy's timeout window");
    assert_bytes(&copy_snapshot.body, &BODY, "the copy's body");
    assert_eq!(
        copy_snapshot.headers.len(),
        2,
        "the case-folded header count"
    );
    let Some((first_name, first_value)) = copy_snapshot.headers.first() else {
        panic!("the copy must carry the first header");
    };
    assert_bytes(first_name, text(HEADER_A), "the first header name");
    assert_bytes(
        first_value,
        text(HEADER_A_REPLACEMENT),
        "the first header value",
    );
    let Some((second_name, second_value)) = copy_snapshot.headers.get(1) else {
        panic!("the copy must carry the second header");
    };
    assert_bytes(second_name, text(HEADER_B), "the second header name");
    assert_bytes(
        second_value,
        text(HEADER_B_VALUE),
        "the second header value",
    );

    // Step 9: close the source, duplicate the copy, then close the copy twice.
    let result = http.close_call(source);
    assert_eq!(result, S_OK, "HCHttpCallCloseHandle(source)");
    // SAFETY: `copy` is a live handle, and duplicate only uses it as a registry key.
    let duplicate = unsafe { (http.duplicate)(copy) };
    assert_eq!(
        duplicate, copy,
        "HCHttpCallDuplicateHandle returns the same handle"
    );
    let result = http.close_call(copy);
    assert_eq!(result, S_OK, "HCHttpCallCloseHandle(copy, first)");
    let result = http.close_call(duplicate);
    assert_eq!(result, S_OK, "HCHttpCallCloseHandle(copy, second)");

    // Step 10: a third call performs offline, into a guard-filled block it must not touch.
    let third = http.new_call();
    let result = set_url(
        http.set_url,
        third,
        b"POST\0",
        b"https://example.invalid/third\0",
    );
    assert_eq!(result, S_OK, "HCHttpCallRequestSetUrl(third)");
    let mut block = [GUARD; BLOCK_LEN];
    let result = http.perform_call(third, &mut block);
    assert_eq!(result, E_HC_NO_NETWORK, "HCHttpCallPerformAsync");
    assert_eq!(block, [GUARD; BLOCK_LEN], "perform never writes its block");

    // Step 11: the network error the response reports.
    let mut error = 0i32;
    let mut platform_error = u32::MAX;
    // SAFETY: both slots are writable, and `third` is a live handle.
    let result = unsafe { (http.get_network_error)(third, &mut error, &mut platform_error) };
    assert_eq!(result, S_OK, "HCHttpCallResponseGetNetworkErrorCode");
    assert_eq!(error, E_HC_NO_NETWORK, "the response network error");
    assert_eq!(platform_error, 0, "the response platform error");

    // Step 12: close it.
    let result = http.close_call(third);
    assert_eq!(result, S_OK, "HCHttpCallCloseHandle(third)");

    // Step 13: cleanup fails synchronously, into a guard-filled block it must not touch.
    let mut block = [GUARD; BLOCK_LEN];
    // SAFETY: `block` is a writable `BLOCK_LEN`-byte buffer, and `HCCleanupAsync` never reads or writes it.
    let result = unsafe { (http.cleanup)(block.as_mut_ptr().cast()) };
    assert_eq!(result, E_FAIL, "HCCleanupAsync");
    assert_eq!(block, [GUARD; BLOCK_LEN], "cleanup never writes its block");
}

#[test]
fn http_client_offline_replays_the_services_call_lifecycle() {
    replay(&Http::resolve());
}

#[test]
fn http_client_offline_never_logs_title_strings() {
    let http = Http::resolve();
    let captured = Arc::new(Mutex::new(String::new()));

    let subscriber = Capture(Arc::clone(&captured));
    tracing::subscriber::with_default(subscriber, || replay(&http));

    let captured = captured.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(
        !captured.is_empty(),
        "the first-call events must reach the capture"
    );
    for marker in ["MARKER", "example.invalid", "profile"] {
        assert!(
            !captured.contains(marker),
            "the capture must not carry a title string"
        );
    }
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
