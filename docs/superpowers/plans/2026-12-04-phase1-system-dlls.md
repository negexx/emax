# Phase 1 system DLLs, offline by default (slice S) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bind 51 of the title's 53 plain-Windows imports with the title offline by default, and keep 2 Media Foundation calls trapping on purpose.

**Architecture:** A new `system` family file, `imports/system.rs`, owns six DLLs. Most rows are `RequiredSystemDll` forwards. A new `offline.rs` holds HLE that fails at the first network-touching call (`socket`, name lookups, `WinHttpSendRequest`), plus a registry that always answers "not found".

**Tech Stack:** Rust 2024, `windows::core::link!`, `tracing`, `cargo-nextest`.

**Spec:** `docs/superpowers/specs/2026-12-04-phase1-system-dlls-design.md`

## Global Constraints

- **Base:** `origin/main` at `8423711` or later.
- **Files you may edit:** `crates/emax-hle/src/imports/mod.rs`, new `crates/emax-hle/src/imports/system.rs`, `crates/emax-hle/src/lib.rs` (one `pub mod offline;` line), new `crates/emax-hle/src/offline.rs`, and new files under `crates/emax-hle/tests/`.
- **Never edit:** `imports/platform.rs`, `imports/api_*.rs`, `imports/msvc_runtime.rs`, `imports/ext_ms.rs`, `crt.rs`, `title.rs`, `kernelx*`, any loader file, any `Cargo.toml`. Slices F and M edit these in parallel.
- **DLL keys** use the binder's convention (lowercase stem, `.dll` optional): `ws2_32`, `winhttp`, `bcrypt`, `advapi32`, `mfplat`, `mfreadwrite`.
- **WS2_32 ordinals (exact):** 1 `accept`, 2 `bind`, 3 `closesocket`, 4 `connect`, 6 `getsockname`, 7 `getsockopt`, 9 `htons`, 10 `ioctlsocket`, 11 `inet_addr`, 13 `listen`, 16 `recv`, 17 `recvfrom`, 18 `select`, 19 `send`, 20 `sendto`, 21 `setsockopt`, 22 `shutdown`, 23 `socket`, 52 `gethostbyname`, 57 `gethostname`, 111 `WSAGetLastError`, 115 `WSAStartup`, 151 `__WSAFDIsSet`. By name: `getaddrinfo`, `freeaddrinfo`.
- **Offline HLE (exact):** `socket`→`INVALID_SOCKET` and `WSASetLastError(WSAENETDOWN=10050)`; `getaddrinfo`→`WSAHOST_NOT_FOUND` (11001) with `*result = null`; `gethostbyname`→null and 11001; `freeaddrinfo`→no-op; `gethostname`→`"localhost\0"` (`WSAEFAULT` 10014 if `namelen < 10`); `WinHttpSendRequest`→`FALSE` and `SetLastError(12007)`; `RegOpenKeyW`→2 with `*out = null`; `RegQueryValueExW`→2; `RegCloseKey`→0 for null or a predefined `HKEY_*` (`0x80000000..=0x80000006`), otherwise 6.
- **Kept traps:** `mfplat!MFCreateSourceResolver`, `mfreadwrite!MFCreateSourceReaderFromMediaSource`.
- **`tracing` events:** fixed text and the API name only. Never a host name, URL, key path or buffer content.
- **Every `unsafe` block** has a `// SAFETY:` comment.
- **No network** in tests: nothing may resolve or connect. Offline tests call the HLE directly.
- **Commits:** conventional, ending with the project's DeepSeek co-author trailer. Do not push.

## Review Focus

1. **A WS2_32 import by name for a function the title imports by ordinal** (`ws2_32!socket` by name). It must reach the same HLE as `#23`, never the real `socket`. Task 2 adds name rows beside every HLE ordinal row and pins both.
2. **`gethostname` with a buffer of exactly 9 bytes.** It returns `SOCKET_ERROR` and `WSAEFAULT` without writing past the buffer. Task 2 pins it with a guard byte.
3. **`RegOpenKeyW` with a null out-pointer.** It returns `ERROR_INVALID_PARAMETER` (87) and writes nothing. Task 2 pins it.
4. **`WinHttpSendRequest` on a session opened with `WINHTTP_FLAG_ASYNC` and a status callback.** It returns `FALSE` with 12007 and the callback never fires. Task 2 pins it with a callback counter, using a real forwarded `WinHttpOpen`/`Connect("localhost")`/`OpenRequest`, which touch no network.
5. **`ws2_32!WSAStartup` or `WSACleanup` called twice.** Forwarded, it follows Windows reference counting. `WSACleanup` is not imported, so no row is added. Task 1's roster pins that it still traps.

---

### Task 1: `system` family and forwards

**Files:** Create `crates/emax-hle/src/imports/system.rs`. Modify `crates/emax-hle/src/imports/mod.rs`.

**Interfaces:**
- Produces: `pub(super) static ROWS: RuleTable` in `system.rs`; `fn is_system_dll(dll: &str) -> bool` in `mod.rs` (the six stems), excluded from the `platform` predicate; `FAMILIES` and `families()` at 6 entries. Forward rows: WS2_32 by ordinal `Key::Ordinal(n)` → `RequiredSystemDll { dll: "ws2_32.dll", symbol: <name> }` for every ordinal except 23, 52 and 57; WinHTTP's 14 names except `WinHttpSendRequest`; bcrypt's 3; `MFStartup`, `MFShutdown`, `MFCreateAttributes`, `MFCreateMediaType`, `MFGetSystemTime`.

- [ ] **Step 1: Failing tests:** `system_family_owns_its_dlls` (add `ws2_32`, `WS2_32.dll`, `winhttp`, `bcrypt`, `ADVAPI32.dll`, `mfplat`, `MFReadWrite.dll` → `system`, and check `platform` no longer claims them); `system_forward_rows` (each forward row's target); `ws2_32_ordinals_match_local_exports` (for every ordinal row, `GetProcAddress(LoadLibraryExW("ws2_32.dll", SYSTEM32), MAKEINTRESOURCE(n))` equals `GetProcAddress(…, name)`, using `imports::test_support::system_export` if it fits); `kept_and_unlisted_still_trap` (`#5`, `WSACleanup`, the two MF kept traps, `winhttp!WinHttpFoo`).
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle system_ ws2_32_ kept_and_unlisted family_ownership`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run, plus the table-wide tests in `imports/mod.rs`. Expect PASS.
- [ ] **Step 5:** Commit `feat: forward the system DLL imports through a system family`.

### Task 2: Offline HLE

**Files:** Create `crates/emax-hle/src/offline.rs`. Modify `crates/emax-hle/src/lib.rs` and `imports/system.rs`.

**Interfaces:**
- Produces in `offline.rs` (`unsafe extern "system"`): `socket(af: i32, ty: i32, proto: i32) -> usize`, `getaddrinfo(node: *const u8, service: *const u8, hints: *const c_void, result: *mut *mut c_void) -> i32`, `freeaddrinfo(ai: *mut c_void)`, `gethostbyname(name: *const u8) -> *mut c_void`, `gethostname(name: *mut u8, len: i32) -> i32`, `WinHttpSendRequest(request: *mut c_void, headers: *const u16, headers_len: u32, optional: *const c_void, optional_len: u32, total_len: u32, context: usize) -> i32`, `RegOpenKeyW(key: isize, sub_key: *const u16, out: *mut isize) -> u32`, `RegQueryValueExW(key: isize, name: *const u16, reserved: *mut u32, ty: *mut u32, data: *mut u8, data_len: *mut u32) -> u32`, `RegCloseKey(key: isize) -> u32`. Rows: `Rule::Hle` for ordinals 23, 52, 57, plus name rows `socket`, `gethostbyname`, `gethostname`, `getaddrinfo`, `freeaddrinfo` (Review Focus 1), `winhttp!WinHttpSendRequest` and the three `advapi32` names.

- [ ] **Step 1: Failing tests:** `socket_is_net_down` (`INVALID_SOCKET`, `WSAGetLastError()==10050`, after a real forwarded `WSAStartup`); `getaddrinfo_localhost_is_not_found` (11001, result null); `gethostbyname_is_not_found`; `gethostname_is_localhost`; `gethostname_short_buffer` (Review Focus 2); `winhttp_send_fails_offline_sync` and `winhttp_send_fails_offline_async` (Review Focus 4); `registry_is_empty` (HKLM and HKCU open → 2, query on `HKEY_LOCAL_MACHINE` → 2, close predefined → 0, close `0x1234` → 6); `reg_open_null_out` (Review Focus 3); `hle_rows_by_ordinal_and_name` (roster).
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle socket_ getaddrinfo_ gethost winhttp_send registry_ reg_open hle_rows`. Expect FAIL.
- [ ] **Step 3:** Implement. One counted `tracing` event per refusal kind.
- [ ] **Step 4:** Run the full gate.
- [ ] **Step 5:** Commit `feat: keep the title offline at the first network call`.
