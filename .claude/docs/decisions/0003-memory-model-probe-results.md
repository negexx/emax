# ADR 0003 — Memory model: probe results for heap windows, file-mapping heaps and GPU upload heaps

**Status:** Accepted
**Date:** 2026-11-26 (accepted 2026-11-26)

## Context

ADR 0002 put CPU-written and streamed title memory in place, in heaps opened with `OpenExistingHeapFromAddress`, split into windows under 4 GiB, and left `OpenExistingHeapFromFileMapping` to be evaluated in phase 0. The audit's window size, 4,095 MiB on an RX 9070 (RDNA4), is XCL's figure, a citation and not ours. The phase 0 probes (spec `docs/superpowers/specs/2026-11-25-hardware-probes-design.md`) measured these on the machine below. This ADR decides the window size, file-mapping versus address-backed heaps, and the use of upload heaps.

Every number is copied from a committed JSON file in `.claude/docs/decisions/probes/`. Items marked **observed, not committed** carry no figures.

## Machine

ADR 0004 shares this table.

| Item | Value (`machine`, `pins`) |
|---|---|
| GPU | AMD Radeon RX 6650 XT (RDNA2), vendor_id 4098, device_id 29679, `dedicated_vram` 8,541,929,472 |
| Driver (UMD) | 32.0.21045.29003 |
| OS build | 10.0.26300.9974 (Insider/preview) |
| WARP | Microsoft Basic Render Driver 10.0.26100.9818, vendor_id 5140, device_id 140 |
| Agility / DXC / AGS | 1.620.2 (loaded as "agility 1.620.2 (SDKVersion 620)") / 1.9.2609.5 / 6.3.1 |
| Commit limit | 32,671,580,160 bytes (`xtask_commit_before.limit`) |
| RAM | 16 GB (stated by the user; not recorded by the probes) |

This is not the roadmap's reference machine (at least 16 GB VRAM and 32 GB RAM, per `.claude/docs/architecture.md`). Only one card, one driver and one preview OS build were probed.

## Measured values

**Heap from address.** The table covers `heap_from_address` in `2026-11-26-hw-agility.json` (run_at 2026-11-26T08:16:48Z), `2026-11-26-warp-agility.json` (run_at 2026-11-26T08:17:01Z) and `2026-11-26-hw-agility-stress-only-heap_from_address.json` (run_at 2026-11-26T08:36:47Z).

| Key | hw | WARP | hw stress |
|---|---|---|---|
| `max_bytes` | **4,294,901,760** | **4,294,901,760** | **4,294,901,760** |
| `ok_4095_mib` / `ok_4096_mib` | true / false | true / false | true / false |
| `fail_stage_above_max`, `fail_hresult_above_max` | open, E_INVALIDARG (0x80070057) | open, E_INVALIDARG | open, E_INVALIDARG |
| `open_ms` (max-size heap) | 625.6914 | 348.807 (stored 348.80699999999996) | 560.8384 |
| `copy_bytes` / `copy_verified` | 67,108,864 / true | 67,108,864 / true | 67,108,864 / true |

The stress-only keys in the stress file:
- `stress_copied_bytes` 4,294,901,760, in 16 of 16 chunks (`stress_chunks_done`) of `stress_chunk_bytes` 268,435,456 each.
- `stress_source` reads "256 MiB upload buffer, re-filled per chunk".
- `stress_copy_ms` 345.8515, `stress_max_chunk_ms` 22.0525.
- All three `*verified_chunks` keys read 16.
- `stress_device_ok` true.

The search ceiling (`search_ceiling` 4,294,967,296) and commit headroom (`commit_headroom_start` at least 22,080,745,472) did not limit the result. The runtime refuses 4,096 MiB, on AMD and WARP alike. Larger sizes weren't tried, because the search ceiling stops at 4,294,967,296. `open_ms` times the open call alone. The `VirtualAlloc` reserve+commit comes on top and was not timed. `max_gpu_va_bits_per_resource` is 47 on hw and 32 on WARP (`feature_matrix`).

**File-mapping heaps.** This is a **single committed run**: `2026-11-26-hw-agility-only-file_mapping_commit_leak.json`, run_at 2026-11-26T08:23:25Z, AMD hw, Agility, debug layer on, CPU view mapped. Repeats exist, but they are observed, not committed.

| Key | Value |
|---|---|
| `heap_bytes` | 268,435,456 |
| `commit_total_before_open` → `_open` → `_closed` → `_settled` | 10,174,681,088 → 10,446,532,608 → 10,451,742,720 → 10,447,540,224 |
| `commit_lost_bytes` (separate process, after the probe exited) | **265,854,976** |

Commit rose when the section was created. It did not come back after the heap, view and handle were released, nor after the process exited. The file-mapping size search was not run: it is opt-in and capped at `SEARCH_CEILING` = 256 MiB in `crates/emax-gpu/src/probe/heap_from_file_mapping.rs`.

The following are observed, not committed. The repro in `docs/reports/2026-11-26-d3d12-openexistingheapfromfilemapping-commit-leak.md` also leaked under both the OS and the Agility runtime on WARP. Earlier emax runs leaked with the debug layer off, with no CPU view, and with the corrected release order, and the charge persisted until reboot.

**Commit noise.** Cross-process `commit_lost_bytes` on outcomes that open no file-mapping heap ranges from −194,428,928 (`hw-os` `feature_matrix`) to +52,633,600 (`hw-agility` `heap_from_address`). That is well above the files' "under ~20 MB" note. These files show no sign of an address-heap leak, but they could not detect a small one. The file-mapping result rests on the in-process bracket above, not on the cross-process delta alone.

**GPU upload heaps.** The table covers `gpu_upload_heap` in the hw and WARP Agility files.

| Key | hw | WARP |
|---|---|---|
| `gpu_upload_heap_supported`, `copy_verified` | true, true | true, true |
| `large_buffer_bytes` / `large_buffer_ok` | 536,870,912 / true | 536,870,912 / true |

`options16_gpu_upload_heap` is true under both runtimes on both adapters. Buffer creation ran under Agility only. The probes do not record Resizable BAR. The cap bit being true is the stronger hint: Microsoft documents GPU upload heaps as needing ReBAR. The 536,870,912-byte buffer is weaker evidence. Neither confirms ReBAR directly.

Observed, not committed: an earlier stress attempt using one very large UPLOAD buffer was refused. There is no committed figure.

## Decision

1. **Heap windows of 4,294,901,760 bytes on a 4 GiB stride.**
   - **Measured vs designed.** Only the size limit is measured: 4,294,901,760 bytes opens, 4,096 MiB is refused. The probe allocates with `VirtualAlloc` and lets the system pick the address. The 4 GiB-aligned stride, a window starting at a stride boundary, and window selection by the high 32 bits were never probed. They are a design decision.
   - **Follow-up before the layout is relied on.** Phase 1's startup check reserves 8 GiB, commits at a 4 GiB-aligned offset inside it, opens the heap there, and records that the aligned base works.
   - **Layout.** Title GPU-visible memory is laid out in 4 GiB-aligned strides of title virtual address space. Each stride is backed by one heap over its first 4,294,901,760 bytes.
   - **Single allocation per stride.** Each stride's window is a **single contiguous `VirtualAlloc` reserve+commit**. Heaps spanning several allocations or gaps were not probed, so they aren't used.
   - **Reserved tail.** The last 64 KiB of every stride stays reserved, uncommitted and never handed out.
   - **Allocations that would cross the tail.** If a title allocation would cross a reserved tail, the kernelx HLE places it in another stride. If no stride can hold it, the call fails loudly, with a `tracing` error and a `report.json` entry. Never silently.
   - **Shader addressing.** Shaders select window = address high 32 bits and offset = low 32 bits, with no bounds arithmetic. That holds only for legal title addresses. On the AGS raw-address path (ADR 0004), out-of-range reads aren't bounds-checked.
   - **Other adapters.** The window is the adapter's probed maximum, rounded down to 64 KiB and capped at 4,294,901,760. The stride stays 4 GiB. The phase 1 startup check reuses `heap_from_address` (open/close only).
   - **When windows open.** They are opened off the render thread, before first use, and never per frame. One open took 348.807–625.6914 ms, and the commit comes on top of that.
2. **No `OpenExistingHeapFromFileMapping` for title memory on this Windows build.**
   - Only `VirtualAlloc` memory with `OpenExistingHeapFromAddress` is used.
   - The probe lost 265,854,976 bytes across processes for a 268,435,456-byte section. Any design that reopens file-mapping heaps would drain commit until reboot.
   - `file_mapping_commit_leak` stays as the re-check gate.
   - A bug report was prepared (`docs/reports/2026-11-26-d3d12-openexistingheapfromfilemapping-commit-leak.md`) and submitted by the maintainer.
3. **GPU upload heaps** are used for descriptor records, constants and bounded, ring-buffered upload arenas only (`.claude/rules/gpu-d3d12.md`).
   - Never for CPU readback, never for title memory.
   - Streaming never uses one upload resource the size of the data. The committed stress run used 268,435,456-byte chunks.
   - Arena size is measured in phase 2.
   - Where `options16_gpu_upload_heap` is false, arenas fall back to UPLOAD heaps plus a copy.
4. **The runtime keeps a commit headroom check.**
   - **When it runs.** Before committing a window or growing an arena, the GPU layer checks that headroom covers the size plus a margin. Otherwise it fails with a clear message instead of reaching ERROR_COMMITMENT_LIMIT.
   - **The margin.** It starts at the probes' `COMMIT_MARGIN` of 2 GiB (`crates/emax-gpu/src/probe/heap_common.rs`). That is a chosen value, not a measured one. Phase 5 soaks revisit it.
   - **Search caps.** The probes' search caps don't carry over, because the runtime opens known sizes.

## Alternatives considered

- **Exactly 4 GiB windows:** refused at open (E_INVALIDARG) on hw and WARP.
- **Packed windows back to back:** no VA gap, but window selection would need a divide or a table lookup instead of a shift. Rejected: 64 KiB of uncommitted VA per stride costs nothing real.
- **2 GiB windows on a 2 GiB stride:** still a shift, but twice the heaps, and a 2 GiB cap per resource. Kept as the fallback if an adapter's maximum falls below 2 GiB.
- **File-mapping heaps for streamed data:** per the audit, they don't pin pages. Unusable while the leak exists.
- **No headroom check:** commit exhaustion breaks unrelated processes and may need a reboot. Rejected.
- **One large upload buffer for streaming:** refused in an earlier attempt (observed). Rejected for bounded arenas.

## Consequences

- Positive:
  - One measured window size shared by WARP and the card.
  - A shift-only window select.
  - A full-size write is verified at 345.8515 ms, with the largest chunk at 22.0525 ms and the device intact, so writing a whole window is no TDR risk on this machine.
  - The leak becomes a repeatable gate.
- Negative:
  - Address-opened heaps pin pages, so the HLE must track pinned ranges.
  - Windows are fully committed up front, so few fit on a 16 GB machine, and the headroom check refuses rather than degrades.
  - No allocation can span a stride boundary. XCL's 4,095 MiB layout had the same constraint, per the audit.
  - Each window open costs hundreds of milliseconds of boot time.
- Neutral:
  - The OS-runtime behaviour of `OpenExistingHeapFromAddress` was not measured. The probe runs on Agility only, which is what emax ships.

## How to revisit

ADRs are immutable once committed. If a decision is wrong, write a superseding ADR that cites fresh probe JSON:

- Safe runs: `cargo xtask probe --adapter hw --commit-copy` and `cargo xtask probe --adapter warp --commit-copy`
- Full-size write, once, with GPU apps closed, never in CI: `cargo xtask probe --adapter hw --only heap_from_address --stress --yes-i-closed-gpu-apps --commit-copy`
- Leak gate, on **every new Windows build or adopted Agility SDK**. It costs about one section (`heap_bytes` 268,435,456) of commit until reboot while the bug exists: `cargo xtask probe --adapter hw --runtime agility --only file_mapping_commit_leak --accept-commit-loss --commit-copy`
- CI: `cargo xtask probe --adapter warp --runtime both --ci`

Revisit file-mapping heaps in any of these cases:
- On a retail build, the leak probe's `commit_total_settled` returns to `commit_total_before_open`, and `commit_lost_bytes` is at the noise floor.
- Microsoft confirms a fix.
- A title needs to reprotect memory that the GPU reads in place.

Revisit the stride layout if the phase 1 aligned-base check fails. Revisit the window size if an adapter's `max_bytes` differs, or a runtime accepts 4,096 MiB.

## Addendum (2026-12-03) — how the committed probe runs were built

`cargo xtask probe` builds the probe examples with `--release --features probe-shaders` (`xtask/src/probe.rs`). The committed JSON files record no profile, so the evidence above is *inferred* to come from optimised builds; it is not a recorded fact.

The probe's copy checks used to hold a `&[u8]` over memory the GPU writes while that borrow was live. That is undefined behaviour, and an optimised build could have kept stale bytes. The copy and stress values above are self-consistent (verification passed), but the code that produced them is not offered as sound evidence until the fix in `probe::memory::MappedView`, which builds each slice only after its fence wait. The measured values themselves are unchanged in meaning.
