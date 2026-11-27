# opencode prompt — `emax-gpu` G1, Opus review fix (completion latency)

Paste everything below the line into an opencode session in this worktree, on branch `claude/agitated-jennings-43520c`.

---

You are the primary opencode session for **emax**. The user's Opus branch review of G1 found one Important bug. Fix only that bug. Don't re-plan or brainstorm, and touch nothing else.

## Read first

1. `.opencode/workflow.md` (roles, done gate, never-list).
2. `crates/emax-gpu/src/submit/spine.rs`, especially `run_complete` and its event arming.
3. `crates/emax-gpu/tests/g1_spine.rs`, for the test helpers (`device()`, `spine()`, `wait_until`).

## The bug

**Where:** `run_complete` arms one completion event per queue for `issued[q] + 1`, the value after the newest notice it has seen.

**What goes wrong:**
- Several submissions on one queue are noticed before they complete.
- Each event registration is one-shot.
- After the first completion wakes the thread, nothing is armed for the values in between.
- Those completions are only seen when the 100 ms `WaitForMultipleObjects` slice times out.

**Measured on WARP:** five Direct submissions, each `[Wait(gate, k), OnComplete]`, released by Copy-queue `Signal(gate, k)` 30 ms apart. Callback lag after release: `[0.1, 30.1, 0.0, 30.3, 106.2]` ms and `[0.1, 0.0, 0.0, 0.0, 104.0]` ms.

**Why it matters:** this delays `wait_frames_ahead` (frame pacing), `OnComplete` callbacks and retirement.

## The task (one implementer task, then a reviewer)

1. **Failing test first,** in `tests/g1_spine.rs`: `a_burst_tail_completes_without_waiting_for_the_slice`.
   - Submit five Direct submissions `[Item::Wait(gate.clone(), k), Item::OnComplete(record (k, Instant::now()))]` for k = 1..=5.
   - Sleep 300 ms.
   - Then, for k = 1..=5: submit `Item::Signal(gate.clone(), k)` on Copy, note the release `Instant`, and sleep 30 ms.
   - After a further 400 ms, assert every callback ran, and ran within **20 ms** of its release.
   - Print the five lags with `eprintln!` (test helper output is allowed).
   - Run it with `cargo nextest run -p emax-gpu -E 'binary(g1_spine)'` and see it fail on the last lag (about 100 ms).
2. **Fix in `run_complete`:**
   - Arm each queue's event for the **next value not yet completed**: `completed[q] + 1`, whenever `completed[q] < issued[q]`.
   - Re-arm on every wake where that target differs from the last armed target.
   - Keep the existing rules: event handles stay valid (they are already leaked at exit), the 100 ms slice stays as a fallback, and the submit path is unchanged.
   - Update the comment above the arming loop to state the new rule.
   - No `unsafe` beyond the existing `SetEventOnCompletion` call. Keep its `// SAFETY:` comment accurate.
3. **Run the full done gate** from `.opencode/workflow.md`:
   - All of it must pass, including `g1_gate` (submit p99 < 50 µs) and every existing `g1_spine` test.
   - If Git Bash's `/usr/bin/link` shadows MSVC `link.exe` ("link: missing operand"), run cargo from PowerShell. That is an environment problem, not a code one.
4. **Commit:** `fix: arm completion events for the next unfinished value`, ending with `Co-Authored-By: DeepSeek <noreply@deepseek.com>`. Don't push.

Then launch a fresh `reviewer` with this file and the commit. On APPROVE with a green gate, stop.

## Out of scope (don't change)

These are review follow-ups, recorded for later:
- `OnComplete` callbacks at shutdown;
- skipped callbacks on a failed recording;
- `TitleVa`/`GpuVa` newtypes.

## Report

- the commit
- the new test's printed lags before and after the fix
- the done-gate output tails
- the review rounds
