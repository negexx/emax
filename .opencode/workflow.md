# Working on emax with opencode

This file adapts `.claude/CLAUDE.md` for opencode sessions. Where the two differ, this file wins for opencode; everything else in `.claude/CLAUDE.md` and `.claude/rules/` applies as written.

## What does not apply here

`.claude/CLAUDE.md` and the global `~/.claude/CLAUDE.md` name Claude models (Haiku/Sonnet/Opus), Claude Code agents (`planner`, `researcher`, `branch-reviewer`) and the codebase-memory MCP tools. opencode has none of these: ignore the model-dispatch tables and agent names, and use ordinary file reading and search instead of the codebase-memory tools. Subagents inherit the session's model.

## Superpowers (installed in opencode)

Use the superpowers skills that `.claude/CLAUDE.md` names, through opencode's skill tool (their IDs may appear without the `superpowers:` prefix):
- `subagent-driven-development` drives the plan. For its implementer role launch this project's `implementer` agent, and for its review roles launch a fresh `reviewer` agent; skip its model-selection advice. The checkpoints, done gate and never-list below still apply.
- `test-driven-development` inside every task; `systematic-debugging` on any failure; `verification-before-completion` before any "done" claim.
- Do **not** run `brainstorming` or `writing-plans` for a slice whose design and plan are already approved (the plan file names its spec). If a task cannot be done as written, stop and ask the user instead of re-planning.

## ctx7 (installed in opencode)

Before writing code against a crate or tool API (`windows`, `serde`, `serde_json`, `insta`, `cargo-nextest`, Win32 functions), fetch current docs with the `ctx7` CLI:
1. `npx ctx7@latest library <name> "<what to look up>"` → pick the best `/org/project` match.
2. `npx ctx7@latest docs <libraryId> "<what to look up>"`, one concept per call, at most 3 calls per question.
Never put secrets in a query. If ctx7 hits a quota error, tell the user; don't silently fall back to memory. `windows` crate feature names and function signatures (`windows` 0.62) are the most likely thing to be wrong in the plan: confirm them with ctx7 before writing the code, and report any plan correction in the task report.

## Roles

- **You (the primary session)** coordinate. You do not write product code yourself: for each task of the plan you launch the `implementer` subagent, then a fresh `reviewer` subagent, through the subagent tool.
- **`implementer`** executes exactly one plan task.
- **`reviewer`** reviews that one task's diff with a fresh context. It never edits.
- A task is done only when the reviewer's verdict is APPROVE and the full done gate (below) is green. On REQUEST_CHANGES, launch a new `implementer` with the findings, then a new `reviewer`.

## The one checkpoint that leaves opencode

Run all tasks through without stopping for outside review. After the last task is approved and the done gate is green, launch the `branch-reviewer` subagent (base: `origin/main`, not local `main`, which can trail the PR base). On REQUEST_CHANGES, launch an `implementer` with its findings, then a fresh `branch-reviewer`, until it approves. Then stop and tell the user to run the whole-branch Opus review in Claude Code before any PR, and hand over the branch-reviewer's final report, including its "closest look" list. The Opus review reads the whole branch itself and decides whether a further, specialised Opus review is needed.

To make that review effective, every task report you give the user lists: tasks that needed more than one review round, and tasks that added `unsafe`, assembly or runtime-written machine code.

## Done gate (run all; report the output, never just "passed")

```
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
```

Tests that need the test title: run `cargo xtask gen-test-title` first, then `cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)'`.

## Never

- Run Linux `cargo` (WSL). This project builds and tests only with the Windows toolchain.
- Run `cargo xtask probe` with `--stress`, the file-mapping probes, or `--run-ignored` on file-mapping tests: they leak system commit until reboot (ADR 0003).
- Use `--run-ignored all`.
- Accept `insta` snapshots. Leave `.snap.new` files for the user's `cargo insta review`.
- Push, force-push, or commit to `main`. Commit on the feature branch only.
- Paste or send game files, `report.json` / `run-report.json` from a real game, crash dumps or memory captures anywhere outside this machine.
