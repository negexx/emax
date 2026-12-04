//! Offline HLE for the plain Windows DLLs: the first network-touching call fails, and the registry is always empty, so
//! the title takes its normal "no connection" path and never reaches the PC's network or configuration.
//!
//! Each function answers with the documented failure of a machine with no network: `socket` and the name lookups report
//! the network or host as unavailable, `gethostname` answers the fixed name `localhost` instead of the PC's name,
//! `WinHttpSendRequest` reports the name as unresolved, and the registry is not found. Refusals log one fixed-text
//! `tracing` event carrying only the API name.
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::ptr;

/// `INVALID_SOCKET` (`winsock2.h`): the value a `SOCKET` holds after a failed creation.
const INVALID_SOCKET: usize = usize::MAX;
/// `SOCKET_ERROR` (`winsock2.h`): the value a Winsock call returns on failure.
const SOCKET_ERROR: i32 = -1;
/// `WSAENETDOWN` (`winsock2.h`): the network subsystem is down.
const WSAENETDOWN: i32 = 10050;
/// `WSAHOST_NOT_FOUND` (`winsock2.h`): no such host is known.
const WSAHOST_NOT_FOUND: i32 = 11001;
/// `WSAEFAULT` (`winsock2.h`): a pointer or buffer length is invalid.
const WSAEFAULT: i32 = 10014;
/// The fixed host name every title sees, never the PC's own name.
const LOCAL_HOST_NAME: [u8; 10] = *b"localhost\0";
/// `ERROR_WINHTTP_NAME_NOT_RESOLVED` (`winerror.h`): the server name could not be resolved.
const ERROR_WINHTTP_NAME_NOT_RESOLVED: u32 = 12007;
/// `ERROR_INVALID_PARAMETER` (`winerror.h`): a parameter is invalid.
const ERROR_INVALID_PARAMETER: u32 = 87;
/// `ERROR_FILE_NOT_FOUND` (`winerror.h`): the registry has no such key or value.
const ERROR_FILE_NOT_FOUND: u32 = 2;
/// `ERROR_INVALID_HANDLE` (`winerror.h`): the handle is not open.
const ERROR_INVALID_HANDLE: u32 = 6;
/// `ERROR_SUCCESS` (`winerror.h`).
const ERROR_SUCCESS: u32 = 0;

mod ws2_32 {
    windows::core::link!("ws2_32.dll" "system" fn WSASetLastError(error: i32));
}

mod kernel32 {
    windows::core::link!("kernel32.dll" "system" fn SetLastError(error: u32));
}

/// True when `key` is null or one of the predefined `HKEY_*` handles the HLE accepts: the `0x80000000..=0x80000007`
/// block (`HKEY_CLASSES_ROOT` through `HKEY_CURRENT_USER_LOCAL_SETTINGS`), `0x80000050` (`HKEY_PERFORMANCE_TEXT`) and
/// `0x80000060` (`HKEY_PERFORMANCE_NLSTEXT`).
///
/// The SDK defines them as `(HKEY)(ULONG_PTR)((LONG)0x8000000n)`, so on 64-bit Windows the value a title passes is
/// sign-extended; both the sign-extended form and the unsigned 32-bit form name the same predefined key.
fn is_predefined_key(key: isize) -> bool {
    let key = key as u64;
    key == 0
        || (0x8000_0000..=0x8000_0007).contains(&key)
        || (0xFFFF_FFFF_8000_0000..=0xFFFF_FFFF_8000_0007).contains(&key)
        || key == 0x8000_0050
        || key == 0xFFFF_FFFF_8000_0050
        || key == 0x8000_0060
        || key == 0xFFFF_FFFF_8000_0060
}

/// Refuses to create a socket: returns `INVALID_SOCKET` and sets `WSAENETDOWN`.
///
/// # Safety
/// The Winsock `socket` ABI: `af`, `ty` and `proto` are the documented address-family, type and protocol integers. The
/// function reads none of them.
pub unsafe extern "system" fn socket(af: i32, ty: i32, proto: i32) -> usize {
    let _ = (af, ty, proto);
    tracing::debug!(api = "socket", "the title is offline: socket refused");
    // SAFETY: `WSASetLastError` only stores its `i32` argument as the calling thread's Winsock error.
    unsafe { ws2_32::WSASetLastError(WSAENETDOWN) };
    INVALID_SOCKET
}

/// Refuses every name lookup: returns `WSAHOST_NOT_FOUND`, sets the Winsock error to it, and writes null to `result`
/// when `result` is non-null.
///
/// # Safety
/// The Winsock `getaddrinfo` ABI: the string pointers are null or NUL-terminated, `hints` is null or a valid hints
/// structure, and `result` is null or a writable pointer. The function reads none of the strings.
pub unsafe extern "system" fn getaddrinfo(
    node: *const u8,
    service: *const u8,
    hints: *const c_void,
    result: *mut *mut c_void,
) -> i32 {
    let _ = (node, service, hints);
    tracing::debug!(
        api = "getaddrinfo",
        "the title is offline: name lookup refused"
    );
    if !result.is_null() {
        // SAFETY: `result` is non-null and, per the `getaddrinfo` contract, points to a writable result slot.
        unsafe { ptr::write(result, ptr::null_mut()) };
    }
    // SAFETY: `WSASetLastError` only stores its `i32` argument as the calling thread's Winsock error.
    unsafe { ws2_32::WSASetLastError(WSAHOST_NOT_FOUND) };
    WSAHOST_NOT_FOUND
}

/// Accepts a null or unused `addrinfo` list and returns, as there is nothing to free.
///
/// # Safety
/// The Winsock `freeaddrinfo` ABI: `ai` is null or a list previously returned by `getaddrinfo`. The function reads
/// nothing.
pub unsafe extern "system" fn freeaddrinfo(ai: *mut c_void) {
    let _ = ai;
}

/// Refuses every host lookup: returns null and sets `WSAHOST_NOT_FOUND`.
///
/// # Safety
/// The Winsock `gethostbyname` ABI: `name` is null or a NUL-terminated host name. The function reads nothing.
pub unsafe extern "system" fn gethostbyname(name: *const u8) -> *mut c_void {
    let _ = name;
    tracing::debug!(
        api = "gethostbyname",
        "the title is offline: name lookup refused"
    );
    // SAFETY: `WSASetLastError` only stores its `i32` argument as the calling thread's Winsock error.
    unsafe { ws2_32::WSASetLastError(WSAHOST_NOT_FOUND) };
    ptr::null_mut()
}

/// Answers the fixed host name `localhost`, never the PC's name. A null buffer, or a buffer shorter than the name with
/// its terminator, returns `SOCKET_ERROR` with `WSAEFAULT` and writes nothing.
///
/// # Safety
/// The Winsock `gethostname` ABI: `name` is null or a writable buffer of `len` bytes; when non-null and `len` is at
/// least 10, the buffer holds 10 writable bytes.
pub unsafe extern "system" fn gethostname(name: *mut u8, len: i32) -> i32 {
    if name.is_null() || len < LOCAL_HOST_NAME.len() as i32 {
        tracing::debug!(
            api = "gethostname",
            "the title is offline: host name buffer missing or too small"
        );
        // SAFETY: `WSASetLastError` only stores its `i32` argument as the calling thread's Winsock error.
        unsafe { ws2_32::WSASetLastError(WSAEFAULT) };
        return SOCKET_ERROR;
    }
    tracing::debug!(
        api = "gethostname",
        "the title is offline: fixed host name answered"
    );
    // SAFETY: the caller passes `len` writable bytes starting at `name`, and `len` is at least the 10 bytes written.
    unsafe { ptr::copy_nonoverlapping(LOCAL_HOST_NAME.as_ptr(), name, LOCAL_HOST_NAME.len()) };
    0
}

/// Refuses to send an HTTP request: returns `FALSE` and sets `ERROR_WINHTTP_NAME_NOT_RESOLVED`, which WinHTTP reports
/// immediately in both synchronous and asynchronous sessions, without a completion callback.
///
/// # Safety
/// The WinHTTP `WinHttpSendRequest` ABI: `request` is a request handle or null, and each buffer pointer is null or valid
/// for its length. The function reads none of them.
pub unsafe extern "system" fn WinHttpSendRequest(
    request: *mut c_void,
    headers: *const u16,
    headers_len: u32,
    optional: *const c_void,
    optional_len: u32,
    total_len: u32,
    context: usize,
) -> i32 {
    let _ = (
        request,
        headers,
        headers_len,
        optional,
        optional_len,
        total_len,
        context,
    );
    tracing::debug!(
        api = "WinHttpSendRequest",
        "the title is offline: WinHTTP send refused"
    );
    // SAFETY: `SetLastError` only stores its `u32` argument as the calling thread's error.
    unsafe { kernel32::SetLastError(ERROR_WINHTTP_NAME_NOT_RESOLVED) };
    0
}

/// Reports the registry as empty: writes null to `out` and returns `ERROR_FILE_NOT_FOUND`, or returns
/// `ERROR_INVALID_PARAMETER` without writing when `out` is null.
///
/// # Safety
/// The `RegOpenKeyW` ABI: `key` is an open or predefined key, `sub_key` is null or a NUL-terminated name, and `out` is
/// null or a writable handle slot. The function reads nothing.
pub unsafe extern "system" fn RegOpenKeyW(key: isize, sub_key: *const u16, out: *mut isize) -> u32 {
    let _ = (key, sub_key);
    if out.is_null() {
        tracing::debug!(
            api = "RegOpenKeyW",
            "the title is offline: registry open refused: invalid parameter"
        );
        return ERROR_INVALID_PARAMETER;
    }
    tracing::debug!(
        api = "RegOpenKeyW",
        "the title is offline: registry open refused: not found"
    );
    // SAFETY: `out` is non-null and, per the `RegOpenKeyW` contract, points to a writable handle slot.
    unsafe { ptr::write(out, 0) };
    ERROR_FILE_NOT_FOUND
}

/// Reports every registry value as missing: returns `ERROR_FILE_NOT_FOUND` for any key, predefined handles included.
///
/// # Safety
/// The `RegQueryValueExW` ABI: `key` is an open or predefined key, `name` is null or a NUL-terminated value name, and
/// every output pointer is null or writable. The function reads and writes nothing.
pub unsafe extern "system" fn RegQueryValueExW(
    key: isize,
    name: *const u16,
    reserved: *mut u32,
    ty: *mut u32,
    data: *mut u8,
    data_len: *mut u32,
) -> u32 {
    let _ = (key, name, reserved, ty, data, data_len);
    tracing::debug!(
        api = "RegQueryValueExW",
        "the title is offline: registry value refused: not found"
    );
    ERROR_FILE_NOT_FOUND
}

/// Reports null and predefined `HKEY_*` handles as closed, and any other handle as invalid. The HLE deliberately
/// reports null as closed, because its `RegOpenKeyW` hands out null and a title closing that result must not see an
/// error.
///
/// # Safety
/// The `RegCloseKey` ABI: `key` is an open or predefined key, or null; the function closes nothing and reads nothing.
pub unsafe extern "system" fn RegCloseKey(key: isize) -> u32 {
    if is_predefined_key(key) {
        return ERROR_SUCCESS;
    }
    tracing::debug!(
        api = "RegCloseKey",
        "the title is offline: registry close refused: invalid handle"
    );
    ERROR_INVALID_HANDLE
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        RegCloseKey, RegOpenKeyW, RegQueryValueExW, WinHttpSendRequest, freeaddrinfo, getaddrinfo,
        gethostbyname, gethostname, socket,
    };

    windows::core::link!("ws2_32.dll" "system" fn WSAStartup(version: u16, data: *mut c_void) -> i32);
    windows::core::link!("ws2_32.dll" "system" fn WSAGetLastError() -> i32);
    windows::core::link!("ws2_32.dll" "system" fn WSASetLastError(error: i32));
    windows::core::link!("kernel32.dll" "system" fn GetLastError() -> u32);
    windows::core::link!("winhttp.dll" "system" fn WinHttpOpen(
        agent: *const u16,
        access_type: u32,
        proxy: *const u16,
        proxy_bypass: *const u16,
        flags: u32,
    ) -> *mut c_void);
    windows::core::link!("winhttp.dll" "system" fn WinHttpConnect(
        session: *mut c_void,
        server: *const u16,
        port: u16,
        reserved: u32,
    ) -> *mut c_void);
    windows::core::link!("winhttp.dll" "system" fn WinHttpOpenRequest(
        connection: *mut c_void,
        verb: *const u16,
        object: *const u16,
        version: *const u16,
        referrer: *const u16,
        accept_types: *const *const u16,
        flags: u32,
    ) -> *mut c_void);
    windows::core::link!("winhttp.dll" "system" fn WinHttpSetStatusCallback(
        internet: *mut c_void,
        callback: *mut c_void,
        notification_flags: u32,
        reserved: usize,
    ) -> *mut c_void);
    windows::core::link!("winhttp.dll" "system" fn WinHttpCloseHandle(internet: *mut c_void) -> i32);

    /// `WINHTTP_ACCESS_TYPE_NO_PROXY` (`winhttp.h`): never read the PC's proxy configuration.
    const NO_PROXY: u32 = 1;
    /// `WINHTTP_FLAG_ASYNC` (`winhttp.h`): complete requests through the status callback.
    const WINHTTP_FLAG_ASYNC: u32 = 0x1000_0000;
    /// `WINHTTP_CALLBACK_FLAG_SEND_REQUEST | WINHTTP_CALLBACK_FLAG_ALL_COMPLETIONS` (`winhttp.h`): count the
    /// send-progress statuses and every request completion, including `SENDREQUEST_COMPLETE` and `REQUEST_ERROR`; the
    /// handle-created notifications the forwarded open, connect and open-request calls produce are excluded.
    const SEND_AND_COMPLETION_NOTIFICATIONS: u32 = 0x0000_0010 | 0x0000_0020 | 0x007E_0000;
    /// `INTERNET_DEFAULT_HTTP_PORT` (`wininet.h`): the port a plain `http` request uses.
    const DEFAULT_HTTP_PORT: u16 = 80;
    /// `HKEY_LOCAL_MACHINE` (`winreg.h`) as the 64-bit sign-extended `HKEY` value a title passes.
    const HKEY_LOCAL_MACHINE: isize = 0xFFFF_FFFF_8000_0002u64 as isize;
    /// `HKEY_CURRENT_USER` (`winreg.h`) as the 64-bit sign-extended `HKEY` value a title passes.
    const HKEY_CURRENT_USER: isize = 0xFFFF_FFFF_8000_0001u64 as isize;

    static CALLBACK_COUNT: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn count_callback(
        _internet: *mut c_void,
        _context: usize,
        _status: u32,
        _information: *const c_void,
        _information_len: u32,
    ) {
        CALLBACK_COUNT.fetch_add(1, Ordering::SeqCst);
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    #[test]
    fn socket_is_net_down() {
        let mut wsa_data = [0usize; 64];
        // SAFETY: `wsa_data` is a writable 512-byte buffer, larger than a `WSADATA`, and 2.2 is the documented version.
        let started = unsafe { WSAStartup(0x0202, wsa_data.as_mut_ptr().cast()) };
        assert_eq!(started, 0, "WSAStartup succeeds");
        // SAFETY: the HLE `socket` reads none of its arguments, which are the documented AF_INET, SOCK_STREAM and
        // IPPROTO_TCP values.
        let created = unsafe { socket(2, 1, 6) };
        assert_eq!(created, usize::MAX, "socket returns INVALID_SOCKET");
        // SAFETY: WSAGetLastError reads the calling thread's Winsock error and has no preconditions.
        assert_eq!(
            unsafe { WSAGetLastError() },
            10050,
            "socket reports WSAENETDOWN"
        );
    }

    #[test]
    fn getaddrinfo_localhost_is_not_found() {
        // SAFETY: WSASetLastError only stores its `i32` argument as the calling thread's Winsock error.
        unsafe { WSASetLastError(0) };
        let node = b"localhost\0";
        let mut result = ptr::dangling_mut::<c_void>();
        // SAFETY: `node` is NUL-terminated, `hints` is null, and `result` is a writable result slot.
        let status = unsafe { getaddrinfo(node.as_ptr(), ptr::null(), ptr::null(), &mut result) };
        assert_eq!(status, 11001, "getaddrinfo reports WSAHOST_NOT_FOUND");
        assert!(result.is_null(), "getaddrinfo writes a null result");
        // SAFETY: WSAGetLastError reads the calling thread's Winsock error and has no preconditions.
        assert_eq!(
            unsafe { WSAGetLastError() },
            11001,
            "getaddrinfo sets WSAHOST_NOT_FOUND as the Winsock error"
        );
        // SAFETY: `freeaddrinfo` accepts the null list the refusal produced and reads nothing.
        unsafe { freeaddrinfo(result) };
    }

    #[test]
    fn gethostbyname_is_not_found() {
        let name = b"localhost\0";
        // SAFETY: `name` is NUL-terminated and the HLE function reads nothing.
        let host = unsafe { gethostbyname(name.as_ptr()) };
        assert!(host.is_null(), "gethostbyname returns no host");
        // SAFETY: WSAGetLastError reads the calling thread's Winsock error and has no preconditions.
        assert_eq!(
            unsafe { WSAGetLastError() },
            11001,
            "gethostbyname reports WSAHOST_NOT_FOUND"
        );
    }

    #[test]
    fn gethostname_is_localhost() {
        let mut buffer = [0xFFu8; 64];
        // SAFETY: `buffer` holds 64 writable bytes, the length passed matches it, and the HLE function writes only the
        // fixed 10-byte name.
        let status = unsafe { gethostname(buffer.as_mut_ptr(), buffer.len() as i32) };
        assert_eq!(status, 0, "gethostname succeeds");
        assert_eq!(
            &buffer[..LOCAL_HOST_NAME_LEN],
            b"localhost\0",
            "gethostname answers the fixed name"
        );
        assert!(
            buffer[LOCAL_HOST_NAME_LEN..]
                .iter()
                .all(|&byte| byte == 0xFF),
            "gethostname writes nothing past the fixed name"
        );
    }

    #[test]
    fn gethostname_short_buffer() {
        let mut buffer = [0xFFu8; 10];
        let writable_len: usize = 9;
        // SAFETY: `buffer` holds 10 bytes but `writable_len` claims only 9, the buffer the API may write; the guard byte
        // at index 9 must stay untouched.
        let status = unsafe { gethostname(buffer.as_mut_ptr(), writable_len as i32) };
        assert_eq!(status, -1, "gethostname reports SOCKET_ERROR");
        // SAFETY: WSAGetLastError reads the calling thread's Winsock error and has no preconditions.
        assert_eq!(
            unsafe { WSAGetLastError() },
            10014,
            "gethostname reports WSAEFAULT"
        );
        assert_eq!(
            buffer[9], 0xFF,
            "gethostname writes nothing past the buffer"
        );
        assert!(
            buffer[..writable_len].iter().all(|&byte| byte == 0xFF),
            "gethostname writes nothing into a too-small buffer"
        );
    }

    #[test]
    fn gethostname_null_buffer() {
        // SAFETY: WSASetLastError only stores its `i32` argument as the calling thread's Winsock error.
        unsafe { WSASetLastError(0) };
        // SAFETY: the null buffer is the tested invalid pointer; the HLE must not write through it.
        let status = unsafe { gethostname(ptr::null_mut(), 64) };
        assert_eq!(status, -1, "gethostname reports SOCKET_ERROR");
        // SAFETY: WSAGetLastError reads the calling thread's Winsock error and has no preconditions.
        assert_eq!(
            unsafe { WSAGetLastError() },
            10014,
            "gethostname reports WSAEFAULT"
        );
    }

    #[test]
    fn winhttp_send_fails_offline_sync() {
        let agent = wide("emax offline test");
        // SAFETY: `agent` is NUL-terminated and outlives the call; `NO_PROXY` keeps `WinHttpOpen` from reading the PC's
        // proxy configuration.
        let session = unsafe { WinHttpOpen(agent.as_ptr(), NO_PROXY, ptr::null(), ptr::null(), 0) };
        assert!(!session.is_null(), "WinHttpOpen succeeds without network");
        let server = wide("localhost");
        // SAFETY: `session` is live and `server` is a NUL-terminated name; connecting touches no network until a
        // request is sent.
        let connection = unsafe { WinHttpConnect(session, server.as_ptr(), DEFAULT_HTTP_PORT, 0) };
        assert!(!connection.is_null(), "WinHttpConnect succeeds");
        let verb = wide("GET");
        let object = wide("/");
        // SAFETY: `connection` is live and the strings are NUL-terminated and outlive the call; opening a request
        // touches no network.
        let request = unsafe {
            WinHttpOpenRequest(
                connection,
                verb.as_ptr(),
                object.as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                0,
            )
        };
        assert!(!request.is_null(), "WinHttpOpenRequest succeeds");
        // SAFETY: `request` is live and the HLE function reads none of its arguments.
        let sent = unsafe { WinHttpSendRequest(request, ptr::null(), 0, ptr::null(), 0, 0, 0) };
        assert_eq!(sent, 0, "WinHttpSendRequest returns FALSE");
        // SAFETY: GetLastError reads the calling thread's error and has no preconditions.
        assert_eq!(
            unsafe { GetLastError() },
            12007,
            "the send reports ERROR_WINHTTP_NAME_NOT_RESOLVED"
        );
        // SAFETY: each handle is live and closed once, request then connection then session.
        unsafe {
            WinHttpCloseHandle(request);
            WinHttpCloseHandle(connection);
            WinHttpCloseHandle(session);
        }
    }

    #[test]
    fn winhttp_send_fails_offline_async() {
        CALLBACK_COUNT.store(0, Ordering::SeqCst);
        let agent = wide("emax offline test");
        // SAFETY: `agent` is NUL-terminated and outlives the call; `NO_PROXY` keeps `WinHttpOpen` from reading the PC's
        // proxy configuration.
        let session = unsafe {
            WinHttpOpen(
                agent.as_ptr(),
                NO_PROXY,
                ptr::null(),
                ptr::null(),
                WINHTTP_FLAG_ASYNC,
            )
        };
        assert!(!session.is_null(), "WinHttpOpen succeeds without network");
        // SAFETY: the callback is an `extern "system"` function that stays valid for the process, and the flags ask for
        // the send-request notifications; the previous callback is null because none was set.
        let previous = unsafe {
            WinHttpSetStatusCallback(
                session,
                count_callback as *mut c_void,
                SEND_AND_COMPLETION_NOTIFICATIONS,
                0,
            )
        };
        assert!(previous.is_null(), "WinHttpSetStatusCallback succeeds");
        let server = wide("localhost");
        // SAFETY: `session` is live and `server` is a NUL-terminated name; connecting touches no network until a
        // request is sent.
        let connection = unsafe { WinHttpConnect(session, server.as_ptr(), DEFAULT_HTTP_PORT, 0) };
        assert!(!connection.is_null(), "WinHttpConnect succeeds");
        let verb = wide("GET");
        let object = wide("/");
        // SAFETY: `connection` is live and the strings are NUL-terminated and outlive the call; opening a request
        // touches no network.
        let request = unsafe {
            WinHttpOpenRequest(
                connection,
                verb.as_ptr(),
                object.as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                0,
            )
        };
        assert!(!request.is_null(), "WinHttpOpenRequest succeeds");
        // SAFETY: `request` is live and the HLE function reads none of its arguments.
        let sent = unsafe { WinHttpSendRequest(request, ptr::null(), 0, ptr::null(), 0, 0, 0) };
        assert_eq!(sent, 0, "WinHttpSendRequest returns FALSE");
        // SAFETY: GetLastError reads the calling thread's error and has no preconditions.
        assert_eq!(
            unsafe { GetLastError() },
            12007,
            "the send reports ERROR_WINHTTP_NAME_NOT_RESOLVED"
        );
        // The HLE never calls into WinHTTP, so this checks that the refusal leaves the async session untouched;
        // WinHTTP delivers async callbacks on its own worker thread, so a zero read right after the call is a
        // regression guard, not a proof.
        assert_eq!(
            CALLBACK_COUNT.load(Ordering::SeqCst),
            0,
            "a failed send reports no completion callback"
        );
        // SAFETY: each handle is live and closed once, request then connection then session; closing may report its own
        // notifications, which is why the counter is read above.
        unsafe {
            WinHttpCloseHandle(request);
            WinHttpCloseHandle(connection);
            WinHttpCloseHandle(session);
        }
    }

    #[test]
    fn registry_is_empty() {
        let sub_key = wide("Software\\emax");
        for key in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
            let mut out: isize = 1;
            // SAFETY: `sub_key` is NUL-terminated and `out` is a writable handle slot.
            let status = unsafe { RegOpenKeyW(key, sub_key.as_ptr(), &mut out) };
            assert_eq!(status, 2, "RegOpenKeyW reports ERROR_FILE_NOT_FOUND");
            assert_eq!(out, 0, "RegOpenKeyW writes a null key");
        }
        // SAFETY: a null value name and null output pointers are the documented query form.
        let queried = unsafe {
            RegQueryValueExW(
                HKEY_LOCAL_MACHINE,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        assert_eq!(queried, 2, "RegQueryValueExW reports ERROR_FILE_NOT_FOUND");
        // SAFETY: RegCloseKey reads one handle value and closes nothing the HLE owns.
        assert_eq!(
            unsafe { RegCloseKey(HKEY_LOCAL_MACHINE) },
            0,
            "closing a predefined key succeeds"
        );
        // SAFETY: the unsigned 32-bit spelling of HKEY_CURRENT_USER names the same predefined key.
        assert_eq!(
            unsafe { RegCloseKey(0x8000_0001) },
            0,
            "the unsigned 32-bit predefined value also closes"
        );
        // SAFETY: the HLE deliberately reports null as closed, because its RegOpenKeyW hands out null and a title
        // closing that result must not see an error.
        assert_eq!(unsafe { RegCloseKey(0) }, 0, "closing null succeeds");
        // SAFETY: `0x1234` is not a predefined key, so the HLE reports it invalid.
        assert_eq!(
            unsafe { RegCloseKey(0x1234) },
            6,
            "closing an unknown handle reports ERROR_INVALID_HANDLE"
        );
    }

    #[test]
    fn predefined_keys_in_both_spellings() {
        const BASE: u64 = 0x8000_0000;
        for offset in 0..=7u64 {
            let key = BASE + offset;
            assert!(super::is_predefined_key(key as isize), "unsigned {key:#x}");
            let signed = (key as u32 as i32) as isize;
            assert!(super::is_predefined_key(signed), "sign-extended {key:#x}");
        }
        for key in [BASE + 0x50, BASE + 0x60] {
            assert!(super::is_predefined_key(key as isize), "unsigned {key:#x}");
            let signed = (key as u32 as i32) as isize;
            assert!(super::is_predefined_key(signed), "sign-extended {key:#x}");
        }
        assert!(super::is_predefined_key(0));
        for key in [BASE + 8, BASE + 0x51, 0x1234] {
            assert!(!super::is_predefined_key(key as isize), "unsigned {key:#x}");
            let signed = (key as u32 as i32) as isize;
            assert!(!super::is_predefined_key(signed), "sign-extended {key:#x}");
        }
    }

    #[test]
    fn reg_open_null_out() {
        let sub_key = wide("Software\\emax");
        // SAFETY: `sub_key` is NUL-terminated; a null out-pointer is the tested parameter error.
        let status = unsafe { RegOpenKeyW(HKEY_LOCAL_MACHINE, sub_key.as_ptr(), ptr::null_mut()) };
        assert_eq!(status, 87, "a null out-pointer is ERROR_INVALID_PARAMETER");
    }

    /// The frozen length of the fixed host name, mirrored so the test does not import the production constant.
    const LOCAL_HOST_NAME_LEN: usize = 10;
}
