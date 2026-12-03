# Phase 2 frame log OpenCode prompt

## Launch this session

Run this block in PowerShell from the primary EMAX checkout. It can run alongside the boot census and the C4 stage two session. It creates `feat/phase2-frame-log` from `origin/main`, which must contain `ddc7d8a`, and copies in the approved spec, the plan and this prompt. The coordinator and all three subagent roles use **OpenCode Go · DeepSeek V4.1 Flash · max**.

```powershell
$baseRef = 'origin/main'
$primary = git rev-parse --show-toplevel
if ($LASTEXITCODE -ne 0 -or -not $primary) { throw "Run from the primary EMAX checkout" }
$registeredPrimary = git worktree list --porcelain | Select-Object -First 1
if ($registeredPrimary -ne "worktree $primary") { throw "Run from the primary EMAX checkout" }
$branch = 'feat/phase2-frame-log'
$worktree = Join-Path (Split-Path -Parent $primary) 'emax-phase2-frame-log'
$stem = '2026-12-02-phase2-frame-log'
$prompt = "docs/superpowers/plans/$stem-opencode-prompt.md"
$briefs = @(
    "docs/superpowers/specs/$stem-design.md"
    "docs/superpowers/plans/$stem.md"
    $prompt
)
if (Test-Path -LiteralPath $worktree) { throw "Worktree path already exists" }
git show-ref --verify --quiet "refs/heads/$branch"
if ($LASTEXITCODE -eq 0) { throw "Feature branch already exists" }
git fetch origin
if ($LASTEXITCODE -ne 0) { throw "Fetch failed" }
$base = git rev-parse --verify "${baseRef}^{commit}"
if ($LASTEXITCODE -ne 0 -or -not $base) { throw "Base could not be resolved" }
git merge-base --is-ancestor ddc7d8a $base
if ($LASTEXITCODE -ne 0) { throw "Base is older than ddc7d8a" }
foreach ($brief in $briefs) {
    if (-not (Test-Path -LiteralPath (Join-Path $primary $brief) -PathType Leaf)) {
        throw "Missing planning document $brief"
    }
}
git worktree add -b $branch $worktree $base
if ($LASTEXITCODE -ne 0) { throw "Worktree setup failed" }
foreach ($brief in $briefs) {
    $destination = Join-Path $worktree $brief
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $destination) | Out-Null
    Copy-Item -LiteralPath (Join-Path $primary $brief) -Destination $destination
}

$selector = 'opencode-go/deepseek-v4.1-flash#max'
$previousConfig = $env:OPENCODE_CONFIG_CONTENT
Push-Location -LiteralPath $worktree
try {
    $env:OPENCODE_CONFIG_CONTENT = @{
        agents = @{
            implementer = @{ model = $selector }
            reviewer = @{ model = $selector }
            'branch-reviewer' = @{ model = $selector }
        }
    } | ConvertTo-Json -Depth 4 -Compress

    $roles = @('implementer', 'reviewer', 'branch-reviewer')
    $agents = opencode --standalone debug agents | Out-String | ConvertFrom-Json
    $pinned = @($agents | Where-Object {
        $_.id -in $roles -and $_.mode -eq 'subagent' -and
        $_.model.providerID -eq 'opencode-go' -and
        $_.model.id -eq 'deepseek-v4.1-flash' -and $_.model.variant -eq 'max'
    })
    if ($pinned.Count -ne $roles.Count) { throw "DeepSeek max subagent preflight failed" }
    $message = "Use the instructions under OpenCode prompt in the attached frame-log brief. Worktree setup is complete. Branch: $branch. Base SHA: $base."
    opencode --standalone run --model $selector --agent build --title 'EMAX 4 - Frame log' --file $prompt $message
    if ($LASTEXITCODE -ne 0) { throw "OpenCode run failed" }
} finally {
    $env:OPENCODE_CONFIG_CONTENT = $previousConfig
    Pop-Location
}
```

## OpenCode prompt

Implement the EMAX Phase 2 frame log and GPU timers slice. Design and planning are finished and approved. Do not brainstorm, redesign or re-plan. Read `.opencode/workflow.md`, `.opencode/agents/`, the [design](../specs/2026-12-02-phase2-frame-log-design.md), the [implementation plan](2026-12-02-phase2-frame-log.md), ADR 0003 and the repo rules under `.claude/rules/`. The launch authorizes Tasks 1–8 of the plan. Where the plan and the design disagree, the design wins: stop and report the conflict instead of choosing.

### Baseline and roles

1. Confirm that the session is in the `feat/phase2-frame-log` worktree, that `HEAD` equals the supplied base SHA, and that `git status --short` shows only the three copied planning documents. Commit them first with `docs: add the phase 2 frame log spec and plan`.
2. Task 1 starts with the baseline: three PowerShell runs of `g1_submit_p99_under_50us` on the base commit, before any code change. Record p50, p99 and max.
3. Use `opencode-go/deepseek-v4.1-flash#max` for the coordinator, every fresh `implementer` and `reviewer`, and the `branch-reviewer`, including fix rounds. Record the effective model and variant from session metadata. Surface any routing or inference failure before going on.
4. Give each subagent the worktree, branch, base SHA, task number, starting SHA, the plan's allowed paths for that task, and its verification commands. Each one confirms its working directory and branch before it runs anything.

### Work and review

- Run Tasks 1–8 in order, one fresh implementer per task. For each task, capture: the red run, the green run, one restored mutation (break the behavior under test, show the test fail, restore it), the task's verification output, and a commit with the plan's message. Commits that add a dependency justify it in the body.

  A fresh reviewer then checks the task diff against the design and reruns the task's verification. Resolve `REQUEST_CHANGES` with a fresh implementer and a fresh reviewer.
- Before writing D3D12 query code (Tasks 4 and 5), fetch current docs with `npx ctx7@latest` for:
  - `ResolveQueryData`;
  - `D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP`;
  - `GetTimestampFrequency`.

  Report what the docs say about resolving copy-queue timestamps on a copy list.
- Stay inside the plan's file ownership:
  - `crates/emax-diag/**`
  - `crates/emax-gpu/src/submit/**`
  - `synthetic_replay.rs` and its example
  - `presentation.rs` (`submit_clear` only)
  - `emax-gpu`'s `lib.rs` and `error.rs`
  - the new `tests/frame_log.rs`
  - `g1_spine.rs` and `g1_windows.rs`, only for `..SpineConfig::default()`
  - `g1_gate.rs`, only to add the one test
  - both `Cargo.toml` files, and `Cargo.lock`
  - the spec, the plan

  `memory/**` and `ownership.rs` are read-only. Stop and report if a task seems to need a file owned by the parallel slices (`emax-launcher`, `emax-core`, `xtask`, `docs/runbooks`, `tools`, `emax-shader*`).
- The title's thread does no new work in `Spine::submit` beyond counting, and in `end_frame` beyond one channel send. Records are assembled only on the completion thread. `Progress` and `frames.rs` stay unchanged.
- Never loosen the 50 µs gate. If logging pushes p99 over the gate, or more than 10 µs over the baseline, debug the root cause.
- Commit only on this feature branch, using conventional commits and the project's DeepSeek co-author trailer. Do not push, open a PR or merge.

### Never

- Accept `insta` snapshots. The schema snapshot stays pending for the owner.
- Add an `EMAX_*` switch, or any dependency beyond `serde`, `serde_json`, `insta` (dev) in `emax-diag` and the `emax-gpu → emax-diag` path dependency.
- Run `cargo xtask probe --stress`, the file-mapping probes, or `--run-ignored all`.
- Write a title address, a path or title data into a record, or use game files.
- Let logging panic a GPU thread, hang the spine or remove the device.

### Gate

Run in Windows PowerShell from the feature worktree, not Git Bash, because Git Bash's `link` shadows MSVC's. Check each command's exit status on its own. Use the supplied base SHA for `$base`.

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
cargo nextest run -p emax-gpu --features synthetic-replay
cargo insta pending-snapshots --workspace
git diff --check "${base}...HEAD"
```

The schema snapshot test (`record_serializes_to_the_documented_shape`) fails until the owner accepts its snapshot. That is the only expected failure. Report it, and don't work around it.

### Hand back

Ask the branch reviewer to review `${base}..HEAD` against the design and to rerun the gate. Then report:

- the base, the branch, the reviewed SHA, and a clean `git status`;
- each task's commit and its number of review rounds;
- the p50, p99 and max table: three baseline runs, three runs of `g1_submit_p99_under_50us` and three of `g1_submit_p99_under_50us_with_frame_log` on the final SHA, all on the same machine and adapter;
- a sample `frames.jsonl` from a 3-frame synthetic replay on WARP (synthetic data only);
- whether WARP took the copy-queue timed path or the `null` path, and what the ctx7 docs said;
- the chosen `DEFAULT_TIMER_SLOTS` and writer capacity, with their reasons;
- the tail of each gate command's output, and the pending snapshot;
- the effective role settings;
- the branch reviewer's closest-look list.

The owner runs the Opus whole-branch review before any PR.
