---
name: codex-review
description: Second-model review of the branch diff by OpenAI Codex (GPT-6.2 Sol, high effort) under the user's own Codex login. Sends the diff to OpenAI.
argument-hint: "[<base-ref>]   (default origin/main)"
---

# /codex-review — Second-model review by Codex

Gets an independent review from GPT-6.2 Sol at high reasoning effort, run through the user's Codex CLI and login. The review covers the diff from the merge base to the working tree: committed, uncommitted and untracked-but-not-ignored files. A different model family misses different bugs, so this complements `branch-reviewer`; it never replaces it.

**What leaves the machine:** the review prompt and that diff go to OpenAI. Codex can also read repo files for context. It runs in a temporary git worktree containing HEAD plus the reviewed changes, so gitignored paths (`game/`, `dumps/`, `.env*`, local reports) don't exist there. Its read-only sandbox blocks writes, not reads, so the rest of the disk stays out of reach only because the script removes `EMAX_GAME_DIR` from its environment and the prompt tells it to stay in the worktree. The script refuses to send anything unless `cargo xtask policy` passes on both sides of the diff: the working tree (the added lines), and the merge-base versions of modified and deleted files via `cargo xtask policy --root` (the removed lines).

## Steps

1. Run `bash .claude/scripts/codex-review.sh $ARGUMENTS` with `run_in_background: true`; high effort can take several minutes. On success, stdout is exactly one line: the review file's path. Progress goes to stderr.
2. Handle the exit code:
   - `0` with a path: go to step 3.
   - `0` with empty stdout: there was nothing to review. Say so and stop.
   - `3`: the Codex CLI is missing. Tell the user to run `npm install -g @openai/codex` (it reuses their `~/.codex` login) and stop.
   - `4`: the policy check failed and nothing was sent. Report the findings.
   - `5`: the diff is over 600 KiB and nothing was sent. Suggest a closer base.
   - `6`: Codex wrote no review. `7`: the base ref was not found. `10`: Codex failed. Any other code: a git failure. For any of these, report the stderr.
3. Read the review file. Apply `superpowers:receiving-code-review`: Codex is a second opinion, not an authority. Check every Critical and Important finding against the code before acting on it, and say for each whether you confirmed or rejected it, and why.
4. Report the confirmed findings in the same Verdict / Critical / Important / Suggestions shape that `branch-reviewer` uses, and give the path to the raw review file.

## Rules

- A confirmed Critical blocks shipping, the same as a `branch-reviewer` Critical. A rejected finding needs one line saying why.
- Never pass game paths, game data or `EMAX_GAME_DIR` contents to Codex, and never paste the review output into a PR if it quotes title memory.
- The model and effort are fixed in the script (`MODEL`, `EFFORT`). Change them there, not with an env switch.
