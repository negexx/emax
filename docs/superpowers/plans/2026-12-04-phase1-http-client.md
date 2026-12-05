# Phase 1 libHttpClient, offline (slice N, http client) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bind the title's 38 `libHttpClient.GDK.dll` imports as an offline HLE:
- `HCInitialize` succeeds.
- Calls are real in-memory records whose request getters return what the setters stored.
- `HCHttpCallPerformAsync` returns `E_HC_NO_NETWORK` without touching its `XAsyncBlock`.
- `HCCleanupAsync` returns `E_FAIL` without touching its block.
- Every response getter writes a fixed offline response.

**Architecture:** A new `http_client` family file, `imports/http_client.rs`, owns the DLL stem `libhttpclient.gdk`. A new `http_client` module holds the HLE:
- `http_client.rs` (module root): HRESULT constants, the `HcError` enum, `first_call`, the library state and its lock, the bounded string reader, lifecycle (`HCInitialize`, `HCCleanupAsync`) and trace and settings (`HCSettingsGetTraceLevel`, `HCTraceSetEtwEnabled`, `HCTraceImplMessage`).
- `http_client/call.rs`: the call registry, create, duplicate and close, `HCHttpCallSetTracing`, `HCHttpCallGetRequestUrl`, the request setters and getters, the process-wide defaults, and `HCHttpCallPerformAsync`.
- `http_client/response.rs`: the nine response getters.

State is process-wide behind one `std::sync::Mutex` and lives for the whole process. Entry points are panic-free, not `catch_unwind`-wrapped.

**Tech Stack:** Rust 2024, `std`, `tracing`, `cargo-nextest`. No Win32 calls, no new dependency, no `Cargo.toml` edit.

**Spec:** `docs/superpowers/specs/2026-12-04-phase1-http-client-design.md`. Its "Behaviour" and "HRESULTs and constants" sections are the source of truth for every value below. If this plan and the spec disagree, **stop and report**. Do not pick one.

## Global Constraints

- **Base:** `origin/main` at `3eb94df` (slice H merged).
- **Files you may edit:**
  - new `crates/emax-hle/src/imports/http_client.rs`
  - new `crates/emax-hle/src/http_client.rs`, `crates/emax-hle/src/http_client/call.rs` and `crates/emax-hle/src/http_client/response.rs`
  - new `crates/emax-hle/tests/http_client_offline.rs`
  - `crates/emax-hle/src/imports/mod.rs`, **only** the lines listed under Task 1
  - `crates/emax-hle/src/lib.rs`, **only** one `pub mod http_client;` line, in alphabetical order after `pub mod crt;`
- **Never edit:**
  - `imports/platform.rs` (slice M) and every other family file: `api_core.rs`, `api_crt.rs`, `msvc_runtime.rs`, `ext_ms.rs`, `system.rs`, `console_audio.rs`, and any `bink.rs` (slice V)
  - `crt.rs`, `title.rs`, `offline.rs`, `kernelx.rs`, `kernelx/**`, `audio.rs`, `audio/**`
  - anything under `crates/emax-loader/` (slice F) or `crates/emax-launcher/`, any `Cargo.toml`, `Cargo.lock`, any snapshot file

  Slices F, M and V edit some of these in parallel.
- **DLL key:** `libhttpclient.gdk`, the lowercase stem the binder uses. `dll_matches` strips only a `.dll` suffix, so `.gdk` stays part of the stem. Add `HTTP_CLIENT_DLLS: [&str; 1] = ["libhttpclient.gdk"]` and `fn is_http_client_dll(dll: &str) -> bool` beside `is_console_audio_dll`, inside the `#[cfg(test)] mod tests` of `imports/mod.rs`, where the other predicates live.
- **Rows (exact, 38), all `Rule::Hle`, dll `"libhttpclient.gdk"`**, in this order:
  - **Lifecycle:** `HCCleanupAsync`, `HCInitialize`
  - **Calls:** `HCHttpCallCloseHandle`, `HCHttpCallCreate`, `HCHttpCallDuplicateHandle`, `HCHttpCallGetRequestUrl`, `HCHttpCallPerformAsync`
  - **Request getters:** `HCHttpCallRequestGetHeaderAtIndex`, `HCHttpCallRequestGetNumHeaders`, `HCHttpCallRequestGetRequestBodyBytes`, `HCHttpCallRequestGetRetryAllowed`, `HCHttpCallRequestGetRetryCacheId`, `HCHttpCallRequestGetRetryDelay`, `HCHttpCallRequestGetTimeout`, `HCHttpCallRequestGetTimeoutWindow`, `HCHttpCallRequestGetUrl`
  - **Request setters:** `HCHttpCallRequestSetHeader`, `HCHttpCallRequestSetRequestBodyBytes`, `HCHttpCallRequestSetRequestBodyString`, `HCHttpCallRequestSetRetryAllowed`, `HCHttpCallRequestSetRetryCacheId`, `HCHttpCallRequestSetRetryDelay`, `HCHttpCallRequestSetTimeout`, `HCHttpCallRequestSetTimeoutWindow`, `HCHttpCallRequestSetUrl`
  - **Response getters:** `HCHttpCallResponseGetHeader`, `HCHttpCallResponseGetHeaderAtIndex`, `HCHttpCallResponseGetNetworkErrorCode`, `HCHttpCallResponseGetNumHeaders`, `HCHttpCallResponseGetPlatformNetworkErrorMessage`, `HCHttpCallResponseGetResponseBodyBytes`, `HCHttpCallResponseGetResponseBodyBytesSize`, `HCHttpCallResponseGetResponseString`, `HCHttpCallResponseGetStatusCode`
  - **Trace:** `HCHttpCallSetTracing`, `HCSettingsGetTraceLevel`, `HCTraceImplMessage`, `HCTraceSetEtwEnabled`
- **Signatures (exact).** Every function is `pub unsafe extern "system"`. `c_void` and `c_char` come from `std::ffi`. Each ends in `-> i32` unless another return type is shown.
  - **Lifecycle:**
    - `HCInitialize(args: *mut c_void)`
    - `HCCleanupAsync(async_block: *mut c_void)`
  - **Calls:**
    - `HCHttpCallCreate(call: *mut *mut c_void)`
    - `HCHttpCallDuplicateHandle(call: *mut c_void) -> *mut c_void`
    - `HCHttpCallCloseHandle(call: *mut c_void)`
    - `HCHttpCallPerformAsync(call: *mut c_void, async_block: *mut c_void)`
    - `HCHttpCallGetRequestUrl(call: *mut c_void, url: *mut *const c_char)`
    - `HCHttpCallSetTracing(call: *mut c_void, trace: u8)`
  - **Request setters:**
    - `HCHttpCallRequestSetUrl(call: *mut c_void, method: *const c_char, url: *const c_char)`
    - `HCHttpCallRequestSetHeader(call: *mut c_void, name: *const c_char, value: *const c_char, allow_tracing: u8)`
    - `HCHttpCallRequestSetRequestBodyBytes(call: *mut c_void, bytes: *const u8, size: u32)`
    - `HCHttpCallRequestSetRequestBodyString(call: *mut c_void, body: *const c_char)`
    - `HCHttpCallRequestSetRetryAllowed(call: *mut c_void, allowed: u8)`
    - `HCHttpCallRequestSetRetryCacheId`, `HCHttpCallRequestSetRetryDelay`, `HCHttpCallRequestSetTimeout` and `HCHttpCallRequestSetTimeoutWindow`, each `(call: *mut c_void, value: u32)`
  - **Request getters:**
    - `HCHttpCallRequestGetUrl(call: *mut c_void, method: *mut *const c_char, url: *mut *const c_char)`
    - `HCHttpCallRequestGetRequestBodyBytes(call: *mut c_void, bytes: *mut *const u8, size: *mut u32)`
    - `HCHttpCallRequestGetNumHeaders(call: *mut c_void, count: *mut u32)`
    - `HCHttpCallRequestGetHeaderAtIndex(call: *mut c_void, index: u32, name: *mut *const c_char, value: *mut *const c_char)`
    - `HCHttpCallRequestGetRetryAllowed(call: *mut c_void, allowed: *mut u8)`
    - `HCHttpCallRequestGetRetryCacheId`, `HCHttpCallRequestGetRetryDelay`, `HCHttpCallRequestGetTimeout` and `HCHttpCallRequestGetTimeoutWindow`, each `(call: *mut c_void, value: *mut u32)`
  - **Response getters:**
    - `HCHttpCallResponseGetHeader(call: *mut c_void, name: *const c_char, value: *mut *const c_char)`
    - `HCHttpCallResponseGetHeaderAtIndex(call: *mut c_void, index: u32, name: *mut *const c_char, value: *mut *const c_char)`
    - `HCHttpCallResponseGetNetworkErrorCode(call: *mut c_void, error: *mut i32, platform_error: *mut u32)`
    - `HCHttpCallResponseGetPlatformNetworkErrorMessage(call: *mut c_void, message: *mut *const c_char)`
    - `HCHttpCallResponseGetResponseBodyBytes(call: *mut c_void, buffer_size: usize, buffer: *mut u8, buffer_used: *mut usize)`
    - `HCHttpCallResponseGetResponseBodyBytesSize(call: *mut c_void, size: *mut usize)`
    - `HCHttpCallResponseGetResponseString(call: *mut c_void, response: *mut *const c_char)`
    - `HCHttpCallResponseGetStatusCode(call: *mut c_void, status: *mut u32)`
    - `HCHttpCallResponseGetNumHeaders(call: *mut c_void, count: *mut u32)`
  - **Trace:**
    - `HCSettingsGetTraceLevel(level: *mut u32)`
    - `HCTraceSetEtwEnabled(enabled: u8)`, which returns nothing (`()`)
    - `HCTraceImplMessage(area: *const c_void, level: u32, format: *const c_char)`, which returns nothing (`()`). It has three fixed parameters only. The C function is variadic; on Win64 the caller cleans the stack, so ignoring the trailing arguments is sound. Say so in a comment.
- **Never `bool` in a signature.** C `bool` is taken and written as `u8`. Non-zero means true, and outputs are exactly 0 or 1.
- **HRESULTs** (one `pub(crate) const` each, in `http_client.rs`):
  - `S_OK` = 0
  - `E_FAIL` = `0x8000_4005u32 as i32`
  - `E_INVALIDARG` = `0x8007_0057u32 as i32`
  - `E_OUTOFMEMORY` = `0x8007_000Eu32 as i32`
  - `E_HC_NOT_INITIALISED` = `0x8923_5001u32 as i32`
  - `E_HC_PERFORM_ALREADY_CALLED` = `0x8923_5003u32 as i32`
  - `E_HC_NO_NETWORK` = `0x8923_5006u32 as i32`

  Do not add `E_HC_ALREADY_INITIALISED`.
- **Typed error:** `pub(crate) enum HcError { InvalidArg, NotInitialised, PerformAlreadyCalled, NoNetwork, OutOfMemory, Fail }`, with `fn hresult(self) -> i32`. Entry points compute a `Result<_, HcError>` internally and convert once at the boundary. HRESULT literals appear only in the constants and in `hresult`.
- **Caps:** `STRING_CAP: usize = 64 * 1024` for the method, URL, header name and header value, and `BODY_CAP: usize = 16 * 1024 * 1024` for a body string and body bytes. Both caps count the NUL for strings. A body-bytes `size` above `BODY_CAP` gives `OutOfMemory`. A string with no NUL within its cap gives `InvalidArg`.
- **Defaults:** retry allowed 1, retry delay 2, timeout 30, timeout window 20, retry cache id 0.
- **Offline response:**
  - network error `E_HC_NO_NETWORK` and platform error 0
  - status 0, 0 headers, body size 0
  - message and response string point at one `static EMPTY: &CStr = c"";`
- **No network, no threads, no Win32.** Nothing in `http_client/**` may `use` `windows`, `std::net`, `std::thread` or `crate::offline`, or call any `link!` function.
- **No panics across the boundary.**
  - No `unwrap`, `expect`, indexing that can panic, or `panic!` in non-test code.
  - Every lock uses `.lock().unwrap_or_else(PoisonError::into_inner)`.
  - Every allocation of title-sized data uses `Vec::try_reserve_exact`.
  - Explain this once in the module doc, as `audio.rs` does.
- **Privacy:** a `tracing` event never carries a string the title passed or a pointer value. It carries only the API name, as a `&'static str`, and numbers: a trace level, a count, an HRESULT.
  - `first_call(api)` emits one `tracing::info!(api, "http client: first call")` per API.
  - `first_level(level)` emits one `tracing::info!(level, "http client: first trace level")` per `HCTraceImplMessage` level.
- **Every `unsafe` block** has a `// SAFETY:` comment. `crates/emax-hle/src/lib.rs` already has `#![deny(unsafe_op_in_unsafe_fn)]`. Every `pub unsafe extern "system" fn` has a `# Safety` doc section stating the ABI contract.
- **Commits:** conventional, one per task, ending with the trailer `Co-Authored-By: DeepSeek <noreply@deepseek.com>`. Never push. Never touch `main`.

## Review Focus

1. **No `XAsyncBlock` access.** Perform and cleanup leave a guard-filled block byte-identical. Tasks 2 and 4 pin it.
2. **Round-trip fidelity.** The title's call copy reproduces the source call byte for byte, binary body included, and returned pointers stay readable until close. Task 5 pins it through `lookup`.
3. **No unwritten out-pointer on success.** Every response getter writes every required output, and the strings are non-null and NUL-terminated. Task 4 pins it.
4. **Privacy.** No URL, header or body text reaches `tracing`. Task 5 pins it with a capture.
5. **Shared-file discipline.** The `imports/mod.rs` and `lib.rs` diffs contain only the lines listed in Task 1. Task 1's review checks `git diff --stat` and the hunks.

---

### Task 1: `http_client` family, rows and entry-point skeleton

**Files:**
- Create `crates/emax-hle/src/imports/http_client.rs`.
- Create `crates/emax-hle/src/http_client.rs`, with a module doc, `#![allow(non_snake_case)]` (as `audio.rs` has), `pub mod call; pub mod response;`, the HRESULT constants, `HcError` and `first_call`.
- Create `crates/emax-hle/src/http_client/call.rs` and `crates/emax-hle/src/http_client/response.rs`.
- Modify `crates/emax-hle/src/imports/mod.rs` and `crates/emax-hle/src/lib.rs`.

**Allowed `imports/mod.rs` edits (nothing else):**
- the module doc's family list: add `` `http_client` `` after `` `console_audio` ``
- `mod http_client;` in the alphabetical `mod` list
- `static FAMILIES: [&RuleTable; 8]`, with `&http_client::ROWS` appended after `&console_audio::ROWS`
- in `mod tests`:
  - `HTTP_CLIENT_DLLS` and `is_http_client_dll`, with doc comments in the style of the console-audio pair
  - in `families()`: `[Family; 8]`, `&& !is_http_client_dll(dll)` in the `platform` closure, and `("http_client", &http_client::ROWS, is_http_client_dll)` appended
  - in `family_ownership_gives_each_dll_exactly_one_family`: three samples, `("libhttpclient.gdk", Some("http_client"))`, `("libHttpClient.GDK.dll", Some("http_client"))` and `("LIBHTTPCLIENT.GDK.DLL", Some("http_client"))`
  - a new test, `http_client_family_owns_its_dlls`, copied in shape from `console_audio_family_owns_its_dlls`

Before editing, check that `FAMILIES` at your base has length 7 and that `families()` returns `[Family; 7]`. If either is not 7 (for example, slice V merged first), **stop and report**. Do not rebase or guess the new length.

**Placement:** the 38 entry points live in these modules:
- `http_client.rs`: `HCInitialize`, `HCCleanupAsync`, `HCSettingsGetTraceLevel`, `HCTraceSetEtwEnabled`, `HCTraceImplMessage`
- `response.rs`: the nine `HCHttpCallResponse*`
- `call.rs`: the other 24

In this task every entry point has its final signature and a stub body:
- it calls `first_call("<name>")`;
- an `i32` function returns `E_FAIL`;
- `HCHttpCallDuplicateHandle` returns null;
- a void function returns.

Tasks 2–4 replace the stubs.

- [ ] **Step 1: Failing tests.**
  - In `imports/http_client.rs`'s `mod tests`:
    - `http_client_rows_are_hle`: a 38-entry `(dll, name, address)` table. `ROWS.0.len() == 38`, and each entry resolves through `lookup` as `RuleKind::Hle` with `Rule::Hle(address)` under `"libhttpclient.gdk"`, `"libHttpClient.GDK.dll"` and `"LIBHTTPCLIENT.GDK.DLL"`.
    - `http_client_unlisted_still_trap`: `lookup` returns `None` for `HCHttpCallRequestSetSSLValidation`, for `ImportKey::Ordinal(1)` and for `VirtualAlloc`, each under `libhttpclient.gdk`.
  - `http_client_family_owns_its_dlls` and the three new ownership samples in `imports/mod.rs`.
  - In `http_client.rs`'s `mod tests`, `http_client_entry_points_match_their_abis`: coerce each of the 38 functions to its exact `unsafe extern "system" fn(...)` type, as `audio.rs`'s `audio_entry_points_match_their_platform_abis` does.
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle http_client family_ownership`. Expect a FAIL: a compile error before the rows exist counts as red. Record the output.
- [ ] **Step 3:** Implement the rows, the module skeleton and the `mod.rs` and `lib.rs` lines.
- [ ] **Step 4:** Run `cargo nextest run -p emax-hle`. Expect a PASS, including `no_two_rows_share_a_dll_and_key_pair`, `no_name_maps_to_two_different_hle_addresses`, `core_contract_no_system_dll_row_reaches_a_memory_mutation` and both `family_ownership_*`. Then run `git diff --stat` and check that only the allowed files appear.
- [ ] **Step 5:** Commit `feat: bind libHttpClient imports through an http_client family`.

### Task 2: Library state, bounded reader, lifecycle and trace

**Files:** Modify `crates/emax-hle/src/http_client.rs`.

**Produces:**
- `struct Library { initialised: bool, defaults: Defaults, calls: HashMap<usize, Box<Call>> }` behind `static LIBRARY: Mutex<Option<Library>>`, with `fn lock() -> MutexGuard<…>`, which recovers from poisoning.
  - `Defaults { retry_allowed: bool, retry_delay: u32, timeout: u32, timeout_window: u32 }`, initialised to the Global Constraints defaults.
  - `Call` is declared in `call.rs` as `pub(crate) struct Call` and is filled in Task 3. In this task it may be an empty struct.
  - The `Option` exists only so the `static` can be `const`-initialised. Create the `Library` on first lock.
- `pub(crate) unsafe fn read_c_string(ptr: *const c_char, cap: usize) -> Result<Vec<u8>, HcError>`:
  - null gives `InvalidArg`;
  - otherwise it reads byte by byte up to `cap` bytes and returns the bytes **including** the NUL;
  - no NUL within `cap` bytes gives `InvalidArg`;
  - it reserves with `try_reserve_exact`, and a failure gives `OutOfMemory`.
- `HCInitialize`: sets `initialised = true` and returns `S_OK`, every time.
- `HCCleanupAsync`:
  - a null block gives `E_INVALIDARG`;
  - not initialised gives `E_HC_NOT_INITIALISED`;
  - otherwise it sets `initialised = false` and returns `E_FAIL`.

  It never touches the block. It keeps `calls` and `defaults`.
- `HCSettingsGetTraceLevel`: null gives `E_INVALIDARG`; otherwise it writes 0 and returns `S_OK`.
- `HCTraceSetEtwEnabled`: `first_call` only.
- `HCTraceImplMessage`: `first_call` plus `first_level(level)`. It never dereferences `area` or `format`.

- [ ] **Step 1: Failing tests** (in `http_client.rs`'s `mod tests`). nextest runs every test in its own process, so each test starts with fresh process-wide state. Still, write each test so it holds when run alone.
  - `read_c_string_accepts_a_string_that_fits`: with cap 8, `b"abcdefg\0"` gives 8 bytes ending in 0.
  - `read_c_string_rejects_a_missing_nul_within_cap`: with cap 8, a 16-byte buffer of `b'x'` gives `Err(HcError::InvalidArg)`.
  - `read_c_string_rejects_null`.
  - `hc_error_maps_to_documented_hresults`: all six variants, compared with the Global Constraints values.
  - `initialize_twice_succeeds`.
  - `cleanup_rejects_a_null_block`: after `HCInitialize`.
  - `cleanup_before_initialize_is_not_initialised`.
  - `cleanup_fails_without_touching_its_block`: a 0x38-byte `[0xA5u8; 0x38]` block gives `E_FAIL`, and the block is still all `0xA5`. A second cleanup gives `E_HC_NOT_INITIALISED`, and `HCInitialize` then gives `S_OK`.
  - `trace_level_is_off`: pre-fill with 7 and expect 0. A null pointer gives `E_INVALIDARG`.
  - `trace_message_never_reads_its_format`: `HCTraceImplMessage(1 as *const c_void, 5, 1 as *const c_char)` returns. A dangling pointer would crash if read.
  - `etw_toggle_returns`: `HCTraceSetEtwEnabled(1)` and `(0)`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle read_c_string hc_error initialize_ cleanup_ trace_ etw_`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit `feat: initialise and clean up libHttpClient as an offline library`.

### Task 3: Call records, request setters and getters, defaults

**Files:** Modify `crates/emax-hle/src/http_client/call.rs`.

**Produces:**
- `pub(crate) struct Call` with these fields:
  - `refs: u32`
  - `performed: bool`
  - `method: Vec<u8>` and `url: Vec<u8>`, each NUL-terminated, empty meaning `vec![0]`
  - `headers: Vec<(Vec<u8>, Vec<u8>)>`, each NUL-terminated
  - `body: Vec<u8>`, raw bytes with no NUL
  - `retry_allowed: bool`, `retry_cache_id: u32`, `retry_delay: u32`, `timeout: u32`, `timeout_window: u32`, `tracing: bool`
- Registry helpers that look a handle up as `handle as usize` in `Library::calls`. They never dereference the handle.
- The handle is the address of the `Box<Call>`'s heap allocation: `std::ptr::from_ref(&*boxed) as usize`. The `Box` never moves its contents, so pointers into its `Vec`s stay valid while the record lives and the field is not reassigned.

Behaviour, exactly as the spec's "Calls", "Request setters" and "Request getters":
- `Create`: a null out-pointer gives `E_INVALIDARG`, and not initialised gives `E_HC_NOT_INITIALISED`. Otherwise it creates a record with `refs = 1`, the four defaults copied and cache id 0, and writes the handle.
- `Duplicate`: increments `refs` and returns the handle. An unknown handle gives null.
- `Close`: decrements `refs`, removes the record at 0, and returns `S_OK`. An unknown handle gives `E_INVALIDARG`.
- `SetTracing`: stores the flag.
- `GetRequestUrl`: writes `url.as_ptr()`.
- **Setters, checked in this order:**
  1. An unknown call gives `E_INVALIDARG`, except the four `_In_opt_` setters with a null call, which set the default and need `initialised`, or give `E_HC_NOT_INITIALISED`.
  2. Required pointers: a null one gives `E_INVALIDARG`.
  3. `performed` gives `E_HC_PERFORM_ALREADY_CALLED`.
  4. Read and copy the title data. A failure returns its error and stores nothing.
  5. Store.
- **Header replace:** compare names without the NUL, ignoring ASCII case (`eq_ignore_ascii_case`). On a match, replace the value in place. Otherwise push.
- **`SetRequestBodyString`:** stores the bytes before the NUL.
- **Getters:** any null out-pointer gives `E_INVALIDARG` before anything is written.
  - The `_In_opt_` getters with a null call read the defaults, and need `initialised`.
  - `GetRequestBodyBytes` writes `(null, 0)` for an empty body, and otherwise `(body.as_ptr(), body.len() as u32)`.
  - `GetHeaderAtIndex` with `index >= len` gives `E_INVALIDARG`, and nothing is written.

`HCHttpCallPerformAsync` stays a stub until Task 4. Do not implement it here.

- [ ] **Step 1: Failing tests** (in `call.rs`'s `mod tests`; each calls `HCInitialize` first unless it tests the uninitialised path).
  - `create_before_initialize_is_not_initialised`.
  - `create_rejects_a_null_out_pointer`.
  - `duplicate_returns_the_same_handle_and_close_frees_on_last`: create, then duplicate (the same value), close gives `S_OK`, `GetTimeout` still gives `S_OK`, close gives `S_OK`, `GetTimeout` gives `E_INVALIDARG`, and close gives `E_INVALIDARG`.
  - `unknown_handle_is_invalid_everywhere`: for a fabricated non-null handle `0x1000 as *mut c_void`, every call-taking entry point in `call.rs` gives `E_INVALIDARG`, the four `_In_opt_` ones included, and `Duplicate` gives null. Only a *null* handle selects the defaults. Use valid out-pointers. `PerformAsync` is still a stub here; it is covered in Task 4.
  - `url_round_trips`: set `"POST"` and `"https://example.invalid/a"`. `GetUrl` gives the identical bytes through `CStr::from_ptr`, and so does `GetRequestUrl`.
  - `unset_url_reads_as_empty_strings`.
  - `headers_append_and_replace_ignoring_case`: set `A: 1`, `B: 2`, `a: 3`. The count is 2, index 0 is `A`/`3`, index 1 is `B`/`2`, and index 2 gives `E_INVALIDARG` with the out-pointers unchanged (pre-filled with `1 as *const c_char`).
  - `body_bytes_round_trip_with_an_interior_zero`: `[1, 0, 2]`.
  - `body_bytes_null_with_zero_size_is_empty`, then `body_bytes_null_with_size_is_invalid`.
  - `body_string_null_is_invalid`, then `body_string_round_trips_without_its_nul`: `"{}"` gives size 2.
  - `bool_arguments_accept_any_non_zero_byte`: `SetRetryAllowed(call, 2)` gives `GetRetryAllowed == 1`, and `SetRetryAllowed(call, 0)` gives 0.
  - `numeric_settings_round_trip_including_zero`: cache id, delay, timeout and window set to 0 read back 0, and set to 7 read back 7.
  - `defaults_are_documented_values`: null-call getters give 1, 2, 30 and 20. A fresh call reads the same, with cache id 0.
  - `null_call_setters_change_defaults_for_later_calls_only`.
  - `retry_cache_id_requires_a_call`: both get and set with a null call give `E_INVALIDARG`.
  - `null_out_pointers_are_invalid`: every request getter.
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle -E 'test(/http_client::call::/)'`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit `feat: keep libHttpClient calls as in-memory request records`.

### Task 4: Perform offline and the fixed response

**Files:** Modify `crates/emax-hle/src/http_client/call.rs` (Perform only) and `crates/emax-hle/src/http_client/response.rs`.

**Produces:**
- `HCHttpCallPerformAsync`, checked in this order:
  1. An unknown call or a null block gives `E_INVALIDARG`.
  2. Not initialised gives `E_HC_NOT_INITIALISED`.
  3. `performed` gives `E_HC_PERFORM_ALREADY_CALLED`.
  4. Otherwise it sets `performed = true` and returns `E_HC_NO_NETWORK`.

  It never reads or writes the block.
- The nine response getters, exactly as the spec's "Response getters". Each checks the call first: an unknown call gives `E_INVALIDARG`. Then it checks the required out-pointers: a null one gives `E_INVALIDARG`, and nothing is written.
  - **Required out-pointers:**
    - `error` and `platform_error`
    - `message`, `response` and `status`
    - both `count` pointers
    - `size` for `GetResponseBodyBytesSize`
    - `value` for `GetHeader`, plus `name`, its input
    - `name` and `value` for `GetHeaderAtIndex`
  - **Never required:** `GetResponseBodyBytes`'s `buffer` and `buffer_used`.
  - `GetHeaderAtIndex` writes null to both outputs and then returns `E_INVALIDARG`. It is the one getter that writes on failure, as the spec says.

- [ ] **Step 1: Failing tests.**
  - `perform_returns_no_network_without_touching_its_block` (Review Focus 1): a `[0xA5u8; 0x38]` block.
  - `perform_twice_is_already_called`.
  - `setters_after_perform_are_rejected_and_change_nothing`: every setter, then every getter, reads the pre-perform values.
  - `perform_rejects_a_null_block_and_an_unknown_call`.
  - `perform_after_cleanup_is_not_initialised`.
  - `response_is_the_fixed_offline_response`, run on a fresh call and again after perform:
    - error and platform error: pre-fill with `-1` and `u32::MAX`, expect `E_HC_NO_NETWORK` and 0;
    - status, both counts and size: pre-fill with `u32::MAX`, expect 0;
    - message and response: non-null and `CStr::from_ptr(p).to_bytes().is_empty()`;
    - `GetHeader(call, c"x", &v)` gives `S_OK` with `v` null;
    - `GetHeaderAtIndex(call, 0, …)` gives `E_INVALIDARG` with both outputs null;
    - `GetResponseBodyBytes(call, 0, null, &used)` gives `S_OK` with `used == 0`;
    - `GetResponseBodyBytes(call, 4, buf, null)` gives `S_OK` with a guard-filled `buf` unchanged.
  - `response_getters_reject_an_unknown_call`: all nine response getters with `0x1000 as *mut c_void` give `E_INVALIDARG`.
  - `response_getters_reject_null_required_outputs`: `GetResponseString(call, null)` gives `E_INVALIDARG`, the title's own null-out-pointer site, and so does every other required output.
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle perform_ setters_after_perform response_`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit `feat: fail libHttpClient performs offline with a fixed response`.

### Task 5: Title-order replay through the import table, and privacy

**Files:** Create `crates/emax-hle/tests/http_client_offline.rs`.

Every entry point is resolved with `emax_hle::imports::lookup("libHttpClient.GDK.dll", ImportKey::Name(..))` and called through its `Rule::Hle` address, transmuted to the exact `unsafe extern "system" fn` type, as `tests/console_audio_bringup.rs` does. Never call the Rust function directly.

- [ ] **Step 1: Failing tests** (they fail before Task 4 merges, or if a row is wrong; when run after Tasks 1–4 they should pass at once, so record red by temporarily pointing one lookup at a wrong name, then revert. Say so in the task report.)
  - `http_client_offline_replays_the_services_call_lifecycle`:
    1. `HCInitialize(null)` gives `S_OK`.
    2. `HCTraceSetEtwEnabled(1)`, then `HCSettingsGetTraceLevel` gives 0.
    3. Create the source call.
    4. Set the URL `"GET"` / `"https://example.invalid/profile?id=MARKER"`.
    5. Set headers `x-a: MARKER`, `x-b: 2` and `X-A: 3`.
    6. Set body bytes `[0x4D, 0, 0x52]`, retry allowed 0, cache id 0, delay 0, timeout 0, window 0, and tracing 1.
    7. Run **the title's copy order** into a second call: Create; GetUrl→SetUrl; GetRetryAllowed→SetRetryAllowed; GetRetryCacheId→SetRetryCacheId; GetRetryDelay→SetRetryDelay; GetTimeout→SetTimeout; GetTimeoutWindow→SetTimeoutWindow; GetNumHeaders, then for each index GetHeaderAtIndex→SetHeader(…, 0); GetRequestBodyBytes→SetRequestBodyBytes. Every result is `S_OK`.
    8. Compare every getter on both calls byte for byte (Review Focus 2).
    9. Close the source call, `DuplicateHandle` the copy, then close the copy twice; each result is `S_OK`.
    10. Create a third call, set its URL, and Perform with a guard block. The result is `E_HC_NO_NETWORK`, and the block is unchanged.
    11. `GetNetworkErrorCode` gives `E_HC_NO_NETWORK`.
    12. Close it.
    13. `HCCleanupAsync` with a guard block gives `E_FAIL`, and the block is unchanged.
  - `http_client_offline_never_logs_title_strings` (Review Focus 4):
    - Install a test-local `tracing::Subscriber` with `tracing::subscriber::with_default`, and run the replay above inside it.
    - The subscriber's `event` method records every field with a `tracing::field::Visit` that appends `record_debug` output to a shared `Mutex<String>`.
    - `enabled` returns `true`, `new_span` returns `span::Id::from_u64(1)`, and the other methods do nothing.
    - Assert that the captured text is non-empty and does not contain `MARKER`, `example.invalid` or `profile`.
    - This uses only the `tracing` crate, already a dependency. No new dev-dependency.
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle --test http_client_offline`. Record red as described, then green.
- [ ] **Step 3:** Run the full gate (prompt "Gate").
- [ ] **Step 4, optional:** Mutation pass on the new code. Run `cargo mutants -p emax-hle --file 'crates/emax-hle/src/http_client*' --file 'crates/emax-hle/src/http_client/**' -j 2 --timeout 300`. If it would take longer than 45 minutes (check the "found N mutants" line, and abort if N > 400), stop it and say so. Triage each survivor as a test gap (add a test), an equivalent mutant (say why) or out of scope. Do not edit `.cargo/mutants.toml`.
- [ ] **Step 5:** Commit `test: replay the services call lifecycle through the libHttpClient rows`.
