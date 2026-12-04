# Phase 1 runtime imports (slice R) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bind the title's C and C++ runtime imports. That is 259 System32 forwards, 4 HLE entry points and 4 counted stubs, with 17 deliberate traps kept, so the real title boots past `_configure_narrow_argv`.

**Architecture:** The binder's existing `RequiredSystemDll` path covers every forward. `api-ms-win-crt-*` rows go to `ucrtbase.dll`, and `vcruntime140`/`vcruntime140_1`/`msvcp140` rows go to the same-named System32 DLL. A new `emax_hle::crt` module adds the title-owned argv (`_configure_narrow_argv`, `__p___argc`, `__p___argv`) and an HLE `_CxxThrowException` that supplies the image base from `emax_hle::title`. A new `runtime-fixture` test title proves argv through the real child host.

**Tech Stack:** Rust 2024, the `windows` crate's `windows::core::link!`, `tracing`, `cargo-nextest`, the generated test title (`cargo xtask gen-test-title`).

**Spec:** `docs/superpowers/specs/2026-12-03-phase1-runtime-imports-design.md`

## Global Constraints

- **Base:** `refactor/hle-import-families` at `1c1cabe` or later. It contains the family split, `emax_hle::title` (base, size, path, `contains`), `tracing` in `emax-hle`, and `imports::test_support::system_export`.
- **Files you may edit:**
  - `crates/emax-hle/src/imports/api_crt.rs` and `crates/emax-hle/src/imports/msvc_runtime.rs`
  - `crates/emax-hle/src/crt.rs` (new)
  - `crates/emax-hle/src/lib.rs`: only the line `pub mod crt;`
  - `test-titles/basic/**` and `xtask/src/gen_test_title.rs`: only for `runtime-fixture`
  - `crates/emax-launcher/tests/run_test_title.rs`: only for the `argv` case
  - `crates/emax-loader/src/bind.rs`: only `#[cfg(test)]` cases that assert a trap on a name this slice moves

  Any other change stops the task and is reported. Slice K is editing `api_core.rs`, `ext_ms.rs` and `kernelx*` in parallel.
- **Never** edit `Cargo.toml` files, `imports/mod.rs`, `imports/platform.rs`, `title.rs`, or non-test `emax-loader` code.
- **Win32 calls** use `windows::core::link!`. Every `unsafe` block has a `// SAFETY:` comment.
- **The local listing** is `target/boot-imports/round2-imports.csv` (columns `id,family,dll,import,rule,first_stop`). It is input only. Never commit it, quote it in a commit message, log it, or copy it outside `target/`. Rows carry the DLL name as the import table spells it, lowercased and without `.dll`, plus the exact import name.
- **`tracing` events** carry fixed text and numbers only, never a path, a module name or an import name.
- **Exception sets** (exact names, from the spec). These keep the trap:
  - **Terminating:** `exit`, `_exit`, `_cexit`, `_c_exit`, `abort`, `terminate`, `_seh_filter_exe`, `_invalid_parameter_noinfo`, `_invalid_parameter_noinfo_noreturn`, `__std_terminate`, `_purecall`.
  - **Left to slice F:** `fopen`, `_wfopen`, `remove`, `_wstat64`, and both `msvcp140` names starting `?_Fiopen@std@@`.
- **HLE rows:** `_configure_narrow_argv`, `__p___argc`, `__p___argv` (all `api-ms-win-crt-runtime-l1-1-0`), and `vcruntime140!_CxxThrowException`.
- **Counted stubs returning 0:** `_initialize_narrow_environment`, `__setusermatherr`, `_set_invalid_parameter_handler`, `_set_purecall_handler`. Each goes under the contract or DLL the listing names.
- **Counts that must hold:**
  - 284 listed trapping rows across `api_set_crt` and `msvc_runtime`
  - 259 forwards, 4 HLE, 4 stubs, 17 kept traps
- **Commits** are conventional and end with the project's DeepSeek co-author trailer. Do not push or open a PR.

## Review Focus

1. **A forwarded export missing on an older Windows or VC++ redistributable.** The row must still bind the trap, not a stub. Task 1 and Task 3 assert every forward is `RequiredSystemDll`; `SystemDll` would install the `E_FAIL` stub.
2. **A data export (`??_7…` vtable, `?id@…`) bound to the optional stub.** The title would read a code address as data. Task 3 asserts that every `msvcp140` row, including data names, is `RequiredSystemDll`.
3. **An exception-set name forwarded by accident**, for example through a broad filter when the implementer generates rows from the listing. Tasks 1 and 3 have one negative control per exception name, through `lookup`.
4. **argv when the host line has no ` -- `, or quotes around `--`.** Task 2 pins both: argv is `[title]`, and a quoted `"--"` still counts as the separator token, matching how the host builds the line.
5. **A `throw_info` pointer just outside the title image** (base + size). It must not take the title's base. Task 4 pins the boundary.

---

### Task 1: Forward the `api-ms-win-crt-*` surface

**Files:**
- Modify: `crates/emax-hle/src/imports/api_crt.rs` (rows and tests)
- Modify: `crates/emax-loader/src/bind.rs` (`#[cfg(test)]` cases only)

**Interfaces:**
- Consumes: `crate::imports::test_support::system_export(dll: &str, symbol: &str) -> Option<usize>`, `super::{ImportRule, Key, Rule, RuleTable}`.
- Produces: `const CRT_FORWARDS: [(&str, &str); 128]` in `api_crt.rs` tests (the count derived in Step 1). Task 2 appends its HLE and stub rows to the same file.

- [ ] **Step 1: Derive the forward list from the listing.** Run this from the worktree, without committing anything, and note the count it prints:
  ```powershell
  Import-Csv target/boot-imports/round2-imports.csv | Where-Object { $_.family -eq 'api_set_crt' -and $_.rule -eq 'trap' } | Measure-Object
  ```
  - Expect 147. Remove the 9 CRT terminating names, the 4 F names, the 3 HLE names and the 3 CRT stub names (`_initialize_narrow_environment`, `__setusermatherr`, `_set_invalid_parameter_handler`; the fourth stub, `_set_purecall_handler`, is a `vcruntime140` import and belongs to Task 3). **Expect 128 forwards.**
  - If a count differs, stop and report.

- [ ] **Step 2: Write the failing tests in `api_crt.rs`.**
  - `crt_forwards_are_required_ucrtbase_rows_that_exist`: for each `(contract, symbol)` in `CRT_FORWARDS`, check four things:
    - `lookup(contract, ImportKey::Name(symbol))` returns kind `SystemDll` with rule `Rule::RequiredSystemDll { dll: "ucrtbase.dll", symbol }`;
    - the same holds for the `.dll` and upper-case spellings;
    - `system_export("ucrtbase.dll", symbol).is_some()`;
    - the row is in `ROWS` with the exact contract spelling.
  - `crt_contract_rows_are_exactly_the_reviewed_roster`: extend the existing test so `CONTRACTS` covers every `api-ms-win-crt-*` contract in `CRT_FORWARDS`. The expected list is startup rows plus `CRT_FORWARDS`, in row order. Removing any row must fail it.
  - `crt_kept_traps_have_no_rule`: each of the 13 CRT exception names (9 terminating + 4 F) under the contract the listing gives it, plus the existing negative controls. `lookup` must return `None`.
  - In `crt_terminating_and_bypassing_functions_have_no_rule`, remove the cases this slice now forwards. These are `_initialize_onexit_table` and `_register_onexit_function` (the onexit tables are caller-owned memory), and the stdio names `fwrite`, `fclose`, `__acrt_iob_func`, `__stdio_common_vfprintf`, which now forward because only the standard streams exist before F. Keep every name that is still unbound (`_wsopen_s`, `_open`, `_read`, `_wremove`, `_wmkdir`, `_access`, `_wfindfirst64i32`, `getenv`, `_wgetenv`, `system`, `_wsystem`, `_beginthread*` and the rest).

- [ ] **Step 3: Run and see it fail.**
  - Run: `cargo nextest run -p emax-hle crt_`
  - Expected: FAIL. The forwards have no rows yet.

- [ ] **Step 4: Add one `ImportRule` per `CRT_FORWARDS` entry.**
  - Each is `dll: "<contract without .dll>"`, `key: Key::Name("<symbol>")`, `rule: Rule::RequiredSystemDll { dll: "ucrtbase.dll", symbol: "<symbol>" }`.
  - Group the rows by contract, with one short comment per group saying why the group is safe to share. Use the spec's Decisions section (stdio on standard streams only, onexit on caller tables, and so on).

- [ ] **Step 5: Run the slice's tests and see them pass.**
  - Run: `cargo nextest run -p emax-hle`
  - Expected: PASS.

- [ ] **Step 6: Switch the loader test cases this task breaks.**
  - Run `cargo nextest run -p emax-loader`. Every red test whose assertion names a symbol now in `CRT_FORWARDS` gets that symbol replaced by a still-unbound name from the same contract (`exit`, `fopen`, `_wsopen_s`, `getenv`, `_beginthreadex`).
  - Never delete a case. Rerun until green.

- [ ] **Step 7: Commit.**
  - Message: `feat: forward the title's C runtime imports to ucrtbase`.
  - The body states the count (128) and the kept exceptions.

### Task 2: Title-owned argv and the shared-state stubs

**Files:**
- Create: `crates/emax-hle/src/crt.rs`
- Modify: `crates/emax-hle/src/lib.rs` (add `pub mod crt;`)
- Modify: `crates/emax-hle/src/imports/api_crt.rs` (3 HLE rows, 3 stub rows, and tests)
- Modify: `crates/emax-loader/src/bind.rs` (`crt_shared_environment_and_argv_setup_remain_unbound` only)

**Interfaces:**
- Consumes: `emax_hle::title::module() -> Option<&'static TitleModule>`, `TitleModule::path() -> &Path`.
- Produces (in `crt.rs`):
  - `pub fn title_args(command_line: &[u16]) -> Vec<Vec<u16>>`: the parsed tokens after the first token equal to `--`, excluding argv[0]. Empty when there is no `--`.
  - `pub fn to_narrow(arg: &[u16], code_page: u32) -> (Vec<u8>, bool)`: the bytes and whether any character was replaced.
  - `pub fn build_argv(title_path: &Path, command_line: &[u16], code_page: u32) -> (Vec<Vec<u8>>, bool)`: argv[0] is the path, then `title_args`, all narrowed. The flag is true if any argument was lossy.
  - `pub unsafe extern "C" fn configure_narrow_argv(mode: i32) -> i32`, `pub extern "C" fn p_argc() -> *mut i32`, `pub extern "C" fn p_argv() -> *mut *mut *mut c_char`.
  - `pub const EINVAL: i32 = 22;`

- [ ] **Step 1: Write the failing unit tests in `crt.rs`.**
  - `title_args_follow_the_first_double_dash`: `r#"C:\h\emax-host.exe -- --emax-mode=argv"#` gives `["--emax-mode=argv"]`.
  - `title_args_are_empty_without_a_separator`: `r#"C:\h\emax-host.exe"#` gives `[]`. The line `r#"C:\h\emax-host.exe --"#` also gives `[]`.
  - `title_args_use_msvc_quoting`:
    - `r#"h -- "a b" c\"d e\\\"f"#` gives `["a b", "c\"d", "e\\\"f"]`, using the MSVC 2008+ rules (2n backslashes + quote → n backslashes and a quote toggle; 2n+1 → n backslashes and a literal quote).
    - `r#"h "--" x"#` gives `["x"]`.
    - `h -- "" y` gives `["", "y"]`.
  - `to_narrow_reports_lossy_characters`: `to_narrow("é", 1252)` gives `([0xE9], false)`, `to_narrow("Ω", 1252)` best-fits to `([b'O'], false)`, and `to_narrow("Ж", 1252)` gives `([b'?'], true)`.
  - `build_argv_starts_with_the_title_path`: path `C:\t\game.exe`, line `h -- x`, code page 1252 gives `[b"C:\\t\\game.exe", b"x"]`, not lossy.

- [ ] **Step 2: Run and see it fail.**
  - Run: `cargo nextest run -p emax-hle crt::`
  - Expected: compile error or FAIL, because `crt` does not exist yet.

- [ ] **Step 3: Implement `crt.rs`.**
  - **Parsing:** a pure function over UTF-16 with the MSVC rules above. Narrowing uses `WideCharToMultiByte(code_page, 0, …, b"?", &mut used_default)` through `link!`.
  - **`configure_narrow_argv`:**
    - It runs once, under a `OnceLock` holding the leaked `Vec<CString>` and a pointer array ending in null. It stores `argc` and the array pointer in two process-lifetime cells that `p_argc`/`p_argv` return. Before configure, those cells read 0 and null.
    - It reads the process line through a `GetCommandLineW` link and uses `CP_ACP` (0).
    - `mode == 2` (expanded) emits `tracing::debug!(mode, "argv wildcard expansion is not supported; unexpanded")`.
    - A lossy argument emits `tracing::debug!("a title argument is not representable in the ANSI code page")`.
    - With no published title it emits `tracing::warn!` and returns `EINVAL`. A second call returns 0 without rebuilding.

- [ ] **Step 4: Add the HLE and stub rows, and pin them in tests.**
  - Add `Rule::Hle(crt::configure_narrow_argv as *const ())` and the same for `p_argc` and `p_argv`, under `api-ms-win-crt-runtime-l1-1-0`.
  - Add `Rule::Stub { ret: 0 }` for the three CRT stub names: `api-ms-win-crt-runtime-l1-1-0!_initialize_narrow_environment`, `api-ms-win-crt-math-l1-1-0!__setusermatherr` and `api-ms-win-crt-runtime-l1-1-0!_set_invalid_parameter_handler`.
  - Tests:
    - `crt_argv_rows_bind_the_title_owned_entry_points` checks each row's address equals the `crt` function.
    - `crt_shared_state_registrations_are_counted_stubs` covers the three CRT stubs, through `lookup`, with spelling variants.
  - Extend `crt_contract_rows_are_exactly_the_reviewed_roster` with these rows.

- [ ] **Step 5: Run and see it pass.**
  - Run: `cargo nextest run -p emax-hle`
  - Expected: PASS.

- [ ] **Step 6: Adjust the loader test `crt_shared_environment_and_argv_setup_remain_unbound`.**
  - Keep the still-unbound names: `_initialize_wide_environment`, `_get_initial_narrow_environment`, `_get_initial_wide_environment`, `_configure_wide_argv` and `__p___wargv`.
  - Replace the moved names (`_initialize_narrow_environment`, `_configure_narrow_argv`, `__p___argc`, `__p___argv`, `__setusermatherr`) with still-unbound ones from the same contracts. Use `_initialize_wide_environment` for runtime and `_matherr` for math.
  - Run: `cargo nextest run -p emax-loader`
  - Expected: PASS.

- [ ] **Step 7: Commit.**
  - Message: `feat: give the title its own argv and keep CRT callbacks host-owned`.

### Task 3: Forward the C++ runtime DLLs

**Files:**
- Modify: `crates/emax-hle/src/imports/msvc_runtime.rs` (rows, the `_set_purecall_handler` stub, and a new test module)

**Interfaces:**
- Consumes: `test_support::system_export`, `super::{ImportRule, Key, Rule, RuleTable}`.
- Produces: `const MSVC_FORWARDS: [(&str, &str, &str); 131]`, holding the import-table DLL (lowercase), the symbol and the System32 target file.

- [ ] **Step 1: Derive the list.**
  - The 137 listed `msvc_runtime` trapping rows, minus `__std_terminate` and `_purecall` (vcruntime140), both `?_Fiopen@std@@` names (msvcp140), `vcruntime140!_CxxThrowException` (Task 4) and the `vcruntime140!_set_purecall_handler` stub. **Expect 131.**
  - The target file is `<dll>.dll`: `vcruntime140.dll`, `vcruntime140_1.dll` or `msvcp140.dll`. If a count differs, stop and report.

- [ ] **Step 2: Write the failing tests.**
  - `msvc_forwards_are_required_rows_that_exist`: for each entry, check that `lookup` gives `Rule::RequiredSystemDll { dll: target, symbol }` with spelling variants, and that `system_export(target, symbol).is_some()`. This covers data names such as `??_7…` and `?id@…`.
  - `msvc_rows_are_exactly_the_reviewed_roster`: `ROWS` equals `MSVC_FORWARDS` in order, each rule `RequiredSystemDll`, plus the one stub row.
  - `msvc_purecall_handler_registration_is_a_counted_stub`: `lookup("vcruntime140", ImportKey::Name("_set_purecall_handler"))` gives kind `Stub` and `Rule::Stub { ret: 0 }`, with spelling variants (`VCRUNTIME140.dll` included).
  - `msvc_kept_traps_have_no_rule`: `__std_terminate`, `_purecall`, both `_Fiopen` names, and `vcruntime140!_CxxThrowException` all give `None` from `lookup` until Task 4. Task 4 removes that last line.

- [ ] **Step 3: Run and see it fail.**
  - Run: `cargo nextest run -p emax-hle msvc_`
  - Expected: FAIL.

- [ ] **Step 4: Add one `ImportRule` per entry.**
  - Each is `dll: "<dll>"`, `key: Key::Name(<symbol>)`, `rule: Rule::RequiredSystemDll { dll: "<dll>.dll", symbol }`, plus `vcruntime140!_set_purecall_handler` with `Rule::Stub { ret: 0 }`.
  - Group the rows by DLL with one comment each: System32 only, the v14 ABI, and the data exports that need the required form.
  - Update the module doc so it no longer says "empty".

- [ ] **Step 5: Run and see it pass.**
  - Run: `cargo nextest run -p emax-hle`
  - Expected: PASS. The `family_ownership_*` tests also pass.

- [ ] **Step 6: Commit.**
  - Message: `feat: forward the title's C++ runtime imports to System32`.

### Task 4: HLE `_CxxThrowException` with the title's image base

**Files:**
- Modify: `crates/emax-hle/src/crt.rs`
- Modify: `crates/emax-hle/src/imports/msvc_runtime.rs` (one HLE row; update `msvc_kept_traps_have_no_rule`)

**Interfaces:**
- Consumes: `TitleModule::contains(address: TitleVa) -> bool` (wrap the raw pointer with `TitleVa::new(throw_info as usize as u64)`), `TitleModule::base() -> TitleVa`.
- Produces:
  - `pub struct ThrowArguments { pub code: u32, pub flags: u32, pub parameters: [usize; 4] }`
  - `pub fn throw_arguments(object: *mut c_void, throw_info: *const c_void, title: Option<&TitleModule>, pc_to_base: impl Fn(usize) -> usize) -> ThrowArguments`
  - `pub unsafe extern "C" fn cxx_throw_exception(object: *mut c_void, throw_info: *const c_void) -> !`

- [ ] **Step 1: Write the failing tests in `crt.rs`.**
  - The code is `0xE06D7363` and the flags are `EXCEPTION_NONCONTINUABLE` (1) in every case.
  - `parameters[0] == 0x1993_0520`, `[1] == object`, `[2] == throw_info`.
  - `[3]` is:
    - the title's base when `throw_info` is inside the title (`base`, and `base + size - 1`);
    - `pc_to_base(throw_info)` when it is outside (`base + size`, and an address in a system DLL);
    - 0 when the title is `None` and `pc_to_base` returns 0.

- [ ] **Step 2: Run and see it fail.**
  - Run: `cargo nextest run -p emax-hle throw`
  - Expected: FAIL.

- [ ] **Step 3: Implement.**
  - `throw_arguments` is pure.
  - `cxx_throw_exception` calls it with `title::module()`, and with a `pc_to_base` that wraps `RtlPcToFileHeader` (kernel32, through `link!`, returning 0 when null). It then calls `RaiseException` (kernel32, through `link!`) with the four parameters. `RaiseException` with the noncontinuable flag does not return; after it, call `unreachable!` with a message naming that invariant.
  - Doc comment source: Raymond Chen, "Decoding the parameters of a thrown C++ exception (0xE06D7363)", and Microsoft Learn `RaiseException`, `RtlPcToFileHeader`.

- [ ] **Step 4: Add the row and update the tests.**
  - The row is `vcruntime140!_CxxThrowException` with `Rule::Hle(crt::cxx_throw_exception as *const ())`.
  - Remove that name from `msvc_kept_traps_have_no_rule`.
  - Add `msvc_throw_binds_the_title_aware_entry_point`.
  - Extend `msvc_rows_are_exactly_the_reviewed_roster` so it expects this HLE row.

- [ ] **Step 5: Run and see it pass.**
  - Run: `cargo nextest run -p emax-hle`
  - Expected: PASS.

- [ ] **Step 6: Commit.**
  - Message: `feat: raise title C++ exceptions with the title's image base`.

### Task 5: `runtime-fixture` argv mode through the real host

**Files:**
- Create: `test-titles/basic/src/runtime.rs`
- Modify: `test-titles/basic/Cargo.toml` (the feature `runtime-fixture = []`), `test-titles/basic/src/main.rs` (cfg-gated `mod runtime;` and the mode dispatch, as `startup` does)
- Modify: `xtask/src/gen_test_title.rs` (a `runtime` output built with `--features runtime-fixture` into `target/test-titles/runtime`, following `startup-fixture`, plus its baseline-purity assertions)
- Modify: `crates/emax-launcher/tests/run_test_title.rs` (one new test)

**Interfaces:**
- Consumes: Task 2's argv rows.
- Produces: the mode `--emax-mode=argv`. On success it returns `0x45`. It returns `0x68` when `argc != 2`, `0x69` when `argv[0]` does not end in `\basic.exe`, and `0x6A` when `argv[1] != "--emax-mode=argv"`.

- [ ] **Step 1: Write the failing launcher test `run_test_title_argv_is_title_owned`.**
  - Build the `runtime` artifact, as the startup test does. Run it through the real child host with `--emax-mode=argv`.
  - Assert the outcome is `returned` with exit `0x45`, and that the three argv rows were bound `hle` in the report.

- [ ] **Step 2: Run and see it fail.**
  - Run `cargo xtask gen-test-title`, then `cargo nextest run -p emax-launcher --run-ignored only -E 'test(/argv_is_title_owned/)'`.
  - Expected: FAIL, because there is no artifact or mode yet.

- [ ] **Step 3: Implement `runtime.rs`.**
  - Declare `_configure_narrow_argv(mode: i32) -> i32`, `__p___argc() -> *mut i32` and `__p___argv() -> *mut *mut *mut u8` with `#[link(name = "api-ms-win-crt-runtime-l1-1-0", kind = "raw-dylib")]` and `extern "C"`.
  - The mode calls configure with mode 1, then checks the three conditions in order.
  - Add the generator output and its purity assertions, so the baseline, startup, overlay and graphics artifacts' import tables are unchanged.

- [ ] **Step 4: Run and see it pass.**
  - Run: `cargo xtask gen-test-title`
  - Run: `cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail`
  - Expected: PASS, including the existing startup test with its pinned import count.

- [ ] **Step 5: Commit.**
  - Message: `test: prove the title-owned argv through the real child host`.

### Task 6: Full gate and hand-back

- [ ] **Step 1:** Run the full gate from the opencode prompt. Every command must exit 0, and `cargo insta pending-snapshots --workspace` must report none.
- [ ] **Step 2:** Run the count check. Through `lookup`, every `api_set_crt`/`msvc_runtime` row of the listing resolves as follows:
  - forwards: `RequiredSystemDll`
  - HLE rows: `Hle`
  - stubs: `Stub`
  - the 17 exceptions: `None`

  Use a throwaway local script under `target/`, and do not commit it. Report only the four counts (259/4/4/17), never names.
