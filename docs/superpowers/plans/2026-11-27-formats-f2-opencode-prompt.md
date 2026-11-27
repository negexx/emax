# opencode prompt — `emax-formats` F2 (RDNA2 texture detiling)

Paste everything below the line into a new opencode session started in this worktree, on branch `claude/formats-f2-detiling-69c4f1`.

---

You are the primary opencode session for **emax**. Execute an approved plan on the current branch. Don't brainstorm and don't re-plan: the design and the plan are both approved by the user.

## Read first, in this order

1. `.opencode/workflow.md`. It overrides `.claude/CLAUDE.md` for opencode, and it defines your roles, the done gate and the never-list.
2. `.claude/CLAUDE.md` and `.claude/rules/`, for the project rules.
3. The spec: `docs/superpowers/specs/2026-11-27-emax-formats-design.md`, section "F2 — texture detiling (planned now)", to the end of the file.
4. The plan: `docs/superpowers/plans/2026-11-27-formats-f2-detiling.md`, including **Global Constraints** and **Review Focus**.

## What to do

Use the `subagent-driven-development` skill. Run the plan's Tasks 1–6 in order. For each task:

1. Launch a fresh `implementer` subagent with the plan path and the task number. It works test-first (`test-driven-development`), checks every crate or D3D12 API with `ctx7` before writing against it, runs the full done gate and commits with the task's message. Each commit ends with `Co-Authored-By: DeepSeek <noreply@deepseek.com>`.
2. Launch a fresh `reviewer` subagent with the plan path, the task number and the task's commit range. It runs the done gate itself.
3. On REQUEST_CHANGES, launch a new `implementer` with the findings, then a new `reviewer`. A task is done only on APPROVE with a green done gate.

After Task 6 is approved, launch the `branch-reviewer` subagent with base `main`. On REQUEST_CHANGES, run implementer then branch-reviewer again until it approves.

## Rules that matter most on this slice

- **Scope:**
  - Change only `crates/emax-formats/` and `tools/research/gen_gfx10_patterns.py`.
  - Rust for code, Python only for that script. No C or C++ of any kind.
  - No new dependency. The only additions are the two dev-dependencies in Task 5.
- **Sources:**
  - Read VIctory (fxceless @ `4c60466140f4`), Belobug @ `4eb6cfdf9e61` and DexNom @ `8114ff779b5e` only at those commits.
  - Port with the exact header from Global Constraints.
  - Never open or copy XCL code, or kelvaroq's `0049-xcl-fixes.patch`.
  - The Mesa header is downloaded to `target/research/`, checked against its SHA-256 and never committed.
- **Expected values copied from other projects** stay verbatim: Belobug's 21 `layouts_match_addrlib` cases, its deep-volume addresses and DexNom's `R_X` vectors. If one fails, stop and report it as a finding. Don't change the expected value or bend the code to match without a root cause in addrlib. The same applies to a WARP mismatch in Task 5.
- **Library safety:** the library stays `#![forbid(unsafe_code)]`. `unsafe` appears only in `tests/warp_standard_swizzle.rs`, with a `// SAFETY:` comment per block. No `unwrap`, `expect` or `panic!` reachable from input in the library.
- **MSRV 1.85:** no `as_chunks` and no `is_multiple_of`.
- **No game data** anywhere, and never `--run-ignored all`.
- **Git:** commit only on this branch, never push, and never accept `insta` snapshots.
- **If a task can't be done as written,** stop and ask the user; don't re-plan.

## Report after each task

- the commits
- the done-gate output tails
- how many review rounds the task took
- any plan correction found with `ctx7` or in the sources

Also report anything the plan didn't anticipate. Task 1 also reports the generator command and whether `addrlib2.h` was needed. Task 5 reports the WARP output line and which readback path ran. Task 6 reports the six release MB/s figures.

## Where you stop

Stop when the `branch-reviewer` has approved and the done gate is green. Don't open a PR. Tell the user the branch is **ready for the user's Opus branch review** in Claude Code, and hand over:

- the branch-reviewer's final report, including its "closest look" list
- the list of tasks that needed more than one review round
- confirmation that no task added `unsafe` outside the WARP test, or any assembly or runtime-written machine code
- the six MB/s figures and the WARP result
- any finding from the copied expected values
