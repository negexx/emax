# Phase 2 frame log and GPU timers

**Date** 2026-12-02
**Status** Approved in design discussion with the owner on 2026-12-02.
**Baseline** `origin/main` at `ddc7d8a`.

## Intent

The roadmap asks for a frame log and GPU timers "from the start of Phase 2". The Phase 2 gate, copy time per frame measured and trending down, can't be measured without them. CLAUDE.md requires perf claims to carry before/after numbers "from the frame log or Tracy". Phase 2 code (the ownership ledger, copy queue, synthetic replay and memory budget baseline) has already merged without any per-frame numbers. This slice adds them.

## Goals

1. **One record per frame:** per-frame totals only, as the owner chose. For each queue that ran work, the record holds:
   - the GPU busy time and the GPU span from first start to last end, from timestamp queries;
   - submission counts, timed and untimed.

   For the frame as a whole it holds:
   - the CPU time spent in `Spine::submit` and the number of calls;
   - the CPU time the title spent in `wait_frames_ahead`;
   - the bytes copied, declared by submitters;
   - the dropped-record count.
2. **GPU timers.** A queue without timestamp support reports `null` busy and span values, never a guess. Today that can only be the copy queue (`CopyQueueTimestampQueriesSupported`).
3. **Output.** Records go to a local file as JSON Lines, one object per line, through a bounded writer that never blocks the GPU threads.
4. **Producer.** The synthetic replay produces a log over N ≥ 3 frames.
5. **Latency.** The title-side `Spine::submit` p99 stays under the G1 gate of 50 µs with logging on, measured against a baseline on the same machine and adapter.

## Non-goals

- Per-submission spans, and Tracy GPU zones.
- CPU/GPU clock correlation. Per-frame totals are durations, so no calibration is needed.
- Wiring the log into `emax-launcher` or a title boot. The boot census is changing the launcher, so that is a follow-up once the census merges.
- An `EMAX_*` switch: logging is enabled by configuration.
- A summarizer tool. `xtask` belongs to the census, so that is a follow-up.
- Real-frame capture, and the CI regression gate on replay pictures.

## Anti-goals

- Any new work on the title's thread inside `Spine::submit` beyond counting, or inside `end_frame` beyond one channel send. Record assembly and the sink send happen on the completion thread only.
- A record that contains a guessed value, a title address, a path or title data.
- A logging failure that removes the device, hangs the spine or panics a GPU thread.

## Approaches considered

| Approach | Decision |
|---|---|
| **Timestamp brackets on the submit thread.** Each `Lists` item's `ExecuteCommandLists` call becomes `[begin(slot), …lists, end(slot)]`, using small command lists recorded once per slot. The completion thread reads the results from a persistently mapped readback buffer once the fence passes. | **Picked by the owner.** No new title-thread work, so the 50 µs gate is protected. Title recordings stay untouched. One `ExecuteCommandLists` call per item, as today. |
| `EndQuery` added into the title's recorded lists by the record workers | Rejected. It changes what title recordings contain, mixes timer state into allocator reuse, and adds work on the record workers. |
| CPU-only timing from fence completion times | Rejected. It measures queue latency, not GPU time, so it can't measure the copy-time gate honestly. |

## Design

### Where the code lives

- **`emax-diag` gets a new `frame_log` module:**
  - the record types: `FrameRecord`, `QueueTotals`, `CpuTotals`;
  - the writer: `FrameLog::create(path, capacity) -> FrameLogSink`, plus a writer thread;
  - the schema version constant.

  It has no GPU code. It gains `serde` and `serde_json`, which are already workspace dependencies. The commit message justifies them.
- **`emax-gpu` takes a new path dependency on `emax-diag`.** Its spine fills in records and hands them to the sink. The commit message justifies the dependency.

### Record schema, version 1

One JSON object per line. Durations are `u64` nanoseconds. Queue keys are always present.

```json
{"schema":1,"frame":3,
 "cpu":{"submit_ns":41200,"submits":5,"wait_ahead_ns":0},
 "queues":{
   "direct":{"submissions":4,"timed":4,"untimed":0,"busy_ns":182000,"span_ns":240500},
   "compute":{"submissions":0,"timed":0,"untimed":0,"busy_ns":0,"span_ns":0},
   "copy":{"submissions":2,"timed":0,"untimed":2,"busy_ns":null,"span_ns":null}},
 "copy_bytes":262144,"dropped_records":0,"error":null}
```

- **What counts.** `cpu.submits` counts `Spine::submit` calls. A queue's `submissions` counts **batches**: `Lists` items that actually reached `ExecuteCommandLists` on that queue. Always `submissions = timed + untimed`. A submission with no `Lists` item (only Signal, Wait or OnComplete), or a `Lists` item whose recordings all failed (so no `ExecuteCommandLists` call happened), adds to `cpu.submits` but to no queue's `submissions`. The two counts are therefore independent.
- **`busy_ns`** is the sum of each timed batch's end minus its begin. **`span_ns`** runs from the first timed begin to the last timed end in the frame. Both are `0` when the queue ran nothing, and `null` when the queue ran work but none of it could be timed: no support, or every slot busy.
- **`untimed`** counts batches that got no slot, because the ring was full or support is missing. The submit thread never waits for a slot.
- **`copy_bytes`** is the sum of a new `Item::CopyBytes(u64)`. Submitters declare it, on any queue. The spine has no other way to know bytes. The synthetic replay declares its readback.
- **`wait_ahead_ns`** is the title-thread time inside `wait_frames_ahead` that is attributed to the frame being ended next.
- **`dropped_records`** is the number of records the writer dropped since the last written record, because its queue was full.
- **`error`** is `null`, or `"device_removed"` / `"spine_failed"` on the last record written after a failure. After a failure, exactly one error record is always written:
  - **Which frame it belongs to:** the oldest ended frame whose record has not been written yet. That frame may already be complete when the final pass has not sent it: its notices cannot be read after a failure (no timer slot is safe), and after a removal every fence reads complete, so the final pass does not flush frames ahead of the error record. If there is none, it belongs to the open frame, and its `frame` is the number the next `end_frame` would have returned.
  - **What it carries:** whatever totals were complete when the failure happened.
  - **Afterwards:** no further records are written.

### Timing mechanics

- **Query heaps and readback.** At spine creation, each queue gets a timestamp query heap: `TIMESTAMP` for direct and compute, `COPY_QUEUE_TIMESTAMP` for copy, and only if `D3D12_OPTIONS3.CopyQueueTimestampQueriesSupported`. Each also gets a readback buffer of `2 × SLOTS` `u64`s, mapped once and kept mapped. `SLOTS` is sized from the frames-ahead limit, and the builder documents the value. 64 is the suggested starting point.
- **Bracket lists.** For each slot there is a begin list (`EndQuery 2s`) and an end list (`EndQuery 2s+1`, then `ResolveQueryData` into readback slot `s`). Both are the queue's own list type, recorded once and closed. The builder confirms with ctx7 that a copy list may resolve `COPY_QUEUE_TIMESTAMP` queries; if it can't, copy timing is reported as unsupported.
- **Slot use.** The submit thread takes a free slot for each `Lists` item and executes `[begin, …lists, end]` in the existing single `ExecuteCommandLists` call. It records `(queue, fence value, slot)` for the completion thread. With no free slot the batch runs untimed.
- **Reading results.** Once the queue's fence passes a batch's value, the completion thread reads its two ticks and converts the difference with `GetTimestampFrequency`, which is read once per queue at creation. It adds the result to the frame that owns that value, then frees the slot.
- **Frame ownership.** A frame owns, per queue, the values after the previous frame's last submitted value, up to its own.
- **Accounting is separate from `frames.rs`.** `Progress` also prunes on the title thread (inside `end_frame` and `wait_ahead`), so record assembly must not hang off pruning. Instead:
  - `Spine::end_frame` sends one message to the completion thread: the frame number, its last submitted `Values`, and the CPU totals snapshot.
  - The completion thread keeps its own ordered queue of pending frame records.
  - A record is finished, in order, once every queue's completed value has reached that frame's values and every timed batch in its range has been read. It is then sent to the sink.
  - `Progress` and `frames.rs` stay unchanged.
- **Shutdown.**
  - `Spine::drop` stops the completion loop before the existing queue drain, then signals the final pass: read completed values, read due timestamps, finish every frame now complete, send it. Work that completes during the drain is therefore written only by the final pass, never by the loop.
  - Frames that are still incomplete, and work submitted after the last `end_frame`, are not written. Their count is logged through `tracing`.
  - The spine owns the `FrameLogSink`. It is not `Clone`. After the completion thread is joined, `Spine::drop` drops the sink, which closes the channel, joins the writer thread and flushes the file.
  - **Once the `Spine` is dropped, the file is complete and flushed.** Tests read it only after that point.
- **CPU timings.** `Spine::submit` measures itself with `Instant` and adds the result to atomics for the open frame. `end_frame` swaps them to zero, puts the snapshot into its message, and sends it. `wait_frames_ahead` adds its elapsed time the same way.

### Configuration

`SpineConfig` gains `frame_log: Option<FrameLogSink>`. It is `None` by default, which means no query heaps, no bracket lists and zero added work.

**Consequences:**
- `SpineConfig` loses its `Copy`, `PartialEq` and `Eq` derives.
- Existing struct-literal uses get `..SpineConfig::default()`. There are exactly two on `origin/main`: `g1_spine.rs` (about line 2336) and `g1_windows.rs` (about line 1924). Each may be edited for exactly that. *(Amended 2026-12-03: `g1_windows.rs` was missing.)*

**The synthetic replay:**
- It produces N frames by clearing the same fixture N times on **one** device and spine, with a readback every frame. Today it builds one spine per fixture.
- The replay takes the sink through a new `ReplayOptions { frames, frame_log }`. Whether the existing `run_synthetic_replay` keeps its signature as a wrapper is the builder's call.
- `submit_clear` in `crates/emax-gpu/src/presentation.rs` may be edited to add `Item::CopyBytes(readback_bytes)` to the submission it already makes. That file belongs to no other running slice.

### Failure handling

- **Device removal or spine failure.** The completion thread writes one final record with `error` set, then stops logging. Logging never turns a failure into a panic or a hang. The record goes through the same bounded, non-blocking sink as every other record, so a stalled writer can drop it; no GPU thread ever blocks for it. An open-frame record carries zero CPU totals: the open frame's counters never left the title thread, so they are not a completed total.
- **Writer I/O errors.** These are logged once through `tracing`, and logging stops. The GPU path is unaffected.

## Tests

- **`frame_log` unit tests** in `emax-diag`:
  - the record serializes to the documented shape, pinned with an `insta` JSON snapshot with fixed sample numbers;
  - the bounded writer drops and counts when full;
  - an I/O error stops logging without panicking.
- **`crates/emax-gpu/tests/frame_log.rs`** on WARP, reading the log back:
  - the synthetic replay over N = 3 frames gives exactly 3 records, in order;
  - each record's direct queue has `timed ≥ 1` and `busy_ns > 0`;
  - `copy_bytes` equals the readback the fixture declared;
  - the copy queue has numbers or is `null` with `untimed` counted, matching the adapter's reported support;
  - with ring exhaustion forced through a small test-only `SLOTS`, batches count as `untimed` and nothing blocks;
  - `inject_device_removed` gives a final record with `"device_removed"`, with no hang;
  - with `frame_log: None`, no heaps are created and existing behavior is unchanged.
- **The `g1_gate` p99** passes with logging on, through a new test `g1_submit_p99_under_50us_with_frame_log`. It goes in `g1_gate.rs`, which may be edited only to add it, and it is the same workload with `frame_log: Some(..)` writing to a temp file.
  - **Baseline:** three runs of the existing `g1_submit_p99_under_50us` on the base commit, before any code change, in the plan's first task.
  - **Report:** the p50, p99 and max of both tests over three runs.
- **Existing tests:** every `g1_*`, `memory_budget`, `warp_smoke` and synthetic replay test stays green.

## Constraints

- **Unsafe code:** every new `unsafe` block carries a `// SAFETY:` comment, covering the mapped readback lifetime against the heap, and fence ordering before reading.
- **Errors:** typed `GpuError` and `DiagError` variants.
- **Dependencies:** `serde` and `serde_json` in `emax-diag`, `insta` as an `emax-diag` dev-dependency (all already workspace dependencies), and the `emax-gpu → emax-diag` path dependency, all justified in their commits. No other dependency.
- **Files** are limited to:
  - `crates/emax-diag/**`
  - `crates/emax-gpu/src/submit/**`
  - `crates/emax-gpu/src/synthetic_replay.rs` and its example
  - `crates/emax-gpu/src/presentation.rs` (`submit_clear` only)
  - `crates/emax-gpu/src/{lib.rs,error.rs}`
  - `crates/emax-gpu/src/probe/start_failure.rs`, only for the one `GpuError::TimerSetup { .. } => "timers"` match arm (amended 2026-12-03)
  - new tests
  - minimal edits to `g1_spine.rs`, `g1_windows.rs` and `g1_gate.rs`, as stated above
  - both crates' `Cargo.toml`, and `Cargo.lock` as a result
  - this spec and its plan
- **Read but don't change:** `crates/emax-gpu/src/memory/**` and `ownership.rs`.
- **Not touched:** the boot census's files (`emax-launcher`, `emax-core`, `xtask`, runbook, `tools`) and C4 stage two's (`emax-shader*`).
- **Safety:** never run `cargo xtask probe --stress`, the file-mapping probes, or `--run-ignored all` (ADR 0003).

## Acceptance

- The done gate is green, plus `cargo nextest run -p emax-gpu --features synthetic-replay`.
- The WARP frame-log tests above pass.
- The schema snapshot is pending for the owner.
- The p99 is under 50 µs with logging on, with the before and after numbers recorded in the hand-back.

## Left to the builder

- `SLOTS`, with a documented reason.
- The writer thread's channel capacity.
- Internal type names.
- Whether `run_synthetic_replay` keeps its signature.

## Open risks

- **WARP support.** WARP may not support copy-queue timestamps, so CI would only see the `null` path for copy. The AMD runner sees real values.
- **Mixed copies.** Copy bytes on the direct queue and the copy queue are summed, but copy *time* is only measured on the copy queue. Copies recorded inside direct-queue lists count in the direct queue's busy time. Phase 2's gate wording may need to name which number it uses. This is a decision for whoever closes the Phase 2 gate.
