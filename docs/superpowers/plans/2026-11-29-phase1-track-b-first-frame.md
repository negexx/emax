# Phase 1 Track B Synthetic First Frame Implementation Plan

> **For agentic workers** Use `subagent-driven-development` to execute one task at a time with OpenCode. Each task uses test-driven development and a fresh reviewer.

**Goal** Submit and retire two pixel-verified generated frames on WARP and present 120 generated frames locally through a real Windows swap chain.

**Architecture** A crate-private clear helper records on the existing direct queue and retains GPU resources through the accepted fence value. Its offscreen readback test runs in the default suite. An opt-in example uses that same path to render into swap-chain back buffers and presents from its window thread.

**Tech stack** Stable Rust 2024, Windows x64 MSVC, pinned `windows` 0.62, D3D12, DXGI, WARP, nextest.

**Spec** [Phase 1 Track B synthetic first-frame design](../specs/2026-11-29-phase1-track-b-first-frame-design.md)

## Global constraints

- Start a dedicated `codex/phase1-track-b-first-frame` worktree at the current PR base. The planned base is `f546722`. Keep A3, A5 and the original worktree independent. Use generated clears only. Keep the code in `crates/emax-gpu`, with Cargo.lock bookkeeping if Cargo updates the workspace dev-dependency list.
- Use the G1 recorder, direct queue, submission tickets and retirement. Preserve existing queue admission, ordering, error reporting and nonblocking `Spine::submit`. Keep the display path opt-in and the default test independent of a desktop. No new dep outside existing workspace crates and no new setting outside the existing adapter switch.
- Keep GPU-based validation and the D3D12 debug layer enabled. Follow the existing serial GPU nextest group. Match stable output and completion, with no wall-clock performance threshold. Use Windows PowerShell and the Rust toolchain. Verify pinned bindings before coding against them per `.opencode/workflow.md`. Leave snapshot acceptance, push, PR and merge to the owner.

## Review focus

- A narrow texture has padded rows. Assert both rows and all four channels across both clears.
- A ticket timeout leaves accepted GPU work live. Hold the actual resource and RTV heap through the accepted fence value, and verify the drop ordering with a gated direct queue.
- A failed recording and a successful HRESULT other than `S_OK` must contribute zero successful presents. Pin failed-render, occluded, and failed-Present cases separately.
- `Present` happens outside the spine's render submission. Check queue identity and prove that the final successful drain follows the last call to `Present`, including early close.
- The diagnostic path may see an empty, absent, or unexpectedly long DRED chain. Bound traversal and retain the original failure if diagnostic collection or cleanup also fails.

## Task 1 — Record, verify and retire an offscreen clear

**Files** Add `crates/emax-gpu/src/presentation.rs` and `crates/emax-gpu/src/presentation/tests.rs`. Modify `crates/emax-gpu/src/lib.rs` to register the private module in unit test builds. Task 2 enables the same module for the opt-in feature.

**Consumes** `GpuDevice`, `Spine::recorder`, `Spine::submit`, `SubmissionTicket::{id, wait}`, `Spine::{retire, completed, end_frame}`, `QueueKind::Direct` and `Item::Lists`. **Produces** `ClearTarget::new(&GpuDevice, ID3D12Resource) -> Result<ClearTarget, GpuError>` and the private `submit_clear(&Spine, &ClearTarget, [f32; 4], D3D12_RESOURCE_STATES, Option<&Readback>) -> Result<SubmissionTicket, GpuError>`. `ClearTarget` owns the render target and RTV heap. `Readback` owns the staging resource and device-provided copy footprint. `D3D12_RESOURCE_STATES` is the resting state before and after the work. The caller marks a frame complete only after it knows the required work succeeded.

- [ ] Write `offscreen_clear_reads_both_rows_and_retires_frames`. Use a 3×2 `R8G8B8A8_UNORM` render target and one reused readback resource. Require every pixel in all six positions to equal `[255, 0, 0, 255]` on frame 1 and `[0, 0, 255, 255]` on frame 2. Assert the queried footprint has padding, direct-fence completion covers both returned submission IDs, `end_frame` returns 1 then 2, the debug error queue is empty after completion, and removal reason is `S_OK`.
- [ ] Write `clear_resources_survive_a_timed_out_ticket`. Hold the direct queue behind an existing `Item::Wait` on a test-controlled fence. Submit a clear, poll its ticket with `Duration::ZERO`, and assert `SubmissionTimedOut` names that submission ID. Drop caller ownership and confirm the resource bundle's drop witness has not fired. Release the wait on every exit path. Use a bounded follow-up ticket and verify the bundle retires once the queue reaches the clear's value. Avoid race-prone sleeping and avoid adding a shipping fault hook.
- [ ] Run `cargo nextest run -p emax-gpu -E 'test(/presentation::tests::/)' --no-tests=fail`. Record the expected failure before implementing the helper.
- [ ] Implement clear recording and lifetime handling. Retain an owned resource bundle for the recording closure and transfer a hold into `Spine::retire` when `submit` accepts work, using the direct queue slot of the ticket ID. Cover the texture, RTV heap and any readback allocation. This hold is independent of a caller waiting or dropping its ticket. For an offscreen clear transition `COMMON → RENDER_TARGET → COPY_SOURCE → COMMON`. Use `GetCopyableFootprints` and `CopyTextureRegion`. Check the footprint and map range, extract each row by its device-supplied offset and pitch, and compare pixel bytes only after success. With no readback, transition from render-target state back to the caller's resting state.
- [ ] Rerun both focused tests on WARP with debug validation. Run `cargo nextest run -p emax-gpu`. Commit `feat: verify generated frames through the GPU submission spine`.

## Task 2 — Present the same clear path in a real DXGI window

**Files** Modify `crates/emax-gpu/src/lib.rs`, `crates/emax-gpu/src/presentation.rs`, `crates/emax-gpu/src/submit/spine.rs` and `crates/emax-gpu/Cargo.toml`. Add `crates/emax-gpu/src/presentation/windowed.rs`, `crates/emax-gpu/src/presentation/windowed/dred.rs` and `crates/emax-gpu/examples/first_frame.rs`. Add feature-on tests as a unit-test module under `crates/emax-gpu/src/presentation/windowed/`. Allow a minimal generated `Cargo.lock` adjustment for the existing workspace `tracing-subscriber` dev-dependency if the example uses it.

**Consumes** Task 1's `ClearTarget` and `submit_clear` with no readback, the existing `TestAdapter`, and an empty `Spine::submit(QueueKind::Direct, Vec::new())` as the final queue drain. **Produces** optional feature `presentation-smoke`, example `first_frame`, feature-gated `pub(crate) fn presentation_queue(&self) -> &ID3D12CommandQueue` on `Spine`, and a feature-gated `run_first_frame(adapter: TestAdapter) -> Result<FirstFrameReport, FirstFrameFailure>` for the example. A report includes the accepted count and which two indices were seen. A failure carries the count, operation, cause and HRESULT where available. Use a typed cause for early close, occlusion, timeout, or GPU/Win32 failure. Keep ownership and any raw queue access crate-private.

- [ ] Write `failed_render_and_non_success_presents_do_not_count` against the result handling. Assert a failed render leaves the Present callback untouched. Assert one `S_OK` increments exactly once and records the supplied back-buffer index. Assert occlusion, an unexpected success status, a failing HRESULT, and a close request leave the count unchanged. Write `close_drains_after_last_present` against the same loop sequencing with a test fake. Assert a close request stops further renders, drains before releasing the target/window, and that a drain failure leaves the retained owner intact and preserves the first error. Use a small private seam for native results rather than a second implementation of the loop.
- [ ] Write `dred_breadcrumb_summary_is_bounded`. Feed the collector a synthetic list with zero nodes, a null progress pointer, and more than eight nodes. Assert no more than eight fixed-label/count entries, correct handling of absent progress, and no change to the original device error if collection fails. Run `cargo nextest run -p emax-gpu --features presentation-smoke -E 'test(/presentation::/)' --no-tests=fail` and record the expected red results.
- [ ] Add the off-by-default feature with only the necessary Win32 bindings. Gate the example on the feature. Create a fixed-size 320×180 window, pump messages on the owner thread, and treat close as a stop request. Bind a two-buffer `R8G8B8A8_UNORM` flip-discard swap chain to the exact G1 direct queue, retrieve `GetCurrentBackBufferIndex` per frame, and use Task 1's helper with resting state `PRESENT`. Wait on the render ticket with a five-second budget and call `Present(1, 0)` from the window thread only after successful rendering. Choose red for accepted frames 1–30 and 61–90, blue for 31–60 and 91–120. Count only `S_OK` and record `end_frame` after that status. The final empty direct ticket uses the same five-second budget and covers work submitted by `Present`.
- [ ] Hold the swap chain, both buffers, RTV heaps and HWND until the drain is confirmed. Release COM objects before HWND destruction on normal close. If drain fails, report the first failure and retain affected owners through dedicated smoke-process exit, with no subsequent GPU work. Enable DRED before device creation. On removal, record the HRESULT and bounded breadcrumb progress before releasing GPU objects. Work with the runtime-owned list only while its owner remains alive, check null pointers and bound traversal. Use `tracing` with an example subscriber, and return a nonzero exit for incomplete results.
- [ ] Run the feature-on focused tests and default workspace tests. On an interactive Windows desktop run `cargo run -p emax-gpu --features presentation-smoke --example first_frame` with `EMAX_TEST_ADAPTER=warp`. Require visible color changes, 120 `S_OK` presents, both buffers, a successful final drain, no debug errors and a healthy device. Repeat with normal early close and verify incomplete status, a successful drain and prompt window teardown. Run with `EMAX_TEST_ADAPTER=hw` when available and report it separately. Record any missing desktop or hardware prerequisite. Commit `feat: present generated frames through a DXGI swap chain`.

## Final verification on exact HEAD

Run the repository gate and the focused presentation checks from Windows PowerShell. Build the opt-in feature explicitly since default workspace jobs leave it off. There are no expected snapshot changes.

```powershell
$env:EMAX_TEST_ADAPTER = 'warp'
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
cargo nextest run -p emax-gpu --features presentation-smoke -E 'test(/presentation::/)' --no-tests=fail
cargo clippy -p emax-gpu --all-targets --features presentation-smoke -- -D warnings
cargo build -p emax-gpu --features presentation-smoke --example first_frame
cargo insta pending-snapshots --workspace
```

Run the interactive WARP acceptance on that same HEAD. Record command exits, test counts, adapter, back-buffer indices, present count, debug/device status, early-close result and any unverified evidence. Then obtain the DeepSeek whole-branch review followed by the separate Codex review of that exact candidate. Use the [execution and review prompts](2026-11-29-phase1-track-b-first-frame-opencode-prompt.md).
