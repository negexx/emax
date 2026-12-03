# S6: emax-gpu memory window and lease soundness

> **For agentic workers:** this plan is executed task by task with test-driven development.
> Each task has a red run, a green run and one restored mutation before its commit, except the
> documentation-only tasks (5 and 6; Task 6 also carries the conditional lint-enablement step)
> called out below. Never accept `insta` snapshots, never push, never touch `main`.

**Status** Revised after plan review round 3 (REQUEST_CHANGES: four plan-text corrections; the
design was accepted). No product code is written until a fresh reviewer approves this plan.

**Branch** `fix/audit-s6-gpu-window`, cut from `main` at `c3e313b6`. Briefs commit `bb64fed`.
Worktree `<checkout>`.

**Spec** `docs/superpowers/plans/2026-12-03-audit-round-1-fix-briefs.md`, section S6. Decision
**D2 = a** ("put `gpu_va` only inside `WindowRecordJob`, so it travels with the managed hold").

**Goal** Close the four soundness findings in the G1 window/lease path (B-L1 within the
file-ownership ruling below, so it lands partly fixed) and rewrite the slice's vague `SAFETY`
comments as checkable invariants.

## Findings and design

### B-M2 (unconfirmed): the section view is unmapped while a lease may outlive the window

Today `InPlaceHeap::release_view` unmaps G1's own `MapViewOfFile3` mapping during `Window::drop`,
after the heap is released. A `BufferLease` can outlive the window: it keeps a COM reference to
the placed buffer and a share of `RangePin`, and `RangePin` keeps the section handle open and the
range pinned. `Window::drop` releases the heap (`window.rs:351`) while that lease's reference is
still alive; the lease does not keep the heap alive, it keeps the resource and the pin. A
`test-memory` `lease.with_resource` can then record a copy into the placed buffer over a section
whose only emax mapping the window already unmapped.

Design: move the view out of `InPlaceHeap` and into `RangePin`, which is already the shared owner
of the pin. The view is unmapped by the last pin share, before `unpin`.

- New private `struct SectionMapping { address: Option<usize>, #[cfg(feature = "test-memory")]
  probe: Option<(Arc<dyn ReleaseObserver>, TitleVa)> }`. One private `fn unmap(&mut self)` takes
  the address, calls `UnmapViewOfFile` once and, in a `test-memory` build, reports
  `GpuObject::View` / `Released`; `fn release(mut self)` calls it, and `impl Drop` calls it too.
  A mapping that is moved out but never attached is therefore unmapped when it drops, and the
  `Option` makes a double unmap impossible. The probe is captured in `Shared::open_window`
  through the existing `release_observer()`, so the view event keeps its current order relative
  to `OrderingMemory::unpin`.
- `InPlaceHeap.view: Option<SectionMapping>`; the section branch wraps its `MapViewOfFile3`
  result in a `SectionMapping` immediately (with the observer from `release_observer()` in a
  `test-memory` build), opens the heap over the mapping's address, and passes `Some(mapping)` to
  `in_place_heap`; the whole and part branches pass `None`. `take_view() ->
  Option<SectionMapping>` moves it out on a successful open. `InPlaceHeap::drop` still releases
  whatever heap is left; a remaining view is unmapped by its own `Drop`. The section error path
  no longer unmaps by hand: the mapping it made drops before the error returns, which keeps
  exactly one unmap.
- `RangePin` gains `view: Mutex<Option<SectionMapping>>` and `fn attach_view(&self, view:
  Option<SectionMapping>)`; it takes the slot without panicking (poison is recovered). The one
  transfer is atomic: `pin.attach_view(heap.take_view())`, evaluated before the window is
  published, so an unwind between the two drops the mapping and unmaps it.
  `RangePin::drop` takes and releases the view, then calls `memory.unpin`; the existing
  `closing` field still drops after the release.
- `Shared::open_reserved` keeps `open_window`'s `(InPlaceHeap, ID3D12Resource)` result together,
  calls `pin.attach_view(opened.0.take_view())`, then builds the `Window`. On an unwind between
  those two, the tuple drops its heap field first, then its buffer, then `pin` releases the view
  and unpins; the heap is gone before the pin unmaps the view.
- `Window::drop` no longer calls `release_view`; its device check stays between the heap release
  and the pin share drop.
- In the confirmed branch, update the docs that would otherwise promise the view dies with the
  window: `GpuObject::View` (`window.rs:113-119`), `BufferLease` (`window.rs:367-380`),
  `WindowTable::close` (`window.rs:853-861`), the module header (`window.rs:4-9`), `InPlaceHeap`
  (`window.rs:140-143`), the `InPlaceHeap::view` field doc (`window.rs:146-147`, now
  `Option<SectionMapping>`), `InPlaceHeap::release_heap`'s doc (`window.rs:184-185`, whose link to
  the deleted `release_view` would dangle), and every other comment in `InPlaceHeap` or
  `Window::drop` that names `release_view` or puts the view's release in the window's teardown
  (`InPlaceHeap`'s `Drop` comment at `window.rs:218-219`, `Window::drop`'s body comment at
  `window.rs:343-345`).
- Two more comments are accurate for today's ownership and become stale only when the view moves;
  change them only in the confirmed branch, never in the not-reproduced branch:
  - `window.rs:643-645`, the `MapViewOfFile3` SAFETY line "it stays mapped until `InPlaceHeap`
    drops" — after the move it stays mapped until the last pin share releases it, after the heap.
  - `window.rs:279-282`, the `RangePin` `Drop` SAFETY line "the window and leases release their
    GPU objects before their pin shares" — after the move the window releases the buffer and heap
    before its share drops; this drop unmaps the view and then unpins, and submitted window
    references reach it after retirement.

Confirmation test (`crates/emax-gpu/tests/g1_windows.rs`), run first; it is expected red on
current code: open a `WindowPolicy::measuring()` section window, take `table.buffer(id)`, call
`close_without_spine_for_test(id)`, record a real copy through `lease.with_resource`, then read
`dev.removed_reason()`, `dev.validation_errors()`, the readback and the title view. The copy uses
a new non-asserting helper beside `gpu_copy`, `gpu_copy_result`: the same recording body, but it
returns the `Signal` outcome and the `WaitForSingleObject` result and maps the readback only when
both succeeded (`Option<Vec<u8>>`), and asserts nothing about the copy outcome. The shared
recording setup keeps its `.expect`s. `gpu_copy` keeps its assertions for every other call site
(it may delegate to the same helper and assert). On current code the copy into the unmapped
section faults or times out, so the test records the failed `Signal` or wait,
`removed_reason` and the validation messages before any assertion;
the assertions are `removed_reason() == S_OK`, the readback and the title view hold the pattern,
and `validation_errors()` is empty; each failure message carries the recorded evidence. Three
outcomes, each recorded verbatim in the task report:

- `Err(GpuError::Unsupported("ID3D12Device13"))` on the open: this is not "not reproduced". The
  test prints a skip and returns; rerun with `$env:EMAX_TEST_ADAPTER="hw"`. If the hardware adapter
  lacks `ID3D12Device13` too, stop and report B-M2 unconfirmed (adapter), not fixed.
- Red as designed: apply the view move and rerun. If the test is still red and the validation
  names the heap or the copy fails, stop and report with the raw `removed_reason` /
  `validation_errors` output: the residual is the window releasing the heap while a lease holds
  the resource, a wider lifetime gap than the view. Never weaken `removed_reason`,
  `validation_errors` or the `title_bytes` assertion to get green; do not commit a red test.
- Green before the change on a capable adapter: keep the test as the guard, leave the docs and
  both comments unchanged (today's ownership is correct), and report B-M2 as not reproduced. The
  mutation below is skipped in this branch.

Mutation, only in the confirmed branch and only once the test is green: add
`self.pin.attach_view(None)` as the first line of `Window::drop` (the assignment drops and
releases the stored mapping). This compiles against the new API; confirm the test goes red,
then remove it.

### B-M3 (D2 = a): `BufferLease::gpu_va` exposes a raw GPU address to safe code

Remove `BufferLease::gpu_va` and the lease's `gpu_va` field. The only way to obtain a window's GPU
base becomes the recorded job, which the spine retires behind the private fence:

```rust
pub type WindowRecordJob = Box<
    dyn FnOnce(&CommandRecorder<'_>, &ID3D12Resource, u64) -> Result<(), GpuError> + Send
>;
```

The third argument is the window's GPU base (`Window::gpu_va`); the job adds its own window offset.
`BoundJob::run` passes `(recorder, window.buffer(), window.gpu_va)`; its doc and
`WindowRecordJob`'s (`window.rs:83-89`) describe all three arguments. The field stays private to
`Window`; `translate` remains `test-memory` only.

Tests: a `compile_fail,E0599` doctest on `BufferLease` showing `lease.gpu_va()` does not exist
(red today: the snippet compiles, so the `compile_fail` doctest fails); the two existing
`g1_windows` assertions that used `buffer.gpu_va()` (`g1_windows.rs:559-564` and `:1256-1260`)
stop deriving the base from the lease. `translate_stays_inside_one_window` becomes the positive
job-VA test: it records one window job through a `Spine`, captures its third argument as
`captured_job_base`, and asserts the value is non-zero and equals `table.translate(va, 4096)`;
the last-4 KiB offset assertion expects `captured_job_base + TEST_WINDOW_BYTES - 4096`, from the
captured third argument and not another `translate` result; the straddle and before-window `None`
assertions stay, and the test never compares `translate` with itself. At `:1256-1260` the
non-zero check becomes `table.translate(va, MIB).is_some_and(|base| base != 0)`.

Stale docs to fix with the removal: `window.rs:371` ("A shipping build exposes only
`BufferLease::gpu_va`"), the `expect(dead_code, ...)` reason at `window.rs:382-388` ("...exposes
only the GPU address" — the resource is now held only for its `Drop`), `Window::gpu_va`'s
field doc at `window.rs:231` ("exposed by its buffer leases and the test translation helper" — the
lease no longer exposes it; the recorded job and the test translation helper do), and
`WindowTable::buffer`'s doc at `window.rs:842-843` ("A shipping build exposes the GPU address
through the lease" — only the recorded job and the test translation helper expose it now).

### B-L1: the `unsafe impl TitleMemory for TestTitleMemory` contract is overclaimed

- `lie_next` and `lie_next_range` become `pub unsafe fn` with `# Safety` sections: the caller
  accepts that the next pin may report a backing or a range the double does not guarantee, and
  must arrange that every open consuming that pin fails before any GPU work is recorded or
  executed against the reported range, and that any heap or view the failed open made is
  released before the pin. The two fault-injection call sites assert `Err(OpenHeap)`
  (`g1_windows.rs:796` and `:893`), not the absence of a GPU object.
- `adopt_stride` keeps its current safe signature and behaviour; its ownership change is blocked
  by S5-owned `crates/emax-gpu/src/memory/measure.rs`, which this slice must not edit. The safe
  signature cannot enforce a lifetime tie, so the doc comment must say plainly: the `unsafe impl`
  promise covers only the ranges the double allocates; an adopted-stride window is described from
  a `Stride` the double does not own, and that is a known hole the safe signature cannot close.
  B-L1 is reported partly fixed; no alternative half-measure is invented.
- `TestTitleMemory::drop` keeps the `debug_assert` for debug builds; in a release build where a
  pin is still live it logs and **leaks** the whole state
  (`std::mem::forget(std::mem::take(&mut *state))`) instead of freeing or unmapping under the pin.
  A test-only leak probe (`leak_probe_for_test`, an `Arc<AtomicUsize>` installed on the double)
  makes the release branch observable.
- Rewrite the `unsafe impl` `SAFETY` comment to state what is really guaranteed and to name the
  remaining gap: every range the double allocates is owned by it and protected by its one mutex;
  free/close decommit/unmap paths refuse live pins; drop leaks in release, and debug builds
  assert instead; section handles and title views stay open until release; each successful pin is
  released exactly once. Then the adopted-stride hole from the paragraph above.
- Tests: the `unsafe fn` conversion cannot have a failing runtime test — the contract is enforced
  at compile time, so the compiler rejecting every existing call site until it gains an `unsafe`
  block and `SAFETY` line is the red evidence, and `cargo check --workspace --all-targets` is
  what shows it. `lie_next` / `lie_next_range` call sites gain `unsafe` blocks and `SAFETY`
  lines; the behaviour change is the release leak probe: a `#[cfg(not(debug_assertions))]` test
  pins a range, drops the double, and asserts the leak probe (run once with
  `cargo nextest run -p emax-gpu --release -E 'test(/drop_leaks/)'`). The `g1_strides` test is
  unchanged by this finding.

### B-L5: recording jobs hold a clonable `ID3D12GraphicsCommandList`

Introduce one borrowed, non-`Clone` recording surface in `submit/record.rs`. Its methods have the
same names as the COM list methods jobs already call, so every job closure written against the
list keeps compiling; the wrapper is the only thing a job receives, and it offers no way to name,
clone, keep or move out of the list.

```rust
pub struct CommandRecorder<'a> {
    list: &'a ID3D12GraphicsCommandList,
}

#[allow(non_snake_case)]
impl<'a> CommandRecorder<'a> {
    fn new(list: &'a ID3D12GraphicsCommandList) -> Self;

    /// # Safety
    /// (per method: the list is recording, and the resources, barriers, descriptors and regions
    /// it names are live for the call and in the states the recorded work needs)
    pub unsafe fn CopyBufferRegion(&self, dst: &ID3D12Resource, dst_offset: u64,
        src: &ID3D12Resource, src_offset: u64, bytes: u64);
    pub unsafe fn ResourceBarrier(&self, barriers: &[D3D12_RESOURCE_BARRIER]);
    pub unsafe fn ClearRenderTargetView(&self, rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
        color: &[f32; 4], rects: Option<&[D3D12_RECT]>);
    pub unsafe fn CopyTextureRegion(&self, dst: &D3D12_TEXTURE_COPY_LOCATION,
        dst_x: u32, dst_y: u32, dst_z: u32, src: &D3D12_TEXTURE_COPY_LOCATION,
        src_box: Option<&D3D12_BOX>);
}
```

Each public `unsafe fn` carries a `# Safety` doc naming its contract; its body is an `unsafe`
block with a `// SAFETY:` line that restates the caller's promise. `new` is private, so a job
cannot construct a recorder (it receives the one the worker builds); the worker still closes the
raw list itself. The internal `Job` and the public `WindowRecordJob` both receive
`&CommandRecorder<'_>` instead of `&ID3D12GraphicsCommandList`, and `submit` re-exports
`CommandRecorder`.

Call sites that compile unchanged because the method names and argument lists match:
`probe/memory_budget/workload.rs:385-393` (S5-owned, not edited), `g1_windows.rs:1362-1369` and
`:1947-1950`, all `g1_record` and `g1_spine` job closures, the two latency-workload closures in
`submit/mod.rs`, and `a2_g1_lifetime.rs:259-266` (its only change is Task 3's third argument).
`presentation.rs`'s private `record_clear` / `transition` / `copy_to_readback` helpers take
`&CommandRecorder<'_>` instead of the raw list.

Guardrail tests: a `compile_fail,E0308` doctest on `Recorder::record` where a job passes its
recorder to `fn keep(_: &ID3D12GraphicsCommandList)` (red today: the job's parameter already is
that type, so the snippet compiles), and a `compile_fail,E0507` doctest on `CommandRecorder`
trying to move it out of a borrow. The E0507 test is a guardrail: it cannot be red for its
intended reason before the type exists, so only the E0308 doctest is the TDD red evidence.
Mutation for the E0308 guard: add `impl<'a> Deref for CommandRecorder<'a>` with
`Target = ID3D12GraphicsCommandList`; deref coercion then accepts `keep(list)` and the
`compile_fail` doctest fails. This mutation is compilable on its own; reverting `Job` to the raw
list is not (it would no longer type-check against `WindowRecordJob` / `record_holding`).

### B (vague SAFETY comments) and the rule note

Rewrite as checkable invariants (task 5):

- `memory/window.rs`'s three `OpenExistingHeapFromAddress*` calls: name the `try_pin` backing that
  authorises each, and the provider's commit/protection/free contract in the brief's wording: the
  range came from a successful `try_pin` with that backing; the trait contract keeps it committed,
  uniformly protected and unfreed until `unpin`. Then state the release order Task 1 established;
  never state the confirmed-branch order unconditionally. If B-M2 was confirmed: `RangePin::drop`
  runs only after `Window::drop` has released this heap, unmaps G1's view and then calls `unpin`,
  and the section heap-open comment (`window.rs:643-645`) says the view stays mapped until the
  last pin share releases it. If B-M2 was not reproduced: `RangePin::drop` only calls `unpin`;
  `Window::drop` has released the buffer, the heap and the view (`InPlaceHeap::release_view`),
  and the section heap-open comment keeps today's "stays mapped until `InPlaceHeap` drops"
  wording, unchanged; the section `try_pin` backing is then named in the `MapViewOfFile3` SAFETY
  comment (`window.rs:623-625`), which is rewritten in both branches.
- `submit/spine.rs`'s `ExecuteCommandLists`: lists admitted for this device and this queue kind,
  closed by their worker, allocators and holds already retired against `value`, which the queue
  signals after the lists.
- `submit/record.rs`'s `reset` comment references a new owner contract on `Allocator` (`:435`):
  drop only after every queue passed the fence covering its last list, retired by the spine in
  `execute` step 2.
- Hoist the two `tests/g1_test_memory.rs` unsafe values (`:161-166` and `:312-316`) into a `let`
  with its `SAFETY` line directly above the `unsafe` expression, instead of a comment above an
  `assert_eq!` whose `unsafe` sits inside the macro.

`.claude/rules/gpu-d3d12.md`: extend the indirect-execution bullet so the first `ExecuteIndirect`
or `CreateCommandSignature` must land with the release-build argument bound and its test. No code
change (there is no indirect path yet).

## Interface summary

- `WindowRecordJob` = `Box<dyn FnOnce(&CommandRecorder<'_>, &ID3D12Resource, u64) -> Result<(),
  GpuError> + Send>`; the `u64` is the window's GPU base.
- `emax_gpu::submit::CommandRecorder<'_>` is public, not `Clone`, has a private constructor, and
  exposes only the four `unsafe` list-named methods above, each with a `# Safety` doc.
- `TestTitleMemory::lie_next` / `lie_next_range` are `unsafe`. `adopt_stride(&self, stride:
  &Stride)` keeps its current signature; its lifetime tie is a known hole blocked by file
  ownership and is reported under B-L1 as partly fixed.
- The job's GPU base is a plain `u64`. A `GpuVa` newtype is out of scope for S6 (it would touch
  `emax-core`).
- No new external dependency.

## Tasks

Each task: write the test first, show it red for the stated reason, implement the minimum, show
it green, restore one mutation to show the test still bites, restore the fix, commit. Tasks 5 and
6 are documentation-only (Task 6 also carries the conditional lint-enablement step): a red test
and a mutation are impossible because no behaviour changes, and the existing suite plus
`cargo clippy … -D warnings` stand in (the brief's process rule allows this when a failing test
is impossible).

### Task 1 — B-M2 confirmation and view ownership

Files: `crates/emax-gpu/src/memory/window.rs`, `crates/emax-gpu/tests/g1_windows.rs`.

- [ ] Add `a_held_lease_keeps_the_section_view_mapped_past_close` exactly as above, plus the
      non-asserting `gpu_copy_result` helper beside `gpu_copy` so the red run prints
      `removed_reason` and the validation messages instead of panicking inside the helper. Run
      `cargo nextest run -p emax-gpu --test g1_windows -E 'test(/held_lease_keeps_the_section/)'`
      on WARP; record the observed `removed_reason` / validation messages. On
      `Unsupported("ID3D12Device13")`, rerun once with `$env:EMAX_TEST_ADAPTER="hw"`; a second
      unsupported result stops the task with B-M2 reported unconfirmed (adapter).
- [ ] If confirmed: add `SectionMapping`, move the view to `RangePin` with the atomic
      `pin.attach_view(heap.take_view())` transfer, update the confirmed-branch docs and comments
      listed above, and carry the `release_view` `SAFETY` obligation to the new
      `SectionMapping::unmap` comment. If not reproduced on a capable adapter: keep the test and
      leave every doc and comment unchanged (today's ownership is correct).
- [ ] Re-run the test (green). Mutation, confirmed branch only: add `self.pin.attach_view(None)`
      as the first line of `Window::drop`, confirm the test goes red, remove it. If the fix is
      still red with validation naming the heap or a failed copy, stop and report (no commit).
- [ ] Commit `fix: keep the section view mapped while a lease holds the range` (or, if not
      reproduced, `test: cover a section view under a live lease`).

### Task 2 — B-L5 recording-jobs wrapper

Files: `crates/emax-gpu/src/submit/record.rs`, `crates/emax-gpu/src/memory/window.rs`.
Allowed out-of-list edits, both required by the new job type and owned by no other slice
(coordinator ruling): `crates/emax-gpu/src/submit/mod.rs` (re-export `CommandRecorder`; the two
latency-workload closures type-check unchanged) and `crates/emax-gpu/src/presentation.rs`
(`submit_clear`'s closure and the private `record_clear` / `transition` / `copy_to_readback`
helpers now take `&CommandRecorder`).

- [ ] Add the `Recorder::record` `compile_fail,E0308` doctest (red: compiles today) and the
      `CommandRecorder` `compile_fail,E0507` guardrail doctest.
- [ ] Add `CommandRecorder` with the four `unsafe` list-named methods, their `# Safety` docs and
      a private `new`; change `Job`, `run`, `BoundJob` and every job type to the wrapper; re-export
      it from `submit`. The worker's `Close`/`Reset` stay on the raw list.
- [ ] Run `cargo test --doc -p emax-gpu` and
      `cargo nextest run -p emax-gpu --test g1_record --test g1_spine --test g1_windows --test g1_latency`.
      Mutation: add `impl Deref for CommandRecorder` (compilable on its own), confirm the E0308
      doctest fails, remove it.
- [ ] Commit `fix: hand recording jobs a borrowed command list`.

### Task 3 — B-M3 (D2 = a) managed GPU address

Files: `crates/emax-gpu/src/memory/window.rs`, `crates/emax-gpu/tests/g1_windows.rs`.
Allowed out-of-list call-site update: `crates/emax-hle/tests/a2_g1_lifetime.rs` (its one
`record_window` closure takes the GPU-base argument; its `list.CopyBufferRegion` call is unchanged
by the wrapper); it is required by the new job type and is not owned by another slice
(coordinator ruling).

- [ ] Add the `BufferLease` `compile_fail,E0599` doctest (red: `gpu_va()` compiles today) and the
      job-VA-based assertions at `g1_windows.rs:559-564` / `:1256-1260` described above.
- [ ] Remove the lease's `gpu_va` field and method; add the third job parameter; update every
      `record_window` closure and replace the two `buffer.gpu_va()` test assertions. Fix the
      stale docs at `window.rs:231`, `:371`, `:842-843` and the `expect(dead_code)` reason at
      `:382-388`.
- [ ] Run `cargo test --doc -p emax-gpu` and
      `cargo nextest run -p emax-gpu --test g1_windows` plus
      `cargo nextest run -p emax-hle --test a2_g1_lifetime`. Mutation: re-add the lease accessor
      and confirm the doctest fails; restore.
- [ ] Commit `fix: expose the window GPU address only to managed recordings`.

### Task 4 — B-L1 test double seams (partly fixed)

Files: `crates/emax-gpu/src/memory/test_memory.rs`, `crates/emax-gpu/tests/g1_test_memory.rs`,
`crates/emax-gpu/tests/g1_windows.rs`.

- [ ] Make `lie_next` / `lie_next_range` `unsafe` with their `# Safety` wording as above; update
      their callers in `g1_windows` with `SAFETY` lines. This conversion has no failing runtime
      test: the contract is compile-time, the compiler rejects every un-updated call site, and
      `cargo check --workspace --all-targets` is the red evidence; the release leak probe is the
      behaviour test. Rewrite the `unsafe impl` `SAFETY` comment (double-owned ranges,
      release-once, drop leaks in release / debug asserts) and document `adopt_stride`'s known
      hole on the method.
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

- [ ] Rewrite the comments listed in the brief. The `RangePin::drop` order is whichever Task 1
      landed: if B-M2 was confirmed, `Window::drop` releases the heap first and `RangePin::drop`
      unmaps the view, then `unpin`s; if B-M2 was not reproduced, keep today's wording (the
      window releases its buffer, heap and view before its pin share drops). Hoist the two
      `g1_test_memory` unsafe values as described. No behaviour change: no red test and no
      mutation are possible, and the existing suite plus `cargo clippy … -D warnings` stand in
      (documentation-only exception).
- [ ] Commit `docs: state checkable invariants in the G1 SAFETY comments`.

### Task 6 — indirect-argument rule

Files: `.claude/rules/gpu-d3d12.md`, plus the root `Cargo.toml` or `crates/emax-gpu/Cargo.toml`
only in the conditional merge-order step.

- [ ] Add the sentence to the indirect-execution bullet. Documentation only: no red test and no
      mutation are possible.
- [ ] Conditional merge-order step: if S6 is the slice merging second (S5 has not enabled
      `clippy::undocumented_unsafe_blocks`), enable it in `[workspace.lints.clippy]` (or the
      emax-gpu package lints), run the full gate, and commit
      `chore: enable clippy's undocumented_unsafe_blocks`, naming the coordinated out-of-list
      file exception in the message. If S5 has already enabled it, only check that the gate stays
      green.
- [ ] Commit `docs: require the argument bound with the first indirect path`.

## Coordination decisions (resolved)

1. **Out-of-list call sites: allowed, exactly three.** The mechanical API update may touch only
   `crates/emax-gpu/src/submit/mod.rs` (re-export `CommandRecorder`; its latency-workload closures
   type-check unchanged), `crates/emax-gpu/src/presentation.rs` (`submit_clear`'s closure and the
   private `record_clear` / `transition` / `copy_to_readback` helpers take `&CommandRecorder`),
   and `crates/emax-hle/tests/a2_g1_lifetime.rs` (its one window-job closure gains the GPU-base
   argument in Task 3; the same-name methods leave its `CopyBufferRegion` call unchanged). Each is
   required by the new job type. No other file outside the S6 list may change; in particular no
   S5-owned file (`probe/*`, `device.rs`, `memory/measure.rs`, `probe/heap_from_address.rs`) and
   no other slice's files. With the same-name wrapper, the `probe/*` call sites,
   `g1_windows.rs:1362-1369` / `:1947-1950`, `g1_record`, `g1_spine` and the a2 copy compile
   unchanged, so they are verified, not edited in Task 2.
2. **`memory/measure.rs` is S5-owned and comments-only:** not edited. The `adopt_stride`
   ownership change is removed from this plan. B-L1 is partly fixed: the unsafe fault-injection
   seams, the release-mode `Drop` leak guard and the rewritten `unsafe impl` SAFETY comment land;
   the `adopt_stride` lifetime tie stays a known hole blocked by file ownership and is reported as
   such. No alternative is invented.
3. **GPU address type:** a plain `u64` for the job's GPU base is accepted for D2(a). No `GpuVa`
   newtype and no `emax-core` change; the newtype gap is out of scope for S6.
4. **`clippy::undocumented_unsafe_blocks` merge-order coordination (S5's brief):** whichever of
   S5 and S6 merges second enables the lint. If S6 merges second it must enable it in the root
   `Cargo.toml`'s `[workspace.lints.clippy]` (or the emax-gpu package lints) before the branch is
   reported done, per Task 6's conditional step. That file is outside the S6 list; the change is
   a deliberate, coordinated exception, recorded in the task report and the commit message. If S5
   has already enabled it, S6 only has to keep the gate green.

## Process and report

Every commit is conventional, on `fix/audit-s6-gpu-window` only, and ends with a blank line and
`Co-Authored-By: DeepSeek <noreply@deepseek.com>`. Never push.

The final report to the coordinator contains: the branch and its commits; per finding ID
(B-M2, B-M3, B-L1, B-L5, vague-comments) fixed / partly fixed / not fixed, with file:line and the
covering test; the gate counts; and anything skipped and why (including the release-only leak run
if it was not executed).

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
