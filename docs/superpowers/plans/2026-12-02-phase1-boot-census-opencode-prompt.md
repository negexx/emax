# Phase 1 boot census OpenCode prompt

## Launch this session

Run this block from the primary EMAX checkout in PowerShell once Session 1 has handed back a reviewed startup-imports commit. Session 2 starts on `feat/phase1-boot-census`. It uses the merged `origin/main` if available, or asks for the approved startup-imports commit. The coordinator and all three subagent roles use **OpenCode Go · DeepSeek V4.1 Flash · max**.

```powershell
$baseRef = 'origin/main'
$primary = git rev-parse --show-toplevel
if ($LASTEXITCODE -ne 0 -or -not $primary) { throw "Run from the primary EMAX checkout" }
$registeredPrimary = git worktree list --porcelain | Select-Object -First 1
if ($registeredPrimary -ne "worktree $primary") { throw "Run from the primary EMAX checkout" }
$branch = 'feat/phase1-boot-census'
$worktree = Join-Path (Split-Path -Parent $primary) 'emax-phase1-boot-census'
$stem = '2026-12-02-phase1-boot-census'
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
git grep -q 'pub fn classify_default_import' $base -- crates/emax-loader/src/bind.rs
if ($LASTEXITCODE -ne 0) {
    $baseRef = Read-Host 'Enter the approved startup-imports commit SHA from Session 1'
    if ($baseRef -notmatch '^[0-9a-fA-F]{7,40}$') { throw 'Enter the reviewed commit SHA' }
    $base = git rev-parse --verify "${baseRef}^{commit}"
    if ($LASTEXITCODE -ne 0 -or -not $base) { throw 'Approved startup commit could not be resolved' }
    git grep -q 'pub fn classify_default_import' $base -- crates/emax-loader/src/bind.rs
    if ($LASTEXITCODE -ne 0) { throw 'Approved startup commit lacks the census classifier' }
}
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
    $message = "Use the instructions under OpenCode prompt in the attached boot-census brief. Worktree setup is complete. Branch: $branch. Base SHA: $base."
    opencode --standalone run --model $selector --agent build --title 'EMAX 2 - Boot census' --file $prompt $message
    if ($LASTEXITCODE -ne 0) { throw "OpenCode run failed" }
} finally {
    $env:OPENCODE_CONFIG_CONTENT = $previousConfig
    Pop-Location
}
```

## OpenCode prompt

Coordinate the EMAX boot census slice. Read `.opencode/workflow.md`, `.opencode/agents/`, the [design](../specs/2026-12-02-phase1-boot-census-design.md), the [implementation plan](2026-12-02-phase1-boot-census.md), the A5 runbook and applicable repo rules. The user's launch authorizes Tasks 1–8. Task 9 requires the owner's confirmation of the earlier historical verdict.

### Baseline and roles

1. Confirm the session starts in the `feat/phase1-boot-census` worktree. Verify the supplied base SHA against `HEAD` and that the base exposes `emax_loader::bind::classify_default_import`. Check `git status --short`. The only expected initial changes are the three copied planning documents. Commit any changes to those documents first with `docs: add the phase 1 boot census spec and plan`.
2. Use `opencode-go/deepseek-v4.1-flash#max` for the coordinator, each fresh `implementer` and `reviewer`, and each whole-branch `branch-reviewer`. Require the same selector on fix rounds. Record the effective model and variant from session metadata, and surface a routing or inference failure before further implementation.
3. Give each subagent the worktree, branch, exact base SHA, task, starting SHA, allowed paths and required verification. Each confirms its working directory and branch before running commands.

### Work and review

- Run Tasks 1–8 in order. For each task capture red, green, restored mutation evidence, gate output, and a commit. Task 5's negative control is the behavioral red. Each fresh reviewer independently checks the task diff and runs the gate. Resolve `REQUEST_CHANGES` with a fresh implementer and reviewer.
- Stay within the plan's path ownership. Reuse the startup classifier and check both the normal and delay rows against the generated title's default bind. Verify the family and rule totals, Windows output aliases, root-image link rejection, fixed-label stdout and the local detail fence.
- Build the PowerShell observation tool from the tracked runbook. Rehearse only with the freshly generated basic image and its synthetic evidence in a fresh temp directory. Keep real title paths, old scratch runs, local scripts and raw observation evidence out of the session. A synthetic rehearsal exercises the D6 predicate. It leaves the historical record conditional.
- Commit only on this feature branch with the plan's messages and the project DeepSeek co-author trailer. Do not push or open a PR.

### Gate

Run in Windows PowerShell from the feature worktree. Check each command's exit status independently. Use the supplied base SHA for `$base`.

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
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
cargo insta pending-snapshots --workspace
git diff --check "${base}...HEAD"
```

Leave pending snapshots for the owner. Run only the filtered ignored test-title suite and skip the repo's hardware probes. After Task 7 and on the reviewed final SHA, run the plan's positive trap-entry rehearsal and refusal controls.

### Hand back

Ask the branch reviewer to compare the candidate against the recorded startup base and rerun the gate and rehearsal. Report the base, branch, reviewed SHA, clean status, task commits and review rounds, gate and rehearsal tails, effective role settings and the closest-look list. Report Task 9 as pending when the owner has yet to confirm D6. The owner handles the whole-branch Opus review before any PR. If the startup merge changes the recorded base, rerun parity on the combined head.
