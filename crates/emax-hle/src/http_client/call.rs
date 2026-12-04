//! The call records and their request setters and getters, as part of the offline libHttpClient HLE.
//!
//! A call is an emax-owned in-memory record reached through an opaque handle. The handle is the address of the
//! boxed record's heap allocation; every entry point looks that address up in the library registry and never
//! dereferences the title's value. Stored strings keep their NUL, so a getter's pointer stays readable until the
//! next set of that field or the record's final close.

use std::ffi::{c_char, c_void};

use super::{BODY_CAP, Defaults, HcError, S_OK, STRING_CAP, read_c_string, with_library};

/// One call record, owned by the library and reached through an opaque handle.
pub(crate) struct Call {
    /// The number of title handles open on this record.
    refs: u32,
    /// Whether perform has already fixed the request.
    performed: bool,
    /// The request method with its NUL; unset is a lone NUL.
    method: Vec<u8>,
    /// The request URL with its NUL; unset is a lone NUL.
    url: Vec<u8>,
    /// The request headers, each name and value with its NUL.
    headers: Vec<(Vec<u8>, Vec<u8>)>,
    /// The request body's raw bytes.
    body: Vec<u8>,
    /// Whether the request may be retried.
    retry_allowed: bool,
    /// The retry cache id.
    retry_cache_id: u32,
    /// The retry delay in seconds.
    retry_delay: u32,
    /// The timeout in seconds.
    timeout: u32,
    /// The timeout window in seconds.
    timeout_window: u32,
    /// The tracing flag the title sets and nothing reads.
    tracing: bool,
}

impl Call {
    /// A new record holding one reference, the process-wide defaults and an unset request.
    fn new(defaults: &Defaults) -> Option<Self> {
        let mut method = Vec::new();
        method.try_reserve_exact(1).ok()?;
        method.push(0);
        let mut url = Vec::new();
        url.try_reserve_exact(1).ok()?;
        url.push(0);
        Some(Self {
            refs: 1,
            performed: false,
            method,
            url,
            headers: Vec::new(),
            body: Vec::new(),
            retry_allowed: defaults.retry_allowed,
            retry_cache_id: 0,
            retry_delay: defaults.retry_delay,
            timeout: defaults.timeout,
            timeout_window: defaults.timeout_window,
            tracing: false,
        })
    }
}

/// The bytes of a stored string without its trailing NUL.
fn without_nul(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(&[0u8]).unwrap_or(bytes)
}

/// Runs `f` on the call `handle` names, under the library lock. The handle is only ever used as a registry key.
fn read<T>(handle: *mut c_void, f: impl FnOnce(&Call) -> T) -> Option<T> {
    with_library(|library| {
        let record = library.calls.get(&(handle as usize))?;
        Some(f(record))
    })
}

/// Runs the request setters' shared checks in their documented order, then `store`:
/// an unknown call, a required pointer, and a call that has already been performed.
fn update(
    handle: *mut c_void,
    pointers_ok: bool,
    store: impl FnOnce(&mut Call) -> Result<(), HcError>,
) -> Result<(), HcError> {
    with_library(|library| {
        let Some(record) = library.calls.get_mut(&(handle as usize)) else {
            return Err(HcError::InvalidArg);
        };
        if !pointers_ok {
            return Err(HcError::InvalidArg);
        }
        if record.performed {
            return Err(HcError::PerformAlreadyCalled);
        }
        store(record)
    })
}

/// Stores a null-call setter's value in the process-wide defaults, which a later create copies.
fn set_defaults(store: impl FnOnce(&mut Defaults)) -> Result<(), HcError> {
    with_library(|library| {
        if !library.initialised {
            return Err(HcError::NotInitialised);
        }
        store(&mut library.defaults);
        Ok(())
    })
}

/// Reads a setting: from the call when there is one, or from the process-wide defaults for a null call.
fn setting<T>(
    handle: *mut c_void,
    from_call: impl FnOnce(&Call) -> T,
    from_defaults: impl FnOnce(&Defaults) -> T,
) -> Result<T, HcError> {
    if handle.is_null() {
        with_library(|library| {
            if library.initialised {
                Ok(from_defaults(&library.defaults))
            } else {
                Err(HcError::NotInitialised)
            }
        })
    } else {
        read(handle, from_call).ok_or(HcError::InvalidArg)
    }
}

/// The HRESULT a setter's outcome maps to.
fn finish(result: Result<(), HcError>) -> i32 {
    match result {
        Ok(()) => S_OK,
        Err(error) => error.hresult(),
    }
}

/// Creates a call and writes its handle.
///
/// # Safety
/// The `HCHttpCallCreate` ABI: `call` is null or points to a writable handle slot.
pub unsafe extern "system" fn HCHttpCallCreate(call: *mut *mut c_void) -> i32 {
    super::first_call("HCHttpCallCreate");
    if call.is_null() {
        return HcError::InvalidArg.hresult();
    }
    let created = with_library(|library| {
        if !library.initialised {
            return Err(HcError::NotInitialised);
        }
        let Some(record) = Call::new(&library.defaults) else {
            return Err(HcError::OutOfMemory);
        };
        let record = Box::new(record);
        let address = std::ptr::from_ref(&*record) as usize;
        if library.calls.try_reserve(1).is_err() {
            return Err(HcError::OutOfMemory);
        }
        library.calls.insert(address, record);
        Ok(address)
    });
    match created {
        Ok(address) => {
            // SAFETY: `call` is non-null and, by the ABI contract above, points to a writable handle slot.
            unsafe { call.write(address as *mut c_void) };
            S_OK
        }
        Err(error) => error.hresult(),
    }
}

/// Adds a reference to a call and answers its handle, or null for an unknown handle.
///
/// # Safety
/// The `HCHttpCallDuplicateHandle` ABI: `call` is a handle the library wrote, or null; the value is never
/// dereferenced.
pub unsafe extern "system" fn HCHttpCallDuplicateHandle(call: *mut c_void) -> *mut c_void {
    super::first_call("HCHttpCallDuplicateHandle");
    with_library(|library| {
        let Some(record) = library.calls.get_mut(&(call as usize)) else {
            return std::ptr::null_mut();
        };
        // A duplicate storm saturates rather than freeing a record the title still holds.
        record.refs = record.refs.saturating_add(1);
        call
    })
}

/// Drops one reference to a call, freeing the record with the last one.
///
/// # Safety
/// The `HCHttpCallCloseHandle` ABI: `call` is a handle the library wrote, or null; the value is never dereferenced.
pub unsafe extern "system" fn HCHttpCallCloseHandle(call: *mut c_void) -> i32 {
    super::first_call("HCHttpCallCloseHandle");
    let released = with_library(|library| {
        let Some(record) = library.calls.get_mut(&(call as usize)) else {
            return Err(HcError::InvalidArg);
        };
        record.refs = record.refs.saturating_sub(1);
        let last = record.refs == 0;
        if last {
            library.calls.remove(&(call as usize));
        }
        Ok(())
    });
    finish(released)
}

/// Starts a call's perform operation and fails at once with `E_HC_NO_NETWORK`; the `XAsyncBlock` is never read or
/// written.
///
/// A synchronous failure is the path the title's perform site handles: it marks the call failed and invokes its own
/// completion callback with the HRESULT, so no perform ever waits on an async completion the HLE cannot deliver.
///
/// # Safety
/// The `HCHttpCallPerformAsync` ABI: `call` is a handle the library wrote, or null, and `async_block` is null or the
/// title's `XAsyncBlock`, which this function never touches.
pub unsafe extern "system" fn HCHttpCallPerformAsync(
    call: *mut c_void,
    async_block: *mut c_void,
) -> i32 {
    super::first_call("HCHttpCallPerformAsync");
    with_library(|library| {
        if async_block.is_null() {
            return HcError::InvalidArg.hresult();
        }
        let Some(record) = library.calls.get_mut(&(call as usize)) else {
            return HcError::InvalidArg.hresult();
        };
        if !library.initialised {
            return HcError::NotInitialised.hresult();
        }
        if record.performed {
            return HcError::PerformAlreadyCalled.hresult();
        }
        record.performed = true;
        HcError::NoNetwork.hresult()
    })
}

/// Writes the call's stored request URL, or an empty string when none is set.
///
/// # Safety
/// The `HCHttpCallGetRequestUrl` ABI: `call` is a handle the library wrote, or null, and `url` is null or points to a
/// writable string-pointer slot.
pub unsafe extern "system" fn HCHttpCallGetRequestUrl(
    call: *mut c_void,
    url: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallGetRequestUrl");
    if url.is_null() {
        return HcError::InvalidArg.hresult();
    }
    match read(call, |record| record.url.as_ptr().cast::<c_char>()) {
        Some(pointer) => {
            // SAFETY: `url` is non-null and, by the ABI contract above, points to a writable string-pointer slot.
            unsafe { url.write(pointer) };
            S_OK
        }
        None => HcError::InvalidArg.hresult(),
    }
}

/// Stores the call's tracing flag.
///
/// # Safety
/// The `HCHttpCallSetTracing` ABI: `call` is a handle the library wrote, or null, and `trace` is a C `bool` byte,
/// where any non-zero value means true.
pub unsafe extern "system" fn HCHttpCallSetTracing(call: *mut c_void, trace: u8) -> i32 {
    super::first_call("HCHttpCallSetTracing");
    let found = with_library(|library| {
        let Some(record) = library.calls.get_mut(&(call as usize)) else {
            return false;
        };
        record.tracing = trace != 0;
        true
    });
    if found {
        S_OK
    } else {
        HcError::InvalidArg.hresult()
    }
}

/// Writes the call's stored request method and URL.
///
/// # Safety
/// The `HCHttpCallRequestGetUrl` ABI: `call` is a handle the library wrote, or null; `method` and `url` are null or
/// point to writable string-pointer slots.
pub unsafe extern "system" fn HCHttpCallRequestGetUrl(
    call: *mut c_void,
    method: *mut *const c_char,
    url: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallRequestGetUrl");
    if method.is_null() || url.is_null() {
        return HcError::InvalidArg.hresult();
    }
    let stored = read(call, |record| {
        (
            record.method.as_ptr().cast::<c_char>(),
            record.url.as_ptr().cast::<c_char>(),
        )
    });
    match stored {
        Some((method_pointer, url_pointer)) => {
            // SAFETY: `method` and `url` are non-null and, by the ABI contract above, point to writable
            // string-pointer slots.
            unsafe {
                method.write(method_pointer);
                url.write(url_pointer);
            }
            S_OK
        }
        None => HcError::InvalidArg.hresult(),
    }
}

/// Writes the call's stored request body and its size.
///
/// # Safety
/// The `HCHttpCallRequestGetRequestBodyBytes` ABI: `call` is a handle the library wrote, or null; `bytes` and `size`
/// are null or point to writable slots.
pub unsafe extern "system" fn HCHttpCallRequestGetRequestBodyBytes(
    call: *mut c_void,
    bytes: *mut *const u8,
    size: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetRequestBodyBytes");
    if bytes.is_null() || size.is_null() {
        return HcError::InvalidArg.hresult();
    }
    let stored = read(call, |record| {
        if record.body.is_empty() {
            (std::ptr::null(), 0)
        } else {
            (record.body.as_ptr(), record.body.len() as u32)
        }
    });
    match stored {
        Some((body_pointer, body_size)) => {
            // SAFETY: `bytes` and `size` are non-null and, by the ABI contract above, point to writable slots.
            unsafe {
                bytes.write(body_pointer);
                size.write(body_size);
            }
            S_OK
        }
        None => HcError::InvalidArg.hresult(),
    }
}

/// Writes the number of request headers the call holds.
///
/// # Safety
/// The `HCHttpCallRequestGetNumHeaders` ABI: `call` is a handle the library wrote, or null, and `count` is null or
/// points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallRequestGetNumHeaders(
    call: *mut c_void,
    count: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetNumHeaders");
    if count.is_null() {
        return HcError::InvalidArg.hresult();
    }
    match read(call, |record| record.headers.len() as u32) {
        Some(headers) => {
            // SAFETY: `count` is non-null and, by the ABI contract above, points to a writable `u32`.
            unsafe { count.write(headers) };
            S_OK
        }
        None => HcError::InvalidArg.hresult(),
    }
}

/// Writes the name and value of the request header at `index`.
///
/// # Safety
/// The `HCHttpCallRequestGetHeaderAtIndex` ABI: `call` is a handle the library wrote, or null; `name` and `value` are
/// null or point to writable string-pointer slots.
pub unsafe extern "system" fn HCHttpCallRequestGetHeaderAtIndex(
    call: *mut c_void,
    index: u32,
    name: *mut *const c_char,
    value: *mut *const c_char,
) -> i32 {
    super::first_call("HCHttpCallRequestGetHeaderAtIndex");
    if name.is_null() || value.is_null() {
        return HcError::InvalidArg.hresult();
    }
    let stored = read(call, |record| {
        record
            .headers
            .get(index as usize)
            .map(|(stored_name, stored_value)| {
                (
                    stored_name.as_ptr().cast::<c_char>(),
                    stored_value.as_ptr().cast::<c_char>(),
                )
            })
    });
    match stored {
        Some(Some((name_pointer, value_pointer))) => {
            // SAFETY: `name` and `value` are non-null and, by the ABI contract above, point to writable
            // string-pointer slots.
            unsafe {
                name.write(name_pointer);
                value.write(value_pointer);
            }
            S_OK
        }
        // An index at or past the count, or an unknown call, writes nothing.
        Some(None) | None => HcError::InvalidArg.hresult(),
    }
}

/// Writes whether the call's request may be retried.
///
/// # Safety
/// The `HCHttpCallRequestGetRetryAllowed` ABI: `call` is a handle the library wrote, or is null for the process-wide
/// default; `allowed` is null or points to a writable C `bool` byte.
pub unsafe extern "system" fn HCHttpCallRequestGetRetryAllowed(
    call: *mut c_void,
    allowed: *mut u8,
) -> i32 {
    super::first_call("HCHttpCallRequestGetRetryAllowed");
    if allowed.is_null() {
        return HcError::InvalidArg.hresult();
    }
    let value = setting(
        call,
        |record| u8::from(record.retry_allowed),
        |defaults| u8::from(defaults.retry_allowed),
    );
    match value {
        Ok(value) => {
            // SAFETY: `allowed` is non-null and, by the ABI contract above, points to a writable C `bool` byte.
            unsafe { allowed.write(value) };
            S_OK
        }
        Err(error) => error.hresult(),
    }
}

/// Writes the call's retry cache id.
///
/// # Safety
/// The `HCHttpCallRequestGetRetryCacheId` ABI: `call` is a handle the library wrote, or null; `id` is null or points
/// to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallRequestGetRetryCacheId(
    call: *mut c_void,
    id: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetRetryCacheId");
    if id.is_null() {
        return HcError::InvalidArg.hresult();
    }
    match read(call, |record| record.retry_cache_id) {
        Some(value) => {
            // SAFETY: `id` is non-null and, by the ABI contract above, points to a writable `u32`.
            unsafe { id.write(value) };
            S_OK
        }
        None => HcError::InvalidArg.hresult(),
    }
}

/// Writes the call's retry delay in seconds.
///
/// # Safety
/// The `HCHttpCallRequestGetRetryDelay` ABI: `call` is a handle the library wrote, or is null for the process-wide
/// default; `delay` is null or points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallRequestGetRetryDelay(
    call: *mut c_void,
    delay: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetRetryDelay");
    if delay.is_null() {
        return HcError::InvalidArg.hresult();
    }
    let value = setting(
        call,
        |record| record.retry_delay,
        |defaults| defaults.retry_delay,
    );
    match value {
        Ok(value) => {
            // SAFETY: `delay` is non-null and, by the ABI contract above, points to a writable `u32`.
            unsafe { delay.write(value) };
            S_OK
        }
        Err(error) => error.hresult(),
    }
}

/// Writes the call's timeout in seconds.
///
/// # Safety
/// The `HCHttpCallRequestGetTimeout` ABI: `call` is a handle the library wrote, or is null for the process-wide
/// default; `timeout` is null or points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallRequestGetTimeout(
    call: *mut c_void,
    timeout: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetTimeout");
    if timeout.is_null() {
        return HcError::InvalidArg.hresult();
    }
    let value = setting(call, |record| record.timeout, |defaults| defaults.timeout);
    match value {
        Ok(value) => {
            // SAFETY: `timeout` is non-null and, by the ABI contract above, points to a writable `u32`.
            unsafe { timeout.write(value) };
            S_OK
        }
        Err(error) => error.hresult(),
    }
}

/// Writes the call's timeout window in seconds.
///
/// # Safety
/// The `HCHttpCallRequestGetTimeoutWindow` ABI: `call` is a handle the library wrote, or is null for the process-wide
/// default; `window` is null or points to a writable `u32`.
pub unsafe extern "system" fn HCHttpCallRequestGetTimeoutWindow(
    call: *mut c_void,
    window: *mut u32,
) -> i32 {
    super::first_call("HCHttpCallRequestGetTimeoutWindow");
    if window.is_null() {
        return HcError::InvalidArg.hresult();
    }
    let value = setting(
        call,
        |record| record.timeout_window,
        |defaults| defaults.timeout_window,
    );
    match value {
        Ok(value) => {
            // SAFETY: `window` is non-null and, by the ABI contract above, points to a writable `u32`.
            unsafe { window.write(value) };
            S_OK
        }
        Err(error) => error.hresult(),
    }
}

/// Stores the call's request method and URL.
///
/// # Safety
/// The `HCHttpCallRequestSetUrl` ABI: `call` is a handle the library wrote, or null; `method` and `url` are null or
/// point to NUL-terminated strings the function only reads.
pub unsafe extern "system" fn HCHttpCallRequestSetUrl(
    call: *mut c_void,
    method: *const c_char,
    url: *const c_char,
) -> i32 {
    super::first_call("HCHttpCallRequestSetUrl");
    let stored = update(call, !method.is_null() && !url.is_null(), |record| {
        // SAFETY: `method` passed the null check above, and the ABI guarantees a readable NUL-terminated string
        // within the cap.
        let method_bytes = unsafe { read_c_string(method, STRING_CAP)? };
        // SAFETY: as above, for `url`.
        let url_bytes = unsafe { read_c_string(url, STRING_CAP)? };
        record.method = method_bytes;
        record.url = url_bytes;
        Ok(())
    });
    finish(stored)
}

/// Stores a request header, replacing the value of an existing name that differs only in ASCII case.
///
/// # Safety
/// The `HCHttpCallRequestSetHeader` ABI: `call` is a handle the library wrote, or null; `name` and `value` are null or
/// point to NUL-terminated strings the function only reads; `allow_tracing` is a C `bool` byte.
pub unsafe extern "system" fn HCHttpCallRequestSetHeader(
    call: *mut c_void,
    name: *const c_char,
    value: *const c_char,
    _allow_tracing: u8,
) -> i32 {
    super::first_call("HCHttpCallRequestSetHeader");
    let stored = update(call, !name.is_null() && !value.is_null(), |record| {
        // SAFETY: `name` passed the null check above, and the ABI guarantees a readable NUL-terminated string
        // within the cap.
        let name_bytes = unsafe { read_c_string(name, STRING_CAP)? };
        // SAFETY: as above, for `value`.
        let value_bytes = unsafe { read_c_string(value, STRING_CAP)? };
        let existing = record.headers.iter_mut().find(|(stored_name, _)| {
            without_nul(stored_name).eq_ignore_ascii_case(without_nul(&name_bytes))
        });
        match existing {
            Some((_, stored_value)) => *stored_value = value_bytes,
            None => {
                record
                    .headers
                    .try_reserve(1)
                    .map_err(|_| HcError::OutOfMemory)?;
                record.headers.push((name_bytes, value_bytes));
            }
        }
        Ok(())
    });
    finish(stored)
}

/// Stores the call's request body as exactly `size` bytes.
///
/// # Safety
/// The `HCHttpCallRequestSetRequestBodyBytes` ABI: `call` is a handle the library wrote, or null; `bytes` is null or
/// points to `size` readable bytes.
pub unsafe extern "system" fn HCHttpCallRequestSetRequestBodyBytes(
    call: *mut c_void,
    bytes: *const u8,
    size: u32,
) -> i32 {
    super::first_call("HCHttpCallRequestSetRequestBodyBytes");
    let pointers_ok = !bytes.is_null() || size == 0;
    let stored = update(call, pointers_ok, |record| {
        if bytes.is_null() {
            record.body = Vec::new();
            return Ok(());
        }
        if size as usize > BODY_CAP {
            return Err(HcError::OutOfMemory);
        }
        let mut body = Vec::new();
        body.try_reserve_exact(size as usize)
            .map_err(|_| HcError::OutOfMemory)?;
        // SAFETY: `bytes` is non-null (checked above) and, by the ABI contract, points to `size` readable bytes.
        body.extend_from_slice(unsafe { std::slice::from_raw_parts(bytes, size as usize) });
        record.body = body;
        Ok(())
    });
    finish(stored)
}

/// Stores the call's request body as the bytes of a string, without its NUL.
///
/// # Safety
/// The `HCHttpCallRequestSetRequestBodyString` ABI: `call` is a handle the library wrote, or null; `body` is null or a
/// NUL-terminated string the function only reads.
pub unsafe extern "system" fn HCHttpCallRequestSetRequestBodyString(
    call: *mut c_void,
    body: *const c_char,
) -> i32 {
    super::first_call("HCHttpCallRequestSetRequestBodyString");
    let stored = update(call, !body.is_null(), |record| {
        // SAFETY: `body` passed the null check above, and the ABI guarantees a readable NUL-terminated string
        // within the cap.
        let mut bytes = unsafe { read_c_string(body, BODY_CAP)? };
        // `read_c_string` returns the string with its NUL; the stored body excludes it.
        bytes.pop();
        record.body = bytes;
        Ok(())
    });
    finish(stored)
}

/// Stores whether the call's request may be retried.
///
/// # Safety
/// The `HCHttpCallRequestSetRetryAllowed` ABI: `call` is a handle the library wrote, or is null to set the
/// process-wide default; `allowed` is a C `bool` byte, where any non-zero value means true.
pub unsafe extern "system" fn HCHttpCallRequestSetRetryAllowed(
    call: *mut c_void,
    allowed: u8,
) -> i32 {
    super::first_call("HCHttpCallRequestSetRetryAllowed");
    let allowed = allowed != 0;
    let stored = if call.is_null() {
        set_defaults(|defaults| defaults.retry_allowed = allowed)
    } else {
        update(call, true, |record| {
            record.retry_allowed = allowed;
            Ok(())
        })
    };
    finish(stored)
}

/// Stores the call's retry cache id.
///
/// # Safety
/// The `HCHttpCallRequestSetRetryCacheId` ABI: `call` is a handle the library wrote, or null; `id` is a plain value.
pub unsafe extern "system" fn HCHttpCallRequestSetRetryCacheId(call: *mut c_void, id: u32) -> i32 {
    super::first_call("HCHttpCallRequestSetRetryCacheId");
    let stored = update(call, true, |record| {
        record.retry_cache_id = id;
        Ok(())
    });
    finish(stored)
}

/// Stores the call's retry delay in seconds.
///
/// # Safety
/// The `HCHttpCallRequestSetRetryDelay` ABI: `call` is a handle the library wrote, or is null to set the process-wide
/// default; `delay` is a plain value.
pub unsafe extern "system" fn HCHttpCallRequestSetRetryDelay(call: *mut c_void, delay: u32) -> i32 {
    super::first_call("HCHttpCallRequestSetRetryDelay");
    let stored = if call.is_null() {
        set_defaults(|defaults| defaults.retry_delay = delay)
    } else {
        update(call, true, |record| {
            record.retry_delay = delay;
            Ok(())
        })
    };
    finish(stored)
}

/// Stores the call's timeout in seconds.
///
/// # Safety
/// The `HCHttpCallRequestSetTimeout` ABI: `call` is a handle the library wrote, or is null to set the process-wide
/// default; `timeout` is a plain value.
pub unsafe extern "system" fn HCHttpCallRequestSetTimeout(call: *mut c_void, timeout: u32) -> i32 {
    super::first_call("HCHttpCallRequestSetTimeout");
    let stored = if call.is_null() {
        set_defaults(|defaults| defaults.timeout = timeout)
    } else {
        update(call, true, |record| {
            record.timeout = timeout;
            Ok(())
        })
    };
    finish(stored)
}

/// Stores the call's timeout window in seconds.
///
/// # Safety
/// The `HCHttpCallRequestSetTimeoutWindow` ABI: `call` is a handle the library wrote, or is null to set the
/// process-wide default; `window` is a plain value.
pub unsafe extern "system" fn HCHttpCallRequestSetTimeoutWindow(
    call: *mut c_void,
    window: u32,
) -> i32 {
    super::first_call("HCHttpCallRequestSetTimeoutWindow");
    let stored = if call.is_null() {
        set_defaults(|defaults| defaults.timeout_window = window)
    } else {
        update(call, true, |record| {
            record.timeout_window = window;
            Ok(())
        })
    };
    finish(stored)
}

#[cfg(test)]
mod tests {
    // These tests share the process-wide http client state (the initialised flag, the defaults and the call
    // registry); they need nextest's process-per-test isolation, because plain `cargo test` interleaves them.
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr;

    use crate::http_client::{
        E_FAIL, E_HC_NO_NETWORK, E_HC_NOT_INITIALISED, E_HC_PERFORM_ALREADY_CALLED, E_INVALIDARG,
        HCCleanupAsync, HCInitialize, S_OK,
    };

    use super::*;

    fn initialise() {
        // SAFETY: `HCInitialize` never reads its argument.
        assert_eq!(unsafe { HCInitialize(ptr::null_mut()) }, S_OK);
    }

    fn create() -> *mut c_void {
        initialise();
        let mut handle = ptr::null_mut();
        // SAFETY: `handle` is a writable handle slot.
        assert_eq!(unsafe { HCHttpCallCreate(&mut handle) }, S_OK, "create");
        assert!(!handle.is_null(), "create writes a handle");
        handle
    }

    fn close(handle: *mut c_void) -> i32 {
        // SAFETY: `handle` is a live call handle the tests opened.
        unsafe { HCHttpCallCloseHandle(handle) }
    }

    fn read_c(pointer: *const c_char) -> Vec<u8> {
        assert!(!pointer.is_null(), "a successful getter writes a string");
        // SAFETY: the request getters return a NUL-terminated string that stays valid while the call lives.
        unsafe { CStr::from_ptr(pointer) }.to_bytes().to_vec()
    }

    fn set_url(handle: *mut c_void, method: &[u8], url: &[u8]) -> i32 {
        // SAFETY: both slices are NUL-terminated readable strings; the handle is used as a registry key.
        unsafe { HCHttpCallRequestSetUrl(handle, method.as_ptr().cast(), url.as_ptr().cast()) }
    }

    fn get_url(handle: *mut c_void) -> (i32, Vec<u8>, Vec<u8>) {
        let mut method = ptr::null();
        let mut url = ptr::null();
        // SAFETY: both slots are writable string-pointer slots; the handle is used as a registry key.
        let result = unsafe { HCHttpCallRequestGetUrl(handle, &mut method, &mut url) };
        (result, read_c(method), read_c(url))
    }

    fn set_header(handle: *mut c_void, name: &[u8], value: &[u8]) -> i32 {
        // SAFETY: both slices are NUL-terminated readable strings; the tracing flag is ignored.
        unsafe {
            HCHttpCallRequestSetHeader(handle, name.as_ptr().cast(), value.as_ptr().cast(), 1)
        }
    }

    fn header_at(handle: *mut c_void, index: u32) -> (i32, *const c_char, *const c_char) {
        let mut name = ptr::null();
        let mut value = ptr::null();
        // SAFETY: both slots are writable string-pointer slots; the handle is used as a registry key.
        let result =
            unsafe { HCHttpCallRequestGetHeaderAtIndex(handle, index, &mut name, &mut value) };
        (result, name, value)
    }

    fn set_body_bytes(handle: *mut c_void, bytes: *const u8, size: u32) -> i32 {
        // SAFETY: `bytes` is null or points to `size` readable bytes, per each case below.
        unsafe { HCHttpCallRequestSetRequestBodyBytes(handle, bytes, size) }
    }

    fn get_body(handle: *mut c_void) -> (i32, *const u8, u32) {
        let mut bytes = ptr::null();
        let mut size = 0u32;
        // SAFETY: both slots are writable output slots; the handle is used as a registry key.
        let result = unsafe { HCHttpCallRequestGetRequestBodyBytes(handle, &mut bytes, &mut size) };
        (result, bytes, size)
    }

    fn read_body(pointer: *const u8, size: u32) -> Vec<u8> {
        if size == 0 {
            assert!(pointer.is_null(), "an empty body reads as null");
            return Vec::new();
        }
        assert!(!pointer.is_null(), "a non-empty body reads as a pointer");
        // SAFETY: the getter returns `size` readable body bytes that stay valid while the call lives.
        unsafe { std::slice::from_raw_parts(pointer, size as usize) }.to_vec()
    }

    fn get_timeout(handle: *mut c_void) -> (i32, u32) {
        let mut value = 0u32;
        // SAFETY: `value` is a writable u32; the handle is used as a registry key.
        let result = unsafe { HCHttpCallRequestGetTimeout(handle, &mut value) };
        (result, value)
    }

    #[test]
    fn create_before_initialize_is_not_initialised() {
        let sentinel = ptr::dangling_mut::<c_void>();
        let mut handle = sentinel;
        // SAFETY: `handle` is a writable handle slot.
        let result = unsafe { HCHttpCallCreate(&mut handle) };
        assert_eq!(result, E_HC_NOT_INITIALISED);
        assert_eq!(handle, sentinel, "a failed create writes no handle");
    }

    #[test]
    fn create_rejects_a_null_out_pointer() {
        initialise();
        // SAFETY: a null out-pointer is the invalid case under test.
        let result = unsafe { HCHttpCallCreate(ptr::null_mut()) };
        assert_eq!(result, E_INVALIDARG);
    }

    #[test]
    fn duplicate_returns_the_same_handle_and_close_frees_on_last() {
        let handle = create();
        // SAFETY: `handle` is a live call handle; the value is only used as a registry key.
        let duplicate = unsafe { HCHttpCallDuplicateHandle(handle) };
        assert_eq!(duplicate, handle, "duplicate returns the same handle");
        assert_eq!(close(handle), S_OK, "one reference remains");
        assert_eq!(get_timeout(handle).0, S_OK, "one reference remains");
        assert_eq!(close(duplicate), S_OK, "the last close frees the record");
        assert_eq!(
            get_timeout(handle).0,
            E_INVALIDARG,
            "a freed handle is unknown"
        );
        assert_eq!(close(handle), E_INVALIDARG);
    }

    #[test]
    fn unknown_handle_is_invalid_everywhere() {
        initialise();
        let unknown = 0x1000usize as *mut c_void;
        let mut method_out = ptr::null();
        let mut url_out = ptr::null();
        let mut name_out = ptr::null();
        let mut value_out = ptr::null();
        let mut bytes = ptr::null();
        let mut size = 0u32;
        let mut flag = 0u8;
        let method = b"POST\0";
        let url = b"https://example.invalid/a\0";
        let name = b"X\0";
        // SAFETY: the handle is fabricated and only ever used as a registry key, never dereferenced; every
        // out-pointer is a valid writable slot and every string is NUL-terminated.
        unsafe {
            assert_eq!(HCHttpCallDuplicateHandle(unknown), ptr::null_mut());
            assert_eq!(HCHttpCallCloseHandle(unknown), E_INVALIDARG);
            assert_eq!(HCHttpCallGetRequestUrl(unknown, &mut url_out), E_INVALIDARG);
            assert_eq!(HCHttpCallSetTracing(unknown, 1), E_INVALIDARG);
            assert_eq!(
                HCHttpCallRequestGetUrl(unknown, &mut method_out, &mut url_out),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetRequestBodyBytes(unknown, &mut bytes, &mut size),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetNumHeaders(unknown, &mut size),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetHeaderAtIndex(unknown, 0, &mut name_out, &mut value_out),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetRetryAllowed(unknown, &mut flag),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetRetryCacheId(unknown, &mut size),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetRetryDelay(unknown, &mut size),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetTimeout(unknown, &mut size),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetTimeoutWindow(unknown, &mut size),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestSetUrl(unknown, method.as_ptr().cast(), url.as_ptr().cast()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestSetHeader(unknown, name.as_ptr().cast(), name.as_ptr().cast(), 1),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestSetRequestBodyBytes(unknown, bytes, 0),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestSetRequestBodyString(unknown, name.as_ptr().cast()),
                E_INVALIDARG
            );
            assert_eq!(HCHttpCallRequestSetRetryAllowed(unknown, 1), E_INVALIDARG);
            assert_eq!(HCHttpCallRequestSetRetryCacheId(unknown, 5), E_INVALIDARG);
            assert_eq!(HCHttpCallRequestSetRetryDelay(unknown, 5), E_INVALIDARG);
            assert_eq!(HCHttpCallRequestSetTimeout(unknown, 5), E_INVALIDARG);
            assert_eq!(HCHttpCallRequestSetTimeoutWindow(unknown, 5), E_INVALIDARG);
        }
    }

    #[test]
    fn url_round_trips() {
        let handle = create();
        assert_eq!(
            set_url(handle, b"POST\0", b"https://example.invalid/a\0"),
            S_OK
        );
        let (result, method, url) = get_url(handle);
        assert_eq!(result, S_OK);
        assert_eq!(method, b"POST".to_vec());
        assert_eq!(url, b"https://example.invalid/a".to_vec());

        let mut source = ptr::null();
        // SAFETY: `source` is a writable string-pointer slot; the handle is a live call.
        assert_eq!(
            unsafe { HCHttpCallGetRequestUrl(handle, &mut source) },
            S_OK
        );
        assert_eq!(read_c(source), b"https://example.invalid/a".to_vec());
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn unset_url_reads_as_empty_strings() {
        let handle = create();
        let (result, method, url) = get_url(handle);
        assert_eq!(result, S_OK);
        assert!(
            method.is_empty(),
            "an unset method reads as an empty string"
        );
        assert!(url.is_empty(), "an unset url reads as an empty string");

        let mut source = ptr::null();
        // SAFETY: `source` is a writable string-pointer slot; the handle is a live call.
        assert_eq!(
            unsafe { HCHttpCallGetRequestUrl(handle, &mut source) },
            S_OK
        );
        assert_eq!(read_c(source), b"".to_vec());
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn headers_append_and_replace_ignoring_case() {
        let handle = create();
        assert_eq!(set_header(handle, b"A\0", b"1\0"), S_OK);
        assert_eq!(set_header(handle, b"B\0", b"2\0"), S_OK);
        assert_eq!(set_header(handle, b"a\0", b"3\0"), S_OK);

        let mut count = 0u32;
        // SAFETY: `count` is a writable u32; the handle is a live call.
        assert_eq!(
            unsafe { HCHttpCallRequestGetNumHeaders(handle, &mut count) },
            S_OK
        );
        assert_eq!(count, 2, "a differing case replaces instead of appending");

        let (first_result, first_name, first_value) = header_at(handle, 0);
        assert_eq!(first_result, S_OK);
        assert_eq!(read_c(first_name), b"A".to_vec());
        assert_eq!(read_c(first_value), b"3".to_vec());

        let (second_result, second_name, second_value) = header_at(handle, 1);
        assert_eq!(second_result, S_OK);
        assert_eq!(read_c(second_name), b"B".to_vec());
        assert_eq!(read_c(second_value), b"2".to_vec());

        let sentinel = ptr::dangling::<c_char>();
        let mut name = sentinel;
        let mut value = sentinel;
        // SAFETY: both slots are writable string-pointer slots; the handle is a live call.
        let past_end =
            unsafe { HCHttpCallRequestGetHeaderAtIndex(handle, 2, &mut name, &mut value) };
        assert_eq!(past_end, E_INVALIDARG);
        assert_eq!(name, sentinel, "an out-of-range index writes no name");
        assert_eq!(value, sentinel, "an out-of-range index writes no value");
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn body_bytes_round_trip_with_an_interior_zero() {
        let handle = create();
        let body = [1u8, 0, 2];
        assert_eq!(
            set_body_bytes(handle, body.as_ptr(), body.len() as u32),
            S_OK
        );
        let (result, pointer, size) = get_body(handle);
        assert_eq!(result, S_OK);
        assert_eq!(size, 3);
        assert_eq!(read_body(pointer, size), body.to_vec());
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn body_bytes_null_with_zero_size_is_empty() {
        let handle = create();
        assert_eq!(set_body_bytes(handle, ptr::null(), 0), S_OK);
        let (result, pointer, size) = get_body(handle);
        assert_eq!(result, S_OK);
        assert!(pointer.is_null(), "an empty body reads as null");
        assert_eq!(size, 0);
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn body_bytes_null_with_size_is_invalid() {
        let handle = create();
        assert_eq!(set_body_bytes(handle, ptr::null(), 5), E_INVALIDARG);
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn body_string_null_is_invalid() {
        let handle = create();
        // SAFETY: a null body is the invalid case under test; the handle is a live call.
        assert_eq!(
            unsafe { HCHttpCallRequestSetRequestBodyString(handle, ptr::null()) },
            E_INVALIDARG
        );
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn body_string_round_trips_without_its_nul() {
        let handle = create();
        // SAFETY: the literal is a readable NUL-terminated string; the handle is a live call.
        assert_eq!(
            unsafe { HCHttpCallRequestSetRequestBodyString(handle, c"{}".as_ptr()) },
            S_OK
        );
        let (result, pointer, size) = get_body(handle);
        assert_eq!(result, S_OK);
        assert_eq!(size, 2, "the stored body excludes the NUL");
        assert_eq!(read_body(pointer, size), b"{}".to_vec());
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn bool_arguments_accept_any_non_zero_byte() {
        let handle = create();
        let mut flag = 9u8;
        // SAFETY: `flag` is a writable C `bool` byte; the handle is a live call.
        unsafe {
            assert_eq!(HCHttpCallRequestSetRetryAllowed(handle, 2), S_OK);
            assert_eq!(HCHttpCallRequestGetRetryAllowed(handle, &mut flag), S_OK);
            assert_eq!(flag, 1, "any non-zero byte reads back as 1");
            assert_eq!(HCHttpCallRequestSetRetryAllowed(handle, 0), S_OK);
            assert_eq!(HCHttpCallRequestGetRetryAllowed(handle, &mut flag), S_OK);
            assert_eq!(flag, 0);
        }
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn numeric_settings_round_trip_including_zero() {
        let handle = create();
        let mut value = 1u32;
        for expected in [0u32, 7] {
            // SAFETY: `value` is a writable u32; the handle is a live call.
            unsafe {
                assert_eq!(HCHttpCallRequestSetRetryCacheId(handle, expected), S_OK);
                assert_eq!(HCHttpCallRequestSetRetryDelay(handle, expected), S_OK);
                assert_eq!(HCHttpCallRequestSetTimeout(handle, expected), S_OK);
                assert_eq!(HCHttpCallRequestSetTimeoutWindow(handle, expected), S_OK);

                assert_eq!(HCHttpCallRequestGetRetryCacheId(handle, &mut value), S_OK);
                assert_eq!(value, expected, "cache id");
                assert_eq!(HCHttpCallRequestGetRetryDelay(handle, &mut value), S_OK);
                assert_eq!(value, expected, "delay");
                assert_eq!(HCHttpCallRequestGetTimeout(handle, &mut value), S_OK);
                assert_eq!(value, expected, "timeout");
                assert_eq!(HCHttpCallRequestGetTimeoutWindow(handle, &mut value), S_OK);
                assert_eq!(value, expected, "window");
            }
        }
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn defaults_are_documented_values() {
        initialise();
        let mut allowed = 9u8;
        let mut delay = 9u32;
        let mut timeout = 9u32;
        let mut window = 9u32;
        // SAFETY: every out-pointer is a writable slot, and a null call selects the process-wide defaults.
        unsafe {
            assert_eq!(
                HCHttpCallRequestGetRetryAllowed(ptr::null_mut(), &mut allowed),
                S_OK
            );
            assert_eq!(
                HCHttpCallRequestGetRetryDelay(ptr::null_mut(), &mut delay),
                S_OK
            );
            assert_eq!(
                HCHttpCallRequestGetTimeout(ptr::null_mut(), &mut timeout),
                S_OK
            );
            assert_eq!(
                HCHttpCallRequestGetTimeoutWindow(ptr::null_mut(), &mut window),
                S_OK
            );
        }
        assert_eq!((allowed, delay, timeout, window), (1, 2, 30, 20));

        let handle = create();
        let mut cache_id = 9u32;
        let mut fresh_allowed = 9u8;
        let mut fresh_delay = 9u32;
        let mut fresh_timeout = 9u32;
        let mut fresh_window = 9u32;
        // SAFETY: every out-pointer is a writable slot; the handle is a live call.
        unsafe {
            assert_eq!(
                HCHttpCallRequestGetRetryAllowed(handle, &mut fresh_allowed),
                S_OK
            );
            assert_eq!(
                HCHttpCallRequestGetRetryCacheId(handle, &mut cache_id),
                S_OK
            );
            assert_eq!(
                HCHttpCallRequestGetRetryDelay(handle, &mut fresh_delay),
                S_OK
            );
            assert_eq!(
                HCHttpCallRequestGetTimeout(handle, &mut fresh_timeout),
                S_OK
            );
            assert_eq!(
                HCHttpCallRequestGetTimeoutWindow(handle, &mut fresh_window),
                S_OK
            );
        }
        assert_eq!(
            (fresh_allowed, fresh_delay, fresh_timeout, fresh_window),
            (1, 2, 30, 20)
        );
        assert_eq!(cache_id, 0);
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn null_call_setters_change_defaults_for_later_calls_only() {
        initialise();
        let early = create();
        // SAFETY: a null call selects the process-wide default; every value is a plain number or flag byte.
        unsafe {
            assert_eq!(HCHttpCallRequestSetRetryAllowed(ptr::null_mut(), 0), S_OK);
            assert_eq!(HCHttpCallRequestSetRetryDelay(ptr::null_mut(), 9), S_OK);
            assert_eq!(HCHttpCallRequestSetTimeout(ptr::null_mut(), 11), S_OK);
            assert_eq!(HCHttpCallRequestSetTimeoutWindow(ptr::null_mut(), 12), S_OK);
        }

        let mut allowed = 9u8;
        let mut delay = 0u32;
        let mut timeout = 0u32;
        let mut window = 0u32;
        // SAFETY: every out-pointer is a writable slot; `early` is a live call.
        unsafe {
            assert_eq!(HCHttpCallRequestGetRetryAllowed(early, &mut allowed), S_OK);
            assert_eq!(HCHttpCallRequestGetRetryDelay(early, &mut delay), S_OK);
            assert_eq!(HCHttpCallRequestGetTimeout(early, &mut timeout), S_OK);
            assert_eq!(HCHttpCallRequestGetTimeoutWindow(early, &mut window), S_OK);
        }
        assert_eq!(
            (allowed, delay, timeout, window),
            (1, 2, 30, 20),
            "a call keeps the defaults it was created with"
        );

        let late = create();
        // SAFETY: every out-pointer is a writable slot; `late` is a live call.
        unsafe {
            assert_eq!(HCHttpCallRequestGetRetryAllowed(late, &mut allowed), S_OK);
            assert_eq!(HCHttpCallRequestGetRetryDelay(late, &mut delay), S_OK);
            assert_eq!(HCHttpCallRequestGetTimeout(late, &mut timeout), S_OK);
            assert_eq!(HCHttpCallRequestGetTimeoutWindow(late, &mut window), S_OK);
        }
        assert_eq!((allowed, delay, timeout, window), (0, 9, 11, 12));
        assert_eq!(close(early), S_OK);
        assert_eq!(close(late), S_OK);
    }

    #[test]
    fn retry_cache_id_requires_a_call() {
        initialise();
        let mut id = 9u32;
        // SAFETY: `id` is a writable u32; a null call is the case under test.
        assert_eq!(
            unsafe { HCHttpCallRequestGetRetryCacheId(ptr::null_mut(), &mut id) },
            E_INVALIDARG
        );
        assert_eq!(id, 9, "a failed get writes nothing");
        // SAFETY: a null call is the case under test; the value is a plain number.
        assert_eq!(
            unsafe { HCHttpCallRequestSetRetryCacheId(ptr::null_mut(), 4) },
            E_INVALIDARG
        );
    }

    #[test]
    fn null_out_pointers_are_invalid() {
        let handle = create();
        let mut text = ptr::null();
        let mut bytes = ptr::null();
        let mut size = 0u32;
        // SAFETY: `handle` is a live call; each call passes one valid slot and one null out-pointer, which is
        // the case under test.
        unsafe {
            assert_eq!(
                HCHttpCallGetRequestUrl(handle, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetUrl(handle, ptr::null_mut(), &mut text),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetUrl(handle, &mut text, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetRequestBodyBytes(handle, ptr::null_mut(), &mut size),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetRequestBodyBytes(handle, &mut bytes, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetNumHeaders(handle, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetHeaderAtIndex(handle, 0, ptr::null_mut(), &mut text),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetHeaderAtIndex(handle, 0, &mut text, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetRetryAllowed(handle, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetRetryCacheId(handle, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetRetryDelay(handle, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetTimeout(handle, ptr::null_mut()),
                E_INVALIDARG
            );
            assert_eq!(
                HCHttpCallRequestGetTimeoutWindow(handle, ptr::null_mut()),
                E_INVALIDARG
            );
        }
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn perform_returns_no_network_without_touching_its_block() {
        let handle = create();
        let mut block = [0xA5u8; 0x38];
        // SAFETY: `block` is a writable 0x38-byte block the function never touches.
        let result = unsafe { HCHttpCallPerformAsync(handle, block.as_mut_ptr().cast()) };
        assert_eq!(result, E_HC_NO_NETWORK);
        assert_eq!(block, [0xA5u8; 0x38], "perform never writes its block");
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn perform_twice_is_already_called() {
        let handle = create();
        let mut block = [0xA5u8; 0x38];
        // SAFETY: `block` is a writable 0x38-byte block the function never touches.
        unsafe {
            assert_eq!(
                HCHttpCallPerformAsync(handle, block.as_mut_ptr().cast()),
                E_HC_NO_NETWORK
            );
            assert_eq!(
                HCHttpCallPerformAsync(handle, block.as_mut_ptr().cast()),
                E_HC_PERFORM_ALREADY_CALLED
            );
        }
        assert_eq!(block, [0xA5u8; 0x38], "perform never writes its block");
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn setters_after_perform_are_rejected_and_change_nothing() {
        let handle = create();
        let body = [1u8, 0, 2];
        assert_eq!(
            set_url(handle, b"POST\0", b"https://example.invalid/a\0"),
            S_OK
        );
        assert_eq!(set_header(handle, b"A\0", b"1\0"), S_OK);
        assert_eq!(
            set_body_bytes(handle, body.as_ptr(), body.len() as u32),
            S_OK
        );
        // SAFETY: every value is a plain number or flag byte; `handle` is a live call.
        unsafe {
            assert_eq!(HCHttpCallRequestSetRetryAllowed(handle, 0), S_OK);
            assert_eq!(HCHttpCallRequestSetRetryCacheId(handle, 5), S_OK);
            assert_eq!(HCHttpCallRequestSetRetryDelay(handle, 6), S_OK);
            assert_eq!(HCHttpCallRequestSetTimeout(handle, 7), S_OK);
            assert_eq!(HCHttpCallRequestSetTimeoutWindow(handle, 8), S_OK);
        }

        let mut block = [0xA5u8; 0x38];
        // SAFETY: `block` is a writable 0x38-byte block the function never touches.
        assert_eq!(
            unsafe { HCHttpCallPerformAsync(handle, block.as_mut_ptr().cast()) },
            E_HC_NO_NETWORK
        );

        let other = b"https://example.invalid/b\0";
        let name = b"A\0";
        let value = b"2\0";
        // SAFETY: every string is NUL-terminated and readable; every handle is a live call.
        unsafe {
            assert_eq!(
                HCHttpCallRequestSetUrl(handle, c"PUT".as_ptr(), other.as_ptr().cast()),
                E_HC_PERFORM_ALREADY_CALLED
            );
            assert_eq!(
                HCHttpCallRequestSetHeader(handle, name.as_ptr().cast(), value.as_ptr().cast(), 1),
                E_HC_PERFORM_ALREADY_CALLED
            );
            assert_eq!(
                HCHttpCallRequestSetRequestBodyBytes(handle, other.as_ptr(), 3),
                E_HC_PERFORM_ALREADY_CALLED
            );
            assert_eq!(
                HCHttpCallRequestSetRequestBodyString(handle, c"{}".as_ptr()),
                E_HC_PERFORM_ALREADY_CALLED
            );
            assert_eq!(
                HCHttpCallRequestSetRetryAllowed(handle, 1),
                E_HC_PERFORM_ALREADY_CALLED
            );
            assert_eq!(
                HCHttpCallRequestSetRetryCacheId(handle, 9),
                E_HC_PERFORM_ALREADY_CALLED
            );
            assert_eq!(
                HCHttpCallRequestSetRetryDelay(handle, 9),
                E_HC_PERFORM_ALREADY_CALLED
            );
            assert_eq!(
                HCHttpCallRequestSetTimeout(handle, 9),
                E_HC_PERFORM_ALREADY_CALLED
            );
            assert_eq!(
                HCHttpCallRequestSetTimeoutWindow(handle, 9),
                E_HC_PERFORM_ALREADY_CALLED
            );
        }

        let (result, method, url) = get_url(handle);
        assert_eq!(result, S_OK);
        assert_eq!(method, b"POST".to_vec(), "a rejected set changes nothing");
        assert_eq!(url, b"https://example.invalid/a".to_vec());

        let (result, pointer, size) = get_body(handle);
        assert_eq!(result, S_OK);
        assert_eq!(size, 3);
        assert_eq!(read_body(pointer, size), body.to_vec());

        let mut count = 9u32;
        // SAFETY: `count` is a writable u32; `handle` is a live call.
        assert_eq!(
            unsafe { HCHttpCallRequestGetNumHeaders(handle, &mut count) },
            S_OK
        );
        assert_eq!(count, 1);
        let (result, header_name, header_value) = header_at(handle, 0);
        assert_eq!(result, S_OK);
        assert_eq!(read_c(header_name), b"A".to_vec());
        assert_eq!(read_c(header_value), b"1".to_vec());

        let mut allowed = 9u8;
        let mut id = 9u32;
        let mut delay = 9u32;
        let mut timeout = 9u32;
        let mut window = 9u32;
        // SAFETY: every out-pointer is a writable slot; `handle` is a live call.
        unsafe {
            assert_eq!(HCHttpCallRequestGetRetryAllowed(handle, &mut allowed), S_OK);
            assert_eq!(HCHttpCallRequestGetRetryCacheId(handle, &mut id), S_OK);
            assert_eq!(HCHttpCallRequestGetRetryDelay(handle, &mut delay), S_OK);
            assert_eq!(HCHttpCallRequestGetTimeout(handle, &mut timeout), S_OK);
            assert_eq!(HCHttpCallRequestGetTimeoutWindow(handle, &mut window), S_OK);
        }
        assert_eq!((allowed, id, delay, timeout, window), (0, 5, 6, 7, 8));
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn perform_rejects_a_null_block_and_an_unknown_call() {
        let handle = create();
        // SAFETY: a null block is the invalid case under test.
        assert_eq!(
            unsafe { HCHttpCallPerformAsync(handle, ptr::null_mut()) },
            E_INVALIDARG
        );
        let block = [0xA5u8; 0x38];
        // SAFETY: the handle is fabricated and only ever used as a registry key, never dereferenced; every
        // out-pointer is a valid writable slot.
        unsafe {
            assert_eq!(
                HCHttpCallPerformAsync(
                    ptr::without_provenance_mut::<c_void>(0x1000),
                    block.as_ptr().cast_mut().cast()
                ),
                E_INVALIDARG
            );
        }
        // A rejected perform leaves the call performable: the block is non-null, so the null check comes first.
        let mut block = [0xA5u8; 0x38];
        // SAFETY: `block` is a writable 0x38-byte block the function never touches.
        assert_eq!(
            unsafe { HCHttpCallPerformAsync(handle, block.as_mut_ptr().cast()) },
            E_HC_NO_NETWORK
        );
        assert_eq!(close(handle), S_OK);
    }

    #[test]
    fn perform_after_cleanup_is_not_initialised() {
        let handle = create();
        let mut block = [0xA5u8; 0x38];
        // SAFETY: `block` is a writable 0x38-byte block the function never touches.
        assert_eq!(unsafe { HCCleanupAsync(block.as_mut_ptr().cast()) }, E_FAIL);
        // SAFETY: `block` is a writable 0x38-byte block the function never touches.
        assert_eq!(
            unsafe { HCHttpCallPerformAsync(handle, block.as_mut_ptr().cast()) },
            E_HC_NOT_INITIALISED
        );
        assert_eq!(block, [0xA5u8; 0x38], "perform never writes its block");
        assert_eq!(close(handle), S_OK);
    }
}
