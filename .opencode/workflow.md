# Working on emax with opencode

This file adapts `.claude/CLAUDE.md` for opencode sessions. Where the two differ, this file wins for opencode; everything else in `.claude/CLAUDE.md` and `.claude/rules/` applies as written.

## What does not apply here

`.claude/CLAUDE.md` names Claude models (Haiku/Sonnet/Opus), Claude Code agents, `superpowers:` skills, the codebase-memory MCP tools and `ctx7`. opencode has none of these. Ignore those instructions; use ordinary file reading and search instead of the codebase-memory tools.

## Roles

- **You (the primary session)** coordinate. You do not write product code yourself: for each task of the plan you launch the `implementer` subagent, then a fresh `reviewer` subagent, through the subagent tool.
- **`implementer`** executes exactly one plan task.
- **`reviewer`** reviews that one task's diff with a fresh context. It never edits.
- A task is done only when the reviewer's verdict is APPROVE and the full done gate (below) is green. On REQUEST_CHANGES, launch a new `implementer` with the findings, then a new `reviewer`.

## Checkpoints that leave opencode (the user runs these in Claude Code)

Stop and tell the user to run an Opus review in Claude Code at these points, and wait for the result before continuing:
1. After Task 5 of the A1 plan (Tasks 4 and 5: import binding/thunks and the TLS carrier), before Task 6 starts.
2. After any task that adds `unsafe`, assembly or runtime-written machine code and was approved only after more than one review round.
3. After the last task: the whole-branch review, before any PR.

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
