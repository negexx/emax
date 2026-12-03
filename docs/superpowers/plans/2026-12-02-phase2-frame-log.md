# Phase 2 frame log and GPU timers — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Write one JSON Lines record per frame, with per-queue GPU busy/span times from timestamp queries, CPU submit and wait-ahead times, and declared copy bytes, without breaking the 50 µs submit p99 gate.

**Architecture:** `emax-diag` gains a GPU-free `frame_log` module: the record types and a bounded writer thread. `emax-gpu`'s spine brackets each `Lists` item's `ExecuteCommandLists` call with pre-recorded timestamp lists on the submit thread. The completion thread reads a persistently mapped readback buffer once the fence passes, assembles records in frame order and sends them to the sink. The title thread only counts and, in `end_frame`, sends one message.

**Tech Stack:** Rust 2024, the `windows` crate (D3D12 query heaps, `ResolveQueryData`, `GetTimestampFrequency`, `D3D12_FEATURE_DATA_D3D12_OPTIONS3`), `serde`, `serde_json`, `insta`, `cargo-nextest`, and WARP.

**Spec:** `docs/superpowers/specs/2026-12-02-phase2-frame-log-design.md`. Read it in full before task 1. The schema, the counting rules, the error-record rule and the shutdown order are all pinned there.

## Global Constraints

- Baseline is `origin/main` at `ddc7d8a`.
- Files are limited to:
  - `crates/emax-diag/**`
  - `crates/emax-gpu/src/submit/**`
  - `crates/emax-gpu/src/synthetic_replay.rs` and `crates/emax-gpu/examples/synthetic_replay.rs`
  - `crates/emax-gpu/src/presentation.rs` (`submit_clear` only)
  - `crates/emax-gpu/src/{lib.rs,error.rs}`
  - `crates/emax-gpu/src/probe/start_failure.rs`, only for the one `GpuError::TimerSetup { .. } => "timers"` match arm (amended 2026-12-03)
  - the new `crates/emax-gpu/tests/frame_log.rs`
  - `g1_spine.rs` and `g1_windows.rs`, only for `..SpineConfig::default()`
  - `g1_gate.rs`, only to add one test
  - both crates' `Cargo.toml` and `Cargo.lock`
  - the spec and this plan
- `crates/emax-gpu/src/memory/**` and `ownership.rs` are read-only. Never touch `emax-launcher`, `emax-core`, `xtask`, `docs/runbooks`, `tools` or `emax-shader*`.
- Allowed dependencies:
  - `serde` and `serde_json` in `emax-diag`, plus `insta` as its dev-dependency (all are workspace dependencies);
  - an `emax-gpu → emax-diag` path dependency.

  Each one is justified in its commit message. No others.
- No `EMAX_*` switch. Logging is on only when `SpineConfig.frame_log` is `Some`.
- Every new `unsafe` block has a `// SAFETY:` comment, covering mapped-readback lifetime against its buffer, and fence completion before any read.
- Errors use typed `GpuError` / `DiagError` variants. Logging must never panic a GPU thread, hang the spine or remove the device.
- Before writing any D3D12 query code, fetch docs with `npx ctx7@latest` for:
  - `ID3D12GraphicsCommandList::ResolveQueryData`;
  - `D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP`;
  - `ID3D12CommandQueue::GetTimestampFrequency`.
- Never run `cargo xtask probe --stress`, the file-mapping probes, or `--run-ignored all` (ADR 0003).
- Never accept `insta` snapshots. Leave `.snap.new` files for the owner.
- Run gates that link from PowerShell, not Git Bash (Git Bash's `link` shadows MSVC's).
- Use conventional commits.

## Review Focus

1. **Spine dropped with frames still in flight.** The file must still be complete and flushed once `Spine` drops, with only finished frames in it and no hang. Pinned in task 6.
2. **`end_frame` called with no submissions since the last frame.** It must write a record with zero counts, not `null` and not skipped. Pinned in task 3.
3. **A `Lists` item whose recordings all failed.** It adds to `cpu.submits` but to no queue's `submissions`, and consumes no timer slot. Pinned in task 4.
4. **A full writer channel during a long stall.** Records are dropped and counted in the next written record's `dropped_records`, and no GPU thread blocks. Pinned in task 2.
5. **Device removed mid-frame.** Exactly one record with `"device_removed"`, for the oldest ended frame not yet written, and nothing after it. Pinned in task 6.

---

### Task 1: Baseline p99 and record types

**Files:**
- Create: `crates/emax-diag/src/frame_log.rs` (module root), `crates/emax-diag/src/frame_log/record.rs`
- Modify: `crates/emax-diag/src/lib.rs`, `crates/emax-diag/Cargo.toml`

**Interfaces:**
- Produces, re-exported from `emax_diag::frame_log`:
  - `pub const SCHEMA_VERSION: u32 = 1;`
  - `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] pub struct FrameRecord { pub schema: u32, pub frame: u64, pub cpu: CpuTotals, pub queues: QueueSet, pub copy_bytes: u64, pub dropped_records: u64, pub error: Option<FrameError> }`
  - `pub struct CpuTotals { pub submit_ns: u64, pub submits: u64, pub wait_ahead_ns: u64 }`
  - `pub struct QueueSet { pub direct: QueueTotals, pub compute: QueueTotals, pub copy: QueueTotals }`
  - `pub struct QueueTotals { pub submissions: u64, pub timed: u64, pub untimed: u64, pub busy_ns: Option<u64>, pub span_ns: Option<u64> }`
  - `#[serde(rename_all = "snake_case")] pub enum FrameError { DeviceRemoved, SpineFailed }`

- [ ] **Step 1: Baseline.** Before any code change, run this from PowerShell three times:

  `cargo nextest run -p emax-gpu --test g1_gate g1_submit_p99_under_50us --no-capture`

  Record p50, p99 and max for each run in the task report. They go in the hand-back.
- [ ] **Step 2: Write the failing test.** `record_serializes_to_the_documented_shape` serializes the spec's sample record (frame 3; `cpu` 41200/5/0; direct 4/4/0/182000/240500; compute zeros with `Some(0)`; copy 2/0/2/`None`/`None`; `copy_bytes` 262144; `dropped_records` 0; `error` `None`) and checks it with `insta::assert_snapshot!` on the `serde_json::to_string` output. Also add `record_round_trips_through_json`.
- [ ] **Step 3:** Run `cargo nextest run -p emax-diag frame_log`. Expected: FAIL (missing types).
- [ ] **Step 4: Implement** the types, and add `serde` (derive), `serde_json` and the `insta` dev-dependency.
- [ ] **Step 5:** Run it again. The round-trip test passes, and the snapshot is left pending as `.snap.new` for the owner. Compare its content with the spec's sample by eye: same keys, same order, `null`s.
- [ ] **Step 6:** Commit: `feat: add frame log record types to emax-diag`. The body justifies `serde`/`serde_json`/`insta`: already workspace deps, needed for the JSON Lines schema.

### Task 2: Bounded writer

**Files:**
- Create: `crates/emax-diag/src/frame_log/writer.rs`
- Modify: `crates/emax-diag/src/error.rs`

**Interfaces:**
- Produces:
  - `pub struct FrameLog;` with `pub fn create(path: &Path, capacity: usize) -> Result<FrameLogSink, DiagError>`. It creates or truncates the file and spawns the writer thread `emax-frame-log`.
  - `pub struct FrameLogSink`, not `Clone`, `Send`, with:
    - `pub fn send(&self, record: FrameRecord)`: it never blocks. When the channel is full it increments an internal dropped counter. The **writer** sets `dropped_records` on the next record it writes to the number dropped since the last written record, then resets it (the design's semantics; amended 2026-12-03, as Task 2 implemented).
    - `Drop`: closes the channel, joins the writer thread and flushes the file.
  - `DiagError::FrameLogIo { reason: String }`, returned only from `create`. Write errors after creation are logged once through `tracing::warn!`, and the writer stops writing.

- [ ] **Step 1: Write failing tests:**
  - `writes_one_json_object_per_line` (3 records, read back after drop, 3 lines that parse in order);
  - `a_full_channel_drops_and_counts` (capacity 1, the writer paused by a test-only gate, 5 sends, then the next written record has `dropped_records == n_dropped`);
  - `create_on_a_missing_directory_is_an_io_error`;
  - `a_write_error_stops_logging_without_panicking` (a test-only writer that fails on the second write; the sink drops cleanly).
- [ ] **Step 2:** Run `cargo nextest run -p emax-diag frame_log`. Expected: FAIL.
- [ ] **Step 3: Implement** with `std::sync::mpsc::sync_channel(capacity)` and `try_send`, plus a `BufWriter`. The pause and failure hooks are `#[cfg(test)]` only. Document the default capacity the spine uses (suggested: 256).
- [ ] **Step 4:** Run it. Expected: PASS.
- [ ] **Step 5:** Commit: `feat: add the bounded frame log writer`.

### Task 3: Spine config, CopyBytes, CPU totals and frame assembly

**Files:**
- Modify: `crates/emax-gpu/Cargo.toml` (add the `emax-diag` path dependency)
- Modify: `crates/emax-gpu/src/submit/{mod.rs,spine.rs,completion.rs}`
- Create: `crates/emax-gpu/src/submit/frame_log.rs` (the spine side: CPU counters, the pending-frame queue, record assembly)
- Modify: `crates/emax-gpu/tests/g1_spine.rs` (~line 2336) and `crates/emax-gpu/tests/g1_windows.rs` (~line 1924), each a one-line `..SpineConfig::default()` edit only (amended 2026-12-03)
- Create: `crates/emax-gpu/tests/frame_log.rs`

**Interfaces:**
- Consumes: `FrameLogSink`, `FrameRecord` and friends.
- Produces:
  - `SpineConfig { record_workers, frame_log: Option<FrameLogSink>, timer_slots: usize }`, with `#[derive(Debug)]` only (no `Copy`/`PartialEq`/`Eq`). `Default` gives `frame_log: None` and `timer_slots: DEFAULT_TIMER_SLOTS`.
  - `pub const DEFAULT_TIMER_SLOTS: usize = 64;`, with a doc comment giving the reason: frames ahead × batches per frame, with headroom. `timer_slots` is documented as a tuning and test knob.
  - `Item::CopyBytes(u64)`: no GPU effect; its value is added to the submission's frame.
  - `end_frame` swaps the CPU atomics to zero, then sends one `FrameEnded { frame, values, cpu }` message to the completion thread, and nothing else.
  - The completion thread keeps the ordered pending queue and sends a finished `FrameRecord` once every queue's completed value reaches the frame's values. In this task every queue that ran work reports `busy_ns`/`span_ns` = `None` with every batch counted `untimed`. A queue that ran nothing reports `Some(0)`.
  - With `frame_log: None`, no counters are touched beyond a branch, and no message is sent.

- [ ] **Step 1: Write failing tests** in `tests/frame_log.rs`, on WARP through `create_device(TestAdapter::from_env())` as the other `g1_*` tests do:
  - `three_end_frames_give_three_records_in_order`;
  - `an_empty_frame_has_zero_counts` (Review Focus 2);
  - `cpu_submits_counts_submit_calls_and_queue_submissions_count_batches` (a Signal-only submission adds to `cpu.submits` only);
  - `copy_bytes_sums_declared_items`;
  - `wait_ahead_time_is_attributed_to_the_next_ended_frame`;
  - `no_frame_log_creates_no_query_heaps` (through a `#[doc(hidden)]` spine introspection method `timer_heaps(&self) -> usize`, which returns 0 here).
- [ ] **Step 2:** Run `cargo nextest run -p emax-gpu --test frame_log`. Expected: FAIL.
- [ ] **Step 3: Implement.** Add `..SpineConfig::default()` wherever a struct literal broke. `Progress` and `frames.rs` stay unchanged.
- [ ] **Step 4:** Run `cargo nextest run -p emax-gpu`. Expected: PASS, every existing `g1_*` included.
- [ ] **Step 5:** Commit: `feat: assemble per-frame records on the spine's completion thread`. The body justifies the `emax-gpu → emax-diag` path dependency: the spine fills the shared record type.

### Task 4: Timestamp brackets on direct and compute queues

**Files:**
- Create: `crates/emax-gpu/src/submit/timers.rs`
- Modify: `crates/emax-gpu/src/submit/{spine.rs,completion.rs,queues.rs,frame_log.rs}`, `crates/emax-gpu/src/error.rs`
- Modify: `crates/emax-gpu/src/probe/start_failure.rs`, only for the one `GpuError::TimerSetup { .. } => "timers"` match arm (amended 2026-12-03)

**Interfaces:**
- Produces: `pub(crate) struct QueueTimers`, one per queue when logging is on, holding:
  - the query heap (`2 × timer_slots` queries);
  - the readback buffer, mapped once and kept mapped;
  - the frequency from `GetTimestampFrequency`, read once;
  - one begin and one end list per slot (recorded once and closed; the end list also resolves its two queries into readback slot `s`);
  - a lock-free free-slot ring.

  The submit thread takes a slot per `Lists` item that reaches `ExecuteCommandLists`, executes `[begin, …lists, end]` in the same single call, and records `(fence value, slot)`. With no free slot, the batch runs untimed. It never waits.

  `GpuError::TimerSetup { .. }` covers heap or readback creation failure at `Spine::new`.

- [ ] **Step 1: Write failing tests:**
  - `direct_queue_batches_are_timed` (`timed ≥ 1`, `busy_ns > 0`, `span_ns ≥ busy_ns` for a single batch);
  - `a_lists_item_whose_recordings_all_failed_takes_no_slot` (Review Focus 3);
  - `exhausted_slots_count_untimed_without_blocking` (`timer_slots: 1`, several batches before the fence passes; `untimed ≥ 1`; the test finishes within its timeout);
  - `submissions_equal_timed_plus_untimed` (asserted on every record in every test from here on, through a shared helper).
- [ ] **Step 2:** Run `cargo nextest run -p emax-gpu --test frame_log`. Expected: the new tests FAIL.
- [ ] **Step 3: Implement.** Each `unsafe` block gets a `// SAFETY:` comment. The readback pointer stays valid because the buffer is owned by `QueueTimers`, which outlives the completion thread. A slot is read only after the queue's fence has reached that batch's value.
- [ ] **Step 4:** Run `cargo nextest run -p emax-gpu`. Expected: PASS.
- [ ] **Step 5:** Commit: `feat: time direct and compute batches with timestamp brackets`.

### Task 5: Copy queue timing and its unsupported path

**Files:**
- Modify: `crates/emax-gpu/src/submit/{timers.rs,queues.rs}`

**Interfaces:**
- Produces: copy-queue timers exist only when `D3D12_FEATURE_DATA_D3D12_OPTIONS3.CopyQueueTimestampQueriesSupported` is set (check the exact field name in the `windows` crate) **and** `GetTimestampFrequency` on the copy queue succeeds; it returns `E_FAIL` on an unsupported copy queue, which means unsupported, not an error. ctx7 (2026-12-03) confirms a copy list may call `ResolveQueryData` on a `COPY_QUEUE_TIMESTAMP` heap, with the destination buffer in `COPY_DEST` (the readback heap's resting state). Without support, every copy batch counts `untimed`, and `busy_ns`/`span_ns` are `None` when the copy queue ran work.

  A `#[doc(hidden)] pub fn copy_timestamps_supported(&self) -> bool` on `Spine` lets the test check against the adapter.

- [ ] **Step 1: Write the failing test.** `copy_queue_reports_numbers_or_null_matching_support` branches on `copy_timestamps_supported()`. With support, `timed ≥ 1` and `busy_ns > 0`. Without it, `timed == 0`, `untimed ≥ 1` and both durations are `None`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-gpu --test frame_log copy_queue`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4:** Run `cargo nextest run -p emax-gpu`. Expected: PASS. Note in the report which path WARP took.
- [ ] **Step 5:** Commit: `feat: time copy-queue batches where the adapter supports it`.

### Task 6: Failure and shutdown

**Files:**
- Modify: `crates/emax-gpu/src/submit/{spine.rs,completion.rs,frame_log.rs}`

**Interfaces:**
- On device removal or spine failure, the completion thread sends exactly one record with `error: Some(DeviceRemoved | SpineFailed)`.

  The record belongs to the oldest ended frame whose record has not been written yet (it may already be complete; see the spec). If there is none, it belongs to the open frame, numbered as the next `end_frame` would have returned. It carries whatever totals were complete.

  After that record, nothing more is sent.

- The `Spine::drop` order is:
  1. joining the submit thread;
  2. stopping the completion loop, so work that finishes during the drain is seen only by the final pass;
  3. the existing queue drain;
  4. signalling the completion thread's final pass (finish every complete frame and send it, or write the one error record after a failure or a removal that surfaced late);
  5. joining the completion thread;
  6. dropping the sink, which joins the writer and flushes the file.

  Unfinished frames and work submitted after the last `end_frame` are not written. Their count goes to `tracing::info!`.

- [ ] **Step 0: Strengthen two Task 3 tests (reviewer follow-up, 2026-12-03).** In the CPU-counts test, assert `submit_ns > 0` for a frame with at least one submit. In the wait-ahead test, assert the second, post-work empty frame has zero counts on every queue and `cpu.submits == 0`. Run `cargo nextest run -p emax-gpu --test frame_log`; expected PASS.
- [ ] **Step 1: Write failing tests:**
  - `device_removed_writes_one_final_error_record` (`inject_device_removed` after two ended frames and one open; the last line has `"error":"device_removed"`, and there is exactly one error line);
  - `dropping_the_spine_with_frames_in_flight_flushes_a_complete_file` (Review Focus 1; read the file only after the drop);
  - `no_record_after_the_error_record`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-gpu --test frame_log`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4:** Run `cargo nextest run -p emax-gpu`. Expected: PASS, with no hang (nextest's slow-timeout catches one).
- [ ] **Step 5:** Commit: `feat: write the frame log's error record and flush it on spine drop`.

### Task 7: Synthetic replay over N frames

**Files:**
- Modify: `crates/emax-gpu/src/synthetic_replay.rs`, `crates/emax-gpu/examples/synthetic_replay.rs`, `crates/emax-gpu/src/presentation.rs` (`submit_clear` only), `crates/emax-gpu/src/lib.rs`

**Interfaces:**
- Produces:
  - `pub struct ReplayOptions { pub frames: u32, pub frame_log: Option<FrameLogSink> }`, with `Default` giving `frames: 1, frame_log: None`.
  - `pub fn run_synthetic_replay_with(path: &Path, adapter: TestAdapter, options: ReplayOptions) -> Result<ReplayOutput, ReplayError>`, which uses one device and one spine, clears the fixture `frames` times with a readback each frame, and calls `end_frame` after each.
  - `run_synthetic_replay` stays as a wrapper with `ReplayOptions::default()`, so existing callers and tests are unchanged.
  - Both are re-exported under the `synthetic-replay` feature.
  - `submit_clear` adds `Item::CopyBytes(readback_bytes)` when it has a readback.
  - The example gains an optional `--frames N --frame-log <path>`.

- [ ] **Step 1: Write the failing test,** in `tests/frame_log.rs`, behind `#[cfg(feature = "synthetic-replay")]`: `synthetic_replay_over_three_frames_logs_three_records`. It asserts:
  - exactly 3 lines, with frames in increasing order;
  - each direct queue has `timed ≥ 1` and `busy_ns > 0`;
  - `copy_bytes` equals the device's `GetCopyableFootprints` total for the readback, which is 268 bytes for the 3×2 RGBA8 fixture (a 256-byte first row plus the last row's 12 used bytes), not the row pitch rounded up to a whole number of rows;
  - the copy queue ran nothing (`submissions` and `timed` are 0): the replay records its readback copy on the direct queue, so this test does not exercise copy-queue support; task 5's tests cover that.
- [ ] **Step 2:** Run `cargo nextest run -p emax-gpu --features synthetic-replay --test frame_log`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4:** Run `cargo nextest run -p emax-gpu --features synthetic-replay`. Expected: PASS, with the existing replay tests unchanged.
- [ ] **Step 5:** Commit: `feat: let the synthetic replay produce a multi-frame log`.

### Task 8: Latency gate with logging on

**Files:**
- Modify: `crates/emax-gpu/tests/g1_gate.rs` (add one test only)

- [ ] **Step 1:** Add `g1_submit_p99_under_50us_with_frame_log`: the same workload and assertion as `g1_submit_p99_under_50us`, with `SpineConfig { frame_log: Some(FrameLog::create(tmp, 256)?), ..SpineConfig::default() }`, writing to a temp file.
- [ ] **Step 2:** From PowerShell, run both gate tests three times each with `--no-capture`. Expected: both pass every run. Record p50, p99 and max for each run next to the task 1 baseline.
- [ ] **Step 3:** If p99 with logging is above 50 µs, or more than 10 µs above the baseline, use superpowers:systematic-debugging and look for title-thread work beyond counting and the one send. Do not loosen the gate.
- [ ] **Step 4:** Commit: `test: hold the G1 submit p99 gate with the frame log on`. The before and after numbers go in the body.

### Done gate (after task 8, from PowerShell)

```
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo nextest run -p emax-gpu --features synthetic-replay
```

Every command must pass, apart from the frame-log schema snapshot, which stays pending for the owner. Record pass and skip counts for the hand-back.
