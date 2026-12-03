# Audit round 1, slice S5 — emax-gpu probe soundness: plan

Source: `docs/superpowers/plans/2026-12-03-audit-round-1-fix-briefs.md`, section S5.
Branch `fix/audit-s5-gpu-probe`, cut from `main` at c3e313b. Tier: large / risky.

Scope: `crates/emax-gpu/src/probe/*`, `crates/emax-gpu/src/device.rs`,
`crates/emax-gpu/src/memory/measure.rs` (comments only), the `OpenHeap` SAFETY comment in
`crates/emax-gpu/src/probe/heap_common.rs`, and a dated addendum to
`.claude/docs/decisions/0003-memory-model-probe-results.md` (required by B-M1's evidence item;
no other slice owns that ADR). `memory/window.rs`, `memory/test_memory.rs`, `submit/*` and
`tests/g1_*` stay untouched: S6 owns them.

## Corrections and ambiguities

- The brief names `crates/emax-gpu/src/memory/heap_from_address.rs`, which does not exist. The
  `heap_from_address.rs:26-28` SAFETY comment is in `crates/emax-gpu/src/probe/heap_from_address.rs`,
  and the `OpenHeap` mechanism it must name is in `probe/heap_common.rs`. Treat the brief's
  `memory/` prefix as a typo for `probe/`.
- `clippy::undocumented_unsafe_blocks` is **deferred** per the dispatch, not added in S5. When the
  coordinator turns it on, it belongs in `[workspace.lints.clippy]` (root `Cargo.toml`) or a
  crate-level `[lints.clippy]` in `crates/emax-gpu/Cargo.toml`; neither file is in this slice's
  list, so the coordinator should say which.
- No probe DLLs are staged at `target/sdks/probe-dlls`, and this agent may not run
  `cargo xtask probe`. The `probe-shaders` ignored tests (DXC, AGS, compute) are therefore
  compile-checked only. The new DXC empty-source observation test is added and left for
  `cargo nextest run -p emax-gpu --run-ignored only -E 'test(dxc_empty)'` after staging.
- `cargo xtask probe` builds probe examples with `--release` (`xtask/src/probe.rs:525-536`), so
  the committed probe JSONs behind ADR 0003 came from optimised builds; the ADR addendum records
  that, because the old `&[u8]` view was live across GPU writes in those runs.

## Tests first, and what stands in for a failing test

- B-M1's optimiser hazard has no reliable failing test. The stand-ins, as the brief requires:
  (1) the existing WARP probe tests stay green; (2) a new release-mode WARP test injects a real
  overlap through the GPU path (a later chunk written at chunk 0's offset) and asserts
  `final_view_verified_chunks` catches it; (3) the ADR addendum. The type change itself is
  compile-enforced: `HeapSource::view` no longer yields a borrow that can outlive a fence wait.
- B-L2 has no fault seam: `ProbeContext::injected_oom` only injects OOM before a copy, and there
  is no way to make `Signal` or `SetEventOnCompletion` fail. The fix is ordering plus a SAFETY
  comment that states the invariant, and the existing fence/probe WARP tests stay green.
- B-L3 is a signature change. If it were reverted while the caller keeps its `unsafe` block,
  `unused_unsafe` fails `clippy -D warnings`; that is its restored mutation.
- B-L4 gets a real unit test on the null/zero guard (a null pointer with length 0 must give
  `&[]`; removing the guard trips `from_raw_parts`' precondition check in debug builds).
- The SAFETY-comment rewrites have no behaviour to test; `check`, `clippy` and the existing GPU
  tests are the evidence, and the transition-pattern rewrite is covered by the existing chunked
  copy test on WARP.

## Task 1 — B-M1: `MappedView`, sliced only after its fence

New type in `probe/memory.rs`:

```rust
pub(crate) struct MappedView<'a> {
    ptr: *const u8,
    len: usize,
    marker: PhantomData<&'a [u8]>,
}

impl<'a> MappedView<'a> {
    /// # Safety
    /// `ptr` is valid for `len` bytes (non-null when `len > 0`) and the memory stays alive and
    /// unmapped-free for `'a`.
    pub(crate) unsafe fn new(ptr: *const u8, len: usize) -> Self;

    pub(crate) fn empty() -> Self;              // null pointer, len 0

    pub(crate) fn len(&self) -> usize;
    pub(crate) fn is_empty(&self) -> bool;

    /// # Safety
    /// The caller has waited for a fence that covers every GPU write to these bytes, and no
    /// further GPU write may be submitted until the slice is dropped.
    pub(crate) unsafe fn bytes_after_fence(&self) -> &[u8];  // `&[]` when len == 0
}
```

`MappedView` is `Clone + Copy`; the raw pointer plus `PhantomData<&'a [u8]>` keeps it tied to the
backing borrow and out of `Send`/`Sync`.

Files and signatures:

- `probe/memory.rs`
  - `VirtualRegion::as_slice` and `PagefileMapping::as_slice` become `unsafe fn` with a `# Safety`
    section naming the fence requirement; their bodies get an inner `unsafe` (crate denies
    `unsafe_op_in_unsafe_fn`).
  - Add `VirtualRegion::mapped_view(&self) -> MappedView<'_>` and
    `PagefileMapping::mapped_view(&self) -> MappedView<'_>`; the latter returns `empty()` when
    `readable()` is false, so a `SEC_RESERVE` or unmapped section never yields a slice.
  - Update the `memory.rs` unit tests to wrap `as_slice()` calls in `unsafe` blocks with SAFETY
    comments, and add a `MappedView` unit test covering `empty()`, `len` and a non-empty region.
- `probe/heap_common.rs`
  - `HeapSource::view(backing: &Self::Backing) -> MappedView<'_>`.
  - `OpenHeap::view(&self) -> MappedView<'_>`.
  - `copy_and_verify(dev, heap, view: MappedView<'_>, bytes, wait_ms)`: only call
    `view.bytes_after_fence()` after the fence wait and the post-wait `alive(dev)?`; the upload
    staging slice keeps its current lifetime (it is CPU-written before submission only).
  - `run_heap_probe` uses `!open.view().is_empty()`.
- `probe/stress_copy.rs`
  - `chunked_copy(dev, heap, view: MappedView<'_>, total, chunk_bytes, report)`.
  - Split the body into `chunked_copy_with_plan(dev, heap, view, plan: &[Chunk], report)`; the
    upload buffer is sized to the largest chunk rather than the first, so the overlap plan is
    sound.
  - Build the per-chunk slice only after that chunk's fence wait; scope it to the check so it is
    not held across the next submission. Rebuild the slice for the final CPU-only pass, after the
    loop has waited out the last chunk.
- `probe/heap_from_address.rs`: `fn view(..) -> MappedView<'_> { backing.mapped_view() }`.
- `probe/heap_from_file_mapping.rs`: the three `view` impls return `backing.mapped_view()` or
  `MappedView::empty()`; no `as_slice()` call remains here.
- `probe/heap_common.rs` tests: add a `#[cfg(test)]` hook on `OpenHeap` to run the custom plan,
  used by the overlap test in `stress_copy.rs`.

Tests:
- Existing `chunked_copy_streams_a_small_heap_in_three_chunks_and_verifies_each` and the rest of
  the probe WARP suite stay green.
- New `stress_copy.rs` test `an_overlapping_chunk_fails_the_final_view_pass`: open a heap over a
  small `VirtualRegion`, run the custom plan `[chunk 0 @ 0, chunk 1 @ 0]`, assert
  `chunks_done == 2`, `verified_chunks == 2`, `view_verified_chunks == 2`,
  `final_view_verified_chunks == 1` and `stress_mismatch(&report, true)`. It runs in the normal
  gate and is also run with `cargo nextest run -p emax-gpu --release -E 'test(overlapping_chunk)'`
  as the release-mode evidence.
- ADR 0003 gets a short dated addendum: probe evidence came from `--release` builds, and the old
  view made the copy checks technically unsound; the measured values are unchanged in meaning,
  but the code that produced them is not offered as sound evidence until this fix.

## Task 2 — B-L2: arm a fence event only after the signal

Reorder so no fallible step can close an event after `SetEventOnCompletion` has registered it
(the D3D12 docs' own sample signals before registering):

- `device.rs` `fence_round_trip`: `Signal`, then `SetEventOnCompletion`, then wait. On a
  registration failure nothing was registered, so the guard's `Drop` is safe; on a wait timeout
  the existing comment/leak stays.
- `probe/heap_common.rs` `copy_and_verify`: move `cast::<ID3D12CommandList>` before
  `SetEventOnCompletion`; order becomes close, cast, execute, signal, register, wait. Every
  post-submit failure already goes through `leak_gpu_objects!`.
- `probe/compute.rs` `execute`: cast the list before `SetEventOnCompletion`; order becomes close,
  cast, execute, signal, register, wait. Post-submit failures return `gpu_busy` and leak `Work`.
- `probe/stress_copy.rs` already registers after the cast and leaks on every post-submit failure;
  no change, note it in the report.
- SAFETY comments state the checkable invariant: the handle is closed only when no registration
  exists (call failed) or after the wait succeeded, and is leaked when the GPU may still signal it.
  No fault seam exists for `Signal`/`SetEventOnCompletion`; say so in the comment.

## Task 3 — B-L3: make `AgsDevice::device` unsafe

`probe/ags.rs`: `pub(crate) unsafe fn device(&self) -> ID3D12Device` with a `# Safety` section
naming the rule already in its doc: every clone and every object created from it is dropped before
the `AgsDevice` is destroyed. Update the caller in `probe/ags_load_dword.rs` with an `unsafe` block
and a SAFETY comment pointing at `drop(gpu)` before `ags_device.destroy()`. No guard type, so no
`compile_fail` doctest is needed.

## Task 4 — B-L4: guard DXC blob slices

`probe/dxc.rs`:

```rust
/// # Safety
/// `ptr` must be DXC-owned and valid for `len` bytes, or null.
unsafe fn blob_slice<'a>(ptr: *const u8, len: usize) -> &'a [u8]  // &[] when null or len == 0
```

`blob_bytes(&IDxcBlob) -> &[u8]` and `blob_utf8_bytes(&IDxcBlobUtf8) -> &[u8]` wrap it with a
SAFETY comment that the blob is live. Replace the three raw `from_raw_parts` calls at
`dxc.rs:139,168` and `compute.rs:197` (the latter imports `dxc::blob_bytes`). Unit test
`a_null_or_zero_length_blob_pointer_is_an_empty_slice` covers null/0 and dangling/0. Add an
`#[ignore]`-d `dxc_empty_source_is_a_compile_error_with_a_log` to record whether DXC returns a
usable error blob; it is not run here because staging is unavailable.

## Task 5 — SAFETY-comment and pattern cleanup

- `probe/compute.rs` and `probe/stress_copy.rs`: replace the `transmute_copy` into
  `ManuallyDrop<Option<I>>` with the `presentation.rs:467-484` pattern: build the descriptor with
  `ManuallyDrop::new(Some(resource.clone()))`, make the call, then
  `ManuallyDrop::drop(&mut transition.pResource)`. In both files this turns the `transition`
  helper into `resource_barrier(list, resource, before, after)`, mirroring `presentation.rs`
  including its SAFETY comments; update the call sites.
- `probe/compute.rs` `pipeline`: `pRootSignature: ManuallyDrop::new(Some(root.clone()))`, then
  drop the field after `CreateComputePipelineState` returns; keep the call's SAFETY comment.
- `probe/heap_from_address.rs:26-28`: name the mechanism — `OpenHeap` owns `backing` and
  `release_in_order` drops the heap before `backing` (field order, `Drop::drop`).
- `memory/measure.rs`: move the `:757` comment directly above its `UnmapViewOfFile` expression;
  give the `:868` `CloseHandle` block its own SAFETY comment instead of "as above".

## Commits, one per finding or tight group

1. `docs: add the S5 probe soundness plan`
2. `fix: build probe CPU views only after their fence` (B-M1 + ADR addendum)
3. `fix: arm probe fence events only after the signal` (B-L2)
4. `refactor: make the AGS device accessor unsafe` (B-L3)
5. `fix: guard DXC blob slices against null or empty buffers` (B-L4)
6. `refactor: use one ManuallyDrop pattern for probe descriptors` (pattern)
7. `docs: make probe SAFETY comments checkable` (comment-only items), or fold into 6 if the diff
   is small.

Each commit ends with the `Co-Authored-By: DeepSeek <noreply@deepseek.com>` trailer.

## Done gate

`cargo check --workspace --all-targets`, `cargo nextest run --workspace`,
`cargo test --doc --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo fmt --all -- --check`, `cargo xtask policy`, plus the release-mode overlap run above.
Report gate counts, any skipped `probe-shaders` tests with the reason, and pending `insta`
snapshots (none expected; never accept them).
