# Phase 2 G1 submission outcomes implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal** Make accepted GPU submissions observable through typed completion results and reject queue mismatches before enqueue.

**Architecture** Keep recording, submission and completion on their existing threads. An accepted submission carries a single-use outcome sender alongside the existing notice. The workload checks completion after timing enqueue and retires any buffers still in use on early exit.

**Tech stack** Rust stable, edition 2024, Windows 11 x64, D3D12, WARP, std synchronization, and nextest.

**Spec** [Approved G1 submission design](../specs/2026-11-28-phase2-g1-submission-outcomes-design.md)

## Global constraints

- Keep `Spine::submit` nonblocking with respect to recording, the driver and the GPU. Include queue validation and ticket setup in its measured cost.
- Preserve per-queue order, partial execution of mixed submissions, the notice-before-signal order, allocator retirement, and success callback semantics. A recording failure affects its submission and does not poison later work.
- Use the existing 4 KiB copies, three-queue rotation, 500-submission batches, percentile method and 50 µs p99 threshold. Keep actual WARP and AMD results distinct.
- Do not expand into ownership-ledger timing, GPU window lifetime, A3/A5 code, hardware gate policy, ADR 0006, G2, watchdog or general shutdown changes. Use the dedicated `codex/phase2-g1-submission-outcomes` branch and its worktree, based on `8afcbcf`.

## Review focus

- A wrong-kind list hidden among otherwise valid items consumes no private fence value and triggers no title signal (Task 1).
- A dropped receiver or callback panic cannot change the accepted GPU work or hide another submission's result (Task 2).
- A fatal spine failure with pending work, a lost sender, and an expired wait are individually observable. An already-published outcome survives a later device error (Task 2).
- A failed mixed submission still runs its valid work in order and keeps its allocators live through the private fence (Task 2).
- A failed sampled submission invalidates the entire latency report. An early return with another queue still using workload buffers must hand those buffers to retirement (Task 3).

## Files and order

| Task | Files | Ownership |
|---|---|---|
| 1 | `crates/emax-gpu/src/submit/{record,spine}.rs`, `crates/emax-gpu/src/error.rs`, `crates/emax-gpu/tests/g1_spine.rs` | Queue identity and pre-enqueue validation |
| 2 | `crates/emax-gpu/src/submit/{completion,spine,mod}.rs`, `crates/emax-gpu/src/error.rs`, `crates/emax-gpu/tests/{g1_spine,g1_gate,g1_windows}.rs` as needed | Tickets, terminal state and caller migration |
| 3 | `crates/emax-gpu/src/submit/mod.rs`, `crates/emax-gpu/src/memory/measure.rs`, `crates/emax-gpu/tests/{g1_gate,g1_measure}.rs` as needed | Workload result, safe early-return cleanup and evidence |

Review and land Task 1 before editing the same files for Task 2. Prepare Task 3's synthetic failure fixture and measurement assertions in parallel once the ticket interface is agreed and the owning files are available. Integrate after Task 2. One owner edits shared files at a time.

### Task 1 — Reject incompatible recorded command lists

**Consumes** `Recorder::record`, `Recorded`, `Item::Lists` and the existing `Spine::submit` entry point.

**Produces** Internal `Recorded::queue_kind(&self) -> QueueKind` and `GpuError::QueueMismatch { recorded: QueueKind, requested: QueueKind }`. Keep the old accepted return type until Task 2.

- [ ] Add `queue_mismatch_is_rejected_before_fence_assignment`. Put a wrong-kind list in a later `Item::Lists` after a title signal and a valid list. Hold the recording worker behind a fixture gate and call submit on a scoped thread. Verify its typed error reaches the test before the gate is released. Release the worker on both sides of the bounded assertion before joining. Verify the signal and success callback stay untouched, and a valid next enqueue gets the first private value. Include an already-failed `Recorded` from the recorder's failure construction path in a unit case.
- [ ] Run `cargo nextest run -p emax-gpu -E 'test(/queue_mismatch|recorded_queue_kind/)'`. Expect failure because recorded results have no queue kind or mismatches are accepted.
- [ ] Store the immutable queue kind in both construction branches. Validate all list groups in item order before allocating a private value or queueing work. Keep fatal-spine rejection precedence. Add the error's display, source and HRESULT mapping, using `E_INVALIDARG` for the mismatch. Keep worker reclaim on receiver drop.
- [ ] Re-run the filtered tests and `cargo nextest run -p emax-gpu --test g1_spine` on WARP. Expect mismatches to be rejected and existing queue and wake behavior to pass.
- [ ] Get fresh task review, fix findings and commit with `fix: reject wrong-queue GPU recordings before enqueue`.

### Task 2 — Return a bounded completion ticket for every accepted submission

**Consumes** Task 1 queue validation, private queue fence values and the existing completion notice path.

**Produces** `Spine::submit(queue: QueueKind, items: Vec<Item>) -> Result<SubmissionTicket, GpuError>`, `SubmissionTicket::id(&self) -> SubmissionId`, and `SubmissionTicket::wait(self, timeout: Duration) -> Result<(), GpuError>`. Keep `SubmissionId` as the same copyable queue and value. Add `GpuError::SubmissionTimedOut { id: SubmissionId }` and `GpuError::SubmissionAbandoned { id: SubmissionId }` for caller timeout and producer loss without a known fatal cause. A zero timeout checks for an already-available outcome.

- [ ] Add `ticket_resolves_at_private_fence` with a title fence that keeps a valid list pending. Assert a live result cannot report success while the private fence is blocked and resolves after the fence passes. Add `mixed_submission_reports_first_recording_failure` with two ordered recording errors and a distinct valid GPU write, a title signal, and a success callback. Assert the first error is returned, valid work is visible via readback, the signal ran, the callback was skipped, and later valid work completes. Cover worker panic, dropped caller ticket, and panic in a success callback.
- [ ] Add `ticket_preserves_published_result_after_spine_failure`, `pending_ticket_returns_fatal_device_error`, and `ticket_distinguishes_timeout_and_producer_loss`. In the fatal case hold work pending so success cannot race the injected failure. Verify timeouts leave work running, abandoned senders cannot report success, and the completion queue can make progress afterward when the spine is healthy. Exercise the notice-before-signal path with the existing wake suite.
- [ ] Run `cargo nextest run -p emax-gpu -E 'test(/ticket_|mixed_submission|pending_ticket|failed_recording|wake/)'`. Expect failing compilation or missing outcome assertions on the old API.
- [ ] Implement one outcome slot per accepted submission in `submit/completion.rs` using a one-shot channel. Carry the sender through the accepted job and its existing notice. On a due notice, publish the terminal value before callbacks. Preserve actual queue order, per-item behavior and allocator retirement. A caller dropping the receiver is ordinary lifecycle. In `wait`, prefer a ready outcome, consult the existing shared fatal progress state, and wait in slices of at most 10 ms within the caller's remaining budget so a fatal state can be observed even if a producer is stalled. Use a monotonic elapsed budget. A disconnected producer reports the known fatal error if available and typed abandonment otherwise. Expose no success from notice arrival alone. Keep completion waits off the title's submit path.
- [ ] Update the immediate callers and tests. Existing fence-only helpers use `ticket.id()`. Keep the latency workload behavior otherwise unchanged until Task 3. Re-run the filtered tests, `cargo nextest run -p emax-gpu --test g1_spine --test g1_windows`, and `cargo check --workspace --all-targets`. Expect typed outcomes, unchanged callback/fence regressions, and a clean caller migration.
- [ ] Get fresh task review, fix findings and commit with `feat: report terminal GPU submission outcomes`.

### Task 3 — Make latency results contingent on successful GPU work

**Consumes** `SubmissionTicket::id`, `SubmissionTicket::wait`, and the existing `Spine::retire` path.

**Produces** `submit_latency_workload(spine: &Spine, n: usize) -> Result<LatencyReport, GpuError>`. Its existing measurement adapter `memory::measure::submit_latency` keeps its signature and propagates a typed workload error. A successful report covers exactly `n` submissions.

- [ ] Add `latency_workload_rejects_a_failed_recording` by failing one recording in the actual timed-path workload. Verify the wrapper yields a typed error and no usable partial percentiles. Add `latency_workload_retires_buffers_on_early_return` with accepted work held behind a fence on another queue. Observe a release sentinel in the holder that owns the real buffers. Verify that it stays alive when the workload reports failure or timeout and releases after the last accepted fence passes. Use a short injected deadline for the timeout fixture and always release the fixture fence. Add a short success run whose test-local observer checks the number of successful ticket results and finite percentiles.
- [ ] Run `cargo nextest run -p emax-gpu -E 'test(/latency_workload|g1_submit_p99/)'`. Expect the failure-injection case to expose the old successful report.
- [ ] Keep only `Spine::submit` inside the timing interval. Retain ticket IDs as accepted, record the last values per queue, then wait for all tickets in each batch under one 30-second completion deadline outside the timer. Return the first observed error. Keep the source and destinations live through the entire workload. On any early exit after enqueue, move them into `Spine::retire` with their accepted per-queue last-use values before returning. Preserve conservative handling of unknown GPU state. Update the latency test and measurement wrapper to require successful completion before inspecting percentiles.
- [ ] Re-run the filtered suite plus `cargo nextest run -p emax-gpu --test g1_gate --test g1_measure`. Verify that a valid workload meets the existing gate on the configured adapter and that a failed workload reports an error. Record adapter, Windows build, sample count, and actual p50, p99 and max. Report WARP and any separately run AMD evidence independently.
- [ ] Get fresh task review, fix findings and commit with `fix: invalidate latency results on GPU submission failure`.

## Windows gate and handoff

```powershell
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
```

Use synthetic tests only. Keep changed snapshots pending for owner review. Record actual outputs and distinguish failures already present at the G1 baseline. Run an OpenCode branch review of the integrated HEAD, then hand off that exact HEAD and the G1 commit list for separate Codex review. The [OpenCode execution prompt](2026-11-28-phase2-g1-submission-opencode-prompt.md) specifies model routing and shared-checkout coordination.
