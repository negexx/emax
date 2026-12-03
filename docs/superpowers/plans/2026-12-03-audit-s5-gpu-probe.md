# Audit round 1, slice S5 — emax-gpu probe soundness: plan

Source: `docs/superpowers/plans/2026-12-03-audit-round-1-fix-briefs.md`, section S5.
Branch `fix/audit-s5-gpu-probe`, cut from `main` at c3e313b. Tier: large / risky.

Scope: `crates/emax-gpu/src/probe/*`, `crates/emax-gpu/src/device.rs`,
`crates/emax-gpu/src/memory/measure.rs` (comments only), the `OpenHeap` SAFETY comment in
`crates/emax-gpu/src/probe/heap_common.rs`, and a dated addendum to
`.claude/docs/decisions/0003-memory-model-probe-results.md` (required by B-M1's evidence item;
no other slice owns that ADR). `memory/window.rs`, `memory/test_memory.rs`, `submit/*` and
`tests/g1_*` stay untouched: S6 owns them.

## Corrections, ambiguities and review fixes

- The brief names `crates/emax-gpu/src/memory/heap_from_address.rs`, which does not exist. The
  `heap_from_address.rs:26-28` SAFETY comment is in `crates/emax-gpu/src/probe/heap_from_address.rs`,
  and the `OpenHeap` mechanism it must name is in `probe/heap_common.rs`. Treat the brief's
  `memory/` prefix as a typo for `probe/`.
- `clippy::undocumented_unsafe_blocks` is **deferred** per the dispatch, not added in S5. When the
  coordinator turns it on, it belongs in `[workspace.lints.clippy]` (root `Cargo.toml`) or a
  crate-level `[lints.clippy]` in `crates/emax-gpu/Cargo.toml`; neither file is in this slice's
  list, so the coordinator should say which.
- No probe DLLs are staged at `target/sdks/probe-dlls`, and this agent may not run
  `cargo xtask probe`. The `probe-shaders` code (`ags.rs`, `ags_load_dword.rs`, `compute.rs`,
  `dxc.rs`, `dll.rs`, `wave_size_64.rs`) is **off by default** (`crates/emax-gpu/Cargo.toml:19`,
  `probe/mod.rs:6-31`), so `cargo check --workspace --all-targets` never compiles it. The gate
  below therefore adds feature-enabled check, clippy and nextest runs; without them Tasks 3, 4
  and 5 would be neither compiled nor run. The ignored tests that need staged DLLs stay unrun.
- `cargo xtask probe` builds probe examples with `--release --features probe-shaders`
  (`xtask/src/probe.rs:525-540`). The committed probe JSONs do not record a profile, so the
  release-build statement in the ADR addendum is an **inference from that build command**, not a
  recorded fact; phrase it that way.
- **B-L2 order is fixed by this revision: register before submission, never after it.** The
  fallible steps must all run before `ExecuteCommandLists`; only `Signal` and the wait may fail
  after submission. `copy_and_verify` and `compute::execute` use
  **close → cast → register → execute → signal → wait** (creating the fence/event may stay where
  it is, before the cast). A registration failure then has nothing submitted, so the event guard
  and the heap/`Work` may be dropped normally. **Do not** move registration after execution:
  `From<Halt> for CopyFailure` sets `gpu_busy = false` (`heap_common.rs:191-198`), so
  `OpenHeap::settle_failure` would free the backing while the GPU may still write it, and
  `compute::execute` would return `(RunError::Halt, false)` so `run_once` would drop `Work` while
  the dispatch may run.
- `device.rs` has no cast: **signal → register → wait**. It additionally **forgets the event on
  `WAIT_FAILED`**, not only on `WAIT_TIMEOUT`: a successful registration may still be outstanding
  when the wait itself fails, and `OwnedEvent::drop` would close the handle the runtime may still
  signal.
- `probe/gpu_upload_heap.rs:141-145` (found while verifying B-L2) registers the event before
  `list.cast::<ID3D12CommandList>()`; it is the same defect and is fixed in Task 2. Its
  post-submit failures already set `gpu_busy: true` and leak.
- `memory/measure.rs:663-666` and `:1220-1224` carry the same register-before-cast shape. The
  brief limits that file to **comment changes** in S5, so the plan does not reorder them; report
  this gap to the coordinator for S6 or a follow-up.
- `probe/compute.rs:197` wraps an **`ID3DBlob`**, not an `IDxcBlob`: `D3D12SerializeRootSignature`
  returns `Option<ID3DBlob>`. `dxc::blob_bytes` is for `IDxcBlob`/`IDxcBlobUtf8`; `compute.rs`
  gets its own `serialized_bytes(&ID3DBlob)` helper calling the shared guarded
  `pub(crate) unsafe fn blob_slice`.
- `blob_slice`'s contract must bound its lifetime: `'a` must not outlive the blob that owns
  `ptr`, and every wrapper's return type is tied to the blob borrow. See Task 4.
- After `heap_from_address.rs` and `heap_from_file_mapping.rs` switch to `mapped_view()`, the only
  callers of `VirtualRegion::as_slice` and `PagefileMapping::as_slice` are unit tests. Both
  become `#[cfg(test)] unsafe fn` (like `as_mut_slice`), or `clippy -D warnings` fails on
  `dead_code`. `PagefileMapping::create_with_view`'s doc link moves to
  [`PagefileMapping::mapped_view`].
- `MappedView` is `!Send`/`!Sync` because it holds a raw pointer; the `PhantomData<&'a [u8]>`
  ties it to the backing borrow. Say that, not the reverse.
- The DXC empty-source observation has no reliable expected result. Its test asserts only what is
  safe in both outcomes and records which branch happened; it is unrun here. See Task 4.
- `probe/wave_size_64.rs` is `probe-shaders`-gated too. The default gate does not build it; the
  feature-enabled nextest run builds and runs its unit tests. The report lists it with the other
  feature-gated tests, and the probe itself as unrun without staged DLLs.

## Tests first, and what stands in for a failing test

- B-M1's optimiser hazard has no reliable failing test. The stand-ins, as the brief requires:
  (1) the existing WARP probe tests stay green; (2) a new release-mode WARP test injects a real
  overlap through the GPU path (a later chunk written at chunk 0's offset) and asserts
  `final_view_verified_chunks` catches it; (3) the ADR addendum. The type change itself is
  compile-enforced: `HeapSource::view` no longer yields a borrow that can outlive a fence wait.
- B-L2 has no fault seam: `ProbeContext::injected_oom` only injects OOM before a copy, and there
  is no way to make `Signal`, `SetEventOnCompletion` or `WaitForSingleObject` fail. The fix is
  ordering plus a SAFETY comment that states the invariant, and the existing fence/probe WARP
  tests stay green.
- B-L3 is a signature change. If it were reverted while the caller keeps its `unsafe` block,
  `unused_unsafe` fails `clippy -D warnings`; that is its restored mutation.
- B-L4 gets a real unit test on the null/zero guard: null with length 0, null with a non-zero
  length, and a dangling pointer with length 0 must all give `&[]`. Removing the guard trips
  `from_raw_parts`' precondition check in debug builds.
- The DXC empty-source test (Task 4) is an observation, not a regression test: it asserts the
  compile fails with `GpuError::ShaderCompile` and a non-empty log, accepts either a usable DXC
  error blob or the `"compilation failed and the compiler gave no log"` fallback, and prints
  which one happened. It does not panic in either case and is unrun here.
- The SAFETY-comment rewrites have no behaviour to test; `check`, `clippy` and the existing GPU
  tests are the evidence, and the transition-pattern rewrite is covered by the existing chunked
  copy test on WARP.

## Task 1 — B-M1: `MappedView`, sliced only after its fence

New type in `probe/memory.rs`:

```rust
pub(crate) struct MappedView<'a> {
    ptr: *const u8,
    len: usize,
    _marker: PhantomData<&'a [u8]>,
}

impl<'a> MappedView<'a> {
    /// # Safety
    /// `ptr` is valid for `len` readable bytes (non-null when `len > 0`) and the memory is not
    /// unmapped, freed or invalidated for `'a`.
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

`MappedView` is `Clone + Copy`. The raw pointer is what makes it `!Send`/`!Sync`; the
`PhantomData<&'a [u8]>` ties it to the backing borrow.

Files and signatures:

- `probe/memory.rs`
  - `VirtualRegion::as_slice` and `PagefileMapping::as_slice` become
    `#[cfg(test)] unsafe fn` with a `# Safety` section naming the fence requirement; their
    bodies get an inner `unsafe` (crate denies `unsafe_op_in_unsafe_fn`). They are test-only
    after the `mapped_view()` switch, hence the `cfg`.
  - Add `VirtualRegion::mapped_view(&self) -> MappedView<'_>` and
    `PagefileMapping::mapped_view(&self) -> MappedView<'_>`; the latter returns `empty()` when
    `readable()` is false, so a `SEC_RESERVE` or unmapped section never yields a slice.
  - Update `create_with_view`'s doc: with `map_view: false`, there is no CPU view and
    [`PagefileMapping::mapped_view`] returns an empty view. Do not leave a doc link to the
    now-test-only `as_slice`.
  - Update the `memory.rs` unit tests to wrap the `#[cfg(test)] as_slice()` calls in `unsafe`
    blocks with SAFETY comments, and add a `MappedView` unit test covering `empty()`, `len` and
    a non-empty region (`bytes_after_fence()` in an `unsafe` block).
- `probe/heap_common.rs`
  - `HeapSource::view(backing: &Self::Backing) -> MappedView<'_>`.
  - `OpenHeap::view(&self) -> MappedView<'_>`.
  - `copy_and_verify(dev, heap, view: MappedView<'_>, bytes, wait_ms)`: only call
    `view.bytes_after_fence()` after the fence wait and the post-wait `alive(dev)?`; the upload
    staging slice keeps its current lifetime (it is CPU-written before submission only).
  - `run_heap_probe` uses `!open.view().is_empty()`.
- `probe/stress_copy.rs`
  - `chunked_copy(dev, heap, view: MappedView<'_>, total, chunk_bytes, report)`.
  - Split the body into `chunked_copy_with_plan(dev, heap, view, plan: &[Chunk], report)`; size
    the upload buffer to the **largest** chunk in the plan, not the first, so an arbitrary plan
    is sound. `chunked_copy` builds the plan with `chunk_plan` and delegates.
  - Build the per-chunk slice only after that chunk's fence wait; scope it to the check block so
    it is not held across the next submission. Rebuild the slice for the final CPU-only pass,
    after the loop has waited out the last chunk. `view_chunk_ok` and `view_verified_chunks`
    keep taking `&[u8]`.
- `probe/heap_from_address.rs`: `fn view(..) -> MappedView<'_> { backing.mapped_view() }`.
- `probe/heap_from_file_mapping.rs`: the three `view` impls return `backing.mapped_view()` or
  `MappedView::empty()`; no `as_slice()` call remains here.
- `probe/heap_common.rs` tests: add a `#[cfg(test)]` hook on `OpenHeap` to run the custom plan
  (for example `chunked_copy_check_with_plan(&self, plan: &[Chunk], report: &mut StressReport)`),
  used by the overlap test in `stress_copy.rs`.

Tests:
- Existing `chunked_copy_streams_a_small_heap_in_three_chunks_and_verifies_each` and the rest of
  the probe WARP suite stay green.
- New `stress_copy.rs` test `an_overlapping_chunk_fails_the_final_view_pass`: open a heap over a
  small `VirtualRegion` (2 MiB), run the custom plan `[chunk 0 @ 0, chunk 1 @ 0]` (1 MiB each),
  assert `chunks_done == 2`, `verified_chunks == 2`, `view_verified_chunks == 2`,
  `final_view_verified_chunks == 1` and `stress_mismatch(&report, true)`. The second chunk
  overwrites the first at the same offset, so only the second survives the final pass. It runs in
  the normal gate and is also run with
  `cargo nextest run -p emax-gpu --release -E 'test(overlapping_chunk)'` as the release-mode
  evidence.
- ADR 0003 gets a short dated addendum: `xtask` builds the probe examples with `--release`, and
  the committed JSONs record no profile, so the evidence is inferred to come from optimised
  builds; the old `&[u8]` view was live across GPU writes in those runs; the measured values are
  unchanged in meaning, but the code that produced them is not offered as sound evidence until
  this fix.

## Task 2 — B-L2: arm a fence event only after the signal or the cast

The invariant in every SAFETY comment: the handle is closed only when no registration exists
(the registration or an earlier step failed) or after the wait returned `WAIT_OBJECT_0`; it is
leaked whenever a successful registration may still fire. No fault seam exists for
`Signal`/`SetEventOnCompletion`/`WaitForSingleObject`; say so in the comment.

- `device.rs` `fence_round_trip`: `Signal(&fence, 1)`, then
  `SetEventOnCompletion(1, event.0)`, then wait. A `Signal` or registration failure leaves
  nothing registered, so the guard's `Drop` is safe. On `WAIT_OBJECT_0` the registration has
  fired and the handle may close. On `WAIT_TIMEOUT` **and `WAIT_FAILED`**, `mem::forget(event)`:
  the wait failing does not cancel a registration the runtime may still signal. Return the
  existing `WAIT_TIMEOUT`/`WAIT_FAILED` errors after the forget.
- `probe/heap_common.rs` `copy_and_verify`: move
  `step(dev, "cast_list", list.cast::<ID3D12CommandList>())` before `SetEventOnCompletion`, so
  the order is close, cast, register, execute, signal, wait. A cast or registration failure is
  pre-submit and returns `CopyFailure::from(halt)`/`?`; the caller may drop the heap. Every
  post-submit failure (signal, wait) keeps going through `leak_gpu_objects!` and
  `CopyFailure::busy`.
- `probe/compute.rs` `execute`: cast the list before `SetEventOnCompletion`; order is close, cast,
  register, execute, signal, wait. Cast and registration failures map with `idle`
  (`(RunError::Halt, false)`); post-submit failures keep returning `(RunError::Halt, true)` so
  `run_once` leaks `Work`.
- `probe/gpu_upload_heap.rs` `copy_and_wait`: move the
  `list.cast::<ID3D12CommandList>()` before `SetEventOnCompletion`; order is close, cast, register,
  execute, signal, wait. Its post-submit failures already leak and report `gpu_busy: true`.
- `probe/stress_copy.rs` `chunked_copy`: already casts before registering and leaks on every
  post-submit failure; no change, note it in the report.
- `memory/measure.rs` is comment-only in this slice; its two register-before-cast sites are
  reported, not reordered (see Corrections).

## Task 3 — B-L3: make `AgsDevice::device` unsafe

`probe/ags.rs`: `pub(crate) unsafe fn device(&self) -> ID3D12Device` with a `# Safety` section
naming the rule already in its doc: every clone and every object created from it is dropped before
the `AgsDevice` is destroyed. Update the caller in `probe/ags_load_dword.rs` with an `unsafe` block
and a SAFETY comment pointing at `drop(gpu)` before `ags_device.destroy()`. No guard type, so no
`compile_fail` doctest is needed.

## Task 4 — B-L4: guard DXC blob slices

`probe/dxc.rs` (module is `#[cfg(feature = "probe-shaders")]`):

```rust
/// # Safety
/// `ptr` is null or points at `len` readable bytes. The returned slice is valid for `'a`;
/// `'a` must not outlive the blob that owns `ptr`.
pub(crate) unsafe fn blob_slice<'a>(ptr: *const u8, len: usize) -> &'a [u8]  // &[] when null or len == 0
```

- The guard is `ptr.is_null() || len == 0`; otherwise `from_raw_parts` runs in an inner `unsafe`
  block with a SAFETY comment.
- `fn blob_bytes(blob: &IDxcBlob) -> &[u8]` and
  `fn blob_utf8_bytes(blob: &IDxcBlobUtf8) -> &[u8]` wrap it. Their SAFETY comments say the blob
  is live for the borrow and its buffer is valid for the returned length for at least that long,
  so the unconstrained `'a` is bounded by the blob borrow. Replace the raw calls at
  `dxc.rs:138-143` and `dxc.rs:167-169`.
- `probe/compute.rs`: `D3D12SerializeRootSignature` returns an `Option<ID3DBlob>` (`:179-199`),
  a different COM interface from `IDxcBlob`. Add a local
  `fn serialized_bytes(blob: &ID3DBlob) -> &[u8]` that calls `dxc::blob_slice` with a SAFETY
  comment naming the same lifetime rule, and use it for the root-signature bytes. Import
  `windows::Win32::Graphics::Direct3D::ID3DBlob`.
- Unit test `a_null_or_zero_length_blob_pointer_is_an_empty_slice` in `dxc.rs` covers null with
  length 0, null with a non-zero length, and a dangling pointer with length 0; all must be `&[]`.
- Add an `#[ignore = "needs fetch-sdks and cargo xtask probe --stage-tests"]` test
  `dxc_empty_source_is_a_compile_error_with_a_log` in `dxc.rs`. It calls `compile_staged("")`
  and asserts `Err(GpuError::ShaderCompile(log))` with `!log.is_empty()`. Both a usable DXC
  error blob and the `"compilation failed and the compiler gave no log"` fallback pass; the test
  prints which branch it saw (a shared private `NO_LOG` const is compared) and never panics on
  either. It is added but unrun here because the DLLs are not staged; the observation is
  reported as unknown.

## Task 5 — SAFETY-comment and pattern cleanup

- `probe/compute.rs` and `probe/stress_copy.rs`: replace the `transmute_copy` into
  `ManuallyDrop<Option<I>>` with the `presentation.rs:467-484` pattern: build the descriptor with
  `ManuallyDrop::new(Some(resource.clone()))`, make the `ResourceBarrier` call, then
  `ManuallyDrop::drop(&mut transition.pResource)`. In both files this turns the `transition`
  helper into `resource_barrier(list, resource, before, after)`, mirroring `presentation.rs`
  including its SAFETY comments; update the call sites (both files use one barrier per call).
- `probe/compute.rs` `pipeline`: `pRootSignature: ManuallyDrop::new(Some(root.clone()))`, make
  `desc` mutable, then drop the field after `CreateComputePipelineState` returns; keep the call's
  SAFETY comment.
- `probe/heap_from_address.rs:26-28`: name the mechanism — `OpenHeap` owns `backing` and
  `release_in_order` drops the heap before `backing` (field order, `Drop::drop`).
- `memory/measure.rs`: move the `:757` comment directly above its `UnmapViewOfFile` expression;
  give the `:868` `CloseHandle` block its own SAFETY comment instead of "as above".

## Commits, one per finding or tight group

1. `docs: add the S5 probe soundness plan`
2. `fix: build probe CPU views only after their fence` (B-M1 + ADR addendum)
3. `fix: arm probe fence events only after the signal` (B-L2, including `gpu_upload_heap.rs`)
4. `refactor: make the AGS device accessor unsafe` (B-L3)
5. `fix: guard DXC blob slices against null or empty buffers` (B-L4)
6. `refactor: use one ManuallyDrop pattern for probe descriptors` (pattern)
7. `docs: make probe SAFETY comments checkable` (comment-only items), or fold into 6 if the diff
   is small.

Each commit ends with the `Co-Authored-By: DeepSeek <noreply@deepseek.com>` trailer.

## Done gate

```
cargo check --workspace --all-targets
cargo check -p emax-gpu --all-targets --features probe-shaders
cargo nextest run --workspace
cargo nextest run -p emax-gpu --features probe-shaders
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p emax-gpu --all-targets --features probe-shaders -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
```

plus `cargo nextest run -p emax-gpu --release -E 'test(overlapping_chunk)'` for the release-mode
overlap evidence. The feature-enabled nextest run executes the non-ignored unit tests in
`dxc.rs`, `compute.rs`, `ags.rs`, `ags_load_dword.rs` and `wave_size_64.rs`; the default workspace
run does not build them. The deferred DXC observation, once DLLs are staged, is:

```
cargo nextest run -p emax-gpu --features probe-shaders --run-ignored only \
  -E 'test(dxc_empty)' --no-tests=pass --no-capture
```

`--no-capture` is required because the test records which branch it saw on stderr, which
nextest otherwise captures.

Report gate counts, the release-overlap result, every skipped `probe-shaders` test with the
reason (including `dxc_compiles_a_trivial_compute_shader`,
`dxc_reports_a_syntax_error_with_the_compiler_log`, the `compute` WARP dispatch tests, the probe
DLL-dependent parts of `ags`/`ags_load_dword`/`wave_size_64`, and the DXC empty-source test), and
pending `insta` snapshots (none expected; never accept them).
