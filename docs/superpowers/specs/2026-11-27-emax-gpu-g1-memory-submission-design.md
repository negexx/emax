# `emax-gpu` G1 — title memory in place, ownership and the submission spine — design

**Status:** approved by the user 27/11/2026 · **Date:** 27/11/2026
**Roadmap:** phase 2 ("Memory and replay"), pulled forward. A comparison of the VIctory-family forks on 27/11/2026 showed that their frame time is spent syncing host copies of title memory and on one submission thread. G1 builds the memory model of ADR 0003 and the threads around it before anything that would need copies exists.
**Recommended as best for performance and stability, and approved by the user on 27/11/2026:**
- the G1 scope (probes, windows, ownership ledger, submission spine; write tracking and VRAM moves go to G2)
- ranges reach G1 through a trait in `emax-gpu`, with a test double
- the hard rules are enforced by types, a source-scan test and a probe gate
- the copy oracle and the measured done gate

## Intent

On the console the CPU and the GPU share one memory, and the title relies on it: it writes vertices, constants and descriptors with the CPU, and the GPU reads them where they are. The VIctory forks keep a host copy of each title buffer instead. Every large cost they measured comes from noticing writes on both sides, moving bytes and waiting for a safe order. Belobug's submission thread spent 48 ms of a 55 ms frame on it. kelvaroq measured the copy loop at about 100 ms of a 130 ms frame.

G1 gives the GPU the title's memory **in place**: heaps opened on the title's own pages, with buffers placed over them. The GPU then reads and writes the title's bytes directly, and nothing needs to be tracked or copied. Around that, G1 builds:
- the per-resource ledger that later decides when a resource may move, only at a fence boundary;
- the threads that keep the title's thread from waiting inside a submit.

**Priorities (the user's): performance and stability.**
- **Stability:** no device removal, no commit leak, no use-after-free of memory the GPU may still touch, no silent failure. Every rule ADR 0003 measured is enforced in code, not left to discipline.
- **Performance:** in place means no per-byte work at submission. The submit thread only hands lists to queues. The title-side submit call returns in microseconds, and window opening (hundreds of milliseconds) never happens on a hot path.
- **Languages:** Rust for all code. No C or C++. No Python in this slice.

## Goals, non-goals, anti-goals

**Goals**
1. **Measurements the design rests on (new):**
   - Does `OpenExistingHeapFromAddress1` work on a committed part of a private allocation, and on a second view of a section, without leaking commit?
   - Does an allocation placed at a 4 GiB-aligned address open at the full window size? This is ADR 0003's follow-up, corrected below.
   - How fast does the GPU read and write each possible home of title memory on AMD?
2. **Window table:** open title ranges as heaps with one placed buffer each, translate title addresses to GPU addresses, and close them in the only safe order. Opening runs off the hot path, behind a commit-headroom check.
3. **Range interface:** a trait that slice A2's range registry will implement, plus a test double that makes real memory.
4. **Ownership ledger:** each GPU-visible resource has a home and a last-use fence value per queue. It is released only after every queue has passed that value, and it may change home only when it is idle.
5. **Submission spine:**
   - record workers, a submit thread and a completion thread;
   - per-queue fences;
   - command allocators recycled only after their fence;
   - a bounded number of frames in flight;
   - a watchdog for GPU waits that never complete;
   - clean handling of device removal.
6. A measured done gate (below).

**Non-goals (G1)**
- Write tracking (write watch, guards), host copies and moving resources between homes. Those are G2. Memory in place needs none of them, and the forks' copy wall is exactly what G1 avoids building.
- VRAM pages, tiled resources, textures, descriptors and pipelines.
- Translating title command lists. G1's record jobs are emax's own closures. Phase 1 D3D12.X wires the title's lists in later.
- The kernelx side of memory (A2): what the title allocates, where, and how `VirtualFree`/`VirtualProtect` behave on pinned ranges. G1 only says which ranges it pinned and when they are free again.
- `PresentX`, swap chains and frame pacing to 30 fps. G1 offers only the frames-in-flight bound they will use.
- The driver-heap swap XCL uses on NVIDIA (re-creating a window as a driver CUSTOM heap at the same address). G1 measures whether AMD needs it; NVIDIA is phase 6.

**Anti-goals**
- Any tile-mapping call into a heap opened from an address. It removes the device (VIctory, XCL, ADR 0003).
- Any call to `OpenExistingHeapFromFileMapping` outside the existing probe module. It leaks the section's commit until reboot on the probed build (ADR 0003).
- Freeing or reusing memory, a heap, a resource or an allocator while a queue may still use it. The debug layer reports CORRUPTION 921 and error 541 for these (XCL `late_release.rs`, `alloc_pool.rs`).
- The title's thread blocking inside a submit call, or any per-byte work on the submit thread.
- Any hash, compare or other compute pass over memory shared with the PC. One such pass removed the device on another VIctory tree (Belobug `port.rs`).
- An `EMAX_*` switch. Gates are constants or named profiles.
- Any XCL code in emax.

## Constraints

- **Scope:** only `crates/emax-gpu/` changes. `emax-core` is unchanged: the user picked the trait in `emax-gpu`. `feat/phase1-a1` owns the loader, PE, launcher and HLE crates; `feat/track-c` owns `emax-shader` and `xtask`; the F2 branch owns `emax-formats`.
- **No `xtask` change.** `ProbeName` is mirrored in `xtask/src/probe.rs`, and a test there fails on drift. G1's measurements therefore live in a new example, `crates/emax-gpu/examples/g1_measure.rs`, built the way `probe_agility.rs` is (same Agility exports, same staged `D3D12\` folder next to the examples). They are not new `ProbeName`s. Registering them with `cargo xtask probe` is a later one-line change on track C's side. *My call.*
- **`windows` 0.62.2.** `ID3D12Device13::OpenExistingHeapFromAddress1(*const c_void, usize)` exists in it (checked in the local registry source, 27/11/2026). New `windows` features are allowed, because they are not new dependencies. No new crates.
- **Edition 2024, MSRV 1.85.** `#![deny(unsafe_op_in_unsafe_fn)]`. Every `unsafe` block gets a `// SAFETY:` comment. Typed `GpuError` variants; no `unwrap`/`expect` outside tests.
- **Diagnostics:** `tracing` spans and events only. `emax-diag` is not wired into `emax-gpu` yet, and G1 doesn't do it.
- **Tests:** WARP by default with the debug layer and GPU-based validation on; `EMAX_TEST_ADAPTER=hw` for the card. The hosted runner uses the OS D3D12 runtime, not Agility.
- **Commit safety:** the existing `COMMIT_MARGIN` (2 GiB) applies before every window commit. Tests use 256 MiB windows. The full-size window runs only in `g1_measure` on hw.

## Approaches

### Sources compared on 27/11/2026

| Repo | Commit | Licence | What was read |
|---|---|---|---|
| fxceless/victory-fork | `9a9091d180f0` | GPL-3.0-or-later | `victory-gpu` `inplace.rs`, `shadow.rs`, `watch.rs`, `queue2.rs`, `heap_worker.rs`, `host.rs` (late wait, relay) |
| Marvisak/VIctory (upstream) | `63bcca43c6a0` | GPL-3.0 | `queue.rs`, `hold.rs`, `fence.rs`, `watch.rs`, `shadow.rs`, `placement.rs` |
| Belobug/VIctory-Belobug-AMD | `4eb6cfdf9e61` | GPL-3.0 | `docs/findings.md`; `port.rs`, `port_cbv.rs`, `port_journal.rs`, `pool.rs`, `land.rs`, `titlewrite.rs` |
| avatarmanz/VIctory-7900XTX | `014d52dedf83` | GPL-3.0 | Same GPU memory design as Belobug (`port*`, `land`, `pool` present); not re-read file by file |
| DexNom/VIctory | `8114ff779b5e` | GPL-3.0 | `writeback.rs` (ownership of guest bytes under in-flight GPU writes), `memory/` probes |
| TaynanGT/Vice-Tay | `fe8a7a26cdfd` | GPL-3.0 | Docs only: `this-fork.md`, `findings-rtx4090.md`, `measurements.md`, `laptop-16gb.md`, `rtx4070-performance.md`. A NVIDIA-first fork on avatarmanz's GPU code: 47.3 ms frame with 33.7 ms of submission preparation (Series S). Its best presets are hybrids (private buffers in place, windows in ReBAR VRAM, small VRAM copies): 16.5 → 21.6 fps on an RTX 5070 Ti |
| zm0kiemedia/Neptune_VI | `b900c6467c17` | GPL-3.0 | Docs only: README, `docs/unified-memory/01–03`, `apps/um-spikes/README.md`. A staged unified-memory plan (U0–U10, unimplemented, no spike results). It rejects whole-title-memory in place (13 GB pinned, PCIe for textures and render targets) and aims for a reserved VRAM mirror with 64 KiB tiles. Its cost map: at 109 ms/frame the submission step takes 49 ms, and per-draw descriptor-table work, not memory, is the largest item |
| stellarr-studio/kelvaroq | `92606ea7f5da` | GPL-3.0 | `documentation.md`; patches `0062-remap`, `0063-uma`, `0038-direct-constants`, `0053-submit` (`0049-xcl-fixes` not opened) |
| xcl-dev/xcl | `06f90c1986f4` | LICENSE file reads GPL-3.0; emax's rules treat it as GPL-2.0-only | `README.md`, `HANDOFF.md`; at the user's request also the code of `gpu/uma.rs`, `hle/d3d12x/{sparse,vram,uma_driver,late_release,cpu_writes,fence_x,alloc_pool,title_list}.rs`, `hle/kernelx/lazy.rs`. Read for ideas and measurements only; no XCL code enters emax |

kelvaroq's patches mark parts as "Approach after XCL <commit>":
- `0062`: `77905f6`
- `0063`: `f3b15b9`
- `0053`: `285560f`, `c55783e`, `712bbbe` and `78fba7b`

Those parts are treated as XCL-derived. emax takes ideas from them, never code.

### What was measured elsewhere

**Rules of the heap-opening calls**
- victory-fork `inplace.rs`, on WARP:
  - `OpenExistingHeapFromAddress` takes only the **base of a whole `VirtualAlloc` allocation**, with every page committed and one protection.
  - Opening pins the pages: 256 MiB never touched took 70 ms and added 256 MB of working set.
  - While the heap stands, the title's `VirtualFree` and `VirtualProtect` on those pages fail with error 87.
  - `OpenExistingHeapFromAddress1` (`ID3D12Device13`) takes **any committed part**, overlapping parts included, and a committed **view of a section**.
  - A buffer in such a heap needs `ALLOW_CROSS_ADAPTER`; a texture must be row-major with one level.
- XCL `gpu/uma.rs` (RX 9070): "a reservation with partial commit is rejected", 4,095 MiB works, opening 4 GiB takes about 0.5 s.

**Data the GPU reads heavily, in place**
- victory-fork run 75: a skinning list took 4.5 ms with its data in VRAM and 50.5 ms over the bus.
- XCL `uma_driver.rs`, NVIDIA: GPU loads and atomics on imported pages ran 8–22× slower than on a driver CUSTOM L0 heap, and a frame replay ran 4–270× faster.
- AMD: not reported anywhere.

**Section-backed title memory**
- GTA VI keeps its constants ring in 185 MB of 32-bit graphics memory at 0x34310000: one `XMemAllocatePhysicalPages`, five `XMemMapPhysicalPages`, one section (Belobug `port.rs`).
- victory-fork (`VICTORY_INPLACE_CONSTANTS`) and Belobug (port #1) map that section **a second time at an address of their own** and open that view with `…FromAddress1`. The title's views stay free to unmap, remap and protect.
- Belobug's `port_cbv` on top of it: about 22,000 constant-buffer copies a frame went to zero, −4.7 ms.
- kelvaroq `0063` opens physical-pool sections with `OpenExistingHeapFromFileMapping` instead, behind its own commit budget. That is the call that leaks on emax's build.

**Submission**
- Upstream VIctory waits for every submit.
- victory-fork's late-wait and relay stages:
  - run 92: 172 ms of a 200 ms frame were waiting;
  - with late wait alone: the card worked about 242 ms of a frame and one thread prepared, waited and copied back for about 220 ms.
- Belobug:
  - the preparing thread is the wall at 48 ms of 55;
  - list calls recorded, then translated by 8 threads: 75 → 68 ms;
  - preparing on a thread of its own: 103 → 75 ms.
- kelvaroq:
  - an async submit thread with at most 2 frames in flight: p50 115.5 → 108.5 ms, p95 568 → 262 ms;
  - after that the submit thread (85.8 ms of work) was the only critical path.
- XCL submits on the title's own thread. It does bottom-of-pipe writes, fence cells and late releases on worker threads.

### Decisions per part

| Part | VIctory family | kelvaroq | XCL | Decision |
|---|---|---|---|---|
| **Memory windows** | Whole private allocation via `…FromAddress`, a part of one or a second view of a section via `…FromAddress1`; cap of 4 GiB in place (`VICTORY_INPLACE_MB`) | File-mapping pool sections (leak here), per-page section+offset lookup while views move | 4/8/16 windows at `base + k·4 GiB`, base aligned to the aperture, each window one `VirtualAlloc(RESERVE\|COMMIT)` at that exact address; window = `(addr>>32) − (base>>32)` | **Adapt, written fresh.** ADR 0003's strides, each a single allocation *placed at* its 4 GiB-aligned address (not a part of a larger reservation, which `…FromAddress` refuses). Plus "part" windows through `…FromAddress1` for ranges the title placed itself (private parts, and second views of sections). Section views stay **off** until the new leak probe clears them. The window table keeps a base per window, so window 0 is not forced to start at address 0 (see "ADR 0005 needed") |
| **Ownership and fences** | Upstream: every submit waited for. Late wait/relay: flights in the air, landed in order by one thread; the title's fences signalled only when the card has run the work. DexNom: guest ranges mapped to submission numbers. Belobug: reuse after 2 s | Fork's relay | `late_release.rs`: last release held until every queue that used the object has passed a fence value; `alloc_pool.rs`: allocators set aside while recordings are in flight | **Write fresh, adapting three ideas:** per-queue last-use values per resource (XCL's late release, generalised to every emax object); allocator recycling only after its fence (XCL); release and range claims keyed to submission numbers (DexNom). No time-based reuse: fences are exact. Title fences are signalled by the GPU queue itself, so they complete only when the card has run the work, as the forks learned |
| **CPU↔GPU write tracking** | Write watch per 4 KiB + read-only guards per 64 KiB + journal; 10–15 ms of the 48 ms submit thread (Belobug) | One `GetWriteWatch` per reservation per submit: p50 129.2 → 109.5 ms | Changed 64-byte chunks per submit, about 0.8 ms per submit | **Not in G1.** In place needs none: CPU and GPU see the same pages, and ordering comes from fences and the title's own waits, as on the console. G2 adds tracking for resources that move to VRAM, and the G1 bandwidth numbers decide which ones are worth moving |
| **Submission threading** | Belobug: recording translated by 8 threads, one preparing thread is the wall | `victory-submit` thread, ≤ 2 frames ahead | Submits on the title's thread; worker threads for bottom-of-pipe writes, fence cells and late release | **Write fresh.** Record workers → one submit thread → one completion thread. The title-side call only enqueues. The submit thread does no per-byte work, which is what made every fork's submit thread the wall. The completion thread does what XCL's workers do (retirement, recycling, fence-ordered CPU work) and adds the watchdog and device-removed handling |

**Why not port VIctory's code.** Its memory code exists to keep host copies coherent, which is exactly the part emax avoids. Its in-place code sits behind about a dozen process-wide `VICTORY_*` switches that the emax rules forbid. What emax takes from it are the measured rules and the second-view technique, written fresh.

**Rejected alternatives:**
- Host copies with write tracking as the base model: the measured wall in every fork.
- One big UMA region as in early XCL: too small (XCL's XDefiant pool of 8 GB didn't fit) and a single commit of many gigabytes.
- A VRAM mirror of everything (XCL's "sparse windows"): it brings back write tracking and upload costs on every submit, and doubled commit (28.7 GB once).
- Submitting on the title's thread (XCL): the title waits on driver time, which kelvaroq measured at about 13 % of busy submit samples.

## Where each kind of data lives (the hybrid model)

Decided 27/11/2026: the user asked for the best approach for performance and stability, AMD first and NVIDIA later. GTA VI is GPU-heavy, so the GPU-hot data goes to VRAM. Data the CPU writes every frame stays in place, where it costs nothing to keep in step.

| Data | Written by | Home | Slice |
|---|---|---|---|
| Render targets, depth, UAV textures, GPU-only buffers | GPU only | **VRAM**, 64 KiB pages with tiled resources, aliasing as on the console (the idea of XCL's `vram.rs`) | G2 |
| Textures from disk | CPU once (after F2 detiling and F3 BCPack), then GPU | **VRAM**, uploaded on the copy queue; a slot shows a texture only after its upload ran (Belobug's fix for a device loss every 15 min) | Phase 3, on G2's pages |
| Constants, vertex and index rings, descriptor memory, per-frame data | CPU every frame | **In place** (G1) | G1 |
| Buffers the GPU reads heavily and the CPU rarely writes | Mostly CPU, rarely | **Moved to VRAM at a fence** when `home_bandwidth` shows the move pays; CPU writes are then found and sent up before the next use | G2 |
| GPU-written data the CPU reads back (ocean height maps) | GPU, then CPU | **In place**, so the CPU sees it after the fence with no copy back | G1 |

**Why not everything in VRAM:**
- every CPU write would have to be found and copied, which is the wall in every fork;
- GPU writes the CPU reads would have to come back: 58–60 ms of a 104 ms frame in VIctory;
- a Series X title's ~13.5 GB doesn't fit an 8 GB card;
- the CPU reads CPU-visible VRAM at about 30 MB/s (kelvaroq).

**Why not everything in place:** the GPU reads system memory over the bus. One skinning list took 50.5 ms over the bus against 4.5 ms in VRAM (victory-fork).

**AMD first:** the G1 `home_bandwidth` numbers on the RX 6650 XT set G2's move threshold. NVIDIA's 8–22× penalty for imported pages (XCL) is handled in phase 6 by the same ledger, with a different threshold.

### G2 — VRAM homes and moves at fences (next slice, outlined)

- **VRAM pages:** a `VramHeap` type (the only type that may take tile mappings), 64 KiB pages, reserved resources for GPU-owned targets. Placements stay on 64 KiB on AMD: Vice-Tay found that 4 KiB pooled texture placements lost the device on an RX 7900 XTX.
- **Moving a buffer to VRAM:**
  - copy a buffer between in place and VRAM only when `Ledger::may_move` says it is idle;
  - CPU writes to a moved range are found by write watch on that range only, and sent up as changed chunks on the copy queue;
  - the direct queue GPU-waits on that copy, so the CPU never stalls.
- **What moves:** a per-resource policy fed by GPU read counts and the AMD bandwidth table.
- **Gate:** a G2 replay scene's GPU time and the submit thread's time per frame, before and after, on the RX 6650 XT.
- G2 gets its own spec and plan after the G1 measurements are in.

## Design

### Module layout

| File | Contents |
|---|---|
| `crates/emax-gpu/src/memory/mod.rs` | Public re-exports |
| `memory/range.rs` | `TitleRange`, `Backing`, the `TitleMemory` trait |
| `memory/window.rs` | `InPlaceHeap`, `Window`, `WindowTable` |
| `memory/stride.rs` | 4 GiB-aligned stride allocation for memory emax places itself, and the headroom check |
| `memory/test_memory.rs` | `TestTitleMemory`, the test double |
| `crates/emax-gpu/src/ownership.rs` | `ResourceId`, `Home`, `Ledger`, `Retirement` |
| `crates/emax-gpu/src/submit/` | `queues.rs`, `record.rs`, `spine.rs` (submit and completion threads), `frames.rs` |
| `crates/emax-gpu/examples/g1_measure.rs` | The new measurements, Agility build, JSON out |
| `crates/emax-gpu/tests/g1_*.rs` | Integration tests on WARP/hw |

**Test double:** `TestTitleMemory` and `WindowPolicy::measuring()` are `#[doc(hidden)] pub` behind a non-default feature `test-memory`, so that A2's tests can use them too.
- `emax-gpu`'s own integration tests and `g1_measure` get the feature through a self dev-dependency: `[dev-dependencies] emax-gpu = { path = ".", features = ["test-memory"] }`.
- A plain `cargo nextest run --workspace` therefore builds and runs them; nothing is skipped silently.
- *My call.*

### Ranges (the interface A2 implements)

```rust
pub struct TitleRange { pub va: u64, pub len: u64, pub backing: Backing }
pub enum Backing {
    /// A whole VirtualAlloc allocation: va is its base, len its full size, every page committed, one protection.
    WholeAllocation,
    /// A committed part of a private allocation (needs ID3D12Device13).
    PrivatePart,
    /// Pages of a section mapped as a title view at `va`. `section` is borrowed (A2 owns it);
    /// G1 maps its own second view of `[offset, offset + len)` and opens that.
    SectionView { section: RawHandle, offset: u64 },
}
pub trait TitleMemory: Send + Sync {
    /// What backs `[va, va + len)` now, or None if it isn't one contiguous, committed, uniformly protected range.
    fn describe(&self, va: u64, len: u64) -> Option<TitleRange>;
    /// G1 has opened a heap over this range: the title must not decommit, free or reprotect it (whole/part),
    /// or the second view keeps the pages alive (section view). Called before the heap exists.
    fn pinned(&self, range: &TitleRange);
    /// Every queue has passed the last use of that heap and it is closed: the range is the title's again.
    fn unpinned(&self, range: &TitleRange);
}
```

- **Threads:** `pinned` runs on the `emax-gpu-open` worker; `unpinned` runs on the completion thread.
- **Contract:** implementations must be cheap and non-blocking, and must not call back into `emax-gpu`. This is documented on the trait. *My call.*
- **`describe`:** it returns a range only if the title will not decommit, free or reprotect it while a heap stands on it.

- **The test double** makes real memory for each kind: `VirtualAlloc` whole allocations; a larger allocation, for parts; `CreateFileMappingW` sections with `SEC_COMMIT` and `SEC_RESERVE`, plus a mapped title view. It records `pinned`/`unpinned` calls, so tests can assert their order.
- **`RawHandle` and the second view:** `RawHandle` is a plain `isize` newtype, so the trait doesn't leak `windows` types. G1 duplicates nothing: it maps its own view with `MapViewOfFile3` and unmaps it in teardown, after the heap is released and its retirement has passed.

### Windows

- **`InPlaceHeap`** owns an `ID3D12Heap` opened from an address, plus what backs it (nothing for a whole allocation, G1's own view for a section).
  - It exposes **no tile-mapping operation**, and it can't be passed to anything that takes a tile-mapping heap: there is no such API in G1, and G2's VRAM module will take its own `VramHeap` type.
  - It has no public constructor other than `WindowTable::open`.
- **`Window`** = the `InPlaceHeap`, one buffer placed over all of it, its GPU VA and its title range.
  - The buffer is created with `ALLOW_CROSS_ADAPTER` only, in state `COMMON`. Buffers promote from `COMMON` for copies, and this is the flag set the probes already proved (`probe/heap_common.rs`).
  - Unordered access is added when shaders need it (phase 1 D3D12.X), with its own WARP test. *My call:* G1 has no shader use.
- **`WindowTable`:**
  - `open(&self, va, len) -> Result<WindowId, GpuError>`: asks the `TitleMemory` to `describe` the range and picks the call:
    - `WholeAllocation` → `…FromAddress`
    - `PrivatePart` → `…FromAddress1`
    - `SectionView` → second view, then `…FromAddress1`
  - `translate(&self, va, len) -> Option<u64>`: the GPU VA, or `None` if the range isn't wholly inside one window.
  - `close(&self, id)`: hands the window to `Retirement` with its last-use values.
  - **Limits:** at most `MAX_WINDOWS = 16` open at once (XCL's widest aperture). Windows never overlap in title VA; an overlapping `open` is `WindowOverlap`.
  - **Part windows and section views are gated** (measure, then enable; ADR 0003: shapes not probed are not used):
    - A `WindowPolicy { parts: bool, section_views: bool }` is passed to `WindowTable::new`. `WindowPolicy::SHIPPING` is `{ parts: false, section_views: false }` and is the only policy a non-test caller can name.
    - While a kind is off, its range is refused with `GpuError::WindowKindGated(kind)`.
    - `WindowPolicy::measuring()`, which turns both on, exists only behind the `test-memory` feature. G1's own tests and `g1_measure` use it.
    - `SHIPPING` changes by a separate, reviewed commit only after:
      - the user has run `from_address_rules` (parts) and `section_view` (sections, with `commit_lost_bytes` at the noise floor) on the card;
      - and ADR 0005 records them.
  - Part windows also need `ID3D12Device13`, obtained by an on-demand `cast` of the device. Its absence is `GpuError::Unsupported(..)` at `open`, never a panic or a fallback that pins different memory.
  - **Reprotection:** only ranges the title will never decommit or reprotect while open may be handed to `open`. `TitleMemory::describe`'s contract says so, and A2's registry decides it (`.claude/rules/gpu-d3d12.md`).
- **Opening off the hot path:**
  - Window opens run on the `emax-gpu-open` worker thread. `WindowTable::open_async` returns a `Ticket` to wait on; `open` is the blocking form, for tests and boot.
  - Before every commit G1 itself makes (strides, test double), the stride code checks commit headroom against `len + COMMIT_MARGIN`. Short of it, the result is `GpuError::CommitHeadroom { need, available }`.
  - The headroom check reuses the probes' code in place: `probe::context::commit_headroom` and `probe::heap_common::COMMIT_MARGIN` become `pub(crate)`, and nothing moves. *My call:* a visibility change only, so the probe and its tests are untouched.
- **Strides** (memory emax places, which A2's allocator will use):
  - `Stride::reserve_at(k)` allocates `VirtualAlloc(base + k·4 GiB, window_bytes, MEM_RESERVE | MEM_COMMIT)` at that exact address.
  - It also reserves the 64 KiB tail as a separate `MEM_RESERVE` allocation, so nothing else lands there.
  - `window_bytes` = the adapter's probed maximum, rounded down to 64 KiB and capped at 4,294,901,760 (ADR 0003). Tests pass 256 MiB.
  - `base` is the first free 4 GiB-aligned address at or above 16 GiB with room for the requested strides.
- **Teardown order:** the same order as the probes' `OpenHeap`, but driven by fence values through `Retirement`, not by a blocking fence round trip. `OpenHeap` is not reused.
  1. Every queue passes the window's last use.
  2. The placed buffer and the heap are released.
  3. The device is checked.
  4. G1's view is unmapped.
  5. `unpinned` is called.

### ADR 0005 needed (flagged, not decided in G1)

- **The aligned-base follow-up.** ADR 0003's follow-up says "reserve 8 GiB, commit at a 4 GiB-aligned offset inside it, open the heap there". VIctory measured that `…FromAddress` refuses that. The `aligned_window` measurement checks the corrected form: an allocation placed at the aligned address.
- **Window 0 and 32-bit memory.** "Window = high 32 bits" can't cover title memory that must sit below 4 GiB (GTA VI's 32-bit graphics memory), because the first 4 GiB stride can't be one allocation. `WindowTable` keeps a base per window, so that memory can be a part or section-view window. Whether shaders then subtract a per-window base (one subtract; XCL subtracts the aperture base) is a shader ABI question for track C.
- **ADR 0005, after the measurements.** It records `…FromAddress1`'s rules, the section-view leak result, the aligned-base result and the bandwidth table. It amends ADR 0003's addressing rule, and the user approves it. It is written after G1's code tasks, from the committed JSON.

### Ownership ledger

- **`ResourceId`:** a `u64` from a counter.
- **`Home`:**
  - `InPlace { window: WindowId, offset: u64 }`, the only variant G1 creates;
  - `Vram`, defined for G2's logic tests, never constructed outside tests in G1.
- **`Ledger`:**
  - `register(home, len) -> ResourceId`.
  - `touch(id, queue, value)`: the submit thread calls it for every resource a submission names.
  - `last_use(id) -> [u64; QUEUES]`.
  - `is_idle(id, completed: [u64; QUEUES]) -> bool`.
  - `may_move(id, completed) -> Result<(), Busy>`: **the "copies only at fence boundaries" rule as code**. It is used by G2. In G1 it is tested only as logic.
- **`Retirement`:**
  - `retire(obj: Box<dyn Retire>, last_use: [u64; QUEUES])`;
  - `collect(completed)` drops, in retirement order, every object whose last use every queue has passed.
  - Windows, placed buffers, G1's own resources and command allocators all go through it. Nothing in `emax-gpu` is dropped while a queue may use it.
- **Range claims** (adapted from DexNom's `writeback.rs`):
  - a submission declares the title ranges its work may write;
  - `Ledger::writes_in_flight(va, len, completed) -> bool` answers whether any unfinished submission declared a write there.
  - That is what A2 needs before it lets the title free or reprotect a range. In G1 it is logic and tested; nothing calls it yet.
- **The ledger is pure logic:** no D3D12 types, `Mutex`-guarded maps, unit-tested on hosted CI without a GPU.

### Submission spine

- **Queues:** `Queues` holds one direct, one compute and one copy queue (`QUEUES = 3`). Each has its own `ID3D12Fence` and a monotonically increasing value. Submission *n* on queue *q* signals *q*'s fence with *n* after its lists.
- **Record workers:**
  - `Recorder::record(queue_kind, job: impl FnOnce(&ID3D12GraphicsCommandList) -> Result<(), GpuError> + Send + 'static) -> Recorded`;
  - runs on one of `record_workers` threads (default 4, *my call*; Belobug used 8 for translation);
  - takes an allocator and a list from per-queue-type pools.
  - An allocator returns to its pool only through `Retirement`, after its fence (XCL `alloc_pool.rs`).
- **Title-side calls:**
  - `Spine::submit(queue, items: Vec<Item>) -> SubmissionId`, with `Item = Lists(Vec<Recorded>) | Signal(&TitleFence, u64) | Wait(&TitleFence, u64) | Touch(ResourceId) | Claim(va, len)`.
  - It **only enqueues** onto an unbounded MPSC channel and returns a `SubmissionId`. It never waits for recording, the driver or the GPU.
  - The submission's number and queue order are fixed at this call, so the queue order is the title's call order.
- **Submit thread** (`emax-gpu-submit`), for each submission in order:
  1. Wait for its recordings to close (a recording failure becomes a submission failure, reported through the completion path).
  2. `touch` the ledger.
  3. `ExecuteCommandLists` in one call per submission.
  4. Translate `Signal`/`Wait` into `queue.Signal`/`queue.Wait` on the title fence's `ID3D12Fence`: GPU-side waits, no CPU wait.
  5. Signal the queue's own fence.
  - It does **no** memory work of any kind.
- **Who owns what:** the queues are created and owned by the `Spine` (`Spine::new(&GpuDevice, SpineConfig)`), not by `GpuDevice`. `device.rs` is unchanged. *My call.*
- **`TitleFence`:**
  - wraps an `ID3D12Fence`, separate from the queues' own fences, so its completed value is the GPU's, and it is signalled only when the card has run the work;
  - one title fence may be signalled and waited on from any queue;
  - a `Wait` enqueued before the matching `Signal` is legal, as on the console and in D3D12: it is a GPU-side wait. A value that is never signalled shows up as a watchdog event, not as an error at `submit`;
  - offers `completed()` and `wait(value, timeout)` for the title's CPU-side waits.
- **Completion thread** (`emax-gpu-complete`):
  - waits on the queue fences with one event per queue (`SetEventOnCompletion` + `WaitForMultipleObjects`, 100 ms slices);
  - on progress, runs `Retirement::collect`, and runs the CPU-side completion callbacks in submission order;
  - G1 supports `Item::OnComplete(Box<dyn FnOnce() + Send>)`, the hook XCL uses for bottom-of-pipe writes into memory the GPU can't see. *My call; small.*
- **Watchdog:** if a queue has work in flight and its fence hasn't moved for `WATCHDOG = 5 s` (XCL's value), the completion thread logs one `tracing::error!` with the queue, the submission number and the pending wait. It goes on waiting and never removes the device.
- **Device removed:**
  - when a fence reads `u64::MAX` or a D3D12 call returns `DXGI_ERROR_DEVICE_REMOVED`, the spine logs `GetDeviceRemovedReason` through `tracing`;
  - it stops both threads and fails every pending ticket with `GpuError::DeviceRemoved(hr)`;
  - later `submit` calls return that error without enqueuing, so `submit` returns `Result<SubmissionId, GpuError>`.
  - Retired objects are leaked on purpose: after removal the GPU's state is unknown, as in `OpenHeap::leak`.
- **Frames in flight:** `Spine::end_frame()` returns a frame number. `Spine::wait_frames_ahead(max)` blocks until at most `max` frames are unfinished (default 2, kelvaroq's measured choice). It is the only blocking call meant for the title's thread, and phase 1's `PresentX` will call it.
- **Shutdown:** `Spine::drop` drains (waits for every queue, with a 5 s per-queue cap and an error log past it), collects retirement and joins the threads. A thread that panics is reported as `GpuError::SpineThread`, never swallowed.

### New measurements (`examples/g1_measure.rs`)

Each subcommand writes one JSON file in the probes' style (`machine`, `pins`, `measurements`) under `target/probes/`. The user runs them; CI never runs the leak or full-size ones. *My call:* output types live in the example, using `serde_json`, which is already a dev-dependency.

| Subcommand | Measures | Safety |
|---|---|---|
| `from_address_rules` | `…FromAddress` on a whole allocation (ok) and on a non-base address of one (expected refusal, HRESULT recorded); `…FromAddress1` on a committed part (ok/refused); `ID3D12Device13` present | 256 MiB, default |
| `section_view` | `SEC_COMMIT` and `SEC_RESERVE` (committed view) sections, 256 MiB, with a "title" view and G1's view; `…FromAddress1` on G1's view; a GPU copy into it read back through the **title** view (same pages); `UnmapViewOfFile` of the title view while the heap stands (recorded either way: an assumption to measure, not a given); commit bracket `before → open → closed → settled` and a cross-process `commit_lost_bytes` (as `file_mapping_commit_leak`) | **Opt-in, `--accept-commit-loss`**; may cost up to 2 × 256 MiB of commit until reboot if it leaks; never in CI |
| `aligned_window` | `VirtualAlloc` at the first free 4 GiB-aligned address ≥ 16 GiB, at the adapter's maximum window size; `…FromAddress`; `open_ms`; a 64 MiB copy check | Full size on hw needs commit headroom of size + 2 GiB; refuses otherwise |
| `home_bandwidth` | GPU copy GB/s, 256 MiB, 5 runs each, median and min: read and write for (a) an imported in-place heap, (b) a driver `CUSTOM` heap, `WRITE_BACK`, `L0`, (c) a `DEFAULT` heap (VRAM), (d) a GPU upload heap where supported; timed with timestamp queries | Default; the copy-only answer to XCL's NVIDIA 8–22× and VIctory's 10× |
| `submit_latency` | The spine's gate workload on the chosen adapter | Default |

### The test oracle

All checks need no shaders and no DXC.

- **Copy oracle:** a GPU `CopyBufferRegion` writes a known pattern from an upload buffer into a window, then copies it back out into a readback buffer. The bytes are verified both through the title's CPU view of the window and through the readback buffer. Section windows are verified through the *title's* view, which proves the GPU wrote the shared pages.
- **Validation:** every integration test starts by clearing the info queue and ends by asserting `validation_errors()` is empty, with the debug layer and GPU-based validation on.
- **Ordering oracle:** every submission's completion callback appends its number to a per-queue log. The test asserts each log is strictly increasing and complete.
- **Commit oracle:** an in-process commit bracket (`GetPerformanceInfo`), as the probes use: before, after N open/close cycles, after settle.

### Done gate (numbers recorded in the PR)

| # | Check | Pass |
|---|---|---|
| G1 | Title-side `submit()` time over 10,000 submissions of one small copy list, round-robin over 3 queues, on WARP | p99 < **50 µs**; p50, p99 and max recorded |
| G2 | Fence order in the G1 workload, plus 1,000 random cross-queue `Wait`/`Signal` pairs (half the waits enqueued before their signal); plus one deliberately never-signalled wait in a separate test | 100 % in order; no watchdog event in the first, exactly one in the second |
| G3 | Debug layer + GPU-based validation across every G1 integration test on WARP | 0 errors |
| G4 | 20 open/close cycles of a 256 MiB whole-allocation window, in-process commit | Settled within ±16 MiB of before |
| G5 | `pinned` called before each heap open, `unpinned` after its close, never while a queue may use it | Asserted in tests |
| G6 | Source-scan test: `UpdateTileMappings`, `CopyTileMappings` and `OpenExistingHeapFromFileMapping` appear in no `crates/emax-gpu/src` file outside `probe/` | Passes |
| G7 | The project done gate (check, nextest, doctests, clippy `-D warnings`, fmt, `cargo xtask policy`) | Green |
| R1 | On hw (user's RX 6650 XT): `aligned_window` open_ms; `home_bandwidth` table; `submit_latency` p99; `from_address_rules`; `section_view` (when the user accepts the commit cost) | Recorded, not gated; they feed ADR 0005 and G2 |

## Risks

- **`…FromAddress1` missing on the hosted runner's OS runtime.**
  - Effect: part-window tests can't run there.
  - Handling: they assert either a verified copy or `Unsupported` naming `ID3D12Device13`, and print which; the hw run must show success.
- **Section views leak commit like file-mapping heaps.**
  - Effect: the gate stays closed, and GTA VI's 32-bit memory waits for another path.
  - Handling: the A2/ADR 0005 options are a private-memory copy of that region, or an XCL-style placement of physical pages inside a stride.
- **Pinning adds working set:** opening locks every page, and a 4 GiB window means 4 GB resident. ADR 0003's headroom check already refuses rather than degrades; A2 sizes windows to what the title actually uses.
  - Neptune_VI rejects whole-title-memory in place for exactly this reason (13 GB pinned).
  - In emax, only CPU-written ranges are in place (see "Where each kind of data lives"); a 16 GB machine must never pin the whole title.
- **The in-place bandwidth on AMD turns out as poor as on NVIDIA.**
  - Effect: GPU-hot resources must move early.
  - Handling: that is G2, and the `home_bandwidth` numbers decide it.

## Left to the builder

- Internal data structures (maps, locks, channel crate: std's `mpsc` unless a measurement says otherwise; no new dependency without approval).
- Exact `GpuError` variant names beyond those named here.
- The JSON layout of `g1_measure` within the probes' style.
- The number of 100 ms slices, and the record-worker pool's internal queueing.
