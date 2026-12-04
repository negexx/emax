# Phase 1 console audio (slice H) OpenCode prompt

## Launch this session

Run this block in PowerShell from the primary EMAX checkout. It creates the `feat/phase1-console-audio` worktree from `origin/main` (which must include `501d62b`, where slice S merged), copies the three planning documents into it, and starts the session.

The coordinator and all three subagent roles use **OpenCode Go · DeepSeek V4.1 Flash · max**.

This slice runs in parallel with slices F (file I/O) and M (xmem), each in its own worktree. The three slices' file sets do not overlap. Only this slice edits `imports/mod.rs` and `lib.rs`. The plan's Global Constraints list the files this slice may edit. No local import listing is needed, because every row is spelled out in the spec.

```powershell
$baseRef = 'origin/main'
$primary = git rev-parse --show-toplevel
if ($LASTEXITCODE -ne 0 -or -not $primary) { throw "Run from the primary EMAX checkout" }
$registeredPrimary = git worktree list --porcelain | Select-Object -First 1
if ($registeredPrimary -ne "worktree $primary") { throw "Run from the primary EMAX checkout" }
$branch = 'feat/phase1-console-audio'
$worktree = Join-Path (Split-Path -Parent $primary) 'emax-phase1-console-audio'
$stem = '2026-12-04-phase1-console-audio'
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
git merge-base --is-ancestor 501d62b $base
if ($LASTEXITCODE -ne 0) { throw 'Base must include slice S (501d62b)' }
foreach ($item in $briefs) {
    if (-not (Test-Path -LiteralPath (Join-Path $primary $item) -PathType Leaf)) {
        throw "Missing planning input $item"
    }
}
git worktree add -b $branch $worktree $base
if ($LASTEXITCODE -ne 0) { throw "Worktree setup failed" }
foreach ($item in $briefs) {
    $destination = Join-Path $worktree $item
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $destination) | Out-Null
    Copy-Item -LiteralPath (Join-Path $primary $item) -Destination $destination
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
    $message = "Use the instructions under OpenCode prompt in the attached console audio brief. Worktree setup is complete. Branch: $branch. Base SHA: $base."
    opencode --standalone run --model $selector --agent build --title 'EMAX 4 - Console audio' --file $prompt $message
    if ($LASTEXITCODE -ne 0) { throw "OpenCode run failed" }
} finally {
    $env:OPENCODE_CONFIG_CONTENT = $previousConfig
    Pop-Location
}
```

## OpenCode prompt

Coordinate the EMAX console audio slice (slice H). First read:
- `.opencode/workflow.md` and `.opencode/agents/`
- `.claude/rules/loader-hle.md`, `.claude/rules/rust.md` and `.claude/rules/tests.md`
- the [design](../specs/2026-12-04-phase1-console-audio-design.md)
- the [implementation plan](2026-12-04-phase1-console-audio.md)

Use the exact rows, counts, error codes and test cases in that plan. The user's launch authorizes this implementation brief.

### Baseline and roles

1. **Check the worktree.**
   - The working directory is the feature worktree, the branch is `feat/phase1-console-audio`, and HEAD matches the provided base SHA.
   - In `git status --short`, the only changes are the three copied planning documents.
   - Commit them first, with `docs: plan phase 1 console audio`.
2. **Check the models.**
   - Verify `opencode-go/deepseek-v4.1-flash#max` in the session metadata.
   - In a fresh session per task, use the named `implementer`, then the `reviewer`. Use a fresh `branch-reviewer` at the end.
   - Pin each role to the same selector, including fixes and re-reviews.
   - Record the effective model and variant. Surface a routing or inference failure before any further implementation.
3. **Brief each subagent.** Pass it:
   - the worktree path and branch
   - the exact base
   - the task and its starting SHA
   - the plan's allowed paths
   - the evidence requirements

   Each subagent confirms its directory and branch before running commands. After launch, nothing is read from the primary checkout.

### Work and review

- **Order.** Run Tasks 1 to 4 in order using subagent-driven development. For each task, record a meaningful red result, a green result, the gate results and the commit SHA.
- **Review.** The reviewer reads the actual diff, reruns the focused checks and the gate itself, and returns `APPROVE` or `REQUEST_CHANGES`. Give concrete findings to a fresh implementer, and re-review the new SHA.
- **File ownership.** Enforce the plan's "Files you may edit" and "Never edit" lists. Slices F and M edit the never-edit files in parallel. A change outside the allowed list stops the task and is reported, never worked around.
- **Watch these.**
  - Work through the plan's Review Focus list, item by item. Each item has a pinned test in its owning task.
  - Nothing is ported, quoted or paraphrased from VIctory, Leonida or their mirrors, and no subagent searches for them. Every constant traces to the spec.
  - No HLE entry point can panic or unwind into the title, and every bring-up call the title makes returns a non-negative HRESULT.
  - The SHAPE contexts HLE never writes at or past byte 0x60 of the title's struct.
  - `tracing` events carry no paths, file names, host names or title strings.
  - The table-wide tests in `imports/mod.rs` (memory-mutation invariant, family ownership, duplicates) stay green.
- **Inputs.** Use project-owned synthetic inputs only. Never read a game folder, set `EMAX_GAME_DIR`, or run an A5 observation.
- **Commits.** Commit only on the feature branch, with the plan's messages and the project's DeepSeek co-author trailer. Do not push or open a PR.

### Gate

Run the gate in Windows PowerShell from the feature worktree. Run each command and check its exit status independently. Use the supplied base SHA for `$base`.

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

The last command must print nothing. Leave pending snapshots for the owner. Use only the filtered ignored test-title suite, and skip the repo's hardware probes.

### Hand back

After the per-task approvals, the branch reviewer reads `git diff <recorded-base-SHA>...HEAD` and reruns the gate.

The hand-back carries:
- the branch, the base and the reviewed SHA
- a clean status
- the gate tails
- role metadata
- the task commits and the review rounds
- any new `unsafe` code
- the reviewer's closest-look list
- the count check, as numbers only: 19 bound as HLE (acphal 9, xapu 5, chad 5), 0 kept traps

The owner runs the whole-branch Opus review before any PR. After F, M and H all merge, the owner reruns `census` on `main`, expecting 93 traps, and then runs the next real A5 observation.
