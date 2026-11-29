# OpenCode prompt for A2–G1 title-memory lifetime

Copy the block below into OpenCode after approving the design and plan.

```text
Act as the OpenCode coordinator for emax. Implement the approved A2–G1 title-memory lifetime slice with Superpowers subagent-driven development. Deliver the production kernelx registry, managed window lifetime, enqueue-time ownership metadata, and the synthetic acceptance fixture.

Implementation branch: codex/phase1-a2-g1-memory-lifetime
Base: c1a8598 (merged main containing the G1 submission outcomes and the CI fix)
Use a dedicated Git worktree from this base. If a suitable checkout was already prepared for this branch, reuse it. Record its absolute path and verify the root, branch, clean starting state and base before implementation. Keep the A3/A5 checkout, the original G1 implementation checkout, and the G1 evidence branch separate.

Read .claude/CLAUDE.md, .opencode/workflow.md if present, applicable path-scoped rules, and these approved documents:

- docs/superpowers/specs/2026-11-29-phase1-a2-g1-memory-lifetime-design.md
- docs/superpowers/plans/2026-11-29-phase1-a2-g1-memory-lifetime.md
- docs/superpowers/plans/2026-11-29-phase1-a2-g1-memory-lifetime-opencode-prompt.md

The documents were prepared in C:\Users\dagda\.codex\worktrees\g1-memory-evidence\emax. If the implementation worktree does not have them yet, transfer those three files from that checkout and commit only those files before dispatching implementation. The measurement commit and the proposed ADR are separate work. Use the same reviewed copy of the documents for every task and the final review.

Use this model routing:

- Each implementation worker and each fresh task reviewer uses OpenCode Go DeepSeek V4.1 Flash at max effort (opencode-go/deepseek-v4.1-flash#max). Review the spec and task acceptance criteria first, then code quality. Provide exact diffs and command output and re-review each fix before accepting a task.
- After the integrated Windows gate, use a fresh read-only whole-branch reviewer with the same DeepSeek model and effort. Review the full c1a8598..HEAD diff, including interactions among the registry, recorder, submitter and teardown. Resolve blocking findings and re-review the exact final candidate.
- Stop after the OpenCode review and handoff. A separate Codex review uses GPT-6.2 Sol at high effort on that exact candidate. Keep the branch local until the owner directs integration.

Assign explicit file ownership. The registry and managed window tasks can proceed independently after their interfaces are fixed. Land the managed window task before the ledger task edits the spine. The acceptance worker may draft fixtures after the shared interfaces are fixed. Apply test-first steps and do not let workers stage or commit. The coordinator commits reviewed task paths only.

Protect only supported whole private title allocations. Verify that pin admission and native mutation cannot race across the registry boundary. Exercise the real imported wrappers and loader binding. A window reference covers queued recording, already-admitted work racing close, valid lists in mixed failures, and GPU retirement. Queue operations must start after allocator ownership has entered retirement. Expose all accepted ledger metadata before work executes and roll back a failed enqueue without exposing phantom state. Keep the submit fast path for batches with no ledger items. Leave section views, general wait policy, wider A2 emulation, real-title launch, G2 and ADR 0006 outside this slice.

Run the plan's full Windows gate, synthetic-title suite, and targeted WARP and AMD tests. The p99 limit remains 50 µs. Use fixture fences and bounded checks to prove ordering. Avoid destructive heap probes and actual title data. Record command output, adapter, OS build, p50/p99/max and test counts. Keep snapshots pending for owner review. If a prerequisite blocks a check, record the exact blocker and continue independent checks.

At handoff, report the worktree, branch, base, exact final HEAD, commit list, full and follow-up diffs, gate logs, fixture evidence, review verdict, and any blockers. Highlight registry mutation atomicity, recording admission versus close, unwind/fatal retirement, and ledger rollback for the Codex pass.
```
