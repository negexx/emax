---
paths:
  - ".github/**"
---

# CI workflows — hosted WARP + self-hosted AMD runner

Read `.claude/docs/ci-runner.md` before changing anything here. The self-hosted runner holds the user's copy of the game; a workflow mistake can leak it or run strangers' code on that machine.

- Hosted jobs (`runs-on: windows-latest`) run on every push and pull request: check, test-title generation, nextest on WARP, the test-title nextest run (`--run-ignored only` filtered to `test_title`, never `--run-ignored all`), doctests, clippy, fmt, `cargo xtask policy`, and fmt/clippy of the excluded `test-titles/basic` crate.
- A `runs-on` that isn't a literal hosted label (including `${{ matrix.os }}`) is treated as self-hosted by `cargo xtask policy`, so hosted matrix jobs must list their labels literally.
- The policy treats a job as self-hosted by the same `runs-on` rule as the workflow.
- Self-hosted jobs target the labels `[self-hosted, windows, amd-gpu]` and trigger only on `push` to `main`, `schedule` and `workflow_dispatch`. Never on `pull_request`, `pull_request_target`, `issue_comment` or `workflow_run` from a PR.
- Every self-hosted job has `if: github.repository == '<owner>/emax' && github.event_name != 'pull_request'` as a second guard.
- Top-level `permissions: contents: read`; grant more per job only when needed. No repository secrets in self-hosted jobs.
- Pin third-party actions to a full commit SHA, not a tag.
- Self-hosted jobs never upload artifacts or caches: no `actions/upload-artifact` step, not even for numeric results, and no `actions/cache` or `rust-cache` step.
- `EMAX_GAME_DIR` is set in the runner's own environment on the machine, never in a workflow file, and is never echoed.
- `actions/cache` keys never include paths under the game directory.
