---
name: verify
description: Run the project's verification gate (typecheck + tests + lint + no-game-data policy) and report results. Required before claiming work is complete.
argument-hint: "[--hw to also run GPU tests on the real adapter] [--game to also run tests that need EMAX_GAME_DIR]"
---

# /verify — Pre-completion gate

Run the standard verification commands for **emax** and report results honestly. If `Cargo.toml` doesn't exist yet, say so and stop — there is nothing to verify.

## Commands to run (in this order)

1. **Typecheck:** `cargo check --workspace --all-targets`
2. **Tests:** `cargo nextest run --workspace` (GPU tests run on WARP)
3. **Doctests:** `cargo test --doc --workspace` (nextest does not run doctests)
4. **Lint:** `cargo clippy --workspace --all-targets -- -D warnings`
5. **Format:** `cargo fmt --all -- --check`
6. **Policy:** `cargo xtask policy` — no game data, keys, BCPack tables or binaries in the tree (skip with a note if `xtask` doesn't exist yet)

Run them sequentially — a typecheck failure invalidates the rest, so stop at step 1 if it fails. Report each one's exit status before moving on.

7. **Workflow hook:** when `.claude/hooks/` changed in the diff and `node` is on PATH, also run `node --test .claude/hooks/edit-scope.test.mjs`.

Optional, only when the flag is passed:

8. `--hw`: `EMAX_TEST_ADAPTER=hw cargo nextest run --workspace` — the same suite on the real AMD card
9. `--game`: only if `EMAX_GAME_DIR` is set in the environment — `cargo nextest run --workspace --run-ignored only`. Never print paths or file contents from the game directory into the report.

## Snapshots

If `insta` reports new or changed snapshots, list them (`cargo insta pending-snapshots`) and stop. Accepting a snapshot is the user's call — don't run `cargo insta accept` yourself.

## Output format

```
✓ Typecheck — passed (12s)
✓ Tests     — 147 passed, 0 failed, 3 skipped (WARP) (31s)
✓ Doctests  — 12 passed
✗ Clippy    — 3 errors in crates/emax-gpu/src/heap.rs
   <paste relevant snippets>

Next: fix clippy errors before claiming this task done.
```

## Rules

- Don't paper over failures. A red is a red.
- Don't claim "passed" without showing the output. Evidence before assertions.
- If a test was flaky, investigate root cause — don't retry until green. GPU flakiness (device removed, TDR) is a bug, not noise.
- A WARP pass does not prove the AMD path; say which adapter the GPU tests ran on.

## When verification fails

Surface the actual error verbatim. Don't summarize away the useful detail. Invoke `superpowers:systematic-debugging` before proposing a fix.

## One more gate after this passes

Passing `/verify` means the code works — it doesn't mean the task is done. Every task also needs a Sonnet 5.5 review at high effort (the `reviewer` subagent, via `superpowers:requesting-code-review`) before it's marked complete. The Opus 5.5 `branch-reviewer` pass happens once per branch in `/ship`.
