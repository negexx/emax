# Phase 1 Bink video, no video (slice V) OpenCode prompt

## How to start this session

The worktree is already prepared. Do not create it again.
- Worktree: `<checkout>/../emax-phase1-bink`, the folder beside your primary checkout `<checkout>`
- Branch: `feat/phase1-bink`, created from `origin/main`
- Base SHA: `3eb94df` (slice H's merge, PR #38)
- Uncommitted in it: only the copied planning documents. Step 1 of the prompt commits them.

To start:
1. Open opencode **in the worktree folder** above, not in the primary checkout `<checkout>`.
2. Select the model `commandcode/deepseek/deepseek-v4.1-flash`, variant `max`. The `implementer`, `reviewer` and `branch-reviewer` agents in `.opencode/agents/` declare no model, so they inherit this session model.
3. Paste everything under **OpenCode prompt** below, starting at its first line, and attach this file or paste it whole.

## OpenCode prompt

Launch facts: worktree `<checkout>/../emax-phase1-bink`, branch `feat/phase1-bink`, base SHA `3eb94df`. The session model is `commandcode/deepseek/deepseek-v4.1-flash`, variant `max`.

Coordinate the EMAX Bink no-video slice (slice V). First read:
- `.opencode/workflow.md` and `.opencode/agents/`
- `.claude/CLAUDE.md`, `.claude/docs/conventions.md`, `.claude/rules/loader-hle.md`, `.claude/rules/rust.md` and `.claude/rules/tests.md`
- the [design](../specs/2026-12-04-phase1-bink-design.md)
- the [implementation plan](2026-12-04-phase1-bink.md)

Use the exact rows, signatures, return values, test names and edit list in that plan. The user's launch authorizes this implementation brief. It authorizes nothing more.

### The one rule above all others

**If anything does not match what this prompt or the plan says, stop the task and report it. Do not guess and do not work around it.** For example:
- a file is missing, or looks different from what the plan describes;
- a test name already exists;
- an array length is not 7;
- a test outside the slice fails;
- a command errors for a reason you do not understand.

Write down what you expected, what you found and the exact command output. Then hand back.

### What this slice is

The title imports 23 functions from `Bink2Scarlett.dll`, a video library. This slice answers all 23 with tiny functions that give the title **no video**:
- `BinkOpenWithOptions` always returns null.
- Every other function returns a fixed number (0, or 1 for exactly three functions).

No function reads, writes or calls any pointer it is given. There is **no** decoding, file access, threads, state or `unsafe` in product code. The plan's signature table is the whole implementation. If you find yourself writing more logic than "log the first call, return a constant", stop and re-read the plan.

### Baseline and roles

1. **Check the worktree.**
   - The working directory ends in `/emax-phase1-bink`, beside the primary checkout.
   - The branch is `feat/phase1-bink`, and HEAD matches the provided base SHA.
   - In `git status --short`, the only changes are the three copied planning documents. Anything else: stop and report.
   - Commit them first, with `docs: plan phase 1 bink`.
2. **Measure the baseline before any code change.** Run the gate commands below on that docs commit and record the results.
   - Expected at `3eb94df`: workspace nextest `1813 passed, 50 skipped`; `cargo nextest run -p emax-hle` `169 passed, 0 skipped`.
   - If the base is newer than `3eb94df`, your numbers may differ. Record yours and use them.
   - If any gate command fails on the untouched base, stop and report. Do not fix it.
3. **Check the models.**
   - Verify that the session metadata shows `commandcode/deepseek/deepseek-v4.1-flash`, variant `max` (provider `commandcode`, model id `deepseek/deepseek-v4.1-flash`). The three subagent roles declare no model and inherit it.
   - In a fresh session per task, use the named `implementer`, then the `reviewer`. Use a fresh `branch-reviewer` at the end.
   - Every role, including fixes and re-reviews, runs on that same inherited model; do not pick another.
   - Record the effective model and variant. Surface a routing or inference failure before any further implementation.
4. **Brief each subagent.** Pass it:
   - the worktree path and branch
   - the exact base
   - the task and its starting SHA
   - the plan's allowed paths
   - the scope fence below
   - the evidence requirements

   Each subagent confirms its directory and branch before running commands. After launch, nothing is read from the primary checkout.

### Running cargo: the Git Bash linker trap

Git Bash puts `/usr/bin/link` (a coreutils tool) ahead of MSVC's `link.exe` on `PATH`. Every Rust build then fails at link time with a confusing error. Avoid it in one of two ways:
- **Preferred:** run every `cargo` command from **Windows PowerShell**, not Git Bash.
- If you must use Git Bash, remove `/usr/bin`, `/bin`, `/mingw64/bin` and `/usr/local/bin` from `PATH` for the cargo command only, and keep `grep`/`tail` out of that same command:

  ```bash
  NP=$(echo "$PATH" | tr ':' '\n' | grep -v -E '^/usr/bin$|^/bin$|^/mingw64/bin$|^/usr/local/bin$' | paste -sd:)
  env PATH="$NP" cargo nextest run -p emax-hle > nextest.log 2>&1
  ```

Then read `nextest.log` with normal tools in a separate command. If a build fails with a `link` error, fix `PATH` first. Never change code because of a linker error.

### Scope fence

**You may edit only:**
- new `crates/emax-hle/src/bink.rs`
- new `crates/emax-hle/src/imports/bink.rs`
- `crates/emax-hle/src/lib.rs`: add exactly one line, `pub mod bink;`, after `pub mod audio;`
- `crates/emax-hle/src/imports/mod.rs`: exactly items 1–7 of the plan's Task 2 edit list, nothing else
- new `crates/emax-hle/tests/bink_no_video.rs`

**You must not edit:**
- `crates/emax-hle/src/imports/platform.rs` (slice M) or any other family file: `system.rs`, `api_core.rs`, `api_crt.rs`, `msvc_runtime.rs`, `ext_ms.rs`, `console_audio.rs`
- `imports/http_client.rs` and `src/http_client.rs` (slice N)
- `kernelx.rs`, `kernelx/**`, `crt.rs`, `title.rs`, `offline.rs`, `audio.rs`, `audio/**`
- anything under `crates/emax-loader/` (slice F), or any other crate
- any `Cargo.toml`, `Cargo.lock`, `.cargo/**`, `deny.toml`, `clippy.toml`, `rustfmt.toml`
- any `snapshots/**` file, `.claude/**`, `.opencode/**`, `tools/**`, `xtask/**`
- the game folder, which must never be read or written

**Before each commit,** run `git diff --name-only <task start SHA>` and check every path against the allowed list. If a path outside it changed, revert that path and report why it was touched.

### Per-step rules for the implementer

1. **TDD, in the plan's order.** Write the plan's failing tests first, run them, and paste the red output: the compile error or the failed assertion. Then implement, and paste the green output. A task without a recorded red is not done.
2. **Copy names exactly.** That covers the 23 function names (case-sensitive, e.g. `BinkSetOSFileCallbacks` with capital `OS`), the DLL key `bink2scarlett`, the family name `bink`, the test names and the commit messages.
3. **Function bodies are exactly two statements:** `first_call("<ExactName>");` and the constant from the signature table. The string passed to `first_call` must equal the function's own name. The reviewer checks all 23.
4. **No `unsafe`** in `bink.rs` or `imports/bink.rs`. The functions are `pub extern "system" fn`, **not** `pub unsafe extern "system" fn`. The only `unsafe` blocks allowed are the `transmute`s in `tests/bink_no_video.rs`, each with a `// SAFETY:` comment.
5. **Log text** is the fixed string `bink: first call` with the single field `api`. It never contains a file name, path, video name, flag value or pointer value.
6. **Comments** follow `conventions.md`: say why, not what, with no SDK text and no title code, addresses or bytes. Never write instruction bytes, image offsets or disassembly into any file. The spec's facts are the only title-derived content allowed, and they already live in the spec.
7. **No new dependency, no `EMAX_*` switch, no `#[allow]`** other than the module-level `#![allow(non_snake_case)]` in `bink.rs`.
8. **Mutation check (Task 1, Step 5).** Run it only if `cargo mutants --version` succeeds. Do not install anything.
   - Every return-value mutant must be caught. If one survives, add the missing assertion and rerun.
   - Mutants in `first_call` may survive. Triage them as "logging only".
   - Report the caught, missed, unviable and timeout counts.
9. **The meaningful red in Task 3** is a temporary, uncommitted edit (`BinkStartAsyncThread` returns 1). Revert it with `git checkout -- crates/emax-hle/src/bink.rs`, and show that `git status --short` lists only the new test file before you commit.
10. **If a test outside this slice fails** after Task 2, stop and report the test name and its output. Do not edit that test or its file. This includes any `kernelx/module.rs` test that walks `hle_names()`.

### Work and review

- **Order.** Run Tasks 1 to 3 in order using subagent-driven development. For each task, record the red result, the green result, the gate results, the changed-path check and the commit SHA.
- **Review.** The reviewer reads the actual diff, reruns the focused checks and the gate itself, and returns `APPROVE` or `REQUEST_CHANGES`. Give concrete findings to a fresh implementer, and re-review the new SHA.
- **Watch these.**
  - Work through the plan's Review Focus list, item by item. Each item has a pinned test in its owning task.
  - The return values match the plan's table exactly. The three `1`s are `BinkRequestStopAsyncThreadsMulti`, `BinkWaitStopAsyncThreadsMulti` and `BinkDoFrameAsyncWait`. Open is null. Everything else is 0.
  - No pointer argument is dereferenced, written or called, anywhere.
  - `FAMILIES` and `families()` are both length 8, and the `platform` predicate excludes `is_bink_dll`.
  - The table-wide tests in `imports/mod.rs` stay green: memory-mutation invariant, family ownership, duplicates and one HLE address per name.
- **Inputs.** Use project-owned synthetic inputs only. Never read a game folder, set `EMAX_GAME_DIR`, run the research scripts, or run an A5 observation.
- **Commits.** Commit only on `feat/phase1-bink`, with the plan's messages and the project's DeepSeek co-author trailer.
  - **Never push.** Never open a PR.
  - **Never check out, commit to, merge into or reset `main`.**
  - Never create another worktree or branch.

### Merge note: shared `imports/mod.rs`

Slice N, designed in parallel, adds a sibling family to `FAMILIES` and `families()`, and also a `mod` line, probably a `pub mod` line in `lib.rs`, and its own ownership samples. Do not anticipate it. Do not add N's entries, and do not rebase onto N's branch. Whichever slice merges second resolves a trivial conflict: keep both entries and set both array lengths to the combined count. The owner does that merge, not you.

### Gate

Run the gate in Windows PowerShell from the feature worktree. Run each command and check its exit status independently. Use the base SHA from the launch facts for `$base`.

```powershell
$env:INSTA_UPDATE = 'no'
$env:EMAX_TEST_ADAPTER = 'warp'
$env:CARGO_TARGET_DIR = Join-Path (Get-Location).Path 'target'
Remove-Item Env:EMAX_GAME_DIR -ErrorAction SilentlyContinue
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo deny check
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
cargo insta pending-snapshots --workspace
git diff --check "${base}...HEAD"
git ls-files target
```

**Expected results:**
- Every command exits 0.
- `cargo insta pending-snapshots` lists nothing. This slice changes no snapshot.
- The last command prints nothing.
- nextest shows `baseline passed + new tests` and the same skip count as the baseline. With the plan's tests that is 13 new tests, for `1826 passed, 50 skipped` on a `3eb94df` base. Report the exact numbers. Any difference from baseline plus your own new-test count must be explained, or it is a stop-and-report.

Use only the filtered ignored test-title suite, and skip the repo's hardware probes.

### Hand back (final report)

After the per-task approvals, the branch reviewer reads `git diff <recorded-base-SHA>...HEAD` and reruns the gate.

The hand-back carries:
- the branch, the base and the reviewed SHA
- `git status --short`, which must be clean
- `git log --oneline <base>..HEAD`: the docs commit plus the three task commits
- `git diff --stat <base>...HEAD`: every path must be on the allowed list
- the gate tails for every command, including the nextest summary line before and after
- role metadata (model and variant per role)
- the review rounds per task, with each finding and its fix
- the mutation-check counts, or "skipped: cargo-mutants not installed"
- `unsafe` added: only the test `transmute`s, with their count
- the reviewer's closest-look list
- the count check, as numbers only:
  - 23 rows bound as `Hle` under `bink2scarlett`;
  - 3 entry points returning 1 and 1 returning null;
  - 0 kept Bink traps in the table.
- every stop-and-report item hit, and how it was resolved

The owner runs the whole-branch Opus review before any PR. After merge, the owner reruns `census` on `main`. The expected result is 23 → 0 `bink2scarlett` traps, with the total trap count down by exactly 23 from the merge's first parent. The first A5 observation that reaches a video should show `bink: first call` for `BinkOpenWithOptions`, with the title moving past it.
