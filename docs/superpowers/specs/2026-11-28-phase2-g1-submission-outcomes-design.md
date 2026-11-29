# Phase 2 G1 submission outcomes and queue validation

**Date** 2026-11-28

**Status** Approved. See the [G1 implementation plan](../plans/2026-11-28-phase2-g1-submission-outcomes.md).

**Scope** Review finding G1 (recording errors are logged but cannot fail the latency workload) and G6 (a recorded list can reach the wrong queue). See the [original G1 specification](2026-11-27-emax-gpu-g1-memory-submission-design.md). This is one Phase 2 slice alongside the A3 overlay and A5 loader work.

## Goal and known behavior

A successful enqueue tells the caller which queue and private fence value identify its submission. A separate result tells whether it completed without a recording or queue failure. The title thread still does no recording, driver or GPU wait. An incompatible list is rejected before enqueue.

Today `Recorded` carries the worker result but omits the queue kind. The submit thread waits for the recordings, collects the first recording error, then executes the remaining valid items. It sends a notice before signalling the private queue fence. The completion thread logs the error and skips the affected submission's success callbacks. The G1 latency workload only checks enqueue and frame drainage, so it can emit usable percentiles for an incomplete run.

The slice keeps the threading model, item order, private fence sequencing and allocator retirement. Window lifetime, ownership ledger timing, watchdog timeouts, hardware gate policy, ADR 0006, shader memory ABI and G2 stay in their own slices.

## Approaches

- **Asynchronous outcome on every accepted submission, selected.** The title path still enqueues without waiting. The completion path resolves an owned ticket. This adds queue-kind checks and one outcome slot per accepted submission, with no retained global history. The existing partial execution behavior remains visible and testable.
- **Reject all items if one recording fails.** This would provide an all-or-nothing preparation rule but skip title fence signals that currently still run. Dependent queues then need a cancellation or fatal-spine policy.
- **Wait for recording before enqueue.** This could report recording errors immediately but blocks the caller on a worker and changes the latency workload's purpose.

## Queue validation and enqueue

- Carry the requested `QueueKind` on each `Recorded`, including a request that failed to reach the recorder. The field comes from `Recorder::record` and the pool selection uses the same kind. It stays immutable and can be checked without waiting on the worker.
- Scan every list in every `Item::Lists` before taking a private fence value or sending a job. On the first mismatch in item and list order, return a typed error naming the recorded and requested queue kinds. Reject the entire enqueue and consume no fence value or execute any item. A dropped recording receiver follows the existing worker reclaim path. Preserve valid asynchronous ordering and the existing fatal-spine rejection.
- Return an owned completion ticket from a successful `Spine::submit`. The ticket exposes its existing `SubmissionId` (queue and private value) for callers that need fence tracking. Exactly one result slot follows the accepted submission from queue entry to completion notice. A caller may drop the ticket without waiting or changing execution. The implementation keeps no completed-outcome history. Preserve the successful hot path's enqueue-only contract and include validation and ticket creation in the timed call.

## Completion and failure semantics

- When a successfully signalled private fence reaches its accepted value, publish `Ok(())` if all recordings and queue operations succeeded, or the first recording error in item and list order otherwise. A recording failure is local to that submission. The successful lists and other items still execute in their original order, including title waits and signals and the current ledger operations. Skip all success callbacks in the failed submission. Later valid submissions can still execute. The failure result does not promise that the submission had no side effects.
- Publish the notice before signalling its private fence, as today. A notice alone is insufficient for success. Preserve fence-ordered allocator retirement and per-queue callback order. Publish a due ticket result before invoking its success callbacks on the completion thread. The result guarantees that the private GPU fence passed, while callbacks, retirement and the cached `Spine::completed()` snapshot can still be pending. Callback panic handling stays local to that callback.
- Expose a consuming wait with an explicit timeout. Distinguish a recorded error, fatal spine or device error, abandoned producer or shutdown, and a caller timeout. An already published result wins. When an outstanding submission cannot complete because the spine is failing or stopping, the wait returns the recorded fatal cause when available or the typed abandonment result. Never manufacture success from a channel disconnect, dropped producer, device-removed sentinel, timeout or failed queue signal. A timeout returns control and leaves submitted work running. A consumer waiting on a ticket never holds a submit, completion or retirement lock.
- Keep the existing spine-wide handling for fatal queue or device errors. Preserve conservative retirement when the GPU's state is unknown. Add no general cancellation of work, automatic retry, or new shutdown guarantee.

## G1 measurement

The G1 workload times only the `Spine::submit` call and checks every accepted submission's terminal outcome outside that interval. Collect tickets by existing batch, with bounded waits using one deadline per batch. Return a typed error for an enqueue or completion failure, timeout, or unfinished run. On a successful run publish percentiles for precisely the requested number of accepted and successful copies. The caller-facing gate and measurement wrapper must propagate an error instead of returning ordinary percentiles for a failed run.

Track the last accepted private fence value on each queue for the workload's copy buffers. If the workload exits early, transfer those buffers to the existing spine retirement path before returning the error. Gates and timeouts must never free resources that an accepted GPU copy may still use. Preserve the spine's conservative device-removal behavior. The batch deadline bounds the workload's completion waits. The enclosing spine's existing shutdown and drain policy remains a separate operation.

Keep the existing 4 KiB copy, three-queue rotation, 500-submission batch, percentile method and existing performance threshold. Record WARP correctness and any timing evidence under its actual adapter and Windows build. Do not claim the Phase 2 or AMD hardware gate from a synthetic WARP run. [G1 workload contract](2026-11-27-emax-gpu-g1-memory-submission-design.md)

## Verification and delivery

- Use synthetic WARP tests to reject a mismatch within a nested list group without waiting on deliberately blocked recording. Verify no assigned value, no title fence side effects and no success callback for the rejected enqueue, then exercise a valid next submission. Include the failed-recording-handle case so its kind never becomes unknown.
- Prove that a good submission has no success result before its private fence and does complete afterward. Verify a mixed submission returns the first recording error, still executes a distinguishable valid list and its title signal, skips success callbacks, and preserves allocator lifetime. Exercise an explicit error and a recording panic. Verify later submissions and a dropped completion ticket still allow progress.
- Exercise a pending ticket through synthetic device removal, producer loss and timeout. Assert those situations never resolve to successful work. Keep deterministic tests synchronized with barriers or synthetic fences. Use existing test timeouts to bound fixture waits.
- Inject one recording failure into the normal latency workload path and verify the gate receives an error, with no successful report. Add a partial-batch failure or timeout case in which another accepted copy still has work in flight. Verify its buffers enter fence-ordered retirement and remain live until their last use. Run a success case and preserve existing queue ordering and wake regression tests.
- Run the repository's Windows verification gate and branch-review checks. Keep production changes in the submission code and its direct workload caller. Update tests that use submission IDs, including any existing window tests that need only the new ID accessor. Run this slice in its dedicated branch and worktree based on the committed S3 pin change. A3 and A5 retain their separate checkout.

The builder may choose the one-shot primitive, specific file split, and fixture mechanics. The implementation plan owns the exact public names and test commands. The OpenCode prompt specifies the G1 worktree, model routing for task and branch reviews, and the separate Codex review.
