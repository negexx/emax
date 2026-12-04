# Phase 1 core imports (slice K) — design

**Date** 2026-12-03 · **Plan** [2026-12-03-phase1-core-imports.md](../plans/2026-12-03-phase1-core-imports.md) · **Runs alongside** [slice R, runtime imports](2026-12-03-phase1-runtime-imports-design.md); file I/O is slice F (later)

## Intent

The real title's census (D6 met on 2026-12-03) leaves 106 core Windows imports trapping: 99 in `api_set_core` (`api-ms-win-core-*`) and 7 in `ext_ms` (`ext-ms-win-rtcore-ntuser-*`). Slice R binds the C/C++ runtime in parallel. This slice binds the reviewed core surface the title imports, so the title can keep booting toward its first D3D12.X call. Most of these imports are plain Windows behaviour with no title-specific state. A few would answer for the host instead of the title (module queries), load host-unsafe code (library loading), or need a console concept the desktop lacks (app-state notifications). Those get small HLE entry points.

Of the 106: 68 forward to Windows, 14 are HLE, 1 is a counted stub, 2 keep the trap as deliberate stops, and 21 file calls keep the trap for slice F.

## Inputs

- The owner-approved local import listing `target/boot-imports/round2-imports.csv`. It is gitignored and never committed, quoted, or attached anywhere. Agents may read it as slice input (owner decision, option B, 2026-12-03). Committed rows carry public API names only.
- The startup-imports design (`2026-12-02-phase1-boot-startup-imports-design.md`) and its memory-mutation invariant: only the kernelx forwards answer `VirtualAlloc`/`VirtualFree`/`VirtualProtect` and their `Ex` and mapping variants.
- The family split, plus `emax_hle::title::module()`, which gives the title's mapped base and absolute EXE path once the loader has published them.

## Goals

1. **Forward (68 rows).** Each row is `Rule::RequiredSystemDll` to the same-named export:
   - **`kernel32.dll`** for these `api-ms-win-core-*` contracts:
     - every listed `synch-l1-1-0` name that still traps (the existing `WaitForSingleObject` kernelx row stays as it is), plus `synch-l1-2-1` (`CreateSemaphoreW`, `WaitForMultipleObjects`)
     - `interlocked`, `string`, `string-obsolete`, `timezone`, `datetime`, `localization` (both contracts), `heap-l2-1-0`, `debug`, `rtlsupport`, `sysinfo`, `processtopology`
     - `processthreads` `GetThreadPriority`, `SetThreadPriority`, `OpenThread`, `SuspendThread`, `ResumeThread`, `GetCurrentThreadStackLimits` and `SetProcessPriorityBoost`
     - `memory` `VirtualQueryEx` (a query, not a mutation), `namedpipe`, `processenvironment` `GetCommandLineA`, and `handle` `CloseHandle`
     - the two pure time conversions under the file contract, `FileTimeToLocalFileTime` and `LocalFileTimeToFileTime`
   - **`combase.dll`** for the 7 `com-l1-1-0` rows.
   - **`user32.dll`** for the 7 `ext-ms-win-rtcore-ntuser-*` rows.
2. **HLE module queries (9 rows), in a new `kernelx/module.rs`.** These cover `GetModuleHandleA/W`, `GetModuleFileNameA/W`, `LoadLibraryExA/W`, `LoadLibraryW`, `GetProcAddress` and `FreeLibrary`. They answer for the title whenever a call names it (a null name or handle, the title's base, or the title's file name). Every other call is restricted as follows:
   - **Loading** happens only from System32. A name with a path separator is refused. For `LoadLibraryEx*`:
     - a non-null `hFile` is refused with `ERROR_INVALID_PARAMETER`;
     - `LOAD_WITH_ALTERED_SEARCH_PATH` and every `LOAD_LIBRARY_SEARCH_*` bit the title passes are cleared, then `LOAD_LIBRARY_SEARCH_SYSTEM32` is set;
     - the data and resource flags (`LOAD_LIBRARY_AS_DATAFILE*`, `LOAD_LIBRARY_AS_IMAGE_RESOURCE`) are kept, since they still resolve only in System32.

     A refusal returns null with `ERROR_MOD_NOT_FOUND`, or `ERROR_INVALID_PARAMETER` for `hFile`, plus a `tracing` event with no name in it. Loading the title's own DLLs is a later slice.
   - **`FreeLibrary` only releases what the HLE loaded.** `module.rs` counts every module handle a `LoadLibrary*` HLE call returned. `FreeLibrary` forwards and decrements only for a counted handle. Any other handle (one from `GetModuleHandle`, a host module, an unknown value) returns `TRUE` and does nothing, so the title can never drop a reference the host depends on.
   - **`GetModuleFileName`** of the title copies the published path with Win32's truncation rules: a buffer that is too small gets a truncated, null-terminated copy, the return value is the buffer size, and the last error is `ERROR_INSUFFICIENT_BUFFER`.
   - **`GetProcAddress`** on the title's base returns null with `ERROR_PROC_NOT_FOUND`. **`FreeLibrary`** on the title's base returns `TRUE` and does nothing.
   - **`GetProcAddress` on any other module** answers an HLE-owned function with its HLE entry by name, by alias and by ordinal, provided the queried module really exports the name; a module that lacks it gets Win32's NULL and last error. The rule table's HLE ownership takes precedence. It refuses a deny-only name in the loader, module, memory-mutation and file deny set with null, `ERROR_PROC_NOT_FOUND` and a `tracing` event, and forwards every other name. A by-name query that resolves to the same address as one of that module's real exports of an HLE-owned name is answered with that HLE entry; one that resolves to an export of a deny-only name is refused. The deny set spells out `K32GetModuleFileNameExA` and `K32GetModuleFileNameExW`, which `kernel32.dll` exports without the plain aliases. A by-ordinal query forwards to Win32 and then applies the same address classification: an HLE-owned export is answered with its HLE entry, a deny-only export is refused, and a forwarded answer that is neither keeps the forwarded call's last error. A deny-only function is refused in all three forms.
   - Other module handles forward to `kernel32`.
3. **HLE app-state notifications (4 rows), in a new `kernelx/appnotify.rs`.** These are `Register`/`Unregister` for `AppStateChange` and `AppConstrainedChange`. The entry points do exist as desktop exports: on 2026-12-04 the `api-ms-win-core-psm-appnotify-l1-1-0` and `-l1-1-1` contracts resolved all four to `twinapi.appcore.dll` on Windows 11 26300. They stay HLE because a desktop Win32 host never receives the PLM suspend or constrain transition, so the system implementation would register for transitions that never arrive. `Register` writes a non-null, process-unique registration token through the out-pointer and returns `ERROR_SUCCESS`. It never calls the routine, because a desktop host is never suspended or constrained. `Unregister` accepts any token it issued and does nothing.
4. **`synch-l1-2-0!Sleep`** binds the existing `kernelx::Sleep` HLE, the same address as the `kernelx` row.
5. **Counted stub.** `windowserrorreporting-l1-1-0!WerRegisterFile` returns 0 (`S_OK`). A child host must not attach title-chosen files to a Windows Error Reporting report.
6. **Deliberate stops keep the trap**, each with a negative control: `processthreads-l1-1-0!TerminateProcess` and `errorhandling-l1-1-0!UnhandledExceptionFilter`.
7. **File I/O keeps the trap for slice F.** That is every other `file-l1-1-0` name (20) and `file-l2-1-0!MoveFileExW`, with negative controls. Under an overlay boot, the loader's file hooks keep answering their own names, as today.

## Non-goals

- File I/O, directories, attributes, find handles and `MoveFileExW` (slice F).
- Loading the title's own DLLs, or GetProcAddress on title exports (A4, later).
- Thread creation beyond the existing kernelx `CreateThread`, and any new memory mutation.
- The `api_set_crt`, `msvc_runtime` (slice R) and `other` families.
- Presentation and window behaviour beyond forwarding the seven `user32` calls (track B).

## Anti-goals

- A memory mutation reaching a System32 passthrough. The table-wide invariant test in `imports/mod.rs` must stay green, untouched.
- A module query that tells the title it is the host, or loads code from the game folder or the current directory.
- A title closing a handle it was never given. `CloseHandle` forwards, and title code cannot obtain a host handle value except by guessing.

  **Overlay boots are not supported with this row until slice F.** Under `--overlay`, a file opened through the hooked contract `CreateFileW` has a native handle owned by the overlay registry. A forwarded `CloseHandle` would close it behind the registry's back, and the registry's later close could hit a reused handle value. Slice F routes `handle-l1-1-0!CloseHandle` through the hooks under an overlay boot, falling back to the native close. F must land before any `--overlay` observation. The binder enforces this: `bind_imports_with_overlay` refuses an image that imports `handle-l1-1-0!CloseHandle` with `BindError::OverlayUnsupportedImport` before a rule is resolved or a slot is written. An ordinal import from the same contract is refused too, named `#<ordinal>`, because an API-set ordinal cannot be mapped to a name at bind time and may be `CloseHandle`. The A5 runbook already runs without `--overlay`, so nothing changes for it. The row's comment states this limit.

  Slice F's scope also covers `GetProcAddress(kernel32 or kernelbase, "CloseHandle")`. On an overlay boot that path forwards the raw close and reaches the same handle-reuse hazard the binder refusal prevents. Slice F must answer it with the hook, or refuse it while an overlay is installed. That needs overlay state that the loader publishes to emax-hle.
- Any title name, path, or the listing itself in the repository or a log.

## Approaches

| Approach | Verdict |
|---|---|
| **Exact forwards, plus HLE only where Windows would answer for the host or load unsafe code** | **Picked.** It is the smallest correct change, and every exception is named and tested. |
| Forward everything, including the library loader | Rejected: `GetModuleHandleW(NULL)` would return the host's base, and `LoadLibrary` of a name could pull a console DLL from the game folder into the Windows loader. |
| Stub the module queries as failures | Rejected: CRT and engine code read their own path and resources through these at boot. A failure here would be a new stop. |

## Decisions

- **Module identity.** The title shares the host process. The loader publishes the title's base and path in `emax_hle::title` before any title code runs (commit `e8cb5a0`). If nothing is published (a unit test), every module HLE forwards to `kernel32` unchanged.
- **Title file-name match.** The match is ASCII-case-insensitive on the file name, with or without `.exe`. A path that resolves to the title's own absolute path also matches. Any other name with a path is refused for loading and forwarded for `GetModuleHandle`, which can only find already-loaded host modules.
- **A and W variants** share one implementation. Narrow names convert through the ANSI code page, the same way R's argv does. For `CP_UTF8`, or when `GetACP()` reports 65001 for `CP_ACP`, `WideCharToMultiByte` is called with both default-character pointers null, as its documentation requires. A failed conversion makes `GetModuleFileNameA` return 0 with the real Win32 error instead of an empty success.
- **Win32 calls without new features.** HLE code calls Windows through `windows::core::link!`, as `kernelx.rs` already does, in its existing `mod kernel32` block. `crates/emax-hle/Cargo.toml` is not edited, because slice R runs in parallel. `tracing` is already an `emax-hle` dependency (commit `ea3473c`). Events carry fixed text, numbers and public API symbols, never a module name or path.
- **One HLE function, several contract rows.** Each HLE entry point is registered once per `(contract, name)` row the title imports. `LoadLibraryW` sits under `libraryloader-l1-2-1` and the rest under `libraryloader-l1-2-0`. The roster tests pin each row.
- **The negative control changes on purpose.** `unlisted_startup_names_and_memory_mutations_have_no_rule` lists `OpenThread`, which now forwards. Remove only that case. `ExitProcess`, `TerminateProcess`, `RaiseException`, `SetErrorMode` and `SetThreadContext` stay trapped and asserted.

## Known deviations

These are accepted for phase 1 and recorded so a later slice can close them.

- **Command line.** `GetCommandLineW` and the forwarded `GetCommandLineA` return the host's command line, `"<host>" -- <args>`. `argv[0]` is the host, not the title path `GetModuleFileName` reports, and `argv[1]` is a literal `--`. A title-shaped command line for both forms is a recorded follow-up.
- **Title-name matching.** `GetModuleHandleW(L"game")` matches the title even though Win32 would append `.dll`; slash-form and `\\?\` spellings of the title path fall through to a refusal; and the host's own exe name still resolves to the host's base.
- **Accidental bypass only.** `GetProcAddress`'s deny set guards against an accidental bypass, not a determined one. `GetModuleHandle` hands out real module bases, so a title can still walk an export table itself. Phase 1 doesn't treat the title as adversarial.
- **Overlay dynamic file queries.** On an overlay boot, a dynamic `GetProcAddress` of a hooked file name (for example `CreateFileW`) returns NULL, while the static import binds to the file hook.

## Follow-ups

- **`GetProcAddress` alias scan.** Every forwarded by-name `GetProcAddress` resolves the HLE-owned and deny-set names on the same handle (about 250 real `GetProcAddress` calls) to catch aliases, with no cache. A per-handle cache would need clearing when a module unloads. The decision is to measure the call count and time on a real boot before adding one.
- **Cross-module aliases.** The alias check compares only within the queried module. A kernel32 or kernelbase name that forwards to a denied ntdll function under a different spelling is caught only when it is listed by hand. A fix: also compare against the denied names resolved once on ntdll and kernelbase, which never unload.
- **Longer term, an allow-list.** `GetProcAddress` would forward only names the rule table forwards, plus an explicit set of capability probes, so static imports and dynamic lookups follow one policy.

## File ownership (parallel with slice R)

K may edit only these files. A needed change outside them stops the task and is reported.
- `crates/emax-hle/src/imports/api_core.rs`
- `crates/emax-hle/src/imports/ext_ms.rs`
- `crates/emax-hle/src/kernelx.rs`: only `mod`/`pub use` lines and the existing `windows::core::link!` block
- `crates/emax-hle/src/kernelx/module.rs` (new)
- `crates/emax-hle/src/kernelx/appnotify.rs` (new)
- `crates/emax-hle/tests/core_imports.rs` (new), if an integration test is clearer than unit tests
- `crates/emax-loader/src/bind.rs`, only inside `#[cfg(test)]`, and only for cases that assert a trap on a name this slice moves. Those are `an_unlisted_processthreads_symbol_still_traps` (`OpenThread`) and the `handle-l1-1-0!CloseHandle` case in `core_contract_file_import_binds_hooks_only_in_an_overlay_boot`. Each switches to a name that still traps (for example `processthreads-l1-1-0!TerminateProcess`), or for `CloseHandle` asserts the new forward in both overlay modes, so the coverage stays. A case is never deleted. Slice R edits different cases in the same test module. Keep the edits to the named cases so the two branches merge without conflict.

R owns `imports/api_crt.rs`, `imports/msvc_runtime.rs`, `crt*`, `lib.rs` and the test-title fixture. Neither slice edits `imports/mod.rs`, `imports/platform.rs`, `title.rs`, `Cargo.toml` files, `emax-loader` or the audit slices' files.

## Acceptance

- Every forwarded row resolves through the production binder to an existing same-named export of its target DLL, checked by a test that iterates the rows.
- Roster tests pin the exact `api_core` and `ext_ms` rows. Removing or retargeting one row turns a named test red.
- Every kept-trap and F-owned name has a negative control.
- Module HLE unit tests cover:
  - a null name, the title's name with and without `.exe`, the title's base, and a foreign module
  - truncation in both A and W forms
  - a refused path and a refused non-System32 name
  - a System32 load (for example `version.dll`) that succeeds and frees
  - `hFile` refusal and flag rewriting
  - `FreeLibrary` on a `GetModuleHandle` result being a no-op
  - behaviour before publication

  Tests that need a published identity use a test seam (an injectable identity) rather than the process-wide slot, which a real boot owns.
- Appnotify tests cover token uniqueness, that the routine is never called, and unregister.
- The full gate, `cargo xtask gen-test-title` and the filtered `test_title` suite are green, with no pending snapshots.
- **Owner-run, local:** the census shows `api_set_core` trapping exactly the 23 kept and F-owned names, and `ext_ms` trapping none.

## Left to the builder

- Row grouping and comments in `api_core.rs` and `ext_ms.rs`.
- The token representation for appnotify. A process-unique counter cast to a non-null pointer-sized value is enough.
- The exact form of the test seam for the module identity, as long as production code reads only `emax_hle::title::module()`.
