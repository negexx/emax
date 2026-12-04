# Phase 1 core imports (slice K) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bind the title's core Windows imports: 68 forwards, 14 HLE entry points and 1 counted stub. Keep 2 deliberate traps and 21 file traps for slice F.

**Architecture:** Forwards use the binder's `RequiredSystemDll` path: `api-ms-win-core-*` to `kernel32.dll`, `com-l1-1-0` to `combase.dll`, and `ext-ms-win-rtcore-ntuser-*` to `user32.dll`. Two new kernelx submodules add HLE.
- `module.rs`: module queries that answer for the title, from `emax_hle::title`, and library loading restricted to System32 with handle tracking.
- `appnotify.rs`: no-op app-state registrations.

`synch-l1-2-0!Sleep` reuses `kernelx::Sleep`.

**Tech Stack:** Rust 2024, `windows::core::link!`, `tracing`, `cargo-nextest`.

**Spec:** `docs/superpowers/specs/2026-12-03-phase1-core-imports-design.md`

## Global Constraints

- **Base:** `refactor/hle-import-families` at `1c1cabe` or later. It contains:
  - the family split
  - `emax_hle::title`: `module()`, `TitleModule::{base, size, path, contains}` and `TitleVa`
  - `tracing` in `emax-hle`
  - `imports::test_support::system_export`
- **Files you may edit:**
  - `crates/emax-hle/src/imports/api_core.rs` and `crates/emax-hle/src/imports/ext_ms.rs`
  - `crates/emax-hle/src/kernelx.rs`: only `mod`/`pub use` lines and the `mod kernel32` `link!` block
  - `crates/emax-hle/src/kernelx/module.rs` and `crates/emax-hle/src/kernelx/appnotify.rs` (new)
  - `crates/emax-hle/tests/core_imports.rs` (new, optional)
  - `crates/emax-loader/src/bind.rs`: only inside `#[cfg(test)]`, only `an_unlisted_processthreads_symbol_still_traps` and the `handle-l1-1-0!CloseHandle` case of `core_contract_file_import_binds_hooks_only_in_an_overlay_boot`

  Any other change stops the task and is reported. Slice R is editing `api_crt.rs`, `msvc_runtime.rs`, `crt.rs`, `lib.rs`, the test title and other `bind.rs` test cases in parallel.
- **Never** edit `Cargo.toml` files, `imports/mod.rs`, `imports/platform.rs`, `title.rs`, or non-test `emax-loader` code. The table-wide memory-mutation invariant in `imports/mod.rs` must stay green untouched.
- **Win32 calls** use `windows::core::link!`. Every `unsafe` block has a `// SAFETY:` comment.
- **The local listing** is `target/boot-imports/round2-imports.csv`. It is input only. Never commit it, quote it, log it, or copy it outside `target/`.
- **`tracing` events** carry fixed text and numbers only, never a module name or path.
- **HLE rows** (exact):
  - `libraryloader-l1-2-0`: `GetModuleHandleA`, `GetModuleHandleW`, `GetModuleFileNameA`, `GetModuleFileNameW`, `LoadLibraryExA`, `LoadLibraryExW`, `GetProcAddress`, `FreeLibrary`
  - `libraryloader-l1-2-1`: `LoadLibraryW`
  - `psm-appnotify-l1-1-0`: `RegisterAppStateChangeNotification`, `UnregisterAppStateChangeNotification`
  - `psm-appnotify-l1-1-1`: `RegisterAppConstrainedChangeNotification`, `UnregisterAppConstrainedChangeNotification`
  - `synch-l1-2-0!Sleep`, bound to `kernelx::Sleep`
- **Counted stub:** `windowserrorreporting-l1-1-0!WerRegisterFile`, returning 0.
- **Kept traps:** `processthreads-l1-1-0!TerminateProcess` and `errorhandling-l1-1-0!UnhandledExceptionFilter`.
- **F-owned traps:** every listed `file-l1-1-0` name except `FileTimeToLocalFileTime` and `LocalFileTimeToFileTime` (20 names), plus `file-l2-1-0!MoveFileExW`.
- **Counts that must hold:** 106 listed trapping rows. Forwards are 68: kernel32 54, combase 7, user32 7. Then HLE 14, stub 1, kept traps 2, F 21.
- **Commits** are conventional and end with the project's DeepSeek co-author trailer. Do not push or open a PR.

## Review Focus

1. **A path-qualified or relative name passed to `LoadLibrary*`** (`..\x.dll`, `C:\game\x.dll`, `x.dll` that exists only beside the title). It must be refused, never loaded from outside System32. Task 3 pins the separator refusal and the forced `LOAD_LIBRARY_SEARCH_SYSTEM32`.
2. **`FreeLibrary` on a `GetModuleHandle` result or an unknown value** (a host module). It must return `TRUE` and never drop a host reference. Task 3 pins it.
3. **`GetModuleFileName*` with a buffer one character too small**: Win32 truncation, the null terminator, the return value equal to `nSize`, and `ERROR_INSUFFICIENT_BUFFER`. Task 3 pins the A and W forms at sizes 0, `len`, and `len + 1`.
4. **`GetProcAddress` by ordinal** (a low-word pointer) on the title's base, or on a forwarded module. On the title it returns null with `ERROR_PROC_NOT_FOUND` without reading the pointer. On another module it forwards unchanged. Task 3 pins both.
5. **A null `Registration` out-pointer to an appnotify register call.** It returns `ERROR_INVALID_PARAMETER` (87) and writes nothing. Task 4 pins it.

---

### Task 1: Forward the core and extension contracts

**Files:**
- Modify: `crates/emax-hle/src/imports/api_core.rs` (rows and tests)
- Modify: `crates/emax-hle/src/imports/ext_ms.rs` (rows, a new test module, the module doc)
- Modify: `crates/emax-loader/src/bind.rs` (the two named `#[cfg(test)]` cases only)

**Interfaces:**
- Consumes: `crate::imports::test_support::system_export(dll, symbol) -> Option<usize>`, `crate::kernelx::Sleep`.
- Produces:
  - `const CORE_FORWARDS: [(&str, &str, &str); 61]`: contract, symbol, target. That is 54 `kernel32.dll` rows and 7 `combase.dll` rows.
  - `const EXT_FORWARDS: [(&str, &str); 7]`: target `user32.dll`.

- [ ] **Step 1: Derive the lists from the listing.**
  - Start from the 106 trapping rows of `api_set_core` and `ext_ms`. Remove the HLE, stub, kept-trap and F-owned names.
  - Expect 61 core forwards (54 kernel32, 7 combase) and 7 ext forwards. If a count differs, stop and report.
  - The existing `kernelx` `WaitForSingleObject` row under `synch-l1-1-0` already exists and is not in the list.

- [ ] **Step 2: Write the failing tests.**
  - **In `api_core.rs`:**
    - `core_forwards_are_required_rows_that_exist`: for each entry, `lookup` gives `Rule::RequiredSystemDll { dll: target, symbol }` with kind `SystemDll`, across the four spelling variants, and `system_export(target, symbol).is_some()`.
    - `core_sleep_contract_binds_the_kernelx_forward`: `lookup("api-ms-win-core-synch-l1-2-0", Name("Sleep"))` is `Rule::Hle(kernelx::Sleep as *const ())`.
    - `core_wer_registration_is_a_counted_stub`: `WerRegisterFile` is `Rule::Stub { ret: 0 }`.
    - `core_kept_and_file_traps_have_no_rule`: `TerminateProcess`, `UnhandledExceptionFilter` and all 21 F-owned names, each under its listed contract, give `None` from `lookup`.
    - `core_rows_are_exactly_the_reviewed_roster`: the `ROWS` of `api_core.rs` equal the existing startup rows plus these rows, in order. Removing or retargeting one fails it.
  - **In `unlisted_startup_names_and_memory_mutations_have_no_rule`:** remove only the `OpenThread` case. Keep `ExitProcess`, `TerminateProcess`, `RaiseException`, `SetErrorMode`, `SetThreadContext` and the kernel32/kernelbase mutation aliases.
  - **In `ext_ms.rs`:** `ext_forwards_are_required_user32_rows_that_exist` and `ext_rows_are_exactly_the_reviewed_roster`.

- [ ] **Step 3: Run and see it fail.**
  - Run: `cargo nextest run -p emax-hle core_ ext_`
  - Expected: FAIL.

- [ ] **Step 4: Add the rows.**
  - Each forward is `Rule::RequiredSystemDll { dll: "<target>", symbol }` under the exact contract, without `.dll`.
  - Also add the `Sleep` HLE row and the `WerRegisterFile` stub.
  - Group by contract with one comment each. The `handle-l1-1-0!CloseHandle` row's comment states the spec's overlay limit, in one sentence: "under `--overlay` this forward can close an overlay-registry handle; slice F routes it through the hooks before any overlay observation".
  - Update the `ext_ms.rs` module doc so it no longer says "empty".

- [ ] **Step 5: Run and see it pass.**
  - Run: `cargo nextest run -p emax-hle`
  - Expected: PASS, including `family_ownership_*` and `core_contract_no_system_dll_row_reaches_a_memory_mutation`.

- [ ] **Step 6: Update the two loader test cases.**
  - In `an_unlisted_processthreads_symbol_still_traps`, switch `OpenThread` to `TerminateProcess` and keep every assertion.
  - In the `handle-l1-1-0!CloseHandle` case of `core_contract_file_import_binds_hooks_only_in_an_overlay_boot`, assert `BindRule::SystemDll` in both overlay modes, which is the new forward. Keep the file-name cases unchanged.
  - Run: `cargo nextest run -p emax-loader`
  - Expected: PASS.

- [ ] **Step 7: Commit.**
  - Message: `feat: forward the title's core Windows and user32 imports`.
  - The body states the counts and the kept traps.

### Task 2: (folded into Task 3)

The `kernel32` links have no user until Task 3, and clippy `-D warnings` rejects unused code. So Task 3 adds them in the same commit. Task 2 has no commit of its own. Task 4 adds `mod appnotify;` itself.

**Links Task 3 adds** (in `crates/emax-hle/src/kernelx.rs`: the `mod kernel32` block, plus the `mod module;` line), with the Win32 x64 signatures from Microsoft Learn:
  - `GetModuleHandleW(*const u16) -> *mut c_void`
  - `GetModuleFileNameW(*mut c_void, *mut u16, u32) -> u32`
  - `LoadLibraryExW(*const u16, *mut c_void, u32) -> *mut c_void`
  - `GetProcAddress(*mut c_void, *const u8) -> *mut c_void`
  - `FreeLibrary(*mut c_void) -> i32`
  - `SetLastError(u32)`
  - `MultiByteToWideChar(u32, u32, *const u8, i32, *mut u16, i32) -> i32` and `WideCharToMultiByte(u32, u32, *const u16, i32, *mut u8, i32, *const u8, *mut i32) -> i32`

  The A entry points convert to UTF-16 and call the W forms. `#[allow(dead_code)]` is not allowed.

### Task 3: Module queries that answer for the title

**Files:**
- Modify: `crates/emax-hle/src/kernelx.rs` (the Task 2 links and `mod module;`)
- Create: `crates/emax-hle/src/kernelx/module.rs`
- Modify: `crates/emax-hle/src/imports/api_core.rs` (9 HLE rows and tests)

**Interfaces:**
- Consumes: `crate::title::{module, TitleModule, TitleVa}`, the Task 2 links.
- Produces (in `kernelx::module`).

  Pure, unit-tested:
  - `pub fn names_title(name: &[u16], title: &TitleModule) -> bool`. ASCII-case-insensitive. It matches the title's file name with or without `.exe`, or a name equal to the title's absolute path.
  - `pub fn has_path_separator(name: &[u16]) -> bool`, for `\`, `/` and `:`.
  - `pub fn rewrite_load_flags(flags: u32) -> u32`. It clears `0x8 | 0x100 | 0x200 | 0x400 | 0x800 | 0x1000 | 0x2000 | 0x4000`, then sets `0x800`.
  - `pub fn copy_path_w(path: &[u16], buffer: &mut [u16]) -> (u32, Option<u32>)`. It returns `GetModuleFileNameW`'s return value and the last error to set, using `ERROR_INSUFFICIENT_BUFFER` = 122.
  - `pub struct LoadedModules`, with `fn issued(&mut self, handle: usize)` and `fn release(&mut self, handle: usize) -> bool`. `release` returns true when the handle was counted, decrements it, and removes it at zero.

  Entry points (`pub unsafe extern "system"`, Win32 signatures): `GetModuleHandleA/W`, `GetModuleFileNameA/W`, `LoadLibraryExA/W`, `LoadLibraryW`, `GetProcAddress`, `FreeLibrary`.

  Error codes: `ERROR_MOD_NOT_FOUND` = 126, `ERROR_PROC_NOT_FOUND` = 127, `ERROR_INVALID_PARAMETER` = 87.

- [ ] **Step 1: Write the failing unit tests in `module.rs`, against a local `TitleModule::new(TitleVa::new(0x1_4000_0000), 0x20_0000, Path::new(r"C:\t\game.exe"))`.**
  - `names_title_matches_file_name_with_or_without_exe_in_any_case`: `game.exe`, `GAME`, `Game.EXE` and `C:\t\game.exe` are true. `game.dll`, `kernel32.dll` and `C:\u\game.exe` are false.
  - `has_path_separator`: `a\b`, `a/b` and `C:x` are true. `version.dll` is false.
  - `rewrite_load_flags`:
    - `0x0` gives `0x800`, and `0x8` gives `0x800`.
    - `0x2 | 0x200` (data file plus the application dir) gives `0x2 | 0x800`.
    - `0x20` gives `0x20 | 0x800`.
  - `copy_path_w_follows_win32_truncation`:
    - for path length L, with buffer L+1, it returns `(L, None)`, a terminated copy;
    - with buffer L, it returns `(L, Some(122))`, holding L-1 characters and a terminator;
    - with buffer 0, it returns `(0, Some(122))`.
  - `loaded_modules_release_only_what_was_issued`:
    - issued twice then released three times gives true, true, false;
    - an unknown handle gives false.
  - **Entry points, in a process with no published title** (cargo tests never publish):
    - `GetModuleHandleW(null)` equals the test process's own `GetModuleHandleW(null)`.
    - `LoadLibraryExW("version.dll", null, 0)` is non-null, and `FreeLibrary` on it returns non-zero.
    - `LoadLibraryW("..\\version.dll")` is null with last error 126.
    - `LoadLibraryExW("version.dll", 1 as _, 0)` is null with last error 87.
    - `FreeLibrary(GetModuleHandleW("kernel32.dll"))` returns non-zero, and kernel32 stays loaded (a second `GetModuleHandleW` is non-null).
    - `GetProcAddress` on a forwarded module, by name and by ordinal, equals `kernel32`'s answer.
  - **Answers for a published title:** test the decision layer with an injected `Option<&TitleModule>`.
    - Make each entry point a thin wrapper over a `fn ..._for(title: Option<&TitleModule>, ...)`, and test that function.
    - With the title: the null handle maps to the base; the title's name maps to the base; `GetModuleFileNameW(base)` copies the path; `GetProcAddress(base, ...)` gives null and 127 without reading the name pointer (pass an ordinal and a dangling low pointer); `FreeLibrary(base)` gives TRUE and nothing is released.

- [ ] **Step 2: Run and see it fail.**
  - Run: `cargo nextest run -p emax-hle kernelx::module`
  - Expected: FAIL.

- [ ] **Step 3: Implement `module.rs`.**
  - One `Mutex<LoadedModules>` static holds the issued handles.
  - The A forms convert with `MultiByteToWideChar(CP_ACP)` and delegate to the W forms. `GetModuleFileNameA` narrows the path with `WideCharToMultiByte(CP_ACP, …, "?")` and applies the same truncation rule to bytes.
  - Refusals emit `tracing::debug!("module load refused: outside System32")` or `"…invalid file handle"`. No names appear in either.

- [ ] **Step 4: Add the 9 HLE rows and pin them.**
  - Test `core_module_rows_bind_the_title_aware_entry_points`: each row's address equals its `module::` function, under the exact contract (`LoadLibraryW` under `-l1-2-1`).
  - Extend `core_rows_are_exactly_the_reviewed_roster`.

- [ ] **Step 5: Run and see it pass.**
  - Run: `cargo nextest run -p emax-hle`
  - Expected: PASS.

- [ ] **Step 6: Commit.**
  - Message: `feat: answer module queries for the title and load only from System32`.

### Task 4: App-state notifications

**Files:**
- Create: `crates/emax-hle/src/kernelx/appnotify.rs`
- Modify: `crates/emax-hle/src/kernelx.rs` (the `mod appnotify;` and `pub use` lines)
- Modify: `crates/emax-hle/src/imports/api_core.rs` (4 HLE rows and tests)

**Interfaces:**
- Produces (in `kernelx::appnotify`, `pub unsafe extern "system"`):
  - `RegisterAppStateChangeNotification(routine: *const c_void, context: *mut c_void, registration: *mut *mut c_void) -> u32`
  - `UnregisterAppStateChangeNotification(registration: *mut c_void)`
  - `RegisterAppConstrainedChangeNotification`, with the same shape as the register function
  - `UnregisterAppConstrainedChangeNotification`, with the same shape as the unregister function

- [ ] **Step 1: Write the failing tests.**
  - Two registrations give `ERROR_SUCCESS` (0), with distinct non-null tokens.
  - A routine that panics when called is never called.
  - A null `registration` gives 87 and nothing is written.
  - Unregister of an issued token, of an unknown token, and of null all return without effect.
  - The 4 rows bind these functions under their exact contracts. Extend `core_rows_are_exactly_the_reviewed_roster`.

- [ ] **Step 2: Run and see it fail.**
  - Run: `cargo nextest run -p emax-hle appnotify`
  - Expected: FAIL.

- [ ] **Step 3: Implement.**
  - Tokens come from a process-wide `AtomicUsize` starting at 1, cast to a pointer.
  - The module doc states why it is a no-op (a desktop host is never suspended or constrained) and records the 2026-12-03 measurement: no desktop export exists.

- [ ] **Step 4: Run and see it pass.**
  - Run: `cargo nextest run -p emax-hle`
  - Expected: PASS.

- [ ] **Step 5: Commit.**
  - Message: `feat: accept app-state registrations the desktop never signals`.

### Task 5: Full gate and hand-back

- [ ] **Step 1:** Run the full gate from the opencode prompt. Every command must exit 0, with no pending snapshots.
- [ ] **Step 2:** Run the count check. Through `lookup`, every `api_set_core`/`ext_ms` row of the listing resolves as follows:
  - forwards: `RequiredSystemDll`
  - HLE rows: `Hle`
  - `WerRegisterFile`: `Stub`
  - the 23 kept and F names: `None`

  Use a throwaway local script under `target/`, and do not commit it. Report only the counts (68/14/1/23), never names.
