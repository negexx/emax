# Phase 1 runtime imports (slice R) — design

**Date** 2026-12-03 · **Plan** [2026-12-03-phase1-runtime-imports.md](../plans/2026-12-03-phase1-runtime-imports.md) · **Runs alongside** [slice K, core imports](2026-12-03-phase1-core-imports-design.md); file I/O is slice F (later)

## Intent

The real title now passes C runtime startup (D6 met on 2026-12-03) and stops at `api-ms-win-crt-runtime-l1-1-0!_configure_narrow_argv`. The static census shows 552 of its 587 imports still trap. The C and C++ runtimes account for 284 of them: 147 in the `api_set_crt` family (`api-ms-win-crt-*`) and 137 in `msvc_runtime` (`vcruntime140`, `vcruntime140_1`, `msvcp140`). Each new trap costs one guarded owner-run observation, so this slice binds the whole reviewed C/C++ runtime surface the title imports in one go. The goal is to boot further toward the first D3D12.X call (the phase 1 menu gate). Every remaining stop should be a deliberate one: a terminating call, or a file call that slice F will route through the overlay.

## Inputs

- The owner-approved local import listing `target/boot-imports/round2-imports.csv` (columns `id, family, dll, import, rule, first_stop`). It is gitignored and never committed, quoted in an issue or PR, or attached to CI. Its DLL and function names are Microsoft's public API names. The owner decided on 2026-12-03 (option B) that agents may read them as slice input. The committed rows are public contract rows, as in the startup-imports slice.
- The startup-imports design (`2026-12-02-phase1-boot-startup-imports-design.md`), whose decisions stand unless this design says otherwise.
- The family split (`refactor/hle-import-families`). Each census family has its own file under `crates/emax-hle/src/imports/`, and `emax_hle::title` holds the title's mapped base and EXE path.

## Goals

1. **Forward the runtime surface.** Every listing row with `family` `api_set_crt` or `msvc_runtime` and `rule` `trap` that is not in an exception set below gets a row:
   - `api-ms-win-crt-*` rows: `Rule::RequiredSystemDll { dll: "ucrtbase.dll", symbol: <same name> }` in `imports/api_crt.rs`.
   - `vcruntime140`, `vcruntime140_1` and `msvcp140` rows: `Rule::RequiredSystemDll` on the same-named System32 DLL and symbol, in `imports/msvc_runtime.rs`. The row's `dll` is the DLL as the import table spells it, without `.dll`.
   - Mangled C++ names and data exports (the vtables `??_7…` and static members such as `?id@…`) forward the same way. A required binding takes the export's address, which is correct for data as well as code. The optional `E_FAIL` stub must never stand in for either.
2. **The title owns its argv.** `_configure_narrow_argv`, `__p___argc` and `__p___argv` bind `Rule::Hle` entry points in a new `emax_hle::crt` module:
   - `argv[0]` is the title EXE's absolute path from `emax_hle::title::module()`.
   - `argv[1..]` are the title arguments after the host's ` -- ` separator, parsed with the MSVC command-line rules.
   - The narrow strings use the process ANSI code page.
3. **Shared CRT state stays the host's.** These calls become counted stubs returning zero:
   - `_initialize_narrow_environment`
   - `__setusermatherr`
   - `_set_invalid_parameter_handler` (zero means "no previous handler")
   - `_set_purecall_handler`
4. **Deliberate stops keep the trap**, with a negative-control test each:
   - **Terminating:** `exit`, `_exit`, `_cexit`, `_c_exit`, `abort`, `terminate`, `_seh_filter_exe`, `_invalid_parameter_noinfo`, `_invalid_parameter_noinfo_noreturn`, `__std_terminate`, `_purecall`.
   - **File I/O, left for slice F:** `fopen`, `_wfopen`, `remove`, `_wstat64`, and both `msvcp140!?_Fiopen@std@@…` overloads.
5. **C++ throw from the title.** `vcruntime140!_CxxThrowException` becomes an HLE entry point in `crt` instead of a forward. On x64, vcruntime finds the thrown type's image base with `RtlPcToFileHeader`, which knows only modules in the Windows loader's list. The emax-mapped title is not in that list, and the loader registers its unwind data with `RtlAddFunctionTable` only, so a forwarded title `throw` would raise with image base 0 and crash.

   The HLE raises the same exception vcruntime does: `RaiseException(0xE06D7363, EXCEPTION_NONCONTINUABLE, 4, [0x19930520, object, throw_info, image_base])`. That format is public, from Raymond Chen's "Decoding the parameters of a thrown C++ exception (0xE06D7363)". `image_base` is the title's base when `emax_hle::title::module()` contains `throw_info`. Otherwise it is `RtlPcToFileHeader`'s answer, which can be 0, just as vcruntime would pass. Catching needs nothing new: the frame handlers read the image base from the dispatcher context, which the registered function table supplies.

   The split is 259 forwards, 4 HLE, 4 stubs and 17 kept traps (284 in all).
6. **Fixture.** The generated test title gains an `argv` mode, run through the real child host. The mode token itself is a title argument, so the title must see `argc == 2`, `argv[0]` equal to its own EXE path (not the host's), and `argv[1] == "--emax-mode=argv"`. The mode lives in a new `runtime-fixture` feature, built by `cargo xtask gen-test-title` into `target/test-titles/runtime`, following the `startup-fixture` pattern. That keeps the existing artifacts' import tables and pinned counts unchanged.

## Non-goals

- File I/O through the overlay, including the CRT `FILE*` opens and `_Fiopen`. That is slice F.
- A title-private CRT instance, or loading the title's own copies of the runtime DLLs. Forwards always use System32.
- Making `exit` real: the atexit stubs from the startup slice stay.
- Environment reads. The title imports no `getenv`/`_wgetenv`/`environ` accessor, so the environment initializer is a no-op stub; the shared snapshot that may hold `EMAX_BOOT` stays unreachable.
- Wildcard argv expansion. Mode `_crt_argv_expanded_arguments` is treated as unexpanded, and the deviation is recorded in a `tracing` event.
- The `api_set_core`, `ext_ms` and `other` families (slice K, and later).

## Anti-goals

- A title write that reaches the game folder outside the overlay. That is why every CRT path that opens or deletes a file by name keeps the trap.
- A title callback registered in host-shared CRT state, such as the math error handler, the invalid-parameter handler or the pure-call handler.
- A wildcard or family-level forward. Each row is one `(contract, symbol)`, so a future title's unknown CRT call still traps visibly.
- Any title name, path or the listing itself in the repository. The rows and tests carry public API names only.

## Approaches

| Approach | Verdict |
|---|---|
| **Exact forwards to System32 with HLE argv, counted stubs for shared state, and the trap for exit and files** | **Picked.** One reviewed row per listed import. It reuses the binder's required-export path, and every exception is named and tested. |
| Forward whole `api-ms-win-crt-*` contracts | Rejected, as in the startup slice: file opens bypass the overlay, and `exit` ends the host without a terminal frame. |
| Load the title's own runtime DLLs through the loader | Rejected for now. It needs the title-DLL path (A4), and every runtime DLL's own imports would then need rows. System32's VC++ 14.51 runtime is ABI-compatible with every v14 toolset. |
| Bind only the next observed stop | Rejected: hundreds of guarded runs. |

## Decisions

- **Why forwarding stdio is safe before slice F.** Without `fopen`/`_wfopen`/`_Fiopen`, the only `FILE*` values a title can hold are the standard streams from `__acrt_iob_func`, so `fread`, `fwrite`, `fclose`, `fseek`, `setvbuf`, `_lock_file` and the rest operate on those. The child host's stdout and stderr are bounded launcher pipes (`emax-launcher/src/spawn.rs`), so title output is captured locally and never reaches the protocol channel. The string-formatting family (`__stdio_common_vsprintf*`, `vswprintf*`, `vsscanf*`) touches only caller buffers.
- **onexit tables.** `_initialize_onexit_table` and `_register_onexit_function` operate on a table the caller passes in, which lives in title memory. Forwarding them shares no host state. The startup slice listed them as trap controls only because nothing needed them. This slice moves them deliberately, and the negative-control test changes with a note.
- **Required exports, System32 only.** A PC without the VC++ redistributable has no `vcruntime140.dll`/`msvcp140.dll` in System32, so those rows bind the existing trap. The census and run report then show the trap rule, and the error names the missing runtime. The measured reference here is 14.51.36247.0. The plan pins no version floor.
- **argv storage and timing.** `_configure_narrow_argv` builds argv once into process-lifetime storage and returns 0 (`errno_t`). A second call returns 0 without rebuilding. The two getters return pointers to that process-wide `int` and `char**`. Before configure, those cells read `0` and null, which matches UCRT. If the title identity is not published, configure returns `EINVAL` (22) and records it. A real boot always publishes first, so that path is a test seam, not a fallback.
- **Mismatch with `GetCommandLineW`.** The title's `GetCommandLineW` still returns the whole host line (`<host> -- <args>`), as the runbook documents. Only argv is title-owned. A title that parses `GetCommandLineW` itself sees the host form. That is recorded, not fixed here.
- **No new dependency and no Cargo feature change.** Any Win32 call the HLE module needs (`WideCharToMultiByte`, `RaiseException`, `RtlPcToFileHeader`) uses `windows::core::link!`, as `kernelx.rs` does. `crates/emax-hle/Cargo.toml` is not edited, because slice K runs in parallel. `tracing` is already an `emax-hle` dependency (commit `ea3473c`). Events carry fixed text and numbers only, never a path or name.
- **ANSI code page.** Narrow argv strings convert with `WideCharToMultiByte(CP_ACP, …)` and the default character `?`. A path that cannot be represented becomes lossy, which is the same thing UCRT does for a narrow argv. That emits one `tracing` event, and configure still returns 0. Tests call the conversion with an explicit code page, so they don't depend on the machine's ACP. Measured in code page 1252: `é` maps to 0xE9 without the default flag, `Ω` best-fits to `O` (0x4F) without the default flag, and `Ж` becomes `?` (0x3F) with the default flag set.
- **UTF-7/UTF-8 argv conversion.** When the effective code page (the caller's, or `GetACP()` for `CP_ACP`) is 65000 or 65001, the conversion passes null default-character pointers, as Win32 requires, and reports no lossy characters: UTF-8 represents every valid UTF-16 string. A failed conversion returns `EINVAL` from configure with the Win32 error recorded, and publishes no argv, so a later call can retry.
- **The `EINVAL` path** emits a `tracing` warning and returns 22. "Records" means exactly that.
- **C++ throw ABI.** `_CxxThrowException` is `extern "C-unwind"` and its `RaiseException` declaration is `system-unwind`, so the title's SEH unwinder may walk through the frame into the title handler; a non-unwinding ABI would make that unwind undefined behaviour.
- **Host standard streams are shared.** A title can `fclose(stderr)` or `setvbuf` the host's streams. That is accepted for phase 1: the host's own diagnostics go through `tracing`, and the launcher's bounded capture still ends cleanly. The design records the risk, with no guard.
- **WinMain command-line getters.** The two startup-slice rows `_get_narrow_winmain_command_line` and `_get_wide_winmain_command_line` keep forwarding. They return the host form, the same as `GetCommandLineW`. That is a known mismatch with the title-owned argv, recorded here and not fixed.
- **Fatal paths inside forwarded code.** A forwarded function can fail fast inside the shared CRT, for example `strcpy_s` on an invalid parameter. That ends the host with an exception-like exit. The A5 decision table already classifies this (row 3), and it is accepted.

## File ownership (parallel with slice K)

R may edit only these files. A needed change outside them stops the task and is reported.
- `crates/emax-hle/src/imports/api_crt.rs`
- `crates/emax-hle/src/imports/msvc_runtime.rs`
- `crates/emax-hle/src/crt.rs` (new), and anything under `crates/emax-hle/src/crt/` (new)
- `crates/emax-hle/src/lib.rs`: exactly one added line, `pub mod crt;`
- `test-titles/basic/**` and `xtask/src/gen_test_title.rs`, only for the new `runtime-fixture` feature, its `argv` mode and its output
- `crates/emax-launcher/tests/run_test_title.rs`, only for the new `argv` fixture case
- `crates/emax-loader/src/bind.rs`, only inside `#[cfg(test)]`, and only for cases that assert a trap on a name this slice moves. Those are the startup-era assertions on `_configure_narrow_argv`, `__setusermatherr`, the onexit pair and similar. Each case switches to a name that still traps, such as `exit`, `fopen` or `_purecall`, so the coverage stays. A case is never deleted.

K owns `imports/api_core.rs`, `imports/ext_ms.rs`, `kernelx.rs` and `kernelx/**`. Neither slice edits `imports/mod.rs`, `imports/platform.rs`, `title.rs`, `Cargo.toml` files, `emax-loader` or the audit slices' files.

## Acceptance

- Every forwarded row resolves through the production binder to the same-named export of its System32 DLL. A test iterates the family's rows and checks the export exists on the test machine; hosted CI has the VC++ runtime.
- Each family file's roster test pins the exact reviewed rows. Removing or retargeting any row turns a named test red.
- Every exception-set name has a negative-control assertion that it keeps the trap.
- `crt` unit tests cover argv parsing: quoting, backslashes, empty args, no ` -- `, the explicit code page 1252 cases, and the expanded-mode deviation. The fixture `argv` mode passes in the filtered `test_title` suite.
- `_CxxThrowException` unit tests run through a seam that captures the `RaiseException` arguments instead of raising. They check the code, the flags, the four parameters, and the image base in three cases: the title's base for a `throw_info` inside the title range, `RtlPcToFileHeader`'s base for an address in a loaded system DLL, and 0 for neither. A real title throw is validated by the owner-run observation. A Rust fixture cannot produce MSVC EH data.
- The full gate, `cargo xtask gen-test-title` and the filtered suite are green, with no pending snapshots.
- **Owner-run, local:** the census shows `api_set_crt` and `msvc_runtime` trapping exactly the exception sets (17 rows). The next A5 observation stops past `_configure_narrow_argv`. The C++ throw path is first proven here.

## Left to the builder

- Row order and the wording of comments in the two family files.
- The internal shape of `crt` (pure `build_argv` plus thin `extern "system"` entry points is the expected split).
- How the export-existence test gets the export address. Use the existing test helpers if one fits.

## Follow-ups

- **Data exports that trap.** A missing `msvcp140` data export resolves to a trap thunk, which a title that reads the slot as a vtable or an id never calls; the failure surfaces somewhere unrelated. The loader should fail the bind with a typed `BindError` for a required data export instead (owner: loader).
- **Title-owned WinMain command line.** Most titles are WinMain titles, so the next argv follow-up is making `_get_narrow_winmain_command_line` and `_get_wide_winmain_command_line` return the title-owned line instead of the host form.
