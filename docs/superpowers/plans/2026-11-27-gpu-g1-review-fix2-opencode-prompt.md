# opencode prompt — `emax-gpu` G1, Opus review fix 2 (missed wake after an idle gap)

Paste everything below the line into an opencode session in this worktree, on branch `claude/agitated-jennings-43520c`.

---

You are the primary opencode session for **emax**. The user's Opus re-check of G1 at `7b91d2f` found one remaining bug. Your last reviewer recorded it as a Minor ("a notice still in flight when the fence passes issued + 1 can miss one wake"), but it is measurable. Fix only that bug. Don't re-plan, and touch nothing else.

## Read first

1. `.opencode/workflow.md` (roles, done gate, never-list).
2. `crates/emax-gpu/src/submit/spine.rs`: `execute` (steps 5 and 6, and the `notices.send`) and `run_complete`.

## The bug

**The sequence, on an idle queue (`completed == issued == n`, event armed for n + 1):**
1. A new submission n + 1 executes, and the submit thread enqueues its queue-fence `Signal(n + 1)`.
2. Only after that does it send the `Notice` for n + 1.
3. On a fast or idle GPU the fence passes n + 1 first. The completion thread wakes and drains the notice channel before the notice is in it.
4. It then sees `completed = n + 1 > issued = n` and arms nothing new (the target `issued + 1 = n + 1` equals `armed`).
5. It sleeps the full 100 ms slice, and the callback for n + 1 runs about 100 ms late.

**Measured on WARP at `7b91d2f`:** 200 single empty submissions, 20 ms apart. p50 0.04 ms, but 2 of 200 took **102.9 and 107.6 ms**. Bursts are fixed: 100 tail completions, max 0.13 ms.

## The task (one implementer task, then a reviewer)

1. **Failing test first,** in `tests/g1_spine.rs`: `an_idle_submission_never_waits_for_the_slice`.
   - Repeat 300 times: sleep 5 ms, submit one Direct submission `[Item::OnComplete(record Instant::now())]`, and wait until it ran.
   - Assert **every** submit-to-callback time is under **20 ms**.
   - Print p50, p99 and max with `eprintln!`.
   - Run it with `cargo nextest run -p emax-gpu -E 'binary(g1_spine)'`, a few times if needed, and see it fail.
2. **The fix (preferred):** in `execute`, send the `Notice` **before** step 5's `Signal(queues.fence(queue), value)`.
   - The notice is then always in the channel by the time the fence can pass `value`, so the completion thread's drain after a wake always sees it.
   - The notice already carries the recording error; if the step-5 signal itself fails, the spine fails as now (`progress.fail`), so nothing depends on the notice carrying that outcome.
   - Keep step 6 (allocator retirement with `value`) unchanged and after the signal.
   - Update the comments on both sides to state the rule: a notice is sent before its fence value is signalled.
3. **Do not** shorten the 100 ms slice or add polling: the fix must be the ordering.
4. **Run the full done gate** from `.opencode/workflow.md`; all of it must pass, including `g1_gate`, the burst test and every existing `g1_spine` test. If Git Bash's `/usr/bin/link` shadows MSVC `link.exe` ("link: missing operand"), run cargo from PowerShell.
5. **Commit:** `fix: send a submission's notice before signalling its fence value`, ending with `Co-Authored-By: DeepSeek <noreply@deepseek.com>`. Don't push.

Then launch a fresh `reviewer` with this file and the commit. On APPROVE with a green gate, stop.

## Out of scope (don't change)

- `OnComplete` callbacks at shutdown;
- skipped callbacks on a failed recording;
- `TitleVa`/`GpuVa` newtypes.

## Report

- the commit
- the new test's p50, p99 and max before and after the fix
- the done-gate output tails
- the review rounds
