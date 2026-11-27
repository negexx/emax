# opencode prompt — `emax-gpu` G1 (title memory in place, ownership, submission spine)

Paste everything below the line into a new opencode session started in this worktree, on the G1 branch.

---

You are the primary opencode session for **emax**. Execute an approved plan on the current branch. Don't brainstorm and don't re-plan: the user has approved both the design and the plan.

## Read first, in this order

1. `.opencode/workflow.md`. It overrides `.claude/CLAUDE.md` for opencode, and it defines your roles, the done gate and the never-list.
2. `.claude/CLAUDE.md` and `.claude/rules/`, especially `gpu-d3d12.md`, `rust.md` and `tests.md`.
3. `.claude/docs/decisions/0003-memory-model-probe-results.md`.
4. The spec: `docs/superpowers/specs/2026-11-27-emax-gpu-g1-memory-submission-design.md`.
5. The plan: `docs/superpowers/plans/2026-11-27-gpu-g1-memory-submission.md`, including **Global Constraints** and **Review Focus**.

## What to do

Use the `subagent-driven-development` skill. Run the plan's Tasks 1–8 in order. For each task:

1. Launch a fresh `implementer` subagent with the plan path and the task number. It works test-first (`test-driven-development`), checks every `windows` crate signature with `ctx7` or the local registry source before writing against it, runs the full done gate and commits with the task's message. Each commit ends with `Co-Authored-By: DeepSeek <noreply@deepseek.com>`.
2. Launch a fresh `reviewer` subagent with the plan path, the task number and the task's commit range. It runs the done gate itself. Have it look hardest at:
   - every `unsafe` block's `// SAFETY:` comment;
   - teardown and retirement order;
   - the hard rules.
3. On REQUEST_CHANGES, launch a new `implementer` with the findings, then a new `reviewer`. A task is done only on APPROVE with a green done gate.

After Task 8 is approved, launch the `branch-reviewer` subagent with base `main`. On REQUEST_CHANGES, run implementer then branch-reviewer again until it approves.

## Rules that matter most on this slice

- **Scope:**
  - Change only `crates/emax-gpu/`.
  - Rust only. No C, C++ or Python of any kind.
  - Only the dependency additions in Global Constraints (`tracing`, optional `serde_json`, the self dev-dependency, `windows` features).
- **Hard rules:**
  - Never call `UpdateTileMappings`, `CopyTileMappings` or `OpenExistingHeapFromFileMapping` outside `src/probe/`. Task 2's source-scan test enforces it.
  - Never change `WindowPolicy::SHIPPING`. Part windows and section views stay off until the user's measurements and ADR 0005.
  - No compute or hash pass over in-place memory.
  - No `EMAX_*` switch.
- **Stability:**
  - Nothing a queue may still use is dropped before its retirement has passed.
  - After device removal, retired objects are leaked, not freed.
  - `Spine::submit` never waits.
  - No `unwrap`, `expect` or `panic!` in library code.
- **Sources:** everything is written fresh from the spec. Never open, copy or paraphrase XCL code, kelvaroq's patches or VIctory's GPU code. The spec already holds the ideas.
- **Commit safety:**
  - Tests use 256 MiB windows.
  - Never run `cargo xtask probe` (any form), the file-mapping probes, `--stress`, or `section_view` with consent. The `g1_measure` example is built, not run.
  - Never use `--run-ignored all`.
- **Git:** commit only on this branch, never push, and never accept `insta` snapshots.
- **If a task can't be done as written** (for example, a `windows` signature differs, or WARP refuses something the plan expects), stop and ask the user; don't re-plan. Tests that the plan allows to report `Unsupported("ID3D12Device13")` on WARP are not failures: report which branch ran.

## Report after each task

- the commits
- the done-gate output tails
- how many review rounds the task took
- any plan correction found with `ctx7` or in the sources

Also report anything the plan didn't anticipate:
- **Tasks 2 and 8:** whether `ID3D12Device13` was present on WARP, and which branch each part or section test took.
- **Task 6:** the commit delta of `window_open_close_cycles_return_commit`.
- **Task 7:** both `G1 submit latency` lines (debug and release).
- **Task 8:** the printed key/value lists.

## Where you stop

Stop when the `branch-reviewer` has approved and the done gate is green. Don't open a PR. Tell the user the branch is **ready for the user's Opus branch review** in Claude Code, and hand over:

- the branch-reviewer's final report, including its "closest look" list
- the list of tasks that needed more than one review round
- every task that added `unsafe`, with the files (most will: D3D12 and `VirtualAlloc` calls)
- confirmation that no task added assembly or runtime-written machine code
- the G1 latency lines, the G4 commit delta and the `ID3D12Device13` result on WARP
- the reminder that the hw measurements (`g1_measure --adapter hw …`) and ADR 0005 are the user's next steps
