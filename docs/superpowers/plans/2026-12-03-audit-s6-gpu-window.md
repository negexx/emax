# S6: emax-gpu memory window and lease soundness

> **For agentic workers:** this plan is executed task by task with test-driven development.
> Each task has a red run, a green run and one restored mutation before its commit. Never accept
> `insta` snapshots, never push, never touch `main`.

**Status** Proposed. No product code is written until a fresh reviewer approves this plan.

**Branch** `fix/audit-s6-gpu-window`, cut from `main` at `c3e313b6`. Briefs commit `bb64fed`.
Worktree `<checkout>`.

**Spec** `docs/superpowers/plans/2026-12-03-audit-round-1-fix-briefs.md`, section S6. Decision
**D2 = a** ("put `gpu_va` only inside `WindowRecordJob`, so it travels with the managed hold").

**Goal** Close the four soundness findings in the G1 window/lease path (B-L1 within the file-ownership
ruling below, so it lands partly fixed) and rewrite the slice's vague `SAFETY` comments as
checkable invariants.

## Findings and design

### B-M2 (unconfirmed): the section view is unmapped while a lease may hold the pin

Today `InPlaceHeap::release_view` unmaps G1's own `MapViewOfFile3` mapping during
`Window::drop`, after the heap is released. A `BufferLease` can outlive the window: it keeps a COM
reference to the placed buffer and a share of `RangePin`, and `RangePin` keeps the section handle
open and the range pinned. The lease therefore keeps the placed buffer (and, through it, the heap)
alive over memory whose only mapping emax made was unmapped. `lease.with_resource` can then record
a copy into it.

Design: move the view out of `InPlaceHeap` and into `RangePin`, which is already the shared owner
of the pin. The view is unmapped by the last pin share, before `unpin`.

- New private `struct SectionMapping { address: usize, #[cfg(feature = "test-memory")]
  probe: Option<(Arc<dyn ReleaseObserver>, TitleVa)> }` with `fn release(self)` that calls
  `UnmapViewOfFile` once and, in a `test-memory` build, reports `GpuObject::View` / `Released`.
  The probe is captured in `Shared::open_window` through the existing `release_observer()`, so the
  view event keeps its current order relative to `OrderingMemory::unpin`.
- `InPlaceHeap.view: Option<SectionMapping>`; `take_view() -> Option<SectionMapping>` moves it
  out on a successful open. `InPlaceHeap::drop` (the failed-open path) still releases whatever is
  left, so the section-error path keeps exactly one unmap.
- `RangePin` gains `view: Mutex<Option<SectionMapping>>` and `attach_view`. `RangePin::drop`
  takes the mapping, releases it, then calls `memory.unpin`; the existing field order still drops
  `closing` after the release.
- `Shared::open_reserved` moves the view from the new `InPlaceHeap` into `pin` after
  `open_window` succeeds and before `Arc::new(pin)`. On an unwind between the two, locals drop
  buffer, heap, then pin, so the heap is released before the view and before `unpin`.
- `Window::drop` no longer calls `release_view`; its device check stays between the heap release
  and the pin share drop.
- Update the docs that currently promise the view dies with the window: `GpuObject::View`,
  `BufferLease`, `WindowTable::close`, the module header and `InPlaceHeap`.

Confirmation test (`crates/emax-gpu/tests/g1_windows.rs`), run first and red on current code:
open a `WindowPolicy::measuring()` section window, take `table.buffer(id)`, call
`close_without_spine_for_test(id)`, record a real copy through `lease.with_resource` with the
existing `gpu_copy` helper, then assert `dev.removed_reason() == S_OK`, the title view holds the
pattern, and `dev.validation_errors()` is empty.

If it does **not** reproduce, keep the test as the guard, fix only the `release_view` `SAFETY`
comment, and report B-M2 as not reproduced. The test stays green either way.

### B-M3 (D2 = a): `BufferLease::gpu_va` exposes a raw GPU address to safe code

Remove `BufferLease::gpu_va` and the lease's `gpu_va` field. The only way to obtain a window's GPU
base becomes the recorded job, which the spine retires behind the private fence:

```rust
pub type WindowRecordJob = Box<
    dyn FnOnce(&CommandRecorder<'_>, &ID3D12Resource, u64) -> Result<(), GpuError> + Send
>;
```

The third argument is the window's GPU base (`Window::gpu_va`); the job adds its own window offset.
`BoundJob::run` passes `(recorder, window.buffer(), window.gpu_va)`. The field stays private to
`Window`; `translate` remains `test-memory` only.

Tests: a `compile_fail,E0599` doctest on `BufferLease` showing `lease.gpu_va()` does not exist
(red today: the snippet compiles, so the `compile_fail` doctest fails); the two existing
`g1_windows` assertions that used `buffer.gpu_va()` move to `table.translate(...)`; a positive
test captures the job's VA and asserts it equals `table.translate(va, ...)` and is non-zero.

### B-L1: the `unsafe impl TitleMemory for TestTitleMemory` contract is overclaimed

- `lie_next` and `lie_next_range` become `pub unsafe fn` with `# Safety` sections: the caller
  accepts that the next pin may report a backing or a range the double does not guarantee, and
  must arrange that every open consuming that pin fails before any GPU object is used (the two
  fault-injection call sites assert `Err(OpenHeap)`).
- `adopt_stride`'s lifetime tie is **blocked and stays unfixed**. Taking ownership of the
  `Stride` requires its call site in `crates/emax-gpu/src/memory/measure.rs`, which is S5-owned
  and comments-only. The method keeps its current signature and behaviour; its doc comment states
  the caller's obligation (the `Stride` must outlive the double and every pin). B-L1 is reported
  partly fixed. No alternative half-measure is implemented.
- `TestTitleMemory::drop` keeps the `debug_assert` for debug tests, and in a release build where a
  pin is still live it logs and **leaks** the whole state
  (`std::mem::forget(std::mem::take(&mut *state))`) instead of freeing or unmapping under the pin.
  A test-only `Arc<AtomicUsize>` leak counter (set by `leak_probe_for_test`) makes the release
  branch observable.
- Rewrite the `unsafe impl` `SAFETY` comment to state what is really guaranteed and to name the
  remaining gap: every range the double allocates is owned by it and protected by its one mutex;
  free/close decommit/unmap paths refuse live pins; drop leaks rather than frees them; section
  handles and title views stay open until release; each successful pin is released exactly once.
  An adopted-stride window is described from a `Stride` the double does not own, so its lifetime
  remains the caller's obligation until the blocked ownership change lands.
- Tests: `lie_next` / `lie_next_range` call sites gain `unsafe` blocks and `SAFETY` lines; a
  `#[cfg(not(debug_assertions))]` test pins a range, drops the double, and asserts the leak
  counter (run once with `cargo nextest run -p emax-gpu --release -E 'test(/drop_leaks/)'`). The
  `g1_strides` test is unchanged by this finding.

### B-L5: recording jobs hold a clonable `ID3D12GraphicsCommandList`

Introduce one borrowed, non-`Clone` recording surface in `submit/record.rs`:

```rust
pub struct CommandRecorder<'a> { list: &'a ID3D12GraphicsCommandList }

impl CommandRecorder<'_> {
    pub unsafe fn copy_buffer_region(&self, dst: &ID3D12Resource, dst_offset: u64,
        src: &ID3D12Resource, src_offset: u64, bytes: u64);
    pub unsafe fn resource_barrier(&self, barriers: &[D3D12_RESOURCE_BARRIER]);
    pub unsafe fn clear_render_target_view(&self, rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
        color: &[f32; 4], rects: Option<&[D3D12_RECT]>);
    pub unsafe fn copy_texture_region(&self, dst: &D3D12_TEXTURE_COPY_LOCATION,
        dst_x: u32, dst_y: u32, dst_z: u32, src: &D3D12_TEXTURE_COPY_LOCATION,
        src_box: Option<&D3D12_BOX>);
}
```

Fields are private, the type is not `Clone`, has no constructor and no `Deref`, so a job can
neither keep the list nor name it again; the worker still closes the raw list itself. The internal
`Job` and the public `WindowRecordJob` both receive `&CommandRecorder<'_>` instead of
`&ID3D12GraphicsCommandList`.

Guardrail tests: a `compile_fail,E0308` doctest on `Recorder::record` where a job tries to keep
`list.clone()` as an `ID3D12GraphicsCommandList` (red today: it compiles), and a
`compile_fail,E0507` doctest on `CommandRecorder` trying to move it out of its borrow.

### B (vague SAFETY comments) and the rule note

Rewrite as checkable invariants (task 5):

- `memory/window.rs`'s three `OpenExistingHeapFromAddress*` calls: name the `try_pin` backing that
  authorises each, the provider's commit/protection/free contract, and the fact that
  `RangePin::drop` releases the heap before `unpin` (and, after B-M2, unmaps the view between
  them).
- `submit/spine.rs`'s `ExecuteCommandLists`: lists admitted for this device and this queue kind,
  closed by their worker, allocators and holds already retired against `value`, which the queue
  signals after the lists.
- `submit/record.rs`'s `reset` comment references a new owner contract on `Allocator`: drop only
  after every queue passed the fence covering its last list, retired by the spine in `execute`
  step 2.
- Move `tests/g1_test_memory.rs`'s two `SAFETY` lines directly above their `unsafe` expressions.

`.claude/rules/gpu-d3d12.md`: extend the indirect-execution bullet so the first `ExecuteIndirect`
or `CreateCommandSignature` must land with the release-build argument bound and its test. No code
change (there is no indirect path yet).

## Interface summary

- `WindowRecordJob` = `Box<dyn FnOnce(&CommandRecorder<'_>, &ID3D12Resource, u64) -> Result<(),
  GpuError> + Send>`; the `u64` is the window's GPU base.
- `emax_gpu::submit::CommandRecorder<'_>` is public, not `Clone`, and exposes only the four
  `unsafe` recording methods above.
- `TestTitleMemory::lie_next` / `lie_next_range` are `unsafe`. `adopt_stride(&self, stride:
  &Stride)` keeps its current signature; its lifetime tie is blocked by file ownership and is
  reported under B-L1 as partly fixed.
- The job's GPU base is a plain `u64`. A `GpuVa` newtype is out of scope for S6 (it would touch
  `emax-core`).
- No new external dependency.

## Tasks

Each task: write the test first, show it red for the stated reason, implement the minimum, show
it green, restore one mutation to show the test still bites, restore the fix, commit.

### Task 1 — B-M2 confirmation and view ownership

Files: `crates/emax-gpu/src/memory/window.rs`, `crates/emax-gpu/tests/g1_windows.rs`.

- [ ] Add `a_held_lease_keeps_the_section_view_mapped_past_close` exactly as above. Run
      `cargo nextest run -p emax-gpu --test g1_windows -E 'test(/held_lease_keeps_the_section/)'`
      on WARP; record the observed `removed_reason` / validation messages.
- [ ] If confirmed: add `SectionMapping`, move the view to `RangePin`, attach in `open_reserved`,
      update docs and the `release_view` `SAFETY` comment. If not reproduced: keep the test and
      only fix the comment.
- [ ] Re-run the test (green). Mutation: release the view from `Window::drop` again and confirm the
      test goes red; restore.
- [ ] Commit `fix: keep the section view mapped while a lease holds the range` (or, if not
      reproduced, `test: cover a section view under a live lease` plus `docs:` for the comment).

### Task 2 — B-L5 recording-jobs wrapper

Files: `crates/emax-gpu/src/submit/record.rs`, `crates/emax-gpu/src/memory/window.rs`,
`crates/emax-gpu/tests/g1_record.rs`, `crates/emax-gpu/tests/g1_spine.rs`.
Allowed out-of-list call-site updates: `crates/emax-gpu/src/submit/mod.rs` (re-export
`CommandRecorder` and update the two latency-workload job closures) and
`crates/emax-gpu/src/presentation.rs` (`submit_clear`'s closure and the private `record_clear` /
`transition` / `copy_to_readback` helpers now take `&CommandRecorder`). Both are required by the
new job type and are not owned by another slice (coordinator ruling).

- [ ] Add the `Recorder::record` `compile_fail` doctest (red: compiles today). Add
      `CommandRecorder` with the four methods and its own `compile_fail` "cannot keep" doctest.
- [ ] Change `Job`, `run`, and every job closure to the wrapper; re-export `CommandRecorder` from
      `submit`. The worker's `Close`/`Reset` stay on the raw list.
- [ ] Run `cargo test --doc -p emax-gpu` and
      `cargo nextest run -p emax-gpu --test g1_record --test g1_spine --test g1_windows`.
      Mutation: restore the raw `&ID3D12GraphicsCommandList` in `Job` and confirm the doctest
      fails; restore.
- [ ] Commit `fix: hand recording jobs a borrowed command list`.

### Task 3 — B-M3 (D2 = a) managed GPU address

Files: `crates/emax-gpu/src/memory/window.rs`, `crates/emax-gpu/tests/g1_windows.rs`.
Allowed out-of-list call-site update: `crates/emax-hle/tests/a2_g1_lifetime.rs` (its one
`record_window` closure gains the GPU-base argument and the wrapper method names); it is required
by the new job type and is not owned by another slice (coordinator ruling).

- [ ] Add the `BufferLease` `compile_fail` doctest (red: `gpu_va()` compiles today) and the
      positive job-VA test.
- [ ] Remove the lease's `gpu_va` field and method; add the third job parameter; update every
      `record_window` closure and replace the two `buffer.gpu_va()` test assertions with
      `table.translate`.
- [ ] Run `cargo test --doc -p emax-gpu` and
      `cargo nextest run -p emax-gpu --test g1_windows` plus
      `cargo nextest run -p emax-hle --test a2_g1_lifetime`. Mutation: re-add the lease accessor
      and confirm the doctest fails; restore.
- [ ] Commit `fix: expose the window GPU address only to managed recordings`.

### Task 4 — B-L1 test double seams (partly fixed)

Files: `crates/emax-gpu/src/memory/test_memory.rs`, `crates/emax-gpu/tests/g1_test_memory.rs`,
`crates/emax-gpu/tests/g1_windows.rs`.

- [ ] Make `lie_next` / `lie_next_range` `unsafe`; update their callers in `g1_windows` with
      `SAFETY` lines. Rewrite the `unsafe impl` `SAFETY` comment, and document `adopt_stride`'s
      caller obligation on the method.
- [ ] Leave `adopt_stride`'s signature and behaviour unchanged: its ownership change needs the
      S5-owned `crates/emax-gpu/src/memory/measure.rs` call site, which this slice must not edit.
      Report B-L1 partly fixed; do not add an alternative.
- [ ] Add the release-only drop-leak test and the leak probe. Run it once with
      `cargo nextest run -p emax-gpu --release -E 'test(/drop_leaks/)'`; mutation: remove the
      pinned check and confirm the probe stays zero, then restore.
- [ ] Run `cargo nextest run -p emax-gpu --test g1_test_memory --test g1_windows`.
- [ ] Commit `fix: make the test title-memory fault seams unsafe` (B-L1 partly fixed; the
      `adopt_stride` lifetime tie is blocked by file ownership).

### Task 5 — checkable SAFETY invariants

Files: `crates/emax-gpu/src/memory/window.rs`, `crates/emax-gpu/src/submit/spine.rs`,
`crates/emax-gpu/src/submit/record.rs`, `crates/emax-gpu/tests/g1_test_memory.rs`.

- [ ] Rewrite the comments listed in the brief; move the two `g1_test_memory` comments directly
      above their `unsafe` blocks. No behaviour change: no red test is possible, and the existing
      suite plus `cargo clippy … -D warnings` stand in.
- [ ] Commit `docs: state checkable invariants in the G1 SAFETY comments`.

### Task 6 — indirect-argument rule

Files: `.claude/rules/gpu-d3d12.md`.

- [ ] Add the sentence to the indirect-execution bullet.
- [ ] Commit `docs: require the argument bound with the first indirect path`.

## Coordination decisions (resolved)

1. **Out-of-list call sites: allowed, exactly three.** The mechanical API update may touch only
   `crates/emax-gpu/src/submit/mod.rs` (re-export `CommandRecorder`; update the two latency-workload
   job closures), `crates/emax-gpu/src/presentation.rs` (`submit_clear`'s closure and the private
   `record_clear` / `transition` / `copy_to_readback` helpers take `&CommandRecorder`), and
   `crates/emax-hle/tests/a2_g1_lifetime.rs` (its one window-job closure gains the GPU-base
   argument and the wrapper method names). Each is required by the new job type. No other file
   outside the S6 list may change; in particular no S5-owned file (`probe/*`, `device.rs`,
   `memory/measure.rs`, `memory/heap_from_address.rs`) and no other slice's files.
2. **`memory/measure.rs` is S5-owned and comments-only:** not edited. The `adopt_stride`
   ownership change is removed from this plan. B-L1 is partly fixed: the unsafe fault-injection
   seams, the release-mode `Drop` leak guard and the rewritten `unsafe impl` SAFETY comment land;
   the `adopt_stride` lifetime tie stays blocked by file ownership and is reported as such. No
   alternative is invented.
3. **GPU address type:** a plain `u64` for the job's GPU base is accepted for D2(a). No `GpuVa`
   newtype and no `emax-core` change; the newtype gap is out of scope for S6.

## Gate

```powershell
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
```

Plus, as evidence for the release-only drop guard:
`cargo nextest run -p emax-gpu --release -E 'test(/drop_leaks/)'`.

No snapshots are expected; any `.snap.new` is left pending for the user.
