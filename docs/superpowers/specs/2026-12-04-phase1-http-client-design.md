# Phase 1 libHttpClient, offline (slice N, http client) — design

**Date** 2026-12-04 · **Plan** [2026-12-04-phase1-http-client.md](../plans/2026-12-04-phase1-http-client.md) · **Runs alongside** [slice F, file I/O](2026-12-04-phase1-file-io-design.md), [slice M, xmem](2026-12-04-phase1-xmem-design.md) and slice V (Bink, designed in parallel), on `origin/main` at `3eb94df` (slice H merged, #38)

## Intent

The census on `origin/main` (`3eb94df`) shows 38 trapping imports from `libHttpClient.GDK.dll`, all in the launcher's `other` census bucket. The title's statically linked Xbox services library calls them: it starts libHttpClient during its own initialisation, builds HTTP calls, performs them and reads their responses. The owner decided on 2026-12-04 that the title runs **offline by default** (slice S). It must never reach its online services from the PC, and it should take its normal "no network" path, as a console does without a connection. The owner also decided that these 38 imports become **HLE in `emax-hle`**, in a new import family. The shipped DLL is not loaded. Loading a title's own DLLs is a later slice.

The HLE is a small in-memory libHttpClient:
- `HCInitialize` succeeds.
- Calls can be created, filled, read back, duplicated and closed.
- `HCHttpCallPerformAsync` fails at once with `E_HC_NO_NETWORK`, so no request ever leaves the process and the title's `XAsyncBlock` is never touched.
- `HCCleanupAsync` fails at once, so the title completes its own cleanup operation without waiting on libHttpClient.

## Status

**Approved by the owner on 2026-12-04**, including the owner calls listed under open items. Every behaviour below is derived from the title's call sites, from `tools/research/audio_callsites.py --dlls libhttpclient.gdk` (38 imports, 72 sites), plus a local caller pass over the three functions that decide the design. API signatures and HRESULT values are confirmed from libHttpClient's public MIT headers.

## Inputs

- **Call-site facts.** These come from the shareable `target/research/libhttpclient.gdk/audio-callsites.summary.txt` and the owner's local disassembly windows. No instruction bytes, addresses or title code are committed. This spec records only derived facts:
  - argument shapes and constants
  - which results are tested and how
  - which out-parameters are read back
  - what the title does on failure
- **libHttpClient public headers** (github.com/microsoft/libHttpClient, MIT), read on 2026-12-04:
  - `Include/httpClient/httpClient.h`: lifecycle, call, request-setter and response-getter signatures, and documented return values.
  - `Include/httpClient/httpProvider.h`: the request getters. `RetryAllowed`, `RetryDelay`, `Timeout` and `TimeoutWindow` take `_In_opt_` call handles, where null means the process-wide default. The defaults are retry allowed `true`, retry delay 2 s, timeout 30 s, timeout window 20 s and retry cache id 0.
  - `Include/httpClient/trace.h`: `HCSettingsGetTraceLevel(HCTraceLevel*)`; `HCTraceSetEtwEnabled(bool)`, which returns `void`; and `HCTraceImplMessage(area, level, format, ...)`, which is variadic and returns `void`. `HCTraceLevel` is a `uint32_t` enum: Off 0, Error 1, Warning 2, Important 3, Information 4, Verbose 5.
  - `Include/httpClient/pal.h`: the `E_HC_*` codes.
  - No libHttpClient code is copied, ported or paraphrased. Only signatures, documented defaults and error numbers are used.
- **Slice S spec.** It sets the offline principle. It also said libHttpClient would be loaded as a title DLL in A4 and inherit offline WinHTTP. The owner's 2026-12-04 decision replaces that for this title: libHttpClient is HLE, and the DLL is not loaded.
- `crates/emax-hle/src/imports/mod.rs`: `FAMILIES`, `families()`, the `family_ownership_*` tests and the `platform` predicate. Today `libhttpclient.gdk` falls to `platform`, because it is not an API set, not the MSVC runtime, not a system DLL and not console audio.

## HRESULTs and constants (confirmed from the public headers)

| Name | Value |
|---|---|
| `S_OK` | `0` |
| `E_FAIL` | `0x80004005` |
| `E_INVALIDARG` | `0x80070057` |
| `E_OUTOFMEMORY` | `0x8007000E` |
| `E_HC_NOT_INITIALISED` | `0x89235001` |
| `E_HC_PERFORM_ALREADY_CALLED` | `0x89235003` |
| `E_HC_NO_NETWORK` | `0x89235006` |

`E_HC_ALREADY_INITIALISED` (`0x89235004`) exists but is not used. See Decisions.

## What the title does (derived)

**Start-up.** The title's Xbox services initialiser calls `HCInitialize(NULL)`. If the result is negative, the initialiser returns that HRESULT at once, and the services library stays uninitialised. The title's own caller **ignores the initialiser's result** and marks services as initialised either way. So a failing `HCInitialize` would not stop the title at once. It would leave every later services call working on an uninitialised library. That makes the "no network" path depend on how each of those calls handles that state, which the call sites do not establish. On a console without a network, `HCInitialize` succeeds.

**Trace plumbing.**
- `HCTraceSetEtwEnabled(1)` is called once, and nothing reads a result.
- `HCSettingsGetTraceLevel(&level)` runs with `level` pre-zeroed and its result unchecked. The title compares `level` with each sink's threshold and forwards a message only when `level` is at least the threshold. A level of 0 (Off) forwards nothing.
- `HCTraceImplMessage(area, level, format, ...)` is called from 5 sites with levels 1 and 5. Nothing reads a result. One of these sites reports a failed `HCCleanupAsync`.

**Building a call.** The services library's call initialiser runs `HCHttpCallCreate(&call)`, then `HCHttpCallRequestSetUrl(call, method, url)`. It tests both results with `js` and returns the failure HRESULT, without `int3`. Other setters follow: headers, body bytes, body string, retry allowed, cache id, delay, timeout, timeout window and tracing. Most are tail calls, and their results go back to services code that the window does not show.
- `SetRequestBodyString` is reached once with a null string.
- `SetRequestBodyBytes` is reached once with a null pointer and size 0.
- `SetRetryAllowed`, `SetRetryCacheId`, `SetRetryDelay`, `SetTimeout` and `SetTimeoutWindow` are each reached once with a value of 0 or false.

**Copying a call.** One services function rebuilds a call from an existing one. It does Create, then each pair GetUrl→SetUrl, GetRetryAllowed→SetRetryAllowed, GetRetryCacheId→SetRetryCacheId, GetRetryDelay→SetRetryDelay, GetTimeout→SetTimeout and GetTimeoutWindow→SetTimeoutWindow. Then it calls GetNumHeaders and, while the index is below the count, GetHeaderAtIndex→SetHeader. Then GetRequestBodyBytes→SetRequestBodyBytes. Then CloseHandle on one handle and DuplicateHandle on the other. Every get and set result is tested with `js`, and a failure abandons the copy and returns the HRESULT. **The request getters must return exactly what the setters stored**, with string pointers that stay readable until the next set or the final close.

**Performing.** `HCHttpCallPerformAsync(call, &block)` is called from one site. The block is a member of the services call object. If the result is negative:
- the services code marks its call object failed (state 3);
- it returns the HRESULT;
- its only caller then passes that HRESULT to the call's completion callback synchronously.

So **a synchronous failure is a handled path that needs no `XAsyncBlock` work.** On success, the services code registers the call as pending and waits for the async completion. Nothing in the HLE could deliver that completion, because XAsync lives in XGameRuntime, which the title reaches at run time and which is a logging stub until A4.

**Reading a response.** One services function calls `ResponseGetNetworkErrorCode(call, &hr, &platform)`, tests the result with `js`, and then reads status, headers and body. Other reads:
- `ResponseGetStatusCode` (result unchecked; the `u32` is read)
- `ResponseGetNumHeaders`
- `ResponseGetHeaderAtIndex` (both string pointers read back)
- `ResponseGetHeader` (value pointer read back)
- `ResponseGetResponseBodyBytesSize` (`js`, then a size compare)
- `ResponseGetResponseBodyBytes` with a null `bufferUsed`
- `ResponseGetResponseString`, reached once with a null out-pointer
- `ResponseGetPlatformNetworkErrorMessage` and `GetRequestUrl`, both tail calls

Every pointer the title reads back is dereferenced as a C string. **No response getter may leave an out-pointer unwritten on success, or hand back a dangling or non-terminated string.**

**Closing.** The services call object's destructor calls `HCHttpCallCloseHandle(call)` only when its handle is non-null, and ignores the result. The call copy closes one handle and duplicates another, and ignores both results.

**Cleanup.** The services cleanup step runs as a callback through a function pointer, not as a direct call. It allocates a 0x48-byte context holding an `XAsyncBlock`, with queue, context and callback filled in, and calls `HCCleanupAsync(&block)`, testing the result with `jns`.
- **On a negative result**, it traces the failure through `HCTraceImplMessage` (level 1) and completes the outer services operation with that HRESULT. It completes it through the title's own runtime-resolved XAsync thunk, not through libHttpClient.
- **On success**, it returns and relies on libHttpClient to call the block's callback later.

So **a synchronous failure lets the title finish its own cleanup operation, and a success that never completes the block would leave that operation pending forever.** The failure path leaks the 0x48-byte context and one duplicated queue handle. That happens once per process, at shutdown.

## Behaviour (38 rows)

**Handles.** An `HCCallHandle` is the address of an emax-owned, boxed call record, registered in a process-wide registry. Every entry point that takes a call looks the address up first:
- A null or unknown handle gives `E_INVALIDARG`, and `DuplicateHandle` gives null.
- The record is never dereferenced through the raw title value.
- Duplicate increments the record's reference count and returns the same handle.
- Close decrements the count and frees the record at zero.

**Strings and blobs.** A title string is read up to its NUL, within a cap.
- The cap is 64 KiB for the method, URL, header names and header values, and 16 MiB for a body string.
- A string with no NUL within its cap gives `E_INVALIDARG`.
- Body bytes copy exactly `size` bytes. A size over 16 MiB gives `E_OUTOFMEMORY`.
- Every copy uses `try_reserve`, so a failed allocation gives `E_OUTOFMEMORY` and never aborts.
- Stored strings keep their NUL, so a getter returns a pointer into the record that stays valid until the next set of that field or the final close.

**Booleans.** C `bool` arguments are taken as `u8`, and any non-zero value is true. `bool*` outputs are written as `u8` 0 or 1. Rust `bool` never appears in an entry point's signature, because a title byte other than 0 or 1 would be undefined behaviour.

**Lifecycle.**
- `HCInitialize(args) -> HRESULT`: marks the library initialised and returns `S_OK`. `args` is never read. A second call while initialised also returns `S_OK` and changes nothing (see Decisions).
- `HCCleanupAsync(XAsyncBlock*) -> HRESULT`:
  - a null block gives `E_INVALIDARG`;
  - before `HCInitialize`, it gives `E_HC_NOT_INITIALISED`;
  - otherwise it marks the library uninitialised and returns `E_FAIL`.

  The block is never read or written. Live call records stay valid until they are closed, and a later `HCInitialize` succeeds again.

**Calls.**
- `HCHttpCallCreate(HCCallHandle*) -> HRESULT`:
  - a null out-pointer gives `E_INVALIDARG`;
  - before `HCInitialize`, it gives `E_HC_NOT_INITIALISED`;
  - otherwise it writes a new handle with reference count 1, copies the four process-wide defaults (retry allowed, retry delay, timeout, timeout window) into the record, sets retry cache id 0, and returns `S_OK`.
- `HCHttpCallDuplicateHandle(call) -> HCCallHandle`: increments the reference count and returns the same handle. An unknown handle gives null.
- `HCHttpCallCloseHandle(call) -> HRESULT`: decrements the reference count, frees the record at zero, and returns `S_OK`. An unknown handle gives `E_INVALIDARG`.
- `HCHttpCallPerformAsync(call, XAsyncBlock*) -> HRESULT`:
  - an unknown call or a null block gives `E_INVALIDARG`;
  - if the library is not initialised, it gives `E_HC_NOT_INITIALISED`;
  - a second perform gives `E_HC_PERFORM_ALREADY_CALLED`;
  - otherwise it marks the call performed and returns `E_HC_NO_NETWORK`.

  The block is never read or written. No socket, WinHTTP handle, DNS lookup or thread is created.
- `HCHttpCallGetRequestUrl(call, const char**) -> HRESULT`: writes the stored URL, or an empty string if none is set. A null out-pointer gives `E_INVALIDARG`.
- `HCHttpCallSetTracing(call, bool) -> HRESULT`: stores the flag and returns `S_OK`. Nothing reads it.

**Request setters (`-> HRESULT`).**
- **Common rules:**
  - An unknown call gives `E_INVALIDARG`.
  - A call that has been performed gives `E_HC_PERFORM_ALREADY_CALLED`, and nothing is stored.
  - Success stores the value and returns `S_OK`.
- `SetUrl(call, method, url)`: both strings are required.
- `SetHeader(call, name, value, allowTracing)`: name and value are required. A name equal to an existing one, ignoring ASCII case, replaces that header's value and keeps its index. A new name is appended. `allowTracing` is accepted and ignored.
- `SetRequestBodyBytes(call, bytes, size)`: `(null, 0)` stores an empty body. A null pointer with a non-zero size gives `E_INVALIDARG`.
- `SetRequestBodyString(call, string)`: a null string gives `E_INVALIDARG`. The stored body is the string's bytes without the NUL, the same body that `GetRequestBodyBytes` returns.
- `SetRetryCacheId(call, id)`: the call is required. Any value is stored, 0 included.
- `SetRetryAllowed`, `SetRetryDelay`, `SetTimeout`, `SetTimeoutWindow`: a null call sets the process-wide default that later creates copy. That requires the library to be initialised, and otherwise gives `E_HC_NOT_INITIALISED`. Values are stored as given and are not clamped.

**Request getters (`-> HRESULT`).**
- **Common rules:**
  - An unknown call gives `E_INVALIDARG`.
  - Any null out-pointer gives `E_INVALIDARG`, and nothing is written.
  - Success returns `S_OK`. Getters work before and after perform.
- `GetUrl(call, &method, &url)`: the stored strings, or empty strings if unset.
- `GetRequestBodyBytes(call, &bytes, &size)`: the stored body, or null and 0 if empty.
- `GetNumHeaders(call, &n)`: the header count.
- `GetHeaderAtIndex(call, i, &name, &value)`: an index at or past the count gives `E_INVALIDARG`.
- `GetRetryCacheId(call, &id)`: the call is required.
- `GetRetryAllowed`, `GetRetryDelay`, `GetTimeout`, `GetTimeoutWindow`: a null call reads the process-wide default.

**Response getters (`-> HRESULT`), the offline response.**
- **Common rules:**
  - An unknown call gives `E_INVALIDARG`.
  - A null required out-pointer gives `E_INVALIDARG`, and nothing is written.
  - Every call has the same fixed response, whether or not it was performed, so a getter can never expose a half-built state.
- `GetNetworkErrorCode(call, &hr, &platform)`: `E_HC_NO_NETWORK` and 0.
- `GetPlatformNetworkErrorMessage(call, &msg)`: a static empty string.
- `GetStatusCode(call, &code)`: 0.
- `GetNumHeaders(call, &n)`: 0.
- `GetHeaderAtIndex(call, i, &name, &value)`: writes null to both outputs and returns `E_INVALIDARG`, because there are no headers.
- `GetHeader(call, name, &value)`: a null `name` gives `E_INVALIDARG`. Otherwise it writes null to `value` and returns `S_OK`; the documented result for a header that does not exist is a null value.
- `GetResponseBodyBytesSize(call, &size)`: 0.
- `GetResponseBodyBytes(call, bufferSize, buffer, bufferUsed)`: `buffer` may be null and is never written. If `bufferUsed` is non-null, 0 is written to it.
- `GetResponseString(call, &s)`: a static empty string.

**Trace and settings.**
- `HCSettingsGetTraceLevel(HCTraceLevel*) -> HRESULT`: writes 0 (Off) and returns `S_OK`. A null pointer gives `E_INVALIDARG`.
- `HCTraceSetEtwEnabled(bool)`: returns `void` and does nothing.
- `HCTraceImplMessage(area, level, format, ...)`: returns `void`. It is declared with its three fixed parameters only. Win64 variadic calls are caller-cleaned, and the callee may ignore the trailing arguments. It never reads `area`, `format` or the varargs: the format arguments can carry URLs, headers or account data. It counts one event per first level value.

## Goals

1. **An `http_client` family.** All 38 rows bind as `Rule::Hle`. They sit in a new family file, `imports/http_client.rs`, which owns the DLL stem `libhttpclient.gdk`. In `imports/mod.rs`, `FAMILIES` and `families()` gain one entry each, and `platform` excludes the DLL. `libHttpClient.GDK.dll`, `LIBHTTPCLIENT.GDK.DLL` and `libhttpclient.gdk` all resolve to the new family.
2. **Fresh HLE code.** It lives in a new `crates/emax-hle/src/http_client.rs` module root with `http_client/call.rs` and `http_client/response.rs`. It is declared in `lib.rs` and written fresh from this spec.
3. **Offline by construction.** No entry point opens a socket, a WinHTTP handle or a DNS lookup, or creates a thread. `HCHttpCallPerformAsync` returns `E_HC_NO_NETWORK` and never reads or writes its `XAsyncBlock`, and `HCCleanupAsync` never reads or writes its block.
4. **Request round-trip.** Every request getter returns exactly what its setter stored, so the title's call copy reproduces the source call.
5. **Fixed offline response.** Every response getter writes a defined value to each required out-pointer: zero, null or a static empty string, plus `E_HC_NO_NETWORK` for the network error.
6. **Safe boundary.** Every entry point is `unsafe extern "system"`, with no panic or unwind across it. The entry points are panic-free, with no `unwrap`/`expect`, poison-recovering locks and `try_reserve` copies, the way `audio.rs` is. Title pointers are null-checked, and handles are validated through the registry.
7. **Typed errors inside.** A `HcError` enum (`InvalidArg`, `NotInitialised`, `PerformAlreadyCalled`, `NoNetwork`, `OutOfMemory`, `Fail`) is mapped to an HRESULT in one function. No other place spells an HRESULT literal.
8. **Private events.** One counted `tracing` event per first call of each API, and per first `HCTraceImplMessage` level. Events carry the fixed text, the API name and numbers only, never a URL, method, header, body, trace format or string the title passed.

## Non-goals

- Real HTTP, an online mode, a switch to enable one, or WebSockets.
- Completing any `XAsyncBlock`, or calling XAsync or XTaskQueue. That belongs to the XGameRuntime passthrough (A4).
- Loading the title's own `libHttpClient.GDK.dll`. That is a later slice that loads title DLLs.
- Changing the launcher's census buckets. `libHttpClient.GDK.dll` stays in the launcher's `other` bucket, and only its trap count changes.
- Other imports from the `other` bucket.

## Anti-goals

- A request leaving the PC, or any network API reached from these rows.
- A title wait that never ends because a perform or cleanup returned success without completing its block.
- A URL, header, body or trace message appearing in a log, event, report or test snapshot.
- A getter that returns success with an unwritten out-pointer, or a string pointer that dangles or lacks a NUL.
- Copying libHttpClient source into the tree.

## Approaches considered

| Approach | Verdict |
|---|---|
| **HLE that succeeds at init, keeps real call records, and fails perform and cleanup synchronously** (chosen) | Matches the console's "initialised, no network" state. It needs no XAsync. Each synchronous failure lands on a path the call sites show is handled: the perform failure reaches the completion callback with the HRESULT, and the cleanup failure completes the outer operation. |
| Fail `HCInitialize` (for example `E_FAIL`) and stub the rest | Rejected. The title ignores the services initialiser's result and marks services initialised. Every later services call would then run on an uninitialised library, whose handling the call sites do not establish. A console offline does not take this path. |
| Accept perform (`S_OK`) and complete the block later with a network error | Rejected for now. It needs `XAsyncBegin`/`XAsyncComplete` from XGameRuntime, which is a stub until A4. Without it, the block never completes, and every services call would hang. It is reconsidered when A4 lands, if a later title needs async completion. |
| Logging stubs that return a fixed HRESULT per row | Rejected. The call copy needs getters to return what setters stored. Response getters must write valid strings, or the title dereferences garbage. |
| Load the shipped DLL with offline WinHTTP underneath (slice S's earlier plan) | Rejected by the owner on 2026-12-04 for this slice. It depends on title-DLL loading and XAsync. |

## Decisions

1. **`HCInitialize` succeeds**, including a second time while initialised. The headers do not document an already-initialised HRESULT for `HCInitialize`, the title calls it once, and idempotent success cannot strand the services library.
2. **Perform fails synchronously with `E_HC_NO_NETWORK`.** This is the documented "no network" code. The services code handles a synchronous failure by marking the call failed and invoking its completion callback with the HRESULT.
3. **Cleanup fails synchronously with `E_FAIL` and still tears down the library state.** `E_FAIL` is the documented generic failure for `HCCleanupAsync`. The title's failure branch completes its own operation, so shutdown cannot hang on libHttpClient. Tearing down lets a later `HCInitialize` start clean.
4. **The response is the same offline response for every call**: network error `E_HC_NO_NETWORK`, status 0, no headers, empty body. Even a getter reached without a failed perform cannot read success.
5. **Header replacement ignores ASCII case and keeps insertion order** for indices. HTTP header names are case-insensitive. The order only has to be stable between `GetNumHeaders` and `GetHeaderAtIndex`.
6. **Process-wide defaults** for the four `_In_opt_` settings live in the library state. A null-call setter or getter needs an initialised library.

## Known deviations / open items

- **Perform's failure is synchronous.** On a console without a network, `HCHttpCallPerformAsync` returns `S_OK` and the block completes later with a network error. Here the error arrives as the return value. The services code handles both, but any title code that waits on the block of a call whose perform failed synchronously would differ. No such wait is visible at the one perform site.
- **The cleanup failure is traced by the title** at level 1 through `HCTraceImplMessage`, which this HLE ignores. It is visible only as an event count.
- **`HCInitialize`'s real result on a second call is unknown** from the public headers. Idempotent success is a choice, not an observation.
- **Real libHttpClient clamps or validates some values,** for example a minimum retry delay of 2 s. This HLE stores values as given. The title only round-trips them, and nothing is sent.
- **`args` to `HCInitialize`** is never read. The title passes null.
- **The run-time `GetProcAddress` path.** `kernelx/module.rs` answers an HLE-owned name with its HLE entry. Once these 38 names are rows, a title that loads `libHttpClient.GDK.dll` itself and queries one of these names would get the HLE entry, because the real export exists. This is intended. `refused_export_at` now scans 38 more names per forwarded query, a cost already noted in that file's follow-ups.

## File ownership (parallel with F, M and V)

N owns:
- new `crates/emax-hle/src/imports/http_client.rs`
- new `crates/emax-hle/src/http_client.rs`
- new `crates/emax-hle/src/http_client/**`
- new `crates/emax-hle/tests/http_client_offline.rs`

N makes **minimal shared edits** to:
- `crates/emax-hle/src/imports/mod.rs`, only:
  - one `mod http_client;` line
  - one `&http_client::ROWS` entry in `FAMILIES`, with the array length bumped
  - the family list in the module doc comment
  - one `HTTP_CLIENT_DLLS` constant and one `is_http_client_dll` function in the test module
  - one `&& !is_http_client_dll(dll)` clause in the `platform` predicate
  - one `("http_client", …)` entry in `families()`, with the array length bumped
  - three sample rows in `family_ownership_gives_each_dll_exactly_one_family`
  - one new `http_client_family_owns_its_dlls` test
- `crates/emax-hle/src/lib.rs`: one `pub mod http_client;` line.

**Slice V (Bink)** adds a sibling family to the same lines: a `mod`, `FAMILIES` and `families()` entries, ownership samples, and a `pub mod` in `lib.rs`. Whichever slice merges second resolves a trivial conflict. It keeps both entries and sets both array lengths to 9 (7 today + N + V).

N **does not touch**:
- `imports/platform.rs` (M) or any other family file: `api_core.rs`, `api_crt.rs`, `msvc_runtime.rs`, `ext_ms.rs`, `system.rs`, `console_audio.rs`, or V's `bink.rs`
- `crt.rs`, `title.rs`, `offline.rs`, `kernelx.rs`, `kernelx/**`, `audio.rs` or `audio/**`
- any file in `emax-loader` (F) or `emax-launcher`, any `Cargo.toml`, or the census snapshot

No launcher or `insta` snapshot changes: the test title imports nothing from libHttpClient, and the census of the real title is not snapshotted. Win32 is not called. The HLE needs only `std` and `tracing`.

## Acceptance

1. **Roster.** All 38 rows resolve as `RuleKind::Hle` to their Rust entry points, under `libHttpClient.GDK.dll`, `libhttpclient.gdk` and `LIBHTTPCLIENT.GDK.DLL`. Negative controls trap: `libhttpclient.gdk!HCHttpCallRequestSetSSLValidation`, an ordinal `#1`, and `libhttpclient.gdk!VirtualAlloc`. The family-ownership tests cover the three spellings and show that `platform` no longer claims them. The table-wide tests (duplicates, one HLE address per name, the memory-mutation invariant) stay green.
2. **ABI pin.** A test coerces each of the 38 entry points to its exact `unsafe extern "system"` signature, the way `audio.rs` does.
3. **Lifecycle tests.**
   - Create before init gives `E_HC_NOT_INITIALISED`.
   - Init, then Init again, gives `S_OK` twice.
   - Cleanup with a null block gives `E_INVALIDARG`.
   - Cleanup gives `E_FAIL` with a guard-filled block unchanged byte for byte, and then Create gives `E_HC_NOT_INITIALISED`.
   - Init again gives `S_OK`.
4. **Handle tests.**
   - Duplicate returns the same handle.
   - Close then close frees the record on the second close, and a third close gives `E_INVALIDARG`.
   - An unknown handle gives `E_INVALIDARG` for each entry point, and null for Duplicate.
   - A null out-pointer gives `E_INVALIDARG` for each getter.
5. **Perform tests.**
   - Perform gives `E_HC_NO_NETWORK` with a guard-filled 0x38-byte block unchanged.
   - A second perform gives `E_HC_PERFORM_ALREADY_CALLED`.
   - Every setter after perform gives `E_HC_PERFORM_ALREADY_CALLED` and changes nothing.
   - Perform after cleanup gives `E_HC_NOT_INITIALISED`.
6. **Round-trip test.** The integration test replays the title's call copy through the `Rule::Hle` addresses from `lookup`:
   - set a URL, three headers (one replaced by a differently cased name), a binary body with an interior zero byte, retry allowed false, cache id 0, delay 0, timeout 0 and window 0;
   - copy it field by field into a new call;
   - every getter on the copy matches the source byte for byte;
   - the string pointers stay readable until close.
7. **Default tests.**
   - A null-call getter returns true, 2, 30 and 20 before any set.
   - A null-call setter changes the default for later creates and not for existing calls.
   - `GetRetryCacheId` with a null call gives `E_INVALIDARG`.
8. **Response tests.** Every response getter on a fresh call and on a performed call writes the fixed offline response:
   - the network error is `E_HC_NO_NETWORK` and 0;
   - the strings are non-null, empty and NUL-terminated;
   - `GetHeaderAtIndex` gives `E_INVALIDARG` and nulls;
   - `GetHeader` gives `S_OK` and null;
   - `GetResponseBodyBytes` with a null buffer gives `S_OK` and `used` 0.
9. **Input-edge tests.**
   - A string without a NUL within the cap gives `E_INVALIDARG`. Test this on the internal bounded reader, `read_c_string(ptr, cap)`, with a small cap such as 8 and a 16-byte buffer of non-zero bytes. A string of exactly `cap - 1` bytes plus its NUL is accepted.
   - `SetRequestBodyBytes(null, 0)` gives `S_OK` and an empty body.
   - `SetRequestBodyBytes(null, 5)` gives `E_INVALIDARG`.
   - `SetRequestBodyString(null)` gives `E_INVALIDARG`.
   - A `bool` argument of `0x02` is read as true, and the getter writes 1.
10. **Trace tests.**
    - `HCSettingsGetTraceLevel` writes 0.
    - `HCTraceSetEtwEnabled(1)` returns.
    - `HCTraceImplMessage` with a dangling `format` (`0x1` cast to a pointer) returns without reading it.
    - A `tracing` capture over a full call round-trip with a URL and a header containing a marker string never sees the marker.
11. **Census on `main` after merge.** The 38 `libHttpClient.GDK.dll` rows bind, and the launcher's `other` bucket loses 38 traps (libHttpClient traps 38 → 0). The owner records the total after F, M, V and N merge.
12. The project's "done" list, a `reviewer` pass per task, and a `branch-reviewer` pass.

## Left to the builder

- The record layout, `struct Call { refs: u32, performed: bool, method, url, headers, body, retry_allowed, retry_cache_id, retry_delay, timeout, timeout_window, tracing }`, and whether the library state and the registry share one `Mutex`. One lock is simplest and is fine at the title's call rate.
- How the bounded string read is written. It must be a separate `unsafe fn read_c_string(ptr: *const c_char, cap: usize) -> Result<Vec<u8>, HcError>` that returns the bytes with their NUL, so it can be tested with a small cap. The cap counts the NUL. A byte loop up to the cap is enough; no SEH probing is required, the same trust level as the other HLE entry points.
- How the `tracing` capture in Acceptance 10 is built: a test-local `tracing` layer collecting formatted fields, with no new dependency.
