# Phase 1 boot startup imports — design

**Date** 2026-12-02 · **Plan** [2026-12-02-phase1-boot-startup-imports.md](../plans/2026-12-02-phase1-boot-startup-imports.md)

## Intent

The existing A5 draft describes a verified unresolved import during C runtime startup. The identity and time API-set queries are already on `main` via PR #24. This slice adds the reviewed public CRT roster, routes the exact core memory, thread and file contracts through existing wrappers, and carries the local unwind fix. A project-owned fixture provides a mapped-title check for the handoff from UCRT to a title initializer. Initializers can make further imports before `main` or `WinMain`.

## Goals

1. An exact `(contract, symbol)` allowlist for the MSVC `/MD` executable startup path (`mainCRTStartup` → `pre_c_initialization` → `_initterm_e` / `_initterm` → `main`/`WinMain`) and its heap, with every other CRT symbol still trapping.
2. `api-ms-win-core-memory-l1-1-0` mutations, `processthreads-l1-1-0!CreateThread` and `synch-l1-1-0!WaitForSingleObject` bind the existing `kernelx` forwards, so no title memory mutation can bypass the title-memory registry.
3. In an overlay boot only, `api-ms-win-core-file-l1-1-0` `CreateFileW`, `ReadFile`, `WriteFile` and `DeleteFileW` bind the existing copy-on-write file hooks.
4. The unwind fix (equal prolog offsets are legal) lands with a positive test.
5. Required startup exports bind to their real address when available and to the existing trap when missing. Optional HRESULT-returning passthrough keeps its existing behavior. The launcher can ask the loader for the default import's rule without mapping a title.

## Non-goals

- Family or deny-list forwarding, a general API-set resolver, a title-private CRT, argv rewriting, console-specific `VirtualAlloc` flags.
- Terminating paths (`exit` family, `abort`, `terminate`, `_seh_filter_exe`, `_invalid_parameter_noinfo*`): they keep the trap, which already yields a terminal frame naming the import.
- CRT stdio, low-level I/O, filesystem, environment, process and CRT thread creation (`_beginthreadex`); `CloseHandle`; `vcruntime140*.dll` and `msvcp140*.dll` (see Constraints).
- Launcher product code, report and runbook changes belong to boot census. This slice owns only the generated startup fixture's integration test in the launcher.

## Approaches considered

| Approach | Verdict |
| --- | --- |
| One rule per observed trap, one real run each | Rejected: each stop costs a build and a guarded run; the sequence is public and fixed. |
| Forward whole `api-ms-win-crt-*` families to `ucrtbase.dll` | Rejected: `fopen`, `_wsopen_s`, `remove`, `system`, `_beginthreadex` would bypass the overlay and the thread hooks; `exit`/`abort` would end the host without a terminal frame. |
| Title-private CRT (load a second UCRT or HLE the startup functions) | Rejected for now: large, and every startup function already has correct semantics in the process's own UCRT. |
| **Exact rows, required forwards, and counted stubs for selected host-owned state** | **Picked.** The public export roster was checked against the installed Windows downlevel forwarders. The Windows SDK and MSVC CRT sources explain the initializer, argument, environment and exit-state interactions that narrow the roster. |

## Key decisions

- **Shared UCRT.** The disposable MSVC host initializes UCRT before Rust `main`. Its initial environment snapshots can retain the inherited `EMAX_BOOT` value after the host scrubs the Win32 environment. The environment initializer/getter pairs stay trapped until there is a sanitized title-owned environment. The argv configurators can expand wildcards through UCRT's filesystem path, so the configurators and their argc/argv pointer getters also stay trapped. The WinMain command-line getters and `_errno` are in scope. The roster also excludes `__setusermatherr`, which would register a guest callback in shared CRT state. `_initterm(_e)` walk the caller's table.
- **Counted stubs where sharing is harmful.** `_set_app_type` (a GUI app type makes CRT error reports modal message boxes in an unattended child), `_crt_atexit`, `_crt_at_quick_exit`, `_register_thread_local_exe_atexit_callback` (a second registration calls `terminate`), and `SetUnhandledExceptionFilter` (the process filter stays host-owned) return 0. While `exit`/`_cexit` trap, no registered handler could ever run: the host ends through `ExitProcess` or `TerminateProcess`, and UCRT's terminating `DLL_PROCESS_DETACH` only flushes streams. Making exit real requires replacing these stubs first.
- **CRT heap vs title-memory registry.** `malloc` and friends allocate from the process heap without crossing the title's import table, so they never reach the registry, which keeps treating untracked memory as plain Win32. GPU-visible memory comes from `VirtualAlloc`-shaped imports, which now all reach the registry.
- **The memory-contract test change.** `unlisted_startup_names_and_memory_mutations_have_no_rule` currently checks that `api-ms-win-core-memory-l1-1-0!VirtualAlloc` has no rule. Binding the contract to the same `Rule::Hle` forward keeps its mutations in the registry. Replace that case with a table-wide invariant that covers both System32 passthrough variants. Direct `kernel32` and `kernelbase` mutation aliases remain outside the roster.
- **File contract, overlay boots only.** The four names are the same KERNELBASE functions the hooks already implement; non-overlay boots keep the trap, as for `kernelbase`. `CloseHandle` (`api-ms-win-core-handle-l1-1-0`) stays trapped: the hook closes only overlay handles, while the contract also closes thread and event handles, and a native fallback would let the title close host-owned handles.
- **Exact matching.** Contract rows are name-only and contract-exact (`memory-l1-1-1`/`-l1-1-2` do not re-export `VirtualAlloc` in the forwarders); ordinals, other spellings and direct `ucrtbase` imports trap. Delay imports bind through the same eager plan.
- **Required versus optional exports.** The 17 new UCRT forwards and four new core startup queries are required. The binder's existing optional `E_FAIL` fallback is suitable for the XAudio HRESULT contract. It can masquerade as success or a non-null pointer under the new ABIs. Required resolutions use the existing `trap` wire token on a missing DLL or symbol. System32 lookup errors still propagate as typed errors. The 12 previously merged Kernel32 rules retain their current behavior. Migrating those rows merits its own review.
- **One classification path.** `emax_loader::bind::classify_default_import(&str, &ImportEntry) -> Result<BindRule, BindError>` uses the binder's rule decision and returns only its manifest token. It observes host export availability without mapping a title, installing hooks or calling import targets. The binder retains live module references for bound addresses. Classification releases its own temporary references on success and failure.
- **Test fixture.** A separate `startup-fixture` output calls the exact public CRT imports through its mapped IAT and returns the fixture success code only after the initializer ran and a counted stub returned the expected value. Existing fixture artifacts and snapshots retain their existing contract.

## Constraints

- Exercise UCRT's initializer call in the current child-host configuration. Any host mitigation incompatibility is a loader finding and requires its own design.
- Keep `vcruntime140.dll` outside this roster. A later slice needs a separately reviewed runtime discovery and binding policy for distributions that lack it.
- No title name, path or import list in the repository; the roster is derived from public contracts.

## Acceptance

- Every roster row resolves through the production binder to the same-named `ucrtbase.dll`/`kernel32.dll` export, a counted stub, the `kernelx` forward or the file hook. Missing required exports trap and optional exports retain the existing `passthrough_unavailable` behavior.
- Every named negative control traps, and each task's mutation check (delete or retarget one row) turns a named test red.
- Full gate, `cargo xtask gen-test-title` and the filtered `test_title` suite are green; no pending snapshots.
- The next real observation is a later owner-run check under the A5 runbook. Progress is a verified transition beyond the previous CRT stop. An initializer's own import, an unsupported runtime function, a verified exit trap, a returned error and a fast-fail without terminal evidence are distinct outcomes.
