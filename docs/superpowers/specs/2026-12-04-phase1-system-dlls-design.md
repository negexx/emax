# Phase 1 system DLLs, offline by default (slice S) — design

**Date** 2026-12-04 · **Plan** [2026-12-04-phase1-system-dlls.md](../plans/2026-12-04-phase1-system-dlls.md) · **Runs alongside** [slice F, file I/O](2026-12-04-phase1-file-io-design.md) and [slice M, xmem](2026-12-04-phase1-xmem-design.md)

## Intent

The 2026-12-04 census on `main` shows 53 trapping imports from plain Windows DLLs: WS2_32 (25), WINHTTP (15), bcrypt (3), ADVAPI32 (3), MFPlat (6) and MFReadWrite (1). The title needs most of them to get through initialisation. The owner decided on 2026-12-04 that the title runs **offline by default**. It must never reach its online services from the PC, and it should take its normal "no network" path, as a console does without a connection. This slice binds 51 of the 53 and leaves 2 Media Foundation calls trapping on purpose.

## Inputs

- The census and trap list from 2026-12-04 (owner paste). Committed rows carry public API names only.
- `crates/emax-hle/src/imports/mod.rs`: `FAMILIES`, `families()` and the two `family_ownership_*` tests. Today any directly named DLL that is not an API set and not the MSVC runtime belongs to `platform`.
- Public Win32 documentation for WS2_32, WinHTTP, bcrypt, the registry API and Media Foundation.

## Goals

1. **A `system` family file.** A new `imports/system.rs` owns `ws2_32`, `winhttp`, `bcrypt`, `advapi32`, `mfplat` and `mfreadwrite`. The `platform` predicate in `mod.rs` excludes those six, `FAMILIES` and `families()` grow to six entries, and the ownership test gains a sample for each DLL.
2. **Winsock, offline (25).** The 23 ordinal imports map to their published WS2_32 export names (1 `accept`, 2 `bind`, 3 `closesocket`, 4 `connect`, 6 `getsockname`, 7 `getsockopt`, 9 `htons`, 10 `ioctlsocket`, 11 `inet_addr`, 13 `listen`, 16 `recv`, 17 `recvfrom`, 18 `select`, 19 `send`, 20 `sendto`, 21 `setsockopt`, 22 `shutdown`, 23 `socket`, 52 `gethostbyname`, 57 `gethostname`, 111 `WSAGetLastError`, 115 `WSAStartup`, 151 `__WSAFDIsSet`). The builder checks each number against the local `ws2_32.dll` export table in a test, the way K checked API-set targets.
   - **HLE, offline:** `socket` returns `INVALID_SOCKET` with `WSAENETDOWN`. `getaddrinfo` returns `WSAHOST_NOT_FOUND`, `gethostbyname` returns null with `WSAHOST_NOT_FOUND`, and `freeaddrinfo` accepts null and returns. `gethostname` writes the fixed name `localhost`, never the PC's name.
   - **Forward** (`RequiredSystemDll` to `ws2_32.dll`): `WSAStartup`, `WSAGetLastError`, `htons`, `inet_addr`, `__WSAFDIsSet`, and every call that takes a socket. With `socket` always failing, those only ever see invalid sockets and fail with `WSAENOTSOCK` natively.
3. **WinHTTP, offline (15).** `WinHttpSendRequest` is HLE. It returns `FALSE` with `ERROR_WINHTTP_NAME_NOT_RESOLVED` (12007) in both sync and async sessions, because the documentation says a `FALSE` return reports the error immediately and no completion callback follows. The other 14 forward. Open, connect, open-request, options, timeouts, headers, `WinHttpCrackUrl` and `WinHttpSetStatusCallback` touch no network. Receive, query, read and write on an unsent request fail natively with `ERROR_WINHTTP_INCORRECT_HANDLE_STATE`.
4. **bcrypt (3)** forwards: `BCryptOpenAlgorithmProvider`, `BCryptGenRandom` and `BCryptCloseAlgorithmProvider`.
5. **Registry (3) is HLE, never the PC's registry.** `RegOpenKeyW` returns `ERROR_FILE_NOT_FOUND` and writes null to the out key. `RegQueryValueExW` returns `ERROR_FILE_NOT_FOUND` for any key, predefined `HKEY_*` handles included. `RegCloseKey` returns `ERROR_SUCCESS` for null and the predefined keys, and `ERROR_INVALID_HANDLE` otherwise.
6. **Media Foundation (5 bind, 2 trap).** `MFStartup`, `MFShutdown`, `MFCreateAttributes`, `MFCreateMediaType` and `MFGetSystemTime` forward. `MFCreateSourceResolver` and `MFReadWrite!MFCreateSourceReaderFromMediaSource` **keep the trap** as deliberate stops: a source resolver can open `http(s)` URLs, which would break the offline rule, and host file paths, which would bypass slice F's overlay. They move to the media slice alongside A4's Bink work.
7. **One tracing debug event per offline refusal.** Each carries fixed text and the API name, never a host name, URL or key path; counting refusals per kind is left to the frame log / diagnostics work.

## Non-goals

- An online mode. When one is wanted, it becomes a named profile in `emax-core` with a switch-registry entry and an expiry, decided separately.
- libHttpClient.GDK, a title-shipped DLL (A4). It reaches WinHTTP through these rows and inherits offline behaviour.
- Socket emulation of any kind (loopback, LAN).

## Anti-goals

- Any byte leaving the machine because of the title.
- Reading the PC's registry, host name or network configuration into the title.

## Approaches

| Approach | Verdict |
|---|---|
| **Fail at the first network-touching call, forward the rest** (chosen) | Fewest HLE functions, and every later call fails natively in the documented way. It mirrors a console with no connection. |
| Fail at `WSAStartup`/`WinHttpOpen` | Rejected: titles often treat a startup failure as fatal, unlike an ordinary "no network". |
| Forward everything | Rejected by the owner (online by default). |

## File ownership (parallel with F and M)

S owns `crates/emax-hle/src/imports/mod.rs`, a new `crates/emax-hle/src/imports/system.rs`, `crates/emax-hle/src/lib.rs` and a new `crates/emax-hle/src/offline.rs` for the HLE functions. S does not touch the other family files, `crt.rs`, `title.rs`, `kernelx*` or the loader. Win32 calls go through `windows::core::link!`. `Cargo.toml` is not edited.

## Acceptance

1. Roster tests pin all 51 bound rows and the 2 deliberate traps, with negative controls: an unlisted WS2_32 ordinal (for example #5) and an unlisted name still trap.
2. Ordinal-to-name test against the local `ws2_32.dll` exports.
3. Offline behaviour tests: `socket` → `INVALID_SOCKET` and `WSAENETDOWN`; `getaddrinfo("localhost")` → `WSAHOST_NOT_FOUND`; `gethostname` → `localhost`; `WinHttpSendRequest` → `FALSE` and 12007 on sync and async sessions; registry calls on `HKEY_LOCAL_MACHINE` → not found.
4. Family-ownership tests updated for six families.
5. Census on `main` after merge: 51 rows bind and the two MF rows trap.
6. The project's "done" list, plus a `reviewer` pass.

## Left to the builder

- Whether the HLE functions share one module or split by DLL inside `offline.rs`.
- Exact `tracing` event names.

## Follow-ups

- **Run-time export lookup bypasses the rule table.** The forwards keep `ws2_32`, `winhttp` and the other system DLLs
  loaded, so a title (or libHttpClient.GDK) can call `GetModuleHandleW(L"ws2_32")` and then
  `GetProcAddress(h, "WSASocketW")`. `kernelx/module.rs` (about lines 639–684 and 796–850) refuses only HLE-owned names
  and `SENSITIVE_EXPORTS`, so the title receives the real export; a real socket plus the forwarded `connect` puts bytes
  on the wire. `GetAddrInfoW`, `GetAddrInfoExW`, `gethostbyaddr`, `WSAConnectByNameW`, `WinHttpGetProxyForUrl` (WPAD)
  and a `wininet` loaded by name are open the same way. This breaks the anti-goal "Any byte leaving the machine because
  of the title" for any title that resolves network exports at run time. The fix is owned by the next slice that owns
  `kernelx/module.rs`: `GetProcAddress` on one of the six system-family DLLs refuses any name no row lists (the
  core-imports spec's allow-list follow-up, narrowed to these DLLs), or, as a smaller step, a deny set of the
  network-creating exports. The fix needs a test that resolves `WSASocketW` and `GetAddrInfoW` through the HLE
  `GetProcAddress` and gets a refusal.
- **Known lookup cost.** The new HLE names add about 9 real `GetProcAddress` probes to each forwarded by-name query, on
  top of the ~250 the core-imports spec already lists; accepted until a boot is measured.
- **Refusal counts.** The HLE emits one `tracing` debug event per refusal but keeps no counter; counting refusals per
  kind is left to the frame log / diagnostics work.
