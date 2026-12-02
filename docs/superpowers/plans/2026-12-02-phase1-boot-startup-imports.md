# Phase 1 boot startup imports — implementation plan

**Goal** Bind the reviewed MSVC startup roster and the core memory, thread and file contracts. Prove a mapped synthetic initializer runs before the next owner-operated observation.

**Spec** [2026-12-02-phase1-boot-startup-imports-design.md](../specs/2026-12-02-phase1-boot-startup-imports-design.md). Read its Key decisions before any task; do not re-decide them.

**Base and branch** `feat/phase1-boot-startup-imports` starts from `origin/main` after PR #24. Protect the pre-existing startup query roster.

**Owned paths** `crates/emax-hle`, `crates/emax-loader`, `crates/emax-pe`, the startup fixture in `test-titles/basic`, its generator in `xtask/src/gen_test_title.rs`, and its test in `crates/emax-launcher/tests/run_test_title.rs`. Census owns launcher product code. Keep the existing public signatures and report schemas. The rule variant and read-only classifier in Task 1 are the new interfaces. Keep dependencies and snapshots stable.

## Conventions for every task

- Rows are `ImportRule { dll: "<contract without .dll>", key: Key::Name("<symbol>"), rule: … }` in `crates/emax-hle/src/imports.rs`, appended at the end of `TABLE` under one comment per task naming the spec. `no_two_rows_share_a_dll_and_key_pair` must stay green.
- For new rows, "ucrtbase" means `Rule::RequiredSystemDll { dll: "ucrtbase.dll", symbol: <same symbol> }`; "kernel32" likewise with `"kernel32.dll"`; "stub" means `Rule::Stub { ret: 0 }`. Retain the 12 existing Kernel32 rows as written.
- Tests are written first and must fail for the stated reason (an assertion, never a compile error). Test names start with `crt_` or `core_contract_` so they can be filtered.
- **Mutation check** (every task): after green, apply the named mutation, run the named test, record that it fails, restore the file (`git diff` must show only the task's change), never commit the mutation.
- Focused runs: use `cargo nextest run -p <affected-package> -E 'test(/crt_|core_contract_/)' --no-tests=fail` where the task adds those tests. Tasks 0 and 7 use their explicit filters. Then run the full gate from the OpenCode prompt.
- Every commit ends with a blank line and `Co-Authored-By: DeepSeek <noreply@deepseek.com>`.

## Task 0 — Carry the unwind fix

**Files** `crates/emax-loader/src/unwind.rs`, `crates/emax-pe/src/exceptions.rs`.

- [ ] Add `unwind_codes_sharing_one_prolog_offset_are_accepted` beside `valid_frame_register_at_zero_offset_is_accepted` in `exceptions.rs`. Use `one_entry_unwind_image(&[0x01, 0x01, 0x03, 0x00, 0x01, 0x34, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00], 0x1000, 0x1010, 0x40)` (prolog 1, saved RBX and 8-byte stack allocation, both active at offset 1). Assert the table parses and `count_of_codes == 3`. Run `cargo nextest run -p emax-pe -E 'test(/unwind_codes_sharing_one_prolog_offset_are_accepted/)' --no-tests=fail` and verify the same-offset assertion fails before carrying the fix.
- [ ] Export the diff of exactly `crates/emax-loader/src/unwind.rs` and `crates/emax-pe/src/exceptions.rs` from the primary checkout with `git -C <primary> diff --binary --output=<temp-patch> HEAD -- <both-paths>`. Check the expected code and test hunks. Run `git apply --check` and `git apply` in the feature worktree. Compare the resulting diff against the exported hunks plus the new test. If the base already contains either change, reconcile that hunk explicitly in the review. Run the new parser test and `cargo nextest run -p emax-loader -E 'test(/unwind_registration_recovers_the_caller_with_equal_offsets_at_both_bases/)' --no-tests=fail`.
- [ ] Mutation: change `code_offset > previous` back to `>=`; the new test and `unwind_registration_recovers_the_caller_with_equal_offsets_at_both_bases` fail. Restore.
- [ ] Commit `fix: accept unwind codes that share a prolog offset`.

## Task 1 — CRT startup runtime → ucrtbase

**Files** `crates/emax-hle/src/imports.rs`, `crates/emax-loader/src/bind.rs`.

**Interfaces**

- Add `Rule::RequiredSystemDll { dll: &'static str, symbol: &'static str }` with `RuleKind::SystemDll`. Factor the existing binder decision into one private function accepting the looked-up rule and an injectable export probe. It returns the internal `(Resolution, BindRule)`. A missing required export yields `(Resolution::Trap, BindRule::Trap)`, a missing optional export keeps the `E_FAIL` stub and `PassthroughUnavailable`, and a System32 directory lookup error propagates.
- Expose `emax_loader::bind::classify_default_import(dll: &str, entry: &emax_pe::ImportEntry) -> Result<BindRule, BindError>`. Derive the lookup key without copying strings, call the same default lookup and binder decision, and return the rule token. Keep mapping, thunks, IAT writes and overlay lookup out of the public interface.
- Share the absolute System32 path, bare-name validation and export lookup. Give the binder ownership of references for installed addresses and balance every successful census-only load with `FreeLibrary`, including a missing symbol. Add a focused lifetime test with an injected acquire/release pair or an isolated subprocess. Classification must never return a callable address.
- Write red tests for required/optional misses and successful lookup with an injected export probe. Verify that only required misses become traps and that both modes propagate the probe error. Mutate the required branch to return the optional fallback and prove the required test fails. Use this same decision in the production binder and classifier.

Rows, contract `api-ms-win-crt-runtime-l1-1-0`, all ucrtbase:

| Symbol | x64 signature | Reason |
| --- | --- | --- |
| `_initterm_e` | `int (_PIFV* first, _PIFV* last)` | Calls each non-null entry, returns the first non-zero; no state. |
| `_initterm` | `void (_PVFV* first, _PVFV* last)` | Calls each non-null entry; no state. |
| `_get_narrow_winmain_command_line` / `_get_wide_winmain_command_line` | `char*` / `wchar_t*` `(void)` | Pointer into the process command line. |
| `_errno` | `int* (void)` | Per-thread slot. |

- [ ] **imports.rs tests (red):** add `const CRT_PASSTHROUGH: [(&str, &str); 5]` (contract, symbol) and `const CRT_STUBS: [(&str, &str); 0] = [];`.
  - `crt_passthrough_rows_resolve_to_the_same_ucrtbase_export`: for each pair and the four spellings used by `the_startup_roster_is_an_exact_api_set_contract_to_kernel32_export_table`, `lookup` returns `RuleSource { kind: SystemDll, rule: RequiredSystemDll { dll: "ucrtbase.dll", symbol } }`. Fails with "… resolves" on the empty CRT roster.
  - `crt_contract_rows_are_exactly_the_reviewed_roster`: compare exact tuples and rule kinds to the union of `CRT_PASSTHROUGH` and `CRT_STUBS`. Every forward uses the same export name as its import, and every stub returns zero. Red today: zero matching rows versus five.
  - `crt_terminating_and_bypassing_functions_have_no_rule` (negative control, green before and after): under `api-ms-win-crt-runtime-l1-1-0`: `exit`, `_exit`, `_Exit`, `quick_exit`, `_cexit`, `_c_exit`, `abort`, `terminate`, `_seh_filter_exe`, `_invalid_parameter_noinfo`, `_invalid_parameter_noinfo_noreturn`, `_set_abort_behavior`, `signal`, `raise`, `system`, `_wsystem`, `_beginthread`, `_beginthreadex`, `_register_onexit_function`, `_initialize_onexit_table`, `_execute_onexit_table`; under `api-ms-win-crt-stdio-l1-1-0`: `fopen`, `_wfopen`, `fwrite`, `fclose`, `__acrt_iob_func`, `__stdio_common_vfprintf`, `_wsopen_s`, `_open`, `_read`; under `api-ms-win-crt-filesystem-l1-1-0`: `remove`, `_wremove`, `_wmkdir`, `_access`, `_wfindfirst64i32`; under `api-ms-win-crt-environment-l1-1-0`: `getenv`, `_wgetenv`. Also `None` for: `("ucrtbase", "_initterm_e")`, `("api-ms-win-crt-heap-l1-1-0", "_initterm_e")`, `("api-ms-win-crt-runtime-l1-1-1", "_initterm_e")`, `("api-ms-win-crt-runtime-l1-1-0", "_INITTERM_E")`, and `lookup("api-ms-win-crt-runtime-l1-1-0", ImportKey::Ordinal(1))`.
- [ ] **bind.rs tests (red):** add helper `bind_api_set_export_from(dll, symbol, host_dll) -> u64` (body of `bind_api_set_export` with `system_export(host_dll, symbol)`), and make `bind_api_set_export` call it with `"kernel32.dll"`.
  - `crt_initterm_e_calls_entries_in_order_and_stops_at_the_first_failure`: table `[Some(ok_a), None, Some(fail_7), Some(never)]` of `Option<unsafe extern "C" fn() -> i32>` backed by `static` atomics; calling the bound `_initterm_e` over `[first, first + 4)` returns 7, `ok_a` ran once, `never` did not run. Bound `_initterm` over `[Some(count), None, Some(count)]` (void entries) runs `count` twice.
  - `crt_initterm_e_calls_code_in_private_executable_memory`: `VirtualAlloc` one RW page, write `B8 2A 00 00 00 C3` (`mov eax, 42; ret`), `VirtualProtect` to `PAGE_EXECUTE_READ`, `FlushInstructionCache` (copy the calls from `thunks.rs`); the bound `_initterm_e` over a one-entry table returns 42; release the page. This is the mapped-title-code shape.
  - `crt_shared_environment_and_argv_setup_remain_unbound`: on the runtime contract, check `_initialize_narrow_environment`, `_initialize_wide_environment`, both `_get_initial_*_environment` getters, both `_configure_*_argv` functions, and `__p___argc`, `__p___argv`, `__p___wargv`. Require `Trap` through the binder and classifier and leave these slots uncalled. Check `__setusermatherr` in the same way under the math contract. Insert a temporary unsafe-policy-forward row for `_get_initial_narrow_environment` and verify the test fails at its rule assertion.
  - `crt_errno_getter_answers_for_the_current_thread`: bound `_errno()` returns a non-null address on the same thread across two calls. Verify the two WinMain getters bind to their own exports.
  - `crt_errno_delay_import_binds_through_the_production_binder`: copy `sysinfo_api_set_delay_import_resolves_through_the_production_binder` with `api-ms-win-crt-runtime-l1-1-0.dll!_errno` and `ucrtbase.dll`.
  - `crt_overlay_boot_binds_the_runtime_rows_identically`: `_initterm_e` fixture bound with `bind_imports_with_overlay` writes the same slot value as with `bind_imports_with_telemetry`.
  - `crt_exit_family_still_traps_through_the_production_binder` (negative control): for `exit`, `_exit`, `abort`, `terminate`, `_seh_filter_exe`, `_invalid_parameter_noinfo` the manifest rule is `BindRule::Trap` and `thunk_count() == 1`. Never call these slots.
- [ ] Expected red: the imports tests fail on missing rows; the bind tests panic in the helper on a `trap` event instead of `system_dll`.
- [ ] Add the five rows. Green.
- [ ] Mutation: delete the `_initterm_e` row → `crt_passthrough_rows_resolve_to_the_same_ucrtbase_export` and `crt_contract_rows_are_exactly_the_reviewed_roster` fail. Add a `("api-ms-win-crt-runtime-l1-1-0", "exit")` ucrtbase row → `crt_terminating_and_bypassing_functions_have_no_rule` and the roster test fail.
- [ ] Commit `feat: bind the CRT startup runtime to ucrtbase`.

## Task 2 — Counted stubs for shared host state

**Files** `crates/emax-hle/src/imports.rs`, `crates/emax-loader/src/bind.rs`.

| Contract | Symbol | x64 signature | Rule | Reason |
| --- | --- | --- | --- | --- |
| `api-ms-win-crt-runtime-l1-1-0` | `_set_app_type` | `void (_crt_app_type)` | stub | GUI app type turns CRT reports into modal boxes in the shared CRT. |
| same | `_crt_atexit` | `int (_PVFV)` | stub | Registration into the host's table; never runs while `exit`/`_cexit` trap. |
| same | `_crt_at_quick_exit` | `int (_PVFV)` | stub | As above, for `quick_exit` (trapped). |
| same | `_register_thread_local_exe_atexit_callback` | `void (_tls_callback_type)` | stub | A second registration calls `terminate`; only `exit` would run it. |
| `api-ms-win-core-errorhandling-l1-1-0` | `SetUnhandledExceptionFilter` | `LPTOP_LEVEL_EXCEPTION_FILTER (LPTOP_LEVEL_EXCEPTION_FILTER)` | stub | The process filter stays host-owned; returns "no previous filter". |

- [ ] **Red:** fill `CRT_STUBS` (four pairs). Add `crt_startup_registrations_are_counted_stubs_returning_zero` for the four CRT stubs and `errorhandling!SetUnhandledExceptionFilter`. The roster test now fails (five versus nine).
- [ ] bind.rs `crt_startup_stubs_bind_counted_thunks`: for each of the five, bind `api_set_import_image` with `Telemetry::attach(bank())`. Assert manifest rule `BindRule::Stub` and `thunk_count() == 1` before calling. Invoke through the declared ABI using correctly typed harmless arguments, assert zero or null for non-void results, and check `counters.count(ImportId::new(0)) == Some(1)` for every stub.
- [ ] Add the five rows. Green.
- [ ] Mutation: retarget `_crt_atexit` to ucrtbase → the stub tests and the roster test fail. Delete the `SetUnhandledExceptionFilter` row → `crt_startup_stubs_bind_counted_thunks` fails at the manifest assertion (it must not reach the call).
- [ ] Commit `feat: stub CRT startup registrations that would change shared host state`.

## Task 3 — CRT heap and startup state setters → ucrtbase

**Files** `crates/emax-hle/src/imports.rs`, `crates/emax-loader/src/bind.rs`.

| Contract | Symbol | x64 signature | Reason |
| --- | --- | --- | --- |
| `api-ms-win-crt-heap-l1-1-0` | `malloc`, `calloc`, `realloc`, `free` | standard C | Process heap, outside the title-memory registry by design. |
| same | `_aligned_malloc` / `_aligned_free` | `void* (size_t, size_t)` / `void (void*)` | Same heap. |
| same | `_callnewh` / `_set_new_mode` / `_query_new_mode` | `int (size_t)` / `int (int)` / `int (void)` | New-handler state; host sets none. |
| `api-ms-win-crt-stdio-l1-1-0` | `_set_fmode` | `errno_t (int)` | Validates and stores the default mode; opens nothing. |
| same | `__p__commode` | `int* (void)` | Address getter. |
| `api-ms-win-crt-locale-l1-1-0` | `_configthreadlocale` | `int (int)` | Calling thread's flag; startup passes the query value 0 by default. |

- [ ] **Red:** extend `CRT_PASSTHROUGH` to 17 pairs (five plus 12). In `crt_heap_round_trips_through_ucrtbase`, verify the named allocator and aligned allocator pairs through the binder. Cover allocation failure without leaking the original allocation on a failed `realloc`. In `crt_state_getters_answer`, check `__p__commode()` is non-null, `_configthreadlocale(0)` returns 1 or 2, and `_query_new_mode()` returns 0 or 1. Use address checks for setters that would mutate the test process's CRT state.
- [ ] Keep `crt_terminating_and_bypassing_functions_have_no_rule` unchanged: its stdio entries are the control that `_set_fmode`/`__p__commode` did not open the family.
- [ ] Add the 12 rows. Green.
- [ ] Mutation: change the `free` row's symbol to `_free_base` → `crt_passthrough_rows_resolve_to_the_same_ucrtbase_export` fails. Add a stdio `fopen` row → the negative control fails.
- [ ] Commit `feat: bind the CRT heap and startup state setters`.

## Task 4 — Core startup queries → kernel32

**Files** `crates/emax-hle/src/imports.rs`, `crates/emax-loader/src/bind.rs`.

| Contract | Symbol | x64 signature | Reason |
| --- | --- | --- | --- |
| `api-ms-win-core-processthreads-l1-1-0` | `GetStartupInfoW` | `void (LPSTARTUPINFOW)` | Fills a caller struct; `WinMain` startup reads the show mode. |
| `api-ms-win-core-errorhandling-l1-1-0` | `GetLastError` / `SetLastError` | `DWORD (void)` / `void (DWORD)` | Calling thread's error slot; the file hooks set the same slot. |
| `api-ms-win-core-memory-l1-1-0` | `VirtualQuery` | `SIZE_T (LPCVOID, PMEMORY_BASIC_INFORMATION, SIZE_T)` | Query only; no registry interaction. |

- [ ] **Red:** preserve `STARTUP_ROSTER` and add a separate exact test table for these four required queries. In `core_contract_startup_queries_bind_kernel32`, use typed, correctly aligned `STARTUPINFOW` and `MEMORY_BASIC_INFORMATION` buffers and `size_of` for their lengths. Check the returned startup-info size, call bound `SetLastError(0x1234)` followed immediately by bound `GetLastError()`, and check the returned information size from `VirtualQuery`. Restore the calling thread's original last-error value.
- [ ] Negative controls (add to `unlisted_startup_names_and_memory_mutations_have_no_rule`): `errorhandling!RaiseException`, `errorhandling!SetErrorMode`, `processthreads-l1-1-0!ExitProcess`, `processthreads-l1-1-0!TerminateProcess` stay `None`.
- [ ] Add the four rows. Green.
- [ ] Mutation: delete the `SetLastError` row → the roster tests fail. Add an `ExitProcess` kernel32 row → the control fails.
- [ ] Commit `feat: bind core startup queries and the last-error pair`.

## Task 5 — Core memory and thread contracts → kernelx forwards

**Files** `crates/emax-hle/src/imports.rs`, `crates/emax-loader/src/bind.rs`.

| Contract | Symbol | Rule |
| --- | --- | --- |
| `api-ms-win-core-memory-l1-1-0` | `VirtualAlloc`, `VirtualFree`, `VirtualProtect` | `Rule::Hle(kernelx::<same> as *const ())` |
| `api-ms-win-core-processthreads-l1-1-0` | `CreateThread` | `Rule::Hle(kernelx::CreateThread as *const ())` |
| `api-ms-win-core-synch-l1-1-0` | `WaitForSingleObject` | `Rule::Hle(kernelx::WaitForSingleObject as *const ())` |

This is the deliberate change the spec argues: the `("api-ms-win-core-memory-l1-1-0", "VirtualAlloc")` case leaves `unlisted_startup_names_and_memory_mutations_have_no_rule`; nothing else in that test changes.

- [ ] **Red:** `core_contract_memory_and_thread_imports_bind_the_kernelx_forwards`: each pair, in all four spellings, resolves to `RuleKind::Hle` with the forward's address. `core_contract_no_system_dll_row_reaches_a_memory_mutation` (invariant, green before and after) covers both passthrough variants and rejects `VirtualAlloc`, `VirtualAllocEx`, `VirtualFree`, `VirtualFreeEx`, `VirtualProtect`, `VirtualProtectEx`, `MapViewOfFile`, `MapViewOfFileEx`, `UnmapViewOfFile` and `CreateFileMappingW`. Test the unsupported contract variants, direct kernel32/kernelbase aliases and unlisted memory operations.
- [ ] bind.rs `core_contract_memory_import_binds_the_registry_forward`: for the three memory names, the production binder writes `emax_hle::kernelx::<name>` into the slot, reports `BindRule::Hle`, and the slot differs from `system_export("kernel32.dll", name)` (pattern: `binding_writes_all_three_kernelx_memory_entry_points`).
- [ ] Move the memory case out of the unlisted test, add the five rows. Green, including `crates/emax-hle/tests/a2_g1_lifetime.rs`.
- [ ] Mutation: retarget the `VirtualAlloc` contract row to kernel32 `SystemDll` → the invariant and both Hle tests fail. Delete the `CreateThread` row → the Hle lookup test fails.
- [ ] Commit `feat: route core memory and thread contracts to the kernelx forwards`.

## Task 6 — Core file contract → overlay hooks (overlay boots only)

**Files** `crates/emax-loader/src/file_hooks.rs`, `crates/emax-loader/src/bind.rs` (tests and the `bind_imports_with_overlay` doc comment only).

**Change** In `file_hooks::lookup`, accept `kernelbase` (all six names, unchanged) or exactly `api-ms-win-core-file-l1-1-0` (only `CreateFileW`, `ReadFile`, `WriteFile`, `DeleteFileW`). Generalize `is_kernelbase` into `fn names_dll(dll: &str, stem: &str) -> bool` with the same suffix and case rules; keep `is_kernelbase` as a one-line caller. Guard `CloseHandle` and `GetLastError` arms with `if kernelbase`. Update the module and function doc comments ("six supported imports" → "six `kernelbase` imports and four file-contract names").

- [ ] **Red:** file_hooks.rs `core_contract_file_names_resolve_to_the_same_hooks` (pure lookup, no install): the four names under the contract in four spellings return the same `Rule::Hle` address as under `kernelbase`. Negative controls in the same test: `file-l1-1-0!CloseHandle`, `file-l1-1-0!GetLastError`, `file-l1-1-0!CreateFileA`, `file-l1-1-0!FindFirstFileW`, `file-l1-2-0!CreateFile2`, `file-l1-1-0` ordinal 1, `handle-l1-1-0!CloseHandle` are `None`.
- [ ] bind.rs `core_contract_file_import_binds_hooks_only_in_an_overlay_boot`: `api_set_import_image("api-ms-win-core-file-l1-1-0.dll", "CreateFileW")` binds to `BindRule::Trap` with `bind_imports_with_telemetry` and to `hook_address("CreateFileW")` with `bind_imports_with_overlay`; `api-ms-win-core-handle-l1-1-0.dll!CloseHandle` is `Trap` in both. Never call the slots.
- [ ] Implement. `overlay_boot_binding_is_explicit` and the ABI child tests stay green unchanged.
- [ ] Mutation: drop the `if kernelbase` guard on `CloseHandle` → the `file-l1-1-0!CloseHandle` control fails. Remove the contract arm → both new tests fail.
- [ ] Commit `feat: route the core file contract to the overlay hooks`.

## Task 7 — Mapped startup fixture

**Files** `test-titles/basic/Cargo.toml`, `test-titles/basic/src/main.rs`, new `test-titles/basic/src/startup.rs`, `xtask/src/gen_test_title.rs`, `crates/emax-launcher/tests/run_test_title.rs`.

- [ ] Add a `startup-fixture` feature and build it in its own directory using the existing graphics variant pattern. Install to `target/test-titles/startup/basic.exe` after delay-import patching. Add an ignored `run_test_title_startup_imports_cross_the_mapped_iat` test using the existing child host and isolated scratch. Run the new filtered test before generating the variant and observe the missing artifact.
- [ ] Add mode `--emax-mode=startup-entry`. Raw-dylib declarations in `startup.rs` import `_initterm_e` and `_crt_atexit` from the exact runtime contract. In the chosen mode, call `_initterm_e` with a project-owned initializer that marks execution and returns zero. Call the counted registration stub with a harmless typed callback. Only return the existing fixture success code when the initializer ran and the registration returned zero.
- [ ] Rebuild and run `cargo nextest run -p emax-launcher --run-ignored only -E 'test(/run_test_title_startup_imports_cross_the_mapped_iat/)' --no-tests=fail`. Use preferred and forced-relocated cases like the graphics fixture test. Require a complete report, the fixture's successful entry return, a `system_dll` initializer row, and a `stub` registration row with one call. Keep the existing basic and inspect snapshot tests green.
- [ ] Mutation: remove the initializer row, rebuild the host, and verify the child reports a matching unresolved-import trap and the success assertion fails. Restore the row and rerun. Check `cargo fmt --manifest-path test-titles/basic/Cargo.toml -- --check` as well as the full gate.
- [ ] Commit `test: exercise startup imports in a mapped synthetic title`.

## Hand-back for the owner

Report the final roster count per contract, the five stubs, and the tested behavior of missing required exports. Hand off the final SHA to census. The owner operates the next real boot under the A5 runbook. Environment, argv setup, `CloseHandle` and `vcruntime140` remain follow-up design work.
