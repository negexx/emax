# Phase 2 memory budget and allocator-retention baseline

**Status** Approved on 2026-11-29. **Planning baseline** `main` at `f546722`. At planning time A3 integration is at `7a5d44e` and Track B first frame is at `bfe4322` in separate worktrees.

## Goal

Make it possible to tell whether a bounded workload is consuming process private commit, physical RAM, a local or non-local GPU budget, or memory still held by emax after submission. Establish a repeatable baseline before designing G2 placement and reclamation policy. Run this slice entirely on generated inputs. It supports the [Phase 2 memory and replay gate](../../../.claude/docs/architecture.md#roadmap-each-phase-closes-on-a-measured-gate) and gives A5 and Track B a sampler they can use when those branches are ready.

## Approach

Use a standalone `emax-gpu` probe and the existing G1 recording, submission and retirement APIs. Keep live queries and report aggregation outside the submit thread. Add a bounded synthetic copy burst that exercises the existing allocator pool so we can see what it retains after GPU completion. This avoids tying the implementation to either active branch. Leave allocator trimming and G2 pressure policy for a separate change informed by the results.

The alternative of instrumenting launcher boot or the Track B frame loop would show a more specific workload, but it would share files and acceptance with work already underway. An allocator trim alone would change retention before there is a baseline to show what it saved or whether it caused churn.

## What to measure

- Process private commit and working set. System commit used, limit and headroom, plus available physical memory. Reuse the existing emax probe helpers. Derive system headroom from the commit limit and charge from the same performance sample. Label the existing `ullAvailPageFile` value as process-available commit if emitted. Record bytes with explicit names. [Windows process counters](https://learn.microsoft.com/en-us/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex) · [Memory status fields](https://learn.microsoft.com/en-us/windows/win32/api/sysinfoapi/ns-sysinfoapi-memorystatusex#members)
- For the same adapter that created the D3D12 device, record DXGI local and non-local `CurrentUsage` and `Budget` independently. Reuse the existing adapter-by-LUID resolver. A failed query has an unavailable status and a reason. A successful zero remains a number. Use DXGI segment names on WARP and hardware so the report does not imply that software rendering uses a discrete card. [DXGI video-memory query](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_4/nf-dxgi1_4-idxgiadapter3-queryvideomemoryinfo)
- Report probe-owned copy buffer bytes held for retirement and the direct recorder's idle allocator/list pair count. These are scoped workload counters. OS and DXGI figures may overlap and change between calls, so report them side by side and avoid a combined memory total. In the report label high-water values as maxima of observed samples.

## Synthetic acceptance

- On a debug-enabled WARP device, initialize one G1 spine, then take a baseline sample. Record a fixed burst of eight direct command lists before submitting any. Copy eight disjoint 512 KiB regions between one 4 MiB upload buffer and one 4 MiB destination buffer. Gate the queue behind a test-owned fence so a sample can reliably capture accepted work while the probe-owned buffers are retained. Release the gate and wait for the submission and resource retirement, then take the final sample. Use bounded waits and release the gate on failure so the probe cannot strand the queue. There is no stress mode, heap import or intentional allocation failure.
- Assert that the report records the stages in order and sees 8 MiB of logical copy-buffer payload awaiting retirement in the held stage and zero after the probe's references have actually been released. A successful ticket alone is insufficient. Observe the resource release and the return of the allocator/list pairs within the same bounded deadline. Verify the pool count increases after the burst and that both normal and failure paths preserve resource lifetime. For volatile Windows and DXGI values, assert units, source, presence handling and aggregation. Avoid requiring an exact process or DXGI delta, an immediate decline after release, or a timing number on WARP.
- Provide one local command to run and report the probe with the existing WARP/hardware adapter selection. Use a schema-versioned structured report with named samples and high-water marks. Emit a partial report and a nonzero exit if the workload fails. Retain measured stages, identify the failed stage, and mark any unconfirmed retirement explicitly without inventing a final sample. Keep the report local by default and include no game data, title paths, or addresses. Exercise the pure report logic and WARP fixture in automated tests and run the same probe on AMD if available, identifying the adapter and any unavailable counters. One report will give a baseline for G2 tuning. It cannot establish the game's memory requirement.

## Implementation boundaries

Build in a new worktree on `codex/phase2-memory-budget-baseline`. Expected files are a new `emax-gpu` probe module and tests, its registration in `probe/mod.rs`, and a dedicated example. Keep the reusable OS and DXGI sampler available without `test-memory`. Use the existing `test-memory` support for the synthetic burst and its recorder pool observation. Avoid changes to launcher, loader, presentation, G1 submission and recorder behavior, Cargo workspace dependencies, and `xtask`. The implementation plan will pin the report fields, exact test assertions, bounded gate and retirement sequence, and Windows verification steps.
