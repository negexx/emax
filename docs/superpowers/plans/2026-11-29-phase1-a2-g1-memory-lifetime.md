# A2–G1 title-memory lifetime implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Status** Proposed. Start implementation after the owner approves the design and plan.

**Goal** Make a whole private title allocation safe from title memory mutations from G1 window open through recording, submission and final retirement.

**Architecture** The kernelx provider serializes native mutations against `TitleMemory` pins. Managed recordings hold a window reference through the existing allocator retirement. The submitter publishes declared ownership metadata when it accepts a submission.

**Tech stack** Rust stable, edition 2024, Windows x64, existing `windows` bindings, D3D12, WARP, nextest.

**Spec** [A2–G1 title-memory lifetime design](../specs/2026-11-29-phase1-a2-g1-memory-lifetime-design.md)

## Global constraints

- Use synthetic memory and synthetic titles only. Keep the existing 50 µs p99 G1 enqueue threshold and report WARP and AMD separately.
- Whole private allocations only. Preserve ordinary unpinned Win32 behavior for the supported imports. No `test-memory` dependency on the production path.
- A title mutation must never invalidate a live pin. A ticket reports the private fence outcome, and can resolve before retirement. Never treat ticket delivery, timeout, abandonment or a removal sentinel as proof that it is safe to release a pin.
- Keep submit free of recording, driver and GPU waits. Preserve queue order, wrong-queue rejection, notice-before-signal, mixed-list execution and callback semantics.
- Leave section views, 32-bit shader addressing, general thread and memory emulation, real-title launch, G2, ADR 0006 and general wait/watchdog redesign to their existing slices.

## Review focus

- A zero-size `MEM_RELEASE` and an unaligned decommit or protect range that covers a pinned page cannot slip past the guard. Task 1.
- Free versus pin races in both directions. A failed native mutation and address reuse cannot publish invalid backing. Task 1.
- A queued record request survives handle drop until its worker is done. An admitted window can be closed while its recording is in flight without losing the pin. Task 2.
- A proven private fence retires the window, while a fatal or unproven GPU state retains it. Rejected submits and mixed recording failures have distinct cleanup. Task 2.
- A submission queued behind a blocked worker exposes all accepted metadata. A rejected enqueue exposes none and leaves prior accepted state intact. Task 3.

## Files and order

| Task | Ownership |
|---|---|
| 1 | `crates/emax-hle/src/{kernelx.rs,kernelx/title_memory.rs,imports.rs}`, `crates/emax-hle/Cargo.toml`, `Cargo.lock`. Registry and binding rules. |
| 2 | `crates/emax-gpu/src/{memory/mod.rs,memory/window.rs,submit/record.rs,submit/spine.rs,error.rs,probe/start_failure.rs}`, `crates/emax-gpu/tests/g1_windows.rs`. Managed window recording and retirement. |
| 3 | `crates/emax-gpu/src/{ownership.rs,submit/spine.rs}`, `crates/emax-gpu/tests/g1_spine.rs`. Atomic ledger publication. |
| 4 | `crates/emax-hle/tests/a2_g1_lifetime.rs`, `crates/emax-loader/src/bind.rs` tests, `.config/nextest.toml`. Cross-component acceptance and branch verification. |

Tasks 1 and 2 have disjoint production ownership. Task 4's fixture may be drafted after their interfaces are agreed. Land Task 2 before Task 3 touches the spine. One worker at a time edits shared files. Add a re-export only where an interface below needs it.

### Task 1 — Bind kernelx memory to the production registry

**Consumes** `emax_gpu::memory::{Backing, TitleMemory, TitleRange}` and `emax_core::TitleVa`.

**Produces** `emax_hle::kernelx::title_memory() -> Arc<dyn TitleMemory>`. Keep the current `VirtualAlloc` signature. Add `pub unsafe extern "system" fn VirtualFree(address: *mut c_void, size: usize, free_type: u32) -> i32` and `pub unsafe extern "system" fn VirtualProtect(address: *mut c_void, size: usize, new_protect: u32, old_protect: *mut u32) -> i32`. `i32` is the Win32 `BOOL` ABI. Route all three bindings through the same process registry.

- [ ] Add `title_memory_requires_whole_live_private_allocation` and `title_memory_refuses_pinned_mutations`. Use a small whole `PAGE_READWRITE` allocation. Pin it twice. Assert zero-size release, unaligned overlapping decommit and protect fail with `ERROR_BUSY`, and the protect output remains unchanged. Unpin once and assert refusal persists. Unpin the other hold and demonstrate native success. Assert unknown, partial and overflowed ranges cannot pin.
- [ ] Add `title_memory_linearizes_pin_and_mutation` and `title_memory_tracks_native_failure_and_reuse`. Coordinate actual in-module mutation admission with a test barrier. Exercise pin-first and mutation-first, a native rejection that preserves eligibility, a successful shape-changing mutation that retires eligibility, and a new reservation at the previous address. Use an isolated child for deterministic address reuse if needed. Test ordinary untracked calls and last-error preservation alongside the refusal path.
- [ ] Run `cargo nextest run -p emax-hle -E 'test(/title_memory|lookup_matches_dll_names/)'`. Expect the registry and mutation assertions to fail or be unavailable on the old API.
- [ ] Add the private registry and module wiring. Use one lock for state admission and a separate serialization lock for wrapper mutations. Mark mutation in progress under state lock before any native call which might change eligible backing. Drop the state lock for the call. Publish success or failure and clear the marker before another mutation can run. Pin admission during an indeterminate mutation may return `None`. `unpin` only acquires the state lock. Check rounded extents and use checked additions. Preserve the native result and last error after metadata work. Keep raw native helpers private, with justified `SAFETY` comments.
- [ ] Add the two HLE rows and confirm the three named imports resolve to the wrappers. Audit reachable `kernel32`/`kernelbase` aliases and any other bound mutation entries before claiming they cannot bypass the registry. Allow unsupported imports to continue taking the existing trap path. Add the existing workspace dependencies without `test-memory`.
- [ ] Re-run the filtered suite and `cargo nextest run -p emax-hle -p emax-loader`. Review and commit `feat: track and pin kernelx title allocations`.

### Task 2 — Hold the window through managed recording and retirement

**Consumes** `WindowTable`, `Spine`, `Recorder`, `Recorded`, `Allocator`, `WindowId`, and `Retirement`.

**Produces** `WindowTable::record_window(&self, spine: &Spine, id: WindowId, queue: QueueKind, job: WindowRecordJob) -> Result<Recorded, GpuError>`. Export `WindowRecordJob` from `emax_gpu::memory` as `Box<dyn FnOnce(&ID3D12GraphicsCommandList, &ID3D12Resource) -> Result<(), GpuError> + Send>`. Use `GpuError::UnknownWindow { id: WindowId }` for a window absent from the open table and `GpuError::WindowRecordingMismatch` for either a different device at record or a different originating spine at submit. Map both to `E_INVALIDARG` and cover display/source and probe-stage matches. `GpuError::QueueMismatch` retains priority when a list is both wrong-kind and foreign.

- [ ] Add `managed_window_record_outlives_close`, `managed_window_releases_after_abandoned_recording`, and `managed_window_rejects_foreign_spine`. Hold the worker on a barrier, acquire the recording, and close the window. A later request returns `UnknownWindow`. The admitted recording may still submit and perform a real write. Check the pin before worker release, while the private fence is held, and after completion and retirement. Exercise an abandoned handle while its job is still active, local recording error, and rejected enqueue with unchanged next private value. Use two spines on the same device to prove origin checking independently of device checking.
- [ ] Add `managed_window_retains_pin_on_fatal` and `managed_window_retains_pin_on_mixed_failure` as separate tests so intentional fatal retention stays process-local. Locally failed lists must leave valid lists and title signals intact. With accepted work demonstrably pending, inject the existing removal path and verify conservative retention even after spine drop. Exercise an unwind after queue dispatch with a controlled test seam or fixture, and verify ownership entered retirement before the unwind. Add `managed_window_counts_closing_entries_until_release` using existing small-window fixtures. Assert the cap includes closing windows and an overlapping reopen stays rejected until final release. Release fixture waits on assertion failure.
- [ ] Run `cargo nextest run -p emax-gpu --test g1_windows -E 'test(/managed_window/)'`. Expect missing managed API or failed lifetime assertions.
- [ ] Store an `Arc`-owned window lifetime in the open table. Give each closed window its stable tombstone until that lifetime actually drops. Use a weak link to table state so an open entry cannot own its table. Keep both reserved opens and closing entries in the `MAX_WINDOWS` count, count each entry once during publication, and keep identities unique among open and closing entries. Never destroy the last reference while holding the table lock.
- [ ] Acquire a window reference under the table lock, then queue its recording after releasing the lock. Verify the device before admission. Tie tracked `Recorded` handles to the originating recorder with a private identity marker and validate this alongside queue kind. Store the keepalive in the request and transfer it with the successful allocator. Retire successfully resolved allocators against the submission's private value before issuing its queue operations, so an unwind after issue cannot drop them early. Keep the existing notice-before-signal order and failure path. Restrict the raw `buffer` and `translate` helpers to `test-memory` and preserve test callers' close snapshot behavior.
- [ ] Re-run the managed tests and `cargo nextest run -p emax-gpu --test g1_windows --test g1_strides --test g1_spine`. Review and commit `fix: hold title windows through recorded GPU use`.

### Task 3 — Publish ownership metadata at submit acceptance

**Consumes** `Item::Touch`, `Item::Claim`, the existing `Ledger` state, and `Spine::submit`.

**Produces** Earlier visibility through the existing `Ledger::last_use` and `Ledger::writes_in_flight` APIs. Public signatures remain unchanged.

- [ ] Add `accepted_ledger_metadata_visible_before_worker_progress`. Park the submit worker in a previous recording and publish a later submission that touches a registered resource and claims two ranges. As soon as enqueue returns, assert the new queue value and both claims are visible with an incomplete snapshot. Release the worker, wait for the private fence and progress, then assert claims are cleared. Use a different queue/range to verify previous accepted entries are preserved.
- [ ] Add `rejected_enqueue_leaves_ledger_unchanged`. Exercise both preflight mismatch and disconnected jobs-channel send without a real queue failure, using a private test seam at the sender as needed. Confirm a concurrent ledger reader cannot observe phantom claims or a larger touch and that a prior accepted batch is preserved. Run `cargo nextest run -p emax-gpu -E 'test(/accepted_ledger_metadata|rejected_enqueue_leaves_ledger/)'`. Expect the immediate-visibility test to fail on the worker-side update.
- [ ] After full submission preflight, stage a nonempty declaration batch under the ledger lock and send under the existing jobs ordering lock. Roll back the batch under the ledger lock if the send fails, retaining the previous touched values and earlier claims. Publish once before the worker can issue commands. Keep destructors of failed sends outside the ledger and jobs locks. Skip this path entirely for submissions without declarations. Remove `Touch` and `Claim` effects from worker steps so a batch is applied once. Preserve validation, typed outcomes and the measured submit boundary.
- [ ] Re-run both focused tests and `cargo nextest run -p emax-gpu --test g1_spine --test g1_gate --test g1_latency`. Review and commit `fix: publish GPU resource use when submissions are accepted`.

### Task 4 — Prove the loader-to-GPU gate

**Consumes** `kernelx::title_memory()`, the three HLE ABI entry points, `WindowTable::record_window`, `Spine::submit` and `WindowPolicy::SHIPPING`.

**Produces** `crates/emax-hle/tests/a2_g1_lifetime.rs` with `title_mutations_wait_for_window_retirement`, loader binding assertions for all three names, and a dedicated nextest GPU group assignment for the HLE test binary.

- [ ] In the HLE fixture, obtain the three production entry points by name from the import table, allocate one 64 KiB whole private buffer, and open it with the provider returned by `title_memory()`. Record a real copy from a distinguishable staging pattern. Hold Direct behind a title fence and use a completing sentinel on another queue to prove the submit worker has reached the held work. Close the window and verify that free, decommit and reprotect return `ERROR_BUSY`. CPU-observe or use a separate readback only with the required ordering. Use a release guard around the held fixture fence.
- [ ] Release the fence, assert ticket success and copied bytes, and wait for eventual release using the registry or mutation path. Demonstrate that reprotect and free now succeed. Any post-ticket polling must distinguish `ERROR_BUSY` from an unexpected failure. Verify debug-layer errors are empty. Test the real binding path in `emax-loader/src/bind.rs` so the production IAT target, not just the rule table, is exercised.
- [ ] Assign `package(emax-hle) & binary(a2_g1_lifetime)` to the existing serial `gpu` nextest group. Run `cargo nextest run -p emax-hle --test a2_g1_lifetime` on WARP and AMD, then `cargo nextest run -p emax-loader -E 'test(/bind/)'`. Tie the fixture to the normal provider. A mutation that drops the window reference before retirement must fail the held-window assertion before the fixture releases the GPU.
- [ ] Review and commit `test: prove title-memory mutation waits for GPU retirement`.

## Windows gate and handoff

```powershell
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
cargo nextest run -p emax-gpu --test g1_gate --no-capture
cargo nextest run -p emax-hle --test a2_g1_lifetime
```

Run the last two commands with `EMAX_TEST_ADAPTER=warp`, then with `EMAX_TEST_ADAPTER=hw` on the reference machine. Capture the actual adapter, OS build, pass/fail results, and p50/p99/max for each G1 gate run. If an environment blocks a check, record the exact failure and continue independent checks. Do not accept snapshots. Run the independent OpenCode whole-branch review after the tasks land, and hand the exact reviewed commit and evidence to Codex for the separate Sol review.
