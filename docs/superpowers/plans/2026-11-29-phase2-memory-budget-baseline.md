# Phase 2 Memory Budget Baseline Implementation Plan

> Use test-driven development for each task and obtain read-only code review before handoff.

**Goal** Measure Windows and DXGI memory alongside the allocations and allocator pairs held by a bounded G1 workload.

**Architecture** Add an adapter-bound, reusable sampler to `emax-gpu::probe`. Build a separate measurement example around G1’s existing recorder, submitter and fence retirement, using the existing test-memory seam for pool counts.

**Tech stack** Rust 2024, pinned `windows` 0.62, Windows x64 MSVC, D3D12, DXGI and nextest.

**Spec** [Phase 2 budget baseline](../specs/2026-11-29-phase2-memory-budget-baseline-design.md)

## Constraints and review focus

- Start from `f546722` in an isolated worktree. Keep product changes in the probe and example. Share no product files with A3 or Track B. Use only generated inputs, existing dependencies and the `EMAX_TEST_ADAPTER` switch.
- Keep successful zero, unavailable metrics and failed workload stages distinguishable. Compute system commit headroom from same-sample system totals. Keep DXGI segments separate and match the D3D12 adapter by LUID.
- Avoid blocking existing submission paths. Keep a fence gate for the synthetic test only, always release it, and account for probe ownership and idle pairs separately from the ticket. Keep unconfirmed retirement visible in a partial report.

## Task 1 — Sample Windows and adapter memory

- [x] Add focused tests in `crates/emax-gpu/tests/memory_budget.rs` for reading actual process/system fields, retaining zero-valued segment counters, leaving an unavailable adapter explicit, and calculating process/system commit independently.
- [x] Run the focused tests to prove the sampler is absent.
- [x] Add `crates/emax-gpu/src/probe/memory_budget.rs` and its module entry. Expose `MemoryBudgetSampler::new(&GpuDevice)`, `sample(&self) -> MemoryBudgetSample`, and typed `Reading<T>` values. Keep the sampler available in normal builds. Reuse `probe::context` for system and adapter queries. Report process, system, local and non-local fields with their byte units.
- [x] Run the focused tests on WARP and check the normal library build.

## Task 2 — Report the bounded copy burst

- [x] Add tests for the phase names, 0/8 MiB/0 payload ownership, idle pool return, high-water fields, unavailable GPU counters and a failed stage without fabricated completion. Run red before writing the workload.
- [x] Add the feature-gated budget workload and `crates/emax-gpu/examples/memory_budget.rs`. Emit schema version 1 JSON to stdout and return failure for partial workloads. Use phase order `baseline`, `held`, `retired`. Report maxima of sampled byte usage, owned payload and pool pairs. Capture per-stage HRESULT and failure stage where applicable.
- [x] On a fresh spine, record eight disjoint copies across a 4 MiB upload and 4 MiB default buffer. Submit a Direct item sequence containing a private gate wait and the eight recorded lists. Insert a queue marker before the wait to confirm the submit worker reached it, publish the held sample, and release the gate. Use one completion deadline for the ticket, actual release of owned COM references, and the expected eight returned pairs. Gate ownership must release on failure before spine teardown. Keep captured resources in retirement after a timeout.
- [x] Run `cargo nextest run -p emax-gpu --test memory_budget` and run `cargo run -p emax-gpu --example memory_budget` on WARP and on the available AMD adapter. Keep live reports outside tracked files and separate observations from test assertions.

## Final verification

Run workspace check, nextest, doctests, Clippy with warnings denied, formatting and policy. Run the generated `test_title` selection and check pending snapshots. Record baseline, exact candidate, per-adapter probe summaries and any unavailable measurements. Keep the changes local for review.

## Initial measurements

Run `cargo run -q -p emax-gpu --example memory_budget` in Windows PowerShell. The example uses `EMAX_TEST_ADAPTER=warp` by default, or set `$env:EMAX_TEST_ADAPTER = 'hw'` for hardware. It prints one JSON report to stdout. Redirect it to a local file if you want to keep the full sample.

| Adapter | Copy payload, baseline → held → retired | Idle direct pairs, baseline → held → retired | Sampled local / non-local peak |
|---|---:|---:|---:|
| Windows WARP | 0 → 8 MiB → 0 | 0 → 0 → 8 | 27.1 MiB / 0 |
| AMD RX 6650 XT | 0 → 8 MiB → 0 | 0 → 0 → 8 | 11.8 MiB / 33.7 MiB |

Both runs confirmed retirement and returned exit 0 with the debug layer and GPU-based validation enabled. The pool count is an exact count for the synthetic burst. The observed DXGI usage is a whole-process reading that includes driver and other device allocations.
