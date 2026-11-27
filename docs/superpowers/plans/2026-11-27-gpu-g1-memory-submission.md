# `emax-gpu` G1 — title memory in place, ownership, submission spine — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `emax-gpu` gives the GPU title memory in place, through heaps opened on the title's own pages, and tracks every GPU object's last use per queue. Nothing is freed while a queue may still use it. Submissions run on dedicated threads, and the title-side call only enqueues.

**Architecture:** Three new module trees in `crates/emax-gpu/src`:
- `memory/`: ranges, the `TitleMemory` trait and its test double, windows, strides.
- `ownership.rs`: ledger and retirement, pure logic.
- `submit/`: queues, record workers, the submit and completion threads, title fences, frames in flight.

A new example, `examples/g1_measure.rs`, takes the measurements the user runs on the card. The oracle is GPU copies verified through CPU views, on WARP with the debug layer and GPU-based validation.

**Tech Stack:** Rust 1.85 (edition 2024), `windows` 0.62.2, `tracing` 0.1 (workspace dependency, newly used by `emax-gpu`), `serde_json` (existing dev-dependency), `cargo-nextest`.

**Status:** plan approved by the user 27/11/2026.

**Spec:** `docs/superpowers/specs/2026-11-27-emax-gpu-g1-memory-submission-design.md` (approved by the user 27/11/2026). Read it in full before Task 1. Also read ADR 0003 and `.claude/rules/gpu-d3d12.md`.

## Global Constraints

- **Priorities:** performance and stability.
- **Scope:** only `crates/emax-gpu/` changes. No change to `emax-core`, `xtask`, `emax-hle`, `emax-loader`, `emax-launcher`, `emax-pe`, `emax-shader` or `emax-formats`.
- **Languages:** Rust only. No C, C++ or Python.
- **Dependencies:** the only additions to `crates/emax-gpu/Cargo.toml` are:
  - `tracing = { workspace = true }` under `[dependencies]`, justified in the Task 1 commit body: "emax rule: diagnostics through tracing";
  - a self dev-dependency `emax-gpu = { path = ".", features = ["test-memory"] }`;
  - a feature `test-memory = []` (Task 8 adds `dep:serde_json` to it);
  - `serde_json = { workspace = true, optional = true }`, enabled only by `test-memory` (Task 8; already a dev-dependency);
  - `windows` features if a call needs one (not new crates).
- **Rust rules:**
  - `#![deny(unsafe_op_in_unsafe_fn)]` stays.
  - Every `unsafe` block gets a `// SAFETY:` comment naming the invariant.
  - No `unwrap`, `expect` or `panic!` in non-test code.
  - Typed `GpuError` variants.
  - MSRV 1.85: no `is_multiple_of`, no `as_chunks`.
- **Hard rules (anti-goals):**
  - No `UpdateTileMappings`, `CopyTileMappings` or `OpenExistingHeapFromFileMapping` anywhere in `crates/emax-gpu/src` outside `probe/`.
  - No compute or hash pass over in-place memory.
  - No `EMAX_*` switch.
  - No blocking on the title-side `Spine::submit` path.
  - Nothing a queue may still use is dropped before its retirement has passed.
- **Window size:** strides are on a 4 GiB stride. The window is the adapter's maximum, capped at `MAX_WINDOW_BYTES = 4_294_901_760`. Tests use `TEST_WINDOW_BYTES = 256 << 20`.
- **Commit margin:** `COMMIT_MARGIN` (2 GiB, `probe::heap_common`) is checked before every commit G1 makes.
- **Gates are code constants:** `WindowPolicy::SHIPPING = { parts: false, section_views: false }`; `WindowPolicy::measuring()` only with feature `test-memory`.
- **Sources:**
  - Nothing from another repo is ported; every part is written fresh from the spec.
  - Never open, copy or paraphrase XCL code, or kelvaroq's patches (`0049`, or the parts of `0053`/`0062`/`0063` marked "Approach after XCL").
  - The spec already holds the ideas you need.
- **Tests:** WARP by default with debug layer + GBV; `EMAX_TEST_ADAPTER=hw` for the card. Every integration test clears validation messages first and asserts `validation_errors()` is empty last.
- **Never run:** `cargo xtask probe --stress`, the file-mapping probes, or `g1_measure section_view`. Those are the user's to run.
- **Done gate per task:**
  - `cargo check --workspace --all-targets`
  - `cargo nextest run --workspace`
  - `cargo test --doc --workspace`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo fmt --all -- --check`
  - `cargo xtask policy`

## Review Focus

1. **The title frees or remaps a range while the GPU still uses it.** `unpinned` must never fire before every queue has passed the window's last use, even when `close` is called right after a submit. (Task 6, `unpinned_waits_for_the_last_use_on_every_queue`)
2. **Device removal mid-flight.** Pending tickets fail with `DeviceRemoved`, later `submit` calls return the error, the threads exit, and retired objects are leaked, not freed. (Task 6, `device_removal_fails_pending_work_and_leaks_retired_objects`, driven by an injected removal)
3. **Garbage ranges from `TitleMemory`.** Zero length, `va + len` overflow, an unaligned va, a range over 4,294,901,760 bytes, an overlap with an open window, a range straddling two windows in `translate`: each gives its typed error or `None`, never a panic. (Task 2, `bad_ranges_are_refused_with_their_reason`)
4. **Commit exhaustion.** A stride or test allocation that would leave less than `COMMIT_MARGIN` free returns `CommitHeadroom`, and nothing is committed. (Task 3, `strides_refuse_without_headroom`, using an injected headroom value)
5. **A recording job that fails or panics.** The submission fails through its ticket, later submissions on that queue still run in order, and the spine keeps working. (Task 5, `a_failing_record_job_fails_only_its_submission`)

---

### Task 1: Errors, ranges, the `TitleMemory` trait and the test double

**Files:**
- Modify:
  - `crates/emax-gpu/Cargo.toml` (`tracing`, feature `test-memory`, self dev-dependency)
  - `crates/emax-gpu/src/lib.rs` (`pub mod memory;`)
  - `crates/emax-gpu/src/error.rs` (new variants)
  - `crates/emax-gpu/src/probe/context.rs` (`commit_headroom` → `pub(crate)`)
  - `crates/emax-gpu/src/probe/heap_common.rs` (`COMMIT_MARGIN` → `pub(crate)`)
  - `crates/emax-gpu/src/probe/mod.rs` (make `heap_common` and `context` reachable as `pub(crate)` if needed)
- Create:
  - `crates/emax-gpu/src/memory/mod.rs`
  - `crates/emax-gpu/src/memory/range.rs`
  - `crates/emax-gpu/src/memory/test_memory.rs` (behind `#[cfg(feature = "test-memory")]`)
  - `crates/emax-gpu/tests/g1_test_memory.rs`

**Interfaces:**
- **Produces, public, from `emax_gpu::memory`:**
  - `pub struct RawHandle(pub isize);`
  - `pub struct TitleRange { pub va: u64, pub len: u64, pub backing: Backing }` (Clone, Debug, PartialEq, Eq)
  - `pub enum Backing { WholeAllocation, PrivatePart, SectionView { section: RawHandle, offset: u64 } }`
  - `pub trait TitleMemory: Send + Sync`, with `fn describe(&self, va: u64, len: u64) -> Option<TitleRange>`, `fn pinned(&self, range: &TitleRange)` and `fn unpinned(&self, range: &TitleRange)`. Copy the trait's doc text from the spec, threading and contract lines included.
  - `pub enum WindowKind { Whole, Part, SectionView }`
- **`GpuError` gains:**
  - `Unsupported(&'static str)`
  - `WindowKindGated(WindowKind)`
  - `BadRange { va: u64, len: u64, reason: &'static str }`
  - `WindowOverlap { va: u64 }`
  - `TooManyWindows`
  - `CommitHeadroom { need: u64, available: u64 }`
  - `OpenHeap(windows::core::Error)`
  - `DeviceRemoved(i32)`
  - `SpineThread(&'static str)`
  - `Record(String)`
  - `Busy`

  Each has `Display` (no repeated source) and `hresult()`. Existing tests in `error.rs` extend to the new variants.
- **Feature `test-memory`:** `#[doc(hidden)] pub struct TestTitleMemory` with:
  - `new() -> Self`
  - `alloc_whole(len) -> Result<u64, GpuError>` (`VirtualAlloc` RESERVE|COMMIT, read-write)
  - `alloc_with_part(total, part_offset, part_len) -> Result<(u64, u64), GpuError>`: returns `(allocation base, part va)`
  - `alloc_section(len, committed: bool) -> Result<u64, GpuError>`: a pagefile section (`SEC_COMMIT`, or `SEC_RESERVE` with the view's pages committed through `VirtualAlloc(MEM_COMMIT)`) and a mapped "title" view; returns the view's va
  - `events(&self) -> Vec<(Event, u64)>`, with `enum Event { Pinned, Unpinned }` and the range's va
  - `Drop` frees everything it made, and asserts in debug builds that no range is still pinned.

- [ ] **Step 1: Write the failing tests** in `tests/g1_test_memory.rs`:
  - `describe_reports_each_backing`: `alloc_whole(1 MiB)` describes as `WholeAllocation` with `va` = the base and `len` = 1 MiB. A part made by `alloc_with_part(4 MiB, 1 MiB, 1 MiB)` describes as `PrivatePart`. `alloc_section(1 MiB, true)` describes as `SectionView` with `offset` 0.
  - `describe_refuses_what_is_not_one_range`: an unknown va → `None`; a len running past the allocation's end → `None`; `len` 0 → `None`.
  - `pinned_and_unpinned_are_recorded_in_order`: call `pinned` then `unpinned` on a range; `events()` is `[(Pinned, va), (Unpinned, va)]`.
  - In `error.rs`'s test module: the new variants follow the existing source/Display rules.
- [ ] **Step 2:** Run `cargo nextest run -p emax-gpu g1_test_memory`. Expected: FAIL (module missing).
- [ ] **Step 3:** Implement the types, the trait and `TestTitleMemory`. Change the two visibilities.
- [ ] **Step 4:** Run the tests. Expected: PASS. Then run the done gate.
- [ ] **Step 5:** Commit: `feat: title memory ranges, the TitleMemory trait and its test double`. The body justifies `tracing`.

### Task 2: In-place windows and the window table

**Files:**
- Create:
  - `crates/emax-gpu/src/memory/window.rs`
  - `crates/emax-gpu/tests/g1_windows.rs`
  - `crates/emax-gpu/tests/g1_hard_rules.rs`
- Modify: `crates/emax-gpu/src/memory/mod.rs`

**Interfaces:**
- **Consumes:** Task 1's types.
- **Produces:**
  - `pub struct WindowPolicy { pub parts: bool, pub section_views: bool }`, with `pub const SHIPPING`. `#[doc(hidden)] pub fn measuring() -> Self` exists only under `test-memory`.
  - `pub struct WindowId(pub u32)` (Copy, Eq, Hash, Debug).
  - `pub const MAX_WINDOWS: usize = 16`, `pub const MAX_WINDOW_BYTES: u64 = 4_294_901_760`.
  - `pub(crate) struct InPlaceHeap`, which owns the `ID3D12Heap` and, for section views, G1's mapped view. It has no tile API.
  - `pub struct WindowTable`, with:
    - `new(dev: &GpuDevice, memory: Arc<dyn TitleMemory>, policy: WindowPolicy) -> Self`
    - `open(&self, va: u64, len: u64) -> Result<WindowId, GpuError>`
    - `translate(&self, va: u64, len: u64) -> Option<u64>`
    - `buffer(&self, id) -> Option<ID3D12Resource>`
    - `pub(crate) take(&self, id) -> Option<Window>`: removes the window from the table for retirement; Task 6 uses it.
  - In this task, `Window`'s `Drop` releases the buffer, then the heap, then unmaps G1's view, then calls `unpinned`. Its teardown order is unit-checked here; Task 6 makes `close` wait for fences before that drop.
- **Rules:**
  - Validation order: `len == 0`, overflow, `va % 65536 != 0` or `len % 65536 != 0`, or `len > MAX_WINDOW_BYTES` → `BadRange`, in that order. Then overlap → `WindowOverlap`; count → `TooManyWindows`; describe `None` → `BadRange { reason: "not one committed range" }`; policy → `WindowKindGated`; a missing `ID3D12Device13` → `Unsupported("ID3D12Device13")`.
  - `pinned` runs before the heap opens. If the open then fails, `unpinned` runs before `open` returns the error.
  - The placed buffer is `ALLOW_CROSS_ADAPTER` only, in `COMMON`, over the whole heap.

- [ ] **Step 1: Write the failing tests** in `tests/g1_windows.rs` (WARP by default):
  - `whole_window_round_trips_a_copy`: `alloc_whole(TEST_WINDOW_BYTES)`; `open`; GPU-copy a 1 MiB pattern (byte i = `(i * 31 + 7) as u8`) from an upload buffer to offset 64 KiB of the window's buffer, then out to a readback buffer. Wait with a fence. Both the title's CPU view at `va + 64 KiB` and the readback buffer hold the pattern. Validation errors: none.
  - `translate_stays_inside_one_window`: `translate(va, 4096)` = buffer GPU VA; `translate(va + len - 4096, 4096)` = GPU VA + len − 4096; `translate(va + len - 4096, 8192)` = `None`; `translate(va - 65536, 4096)` = `None`.
  - `shipping_policy_refuses_parts_and_section_views`: with `SHIPPING`, a part and a section give `WindowKindGated(Part)` and `WindowKindGated(SectionView)`, and `events()` is empty.
  - `part_and_section_windows_round_trip_or_report_device13`: with `measuring()`, each either passes the copy check or returns exactly `Unsupported("ID3D12Device13")`. Print which. The section copy is verified through the **title's** view.
  - `bad_ranges_are_refused_with_their_reason` (Review Focus 3): len 0; `va = u64::MAX - 65535`, len 131072; va + 4096; len `MAX_WINDOW_BYTES + 65536`; a range overlapping an open one; a 17th window (open 16 whole windows of 64 KiB each first). Each gives its exact variant.
  - `failed_open_unpins`: with `measuring()`, if parts give `Unsupported`, `events()` for that va is `[Pinned, Unpinned]`. If parts are supported, open a part whose describe the test double is told to lie about (a `#[doc(hidden)]` `TestTitleMemory::lie_next(Backing::WholeAllocation)` for a non-base va), so `…FromAddress` refuses. `open` returns `OpenHeap(_)` and the events are `[Pinned, Unpinned]`.
- [ ] **Step 2: Write the failing test** `tests/g1_hard_rules.rs::no_forbidden_calls_outside_probe` (gate G6):
  - It walks `crates/emax-gpu/src/**/*.rs` (path from `env!("CARGO_MANIFEST_DIR")`), skipping `src/probe/`.
  - It asserts no file contains `UpdateTileMappings`, `CopyTileMappings` or `OpenExistingHeapFromFileMapping`.
  - It also asserts `src/memory/window.rs` contains `const SHIPPING` with `parts: false` and `section_views: false`.
- [ ] **Step 3:** Run `cargo nextest run -p emax-gpu g1_windows g1_hard_rules`. Expected: FAIL (items missing).
- [ ] **Step 4:** Implement `window.rs`. Opening goes through `ID3D12Device3::OpenExistingHeapFromAddress` (whole) or `ID3D12Device13::OpenExistingHeapFromAddress1` (part, section). For section views, G1 maps its own view with `MapViewOfFile3(section, process, null, offset, len, 0, PAGE_READWRITE)` and opens on that view. Check the `windows` signatures with ctx7 or the local registry source.
- [ ] **Step 5:** Run the tests. Expected: PASS. Then run the done gate.
- [ ] **Step 6:** Commit: `feat: in-place windows over title memory, gated by kind`.

### Task 3: Strides, the headroom check and the open worker

**Files:**
- Create:
  - `crates/emax-gpu/src/memory/stride.rs`
  - `crates/emax-gpu/tests/g1_strides.rs`
- Modify:
  - `crates/emax-gpu/src/memory/window.rs` (`open_async`)
  - `crates/emax-gpu/src/memory/mod.rs`

**Interfaces:**
- **Consumes:** `probe::context::commit_headroom`, `probe::heap_common::COMMIT_MARGIN`, `WindowTable`.
- **Produces:**
  - `pub const STRIDE: u64 = 1 << 32`
  - `pub struct Stride { pub base: u64, pub window_bytes: u64 }`, with `Drop` releasing the window allocation and the tail reservation.
  - `pub fn reserve_strides(count: usize, window_bytes: u64) -> Result<Vec<Stride>, GpuError>`:
    - finds the first `base` ≥ 16 GiB, 4 GiB-aligned, with `count` free strides;
    - per stride: `VirtualAlloc(base + k·STRIDE, window_bytes, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)`, plus a `MEM_RESERVE` of the 64 KiB tail when `window_bytes == STRIDE - 65536`;
    - all or nothing: on any failure it frees what it made.
  - `pub(crate) fn check_headroom(need: u64, headroom: Option<u64>) -> Result<(), GpuError>`: `need + COMMIT_MARGIN <= headroom`, checked add; `None` headroom → `CommitHeadroom { need, available: 0 }`.
  - `WindowTable::open_async(&self, va, len) -> Ticket`, `Ticket::wait(self) -> Result<WindowId, GpuError>`. One `emax-gpu-open` thread per `WindowTable`, started lazily and joined in `Drop`.
- **`TestTitleMemory`** gains `adopt_stride(&Stride)`, which describes it as `WholeAllocation`.

- [ ] **Step 1: Write the failing tests** in `tests/g1_strides.rs`:
  - `strides_are_aligned_and_open_whole`: `reserve_strides(2, TEST_WINDOW_BYTES)`. Each `base % STRIDE == 0` and `base >= 16 << 30`; the second base is the first + `STRIDE`. Adopt both, open both through `open_async(...).wait()`, and run Task 2's copy check on the second.
  - `strides_refuse_without_headroom` (Review Focus 4, unit test in `stride.rs`): `check_headroom(1 << 30, Some((2 << 30) + (1 << 30) - 1))` → `CommitHeadroom`; `Some(3 << 30)` → Ok; `None` → `CommitHeadroom { available: 0, .. }`; `need = u64::MAX` → `CommitHeadroom`, no overflow.
  - `open_async_never_runs_on_the_caller`: `open_async` returns before the open completes. The ticket's result carries the open thread's name, `emax-gpu-open`, through a `#[doc(hidden)]` test hook recording `std::thread::current().name()`.
- [ ] **Step 2:** Run the tests. Expected: FAIL.
- [ ] **Step 3:** Implement. `reserve_strides` calls `check_headroom(window_bytes * count, commit_headroom())` before any `VirtualAlloc`.
- [ ] **Step 4:** Run the tests. Expected: PASS. Then run the done gate.
- [ ] **Step 5:** Commit: `feat: 4 GiB-aligned strides, commit headroom and off-thread window opens`.

### Task 4: Ownership ledger and retirement (pure logic)

**Files:**
- Create: `crates/emax-gpu/src/ownership.rs` (with its `#[cfg(test)] mod tests`)
- Modify: `crates/emax-gpu/src/lib.rs` (`pub mod ownership;`)

**Interfaces:**
- **Produces:**
  - `pub const QUEUES: usize = 3`, `pub enum QueueKind { Direct = 0, Compute = 1, Copy = 2 }`, `pub type Values = [u64; QUEUES]`.
  - `pub struct ResourceId(pub u64)`, `pub enum Home { InPlace { window: WindowId, offset: u64 }, Vram }`.
  - `pub struct Ledger`, with:
    - `new()`
    - `register(&self, home: Home, len: u64) -> ResourceId`
    - `touch(&self, id, q: QueueKind, value: u64)`: keeps the max per queue
    - `last_use(&self, id) -> Option<Values>`
    - `is_idle(&self, id, completed: &Values) -> bool`
    - `may_move(&self, id, completed: &Values) -> Result<(), GpuError>`: `Busy` unless idle
    - `forget(&self, id) -> Option<Values>`
    - `claim(&self, submission: u64, q: QueueKind, value: u64, va: u64, len: u64)`
    - `writes_in_flight(&self, va: u64, len: u64, completed: &Values) -> bool`
  - `pub trait Retire: Send {}`, with a blanket impl for `T: Send`.
  - `pub struct Retirement`, with `retire(&self, obj: Box<dyn Retire>, last_use: Values)`, `collect(&self, completed: &Values) -> usize` (drops due objects in retirement order, returns how many) and `leak_all(&self)` (forgets everything without dropping).
- No D3D12 types in this file except `WindowId` from Task 2.

- [ ] **Step 1: Write the failing unit tests:**
  - `touch_keeps_the_latest_value_per_queue`: touch Direct 5, Direct 3, Copy 9 → `last_use` = `[5, 0, 9]`.
  - `idle_needs_every_queue_past_its_last_use`: last use `[5, 0, 9]`. Completed `[5, 0, 8]` → not idle; `[5, 0, 9]` → idle; `may_move` → `Busy` then `Ok`.
  - `retirement_drops_in_order_only_when_due`: three objects with drop counters, last uses `[1,0,0]`, `[0,2,0]`, `[1,0,0]`. `collect([1,0,0])` drops the 1st and 3rd and returns 2; `collect([1,2,0])` drops the 2nd.
  - `leak_all_drops_nothing`: after `leak_all`, the drop counters are unchanged and `collect([u64::MAX; 3])` returns 0.
  - `claims_report_writes_in_flight_until_done`: claim (sub 7, Compute, 4, va 0x1000, len 0x100). `writes_in_flight(0x10f0, 0x20, [0,3,0])` = true; `writes_in_flight(0x1100, 0x10, ..)` = false (adjacent); `[0,4,0]` → false.
  - `ledger_is_shareable`: `Ledger` and `Retirement` are `Send + Sync` (static assert).
- [ ] **Step 2:** Run `cargo nextest run -p emax-gpu ownership`. Expected: FAIL.
- [ ] **Step 3:** Implement with `Mutex`-guarded maps. `Retirement` is a `VecDeque` scanned in order.
- [ ] **Step 4:** Run the tests. Expected: PASS. Then run the done gate.
- [ ] **Step 5:** Commit: `feat: per-resource ownership ledger and fence-value retirement`.

### Task 5: Queues, record workers and title fences

**Files:**
- Create:
  - `crates/emax-gpu/src/submit/mod.rs`
  - `crates/emax-gpu/src/submit/queues.rs`
  - `crates/emax-gpu/src/submit/record.rs`
  - `crates/emax-gpu/tests/g1_record.rs`
- Modify: `crates/emax-gpu/src/lib.rs` (`pub mod submit;`)

**Interfaces:**
- **Consumes:** `QueueKind`, `QUEUES`, `Values` from Task 4; `Retirement`.
- **Produces:**
  - `pub(crate) struct Queues`:
    - `new(dev: &GpuDevice) -> Result<Self, GpuError>` creates DIRECT, COMPUTE and COPY queues, each with its own fence starting at 0;
    - `queue(q) -> &ID3D12CommandQueue`, `fence(q) -> &ID3D12Fence`, `completed(&self) -> Values`.
  - `pub struct TitleFence`, with `new(dev: &GpuDevice) -> Result<Self, GpuError>`, `completed(&self) -> u64`, `wait(&self, value: u64, timeout: Duration) -> Result<bool, GpuError>`, and `pub(crate) fn raw(&self) -> &ID3D12Fence`. It is Clone (shared COM pointer) and Send + Sync.
  - `pub struct Recorder`:
    - `new(dev: &GpuDevice, workers: usize) -> Result<Self, GpuError>`; threads are named `emax-gpu-record-{k}`;
    - `record(&self, q: QueueKind, job: Box<dyn FnOnce(&ID3D12GraphicsCommandList) -> Result<(), GpuError> + Send>) -> Recorded`.
  - `pub struct Recorded`; `pub(crate) fn wait(self) -> Result<(ID3D12GraphicsCommandList, Allocator), GpuError>`. A job that returns `Err` or panics (caught with `catch_unwind`) gives `GpuError::Record(msg)`, and its allocator goes back unused.
  - `pub(crate) struct Allocator`: an allocator and list pair, owned by a per-type pool. It goes back to the pool only through `Retirement` (Task 6).
- `SpineConfig { record_workers: usize }`, with `Default` = 4, lives in `submit/mod.rs`.

- [ ] **Step 1: Write the failing tests** in `tests/g1_record.rs`:
  - `recordings_close_and_execute`: record a copy job on each queue kind. Execute each on its `Queues` queue, signal, and wait; a 64 KiB copy between two DEFAULT buffers then a readback verifies. No validation errors.
  - `a_failing_record_job_fails_only_its_submission` (Review Focus 5, recorder part): job A returns `Err`, job B panics, job C succeeds. `wait` gives `Record(_)`, `Record(_)`, then `Ok`, and the recorder still records afterwards.
  - `title_fence_reports_the_gpu_value`: signal 3 on the direct queue → `wait(3, 5 s)` = `Ok(true)` and `completed() == 3`; `wait(4, 50 ms)` = `Ok(false)`.
- [ ] **Step 2:** Run the tests. Expected: FAIL.
- [ ] **Step 3:** Implement. Record workers take jobs from a shared `mpsc` channel behind a `Mutex<Receiver>`, or an equivalent std-only queue.
- [ ] **Step 4:** Run the tests. Expected: PASS. Then run the done gate.
- [ ] **Step 5:** Commit: `feat: command queues, record workers and title fences`.

### Task 6: The spine (submit and completion threads, retirement, watchdog, device removal, frames)

**Files:**
- Create:
  - `crates/emax-gpu/src/submit/spine.rs`
  - `crates/emax-gpu/src/submit/frames.rs`
  - `crates/emax-gpu/tests/g1_spine.rs`
- Modify:
  - `crates/emax-gpu/src/memory/window.rs` (`WindowTable::close(&self, id, spine: &Spine)`)
  - `crates/emax-gpu/src/submit/mod.rs`

**Interfaces:**
- **Consumes:** Tasks 2–5.
- **Produces:**
  - `pub enum Item { Lists(Vec<Recorded>), Signal(TitleFence, u64), Wait(TitleFence, u64), Touch(ResourceId), Claim { va: u64, len: u64 }, OnComplete(Box<dyn FnOnce() + Send>) }`.
  - `pub struct SubmissionId { pub queue: QueueKind, pub value: u64 }`.
  - `pub struct Spine`:
    - `new(dev: &GpuDevice, cfg: SpineConfig) -> Result<Self, GpuError>`; starts `emax-gpu-submit` and `emax-gpu-complete`;
    - `recorder(&self) -> &Recorder`, `ledger(&self) -> &Ledger`;
    - `submit(&self, q: QueueKind, items: Vec<Item>) -> Result<SubmissionId, GpuError>`: enqueue only, with the value assigned here, in call order per queue;
    - `retire(&self, obj: Box<dyn Retire>, last_use: Values)`;
    - `completed(&self) -> Values`;
    - `end_frame(&self) -> u64`, `wait_frames_ahead(&self, max: u64) -> Result<(), GpuError>`;
    - `#[doc(hidden)] fn inject_device_removed(&self)`: test hook; makes the completion thread act as if the queue fence read `u64::MAX`.
  - `pub const WATCHDOG: Duration = Duration::from_secs(5)`.
  - `WindowTable::close(&self, id, spine: &Spine)`: `take`s the window and retires it with every queue's last submitted value at the time of the call. `Window`'s `Drop` (Task 2) then runs on the completion thread.
- **Submit thread, per submission in title order:**
  1. Wait each `Recorded`; on `Err`, skip its lists, still signal the queue fence, and fail the submission.
  2. Ledger `touch`/`claim`.
  3. One `ExecuteCommandLists` per submission.
  4. `Signal`/`Wait` → `queue.Signal`/`queue.Wait` on the title fence.
  5. Signal the queue fence with the submission's value.
  6. Retire the allocators with that value.
  - No memory work.
- **Completion thread:**
  - `SetEventOnCompletion(last_submitted + 1)` per queue, `WaitForMultipleObjects` in 100 ms slices;
  - on progress: run `OnComplete` callbacks in submission order per queue, then `Retirement::collect`;
  - watchdog: one `tracing::error!` per stall longer than `WATCHDOG`, counted in a `#[doc(hidden)] watchdog_events()` getter;
  - on removal: log `GetDeviceRemovedReason`, set the error, wake all waiters, `leak_all`, exit.
- **`Drop`:** drain with a 5 s cap per queue (error log past it), collect, join. Thread panics become `SpineThread`.

- [ ] **Step 1: Write the failing tests** in `tests/g1_spine.rs`:
  - `submit_returns_before_the_gpu_runs_it`: a submission waits on a title fence nobody has signalled yet. `submit` returns `Ok` within 1 ms, the `OnComplete` callback hasn't run, and then a second submission signals the fence and both complete.
  - `on_complete_runs_in_submission_order_per_queue`: 300 submissions over 3 queues, each `OnComplete` pushing `(queue, value)` into a shared log. Each queue's log is 1..=100 in order.
  - `unpinned_waits_for_the_last_use_on_every_queue` (Review Focus 1): open a whole window; submit on Direct a copy into it, after a `Wait` on a title fence; `close` immediately. `events()` has no `Unpinned` after 200 ms. Signal the fence, wait for completion, and `Unpinned` follows. G5.
  - `window_open_close_cycles_return_commit` (G4): 20 cycles of `alloc_whole(TEST_WINDOW_BYTES)` + open + one copy + close + free, then drain. `commit_status().total_bytes` after settling (poll up to 10 × 100 ms) is within ±16 MiB of before.
  - `a_never_signalled_wait_raises_one_watchdog_event` (G2, second half): submit a `Wait(fence, 1)` that is never signalled. After `WATCHDOG + 1 s`, `watchdog_events() == 1`. Then signal it; it completes.
  - `device_removal_fails_pending_work_and_leaks_retired_objects` (Review Focus 2): with a pending wait and a retired object holding a drop counter, call `inject_device_removed`. `wait_frames_ahead(0)` returns `DeviceRemoved`, a new `submit` returns `DeviceRemoved` without enqueuing, the drop counter stays 0, and `Spine::drop` returns within 5 s.
  - `frames_ahead_blocks_only_at_the_bound`: three frames whose last submission waits on an unsignalled fence. `wait_frames_ahead(2)` blocks; `wait_frames_ahead(3)` doesn't; signal → `wait_frames_ahead(0)` returns.
- [ ] **Step 2:** Run `cargo nextest run -p emax-gpu g1_spine`. Expected: FAIL.
- [ ] **Step 3:** Implement `spine.rs` and `frames.rs`, plus `WindowTable::close`.
- [ ] **Step 4:** Run the tests. Expected: PASS. Then run the done gate.
- [ ] **Step 5:** Commit: `feat: submission spine with ordered completion, retirement and watchdog`.

### Task 7: Gate tests (latency and ordering stress)

**Files:**
- Create: `crates/emax-gpu/tests/g1_gate.rs`

**Interfaces:**
- **Consumes:** `Spine`, `Recorder`, `TitleFence`.
- **Produces:** `pub fn submit_latency_workload(spine: &Spine, n: usize) -> LatencyReport { p50_us: f64, p99_us: f64, max_us: f64 }`, `#[doc(hidden)]` in `submit/mod.rs`. Task 8 reuses it.

- [ ] **Step 1: Write the failing tests:**
  - `g1_submit_p99_under_50us` (G1): 10,000 small copy jobs (4 KiB, DEFAULT → DEFAULT), round-robin over 3 queues, in 20 batches of 500.
    - Each batch is recorded first, then submitted, then drained before the next, so allocators recycle and at most 500 are live.
    - Only each `spine.submit(..)` call is timed, with `Instant`. Print `G1 submit latency: p50 {} us, p99 {} us, max {} us`. Assert `p99_us < 50.0`. Then drain.
  - `g1_cross_queue_order_holds` (G2, first half):
    - 1,000 pairs with a fixed seed (a 64-bit LCG in the test, no `rand` dependency): queue A `Signal(f, k)`, queue B `Wait(f, k)`;
    - for half the pairs, the `Wait` is submitted before the `Signal`;
    - all `OnComplete` logs are in order, and `watchdog_events() == 0`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-gpu g1_gate`. Expected: FAIL (`submit_latency_workload` missing).
- [ ] **Step 3:** Implement `submit_latency_workload`.
- [ ] **Step 4:** Run the tests in release too: `cargo nextest run -p emax-gpu --release g1_gate`. Expected: PASS in debug and release. Record both printed lines in the task report. Then run the done gate.
- [ ] **Step 5:** Commit: `test: G1 gate for submit latency and cross-queue order`.

### Task 8: G1 measurements and the `g1_measure` example

**Files:**
- Create:
  - `crates/emax-gpu/src/memory/measure.rs` (behind `test-memory`: the measurement routines)
  - `crates/emax-gpu/examples/g1_measure.rs` (a thin CLI over them)
  - `crates/emax-gpu/tests/g1_measure.rs`
- Modify: `crates/emax-gpu/Cargo.toml` (`[[example]] name = "g1_measure"`, `required-features = ["test-memory"]`)

**Interfaces:**
- **Consumes:** `TestTitleMemory`, `WindowPolicy::measuring()`, `reserve_strides`, `check_headroom`, `submit_latency_workload`, `probe::{machine_info, commit_status, AGILITY_SDK_VERSION}`.
- **Produces:**
  - **Routines in `memory::measure`:** `#[doc(hidden)] pub fn from_address_rules(dev) | aligned_window(dev, window_bytes) | home_bandwidth(dev) | submit_latency(dev) -> Result<Vec<(String, serde_json::Value)>, GpuError>`.
    - `section_view(dev, consent: bool)` returns `GpuError::Unsupported("--accept-commit-loss required")` without touching memory when `consent` is false.
    - `serde_json` becomes an optional dependency enabled by `test-memory`. Justify it in the commit: it is already a dev-dependency.
  - **CLI:** `g1_measure --adapter hw|warp <subcommand> [--accept-commit-loss]`, where the subcommand is one of `from_address_rules | section_view | aligned_window | home_bandwidth | submit_latency`.
  - **Output:** each subcommand writes `target/probes/<date>-<adapter>-g1-<subcommand>.json` with `machine`, `pins` and `measurements` (key → number/bool/string) and prints its path.
  - **Agility:** the example exports `D3D12SDKVersion` and `D3D12SDKPath` exactly as `examples/probe_agility.rs` does, and uses the `D3D12\` folder `cargo xtask probe` stages next to the examples. If that folder is missing, it exits 2 with "run `cargo xtask probe --adapter warp` once to stage the Agility runtime".
- **Keys:**
  - `from_address_rules`: `device13`; `whole_ok`; `non_base_hresult`; `part_ok` / `part_hresult`.
  - `section_view`: `sec_commit_ok`, `sec_reserve_ok`, `copy_seen_in_title_view`, `title_unmap_while_open_ok`, `commit_total_before_open`, `commit_total_open`, `commit_total_closed`, `commit_total_settled`, and `commit_lost_bytes` (cross-process: re-run of `--commit` mode, as `examples/probe.rs` does).
  - `aligned_window`: `base`, `window_bytes`, `open_ms`, `copy_verified`.
  - `home_bandwidth`: `{imported,custom_l0,default,gpu_upload}_{read,write}_gbps_{median,min}`, from 5 timestamped 256 MiB copies each; `gpu_upload` is absent when unsupported.
  - `submit_latency`: `p50_us`, `p99_us`, `max_us`.
- **Refusals:**
  - `section_view` without `--accept-commit-loss` exits 2 with no JSON.
  - `aligned_window` checks `check_headroom` for the adapter's maximum window before allocating.

- [ ] **Step 1: Write the failing tests** in `crates/emax-gpu/tests/g1_measure.rs`. They call the routines directly, on the OS runtime.
  - `section_view_refuses_without_consent`: `section_view(&dev, false)` is `Err(Unsupported(..))`, and `commit_status().total_bytes` moved by less than 16 MiB.
  - `from_address_rules_reports_its_keys`: on WARP the result has `device13` (bool), `whole_ok == true` and `non_base_hresult` (a non-zero failure code).
  - `home_bandwidth_reports_every_home`: each `*_gbps_median` key present (except `gpu_upload_*` when unsupported) is a number > 0.
- [ ] **Step 2:** Run the tests. Expected: FAIL.
- [ ] **Step 3:** Implement the example.
- [ ] **Step 4:** Run the tests. Expected: PASS. Have the tests print their key/value lists, and paste them into the task report.
  - Build the example with `cargo build -p emax-gpu --example g1_measure --features test-memory`, but don't run it: the implementer agent may not run `cargo xtask probe`, which stages the Agility runtime. Running the example is the user's step.
  - **Never call `section_view(.., true)`.**
  - Then run the done gate.
- [ ] **Step 5:** Commit: `feat: g1_measure example for the in-place memory measurements`.

---

## After the plan (the user, not opencode)

1. Run on the card:
   - `g1_measure --adapter hw from_address_rules | aligned_window | home_bandwidth | submit_latency`
   - and, accepting up to 512 MiB of commit until reboot, `section_view --accept-commit-loss`.
2. Commit the JSON under `.claude/docs/decisions/probes/`.
3. Claude Code drafts **ADR 0005** from those files: `…FromAddress1` rules, the section-view leak result, the aligned-base result, the bandwidth table and the window-0 base question. The user approves it.
4. Only then, a separate reviewed commit may change `WindowPolicy::SHIPPING`.
