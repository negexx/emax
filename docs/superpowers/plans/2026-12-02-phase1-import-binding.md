# Phase 1 startup import-binding implementation plan

**Goal** Move the title's startup past verified missing Windows query imports with a reviewable batch of exact bindings. Measure progress at the next confirmed boot stop.

**Architecture** Extend the existing import rule table with explicit API-set and symbol pairs that resolve to trusted System32 exports. Use the same production binding path for regular imports and delay imports. Keep current HLE, overlay and unknown-import behavior as the controls.

**Tech stack** Rust, Windows x64 MSVC, existing Windows bindings, synthetic PE fixtures, and nextest.

**Context** [A5 observation and D6 runbook](../../runbooks/a5-observation.md). Guarded-image support and the unwind fix are prerequisites for local real-title observation. The binding branch can build and pass synthetic tests independently.

## Brainstorm and decision

* **One exact rule per observed trap** gives clear evidence for each startup dependency. The first runs reached several related Windows queries, so separate rebuilds give diminishing returns.
* **An exact, reviewed batch of queries** keeps the evidence and the existing binding policy. Group related imports by their calling convention and behavior. Prefer documented operations with no file, memory, process, or thread mutation. This is the proposed first slice.
* **A general API-set resolver** would cover more imports but would also change which capabilities are exposed to the title. That needs its own loader design and compatibility tests. A new HLE wrapper is useful when a native export has different semantics or needs title state. The currently observed queries fit the existing system-export path.

The selected executable's local inspection showed 587 import slots, with 585 unmatched after the first two rules and 116 of those under core Windows API sets. Those counts describe the static manifest. Execution order and the number of reachable traps require a real run. Keep the title manifest, raw reports, and paths local.

## Task 1 — Preserve the two verified bindings

* [ ] Review the transferred rules in `crates/emax-hle/src/imports.rs` and production-binder regressions in `crates/emax-loader/src/bind.rs` for `GetSystemTimeAsFileTime` and `GetCurrentThreadId`.
* [ ] Run the focused binder and import-table tests. Confirm that each bound address is the documented Kernel32 export and that fixture calls observe the expected output.

## Task 2 — Curate and implement the first batch

* [ ] In the latest local manifest, identify the first confirmed trap (`GetCurrentProcessId`) and adjacent imported identity, time, and capability queries that fit this slice. For each candidate, record its API-set contract, exact symbol, supported Windows export, x64 signature, and any title-state assumptions. Verify with official documentation and with the local Windows export. Leave ambiguous APIs for their owning subsystem.
* [ ] Put `GetCurrentProcessId` in the first batch using the exact `api-ms-win-core-processthreads-l1-1-0.dll` contract. Prove through the production binder that it obtains the Kernel32 export and returns the calling process's ID. Use the same pattern for any additional confirmed query. [Microsoft API-set reference](https://learn.microsoft.com/en-us/windows/win32/apiindex/windows-apisets) · [GetCurrentProcessId](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getcurrentprocessid).
* [ ] Add failing generated tests before changing the allowlist. Verify exact contract and name matching, case-insensitive DLL names, normal and delay binding where applicable, and observable results for the selected calls. Pin one unlisted symbol under the same contract to a trap. Retain the existing memory-mutation and overlay controls.
* [ ] Add only the reviewed `Rule::SystemDll` rows in `crates/emax-hle/src/imports.rs`. Keep the binder's existing DLL search restrictions and typed outcomes. Inspect the final diff for unrelated changes and run the Windows workspace gate and generated `test_title` suite from `.opencode/workflow.md`.

## Task 3 — Observe the combined build locally

* [ ] Review the full binding diff independently. Give the reviewer the verified allowlist roster, ABI tests, and exact candidate.
* [ ] Prepare an isolated local release build combining the binding candidate, guarded-image candidate, and tested unwind fix. Record the component SHAs or patch identities. Keep the production branches independent.
* [ ] Repeat static inspection under the verified read-only launch account. Follow the A5 runbook for one bounded preferred-base run in a fresh evidence directory. Compare whether it gets past the old import and identify the next confirmed trap or terminal outcome. Keep reports local and record only the verified outcome and generalized blocker category in shareable notes.
