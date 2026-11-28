# OpenCode prompt for Phase 2 G1 submission outcomes

Copy the block below into OpenCode.

```text
Act as the OpenCode coordinator for emax. Implement the approved Phase 2 G1 submission outcomes and queue-validation slice in its dedicated Git worktree.

Worktree: C:\Users\dagda\.codex\worktrees\g1-submission-outcomes\emax
Branch: codex/phase2-g1-submission-outcomes
Base: 8afcbcf (the committed S3 pin change)

Use this worktree and branch for all G1 edits, commands, verification and commits. Confirm the checkout root, branch and base ancestry before editing. Leave the original checkout and codex/phase1-loader-hardening-a5 branch to A3/A5. Do not create another branch or worktree.

Read .claude/CLAUDE.md, .opencode/workflow.md if present, the applicable path-scoped rules, and both G1 documents:

- docs/superpowers/specs/2026-11-28-phase2-g1-submission-outcomes-design.md
- docs/superpowers/plans/2026-11-28-phase2-g1-submission-outcomes.md

Follow Superpowers subagent-driven development. Use this model routing for the run:

- Every implementation worker uses OpenCode Go DeepSeek V4.1 Flash at max effort (opencode-go/deepseek-v4.1-flash#max).
- After each worker finishes, dispatch a fresh reviewer using the same model and effort. Give it the task, acceptance criteria, exact diff and verification output. Review spec compliance first, then code quality. Send findings back to the worker and re-review fixes before accepting the task.
- After all tasks and gates are complete, dispatch a fresh whole-branch reviewer in OpenCode using the same DeepSeek model and effort. Review the G1 branch against 8afcbcf. Resolve G1 blocking findings, rerun affected checks, and re-review the exact final HEAD.
- Stop after the OpenCode branch review and handoff. I will run a separate branch review in Codex using GPT-6.2 Sol at high effort. Do not run that review in OpenCode, push, open a PR, or merge into the A5 branch.

Assign explicit file ownership in the G1 worktree. Execute queue validation first, then completion tickets and caller migration, then latency workload integration. Prepare latency fixtures and assertions in parallel once the interfaces and file ownership are clear. Sequence changes to shared files within G1. Workers must not stage or commit. The coordinator stages only reviewed task paths and commits on the G1 branch. Keep all A3 and A5 work in its existing checkout.

Reject wrong-kind recorded lists before assigning a private fence value. Keep submit nonblocking. Report terminal results through the completion path and preserve mixed-submission partial execution and fence order. A failed sample must invalidate the latency result. Keep in-flight workload buffers alive through retirement on early exit. G1 window lifetime, ownership-ledger timing, ADR 0006, G2, watchdog, and general shutdown changes remain outside this slice.

Run the plan's test-first steps, the Windows workspace checks, and the filtered synthetic-title suite. Preserve the existing latency threshold. Record actual outputs, adapter and Windows build. Distinguish WARP from AMD hardware evidence. Leave changed snapshots pending for my review. If a check fails at the base or depends on a missing prerequisite, report the exact blocker and continue independent checks.

At handoff, report the G1 worktree path, branch name, exact final HEAD, G1 commit IDs, verification results, latency evidence, DeepSeek branch-review verdict, and remaining blockers. Then stop so I can review that exact HEAD in Codex.
```
