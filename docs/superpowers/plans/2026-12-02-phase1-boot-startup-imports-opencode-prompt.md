# Phase 1 boot startup imports OpenCode prompt

## Launch this session

Run this block from the primary EMAX checkout in PowerShell. It creates the `feat/phase1-boot-startup-imports` worktree from the fetched `origin/main` and starts Session 1. The coordinator and all three subagent roles use **OpenCode Go · DeepSeek V4.1 Flash · max**.

```powershell
$baseRef = 'origin/main'
$primary = git rev-parse --show-toplevel
if ($LASTEXITCODE -ne 0 -or -not $primary) { throw "Run from the primary EMAX checkout" }
$registeredPrimary = git worktree list --porcelain | Select-Object -First 1
if ($registeredPrimary -ne "worktree $primary") { throw "Run from the primary EMAX checkout" }
$branch = 'feat/phase1-boot-startup-imports'
$worktree = Join-Path (Split-Path -Parent $primary) 'emax-phase1-boot-startup-imports'
$stem = '2026-12-02-phase1-boot-startup-imports'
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
git merge-base --is-ancestor 6d591b4 $base
if ($LASTEXITCODE -ne 0) { throw 'Startup imports base must include the earlier import-binding merge' }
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
    $message = "Use the instructions under OpenCode prompt in the attached boot-startup-imports brief. Worktree setup is complete. Branch: $branch. Base SHA: $base. Primary checkout for Task 0 read-only inputs: $primary."
    opencode --standalone run --model $selector --agent build --title 'EMAX 1 - Startup imports' --file $prompt $message
    if ($LASTEXITCODE -ne 0) { throw "OpenCode run failed" }
} finally {
    $env:OPENCODE_CONFIG_CONTENT = $previousConfig
    Pop-Location
}
```

## OpenCode prompt

Coordinate the EMAX startup-imports slice. Read `.opencode/workflow.md`, `.opencode/agents/`, `.claude/rules/loader-hle.md`, `.claude/rules/rust.md`, `.claude/rules/tests.md`, the [design](../specs/2026-12-02-phase1-boot-startup-imports-design.md), and the [implementation plan](2026-12-02-phase1-boot-startup-imports.md). Use the exact roster and test cases in that plan. The user's launch authorizes this implementation brief.

### Baseline and roles

1. Confirm this session's working directory is the feature worktree, the current branch is `feat/phase1-boot-startup-imports`, and the provided base SHA matches HEAD. Check `git status --short` before editing. The only expected initial changes are the three copied planning documents. Commit any changes to those documents first with `docs: plan phase 1 boot startup imports`.
2. Verify `opencode-go/deepseek-v4.1-flash#max` in the session metadata. In a fresh session per task, use the named `implementer`, then `reviewer`. Use a fresh `branch-reviewer` at the end. Pin each role to the same selector, including fixes and re-reviews. Record effective model and variant, and surface a routing or inference failure before further implementation.
3. Pass each subagent the worktree path, branch, exact base, task, task starting SHA, allowed paths and evidence requirements. Each confirms its directory and branch before running commands. The primary checkout is read-only and the only inputs needed from it after launch are Task 0's two explicitly named diff paths.

### Work and review

- Run Tasks 0–7 in order using subagent-driven development. For each task record a meaningful red result, a green result, the restored mutation control, the gate results and commit SHA. For the new fixture, the missing artifact is setup evidence and the removed-row child trap is the behavioral control.
- The reviewer checks the actual diff, independently reruns focused checks and the gate, and returns `APPROVE` or `REQUEST_CHANGES`. Feed concrete findings to a fresh implementer and rereview the new SHA.
- Enforce the plan's path ownership, including the generated fixture and its single launcher test file. Keep startup and overlay ownership boundaries in the existing wrappers. Check both passthrough variants for memory-mutation bypasses. Verify the environment and argv exclusions, required-export traps, and retained versus temporary System32 module ownership.
- Use only project-owned synthetic inputs. Read only the scoped paths. Keep real-title and earlier A5 evidence out of agent context. Use the existing test-title generator and dedicated child. Assert the bound rule before invoking a test slot.
- Commit only on the feature branch with the plan's messages and the project DeepSeek co-author trailer. Do not push or open a PR.

### Gate

Run in Windows PowerShell from the feature worktree. Run each command and check its exit status independently. Use the supplied base SHA for `$base`.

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
cargo fmt --manifest-path test-titles/basic/Cargo.toml -- --check
cargo xtask policy
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
cargo insta pending-snapshots --workspace
git diff --check "${base}...HEAD"
```

Leave pending snapshots for the owner. Use only the filtered ignored test-title suite and skip the repo's hardware probes in this slice.

### Hand back

After the per-task approvals, the branch reviewer reads `git diff <recorded-base-SHA>...HEAD` and reruns the gate. Hand back the branch, base and reviewed SHA, clean status, gate tails, role metadata, task commits, review rounds, any new unsafe code, and the reviewer's closest-look list. Report the exact classifier interface and reviewed startup SHA for census. The owner handles the whole-branch Opus review before any PR and operates the next real A5 observation.
