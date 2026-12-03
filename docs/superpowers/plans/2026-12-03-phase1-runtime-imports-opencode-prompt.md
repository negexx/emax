# Phase 1 runtime imports (slice R) OpenCode prompt

## Launch this session

Run this block in PowerShell from the primary EMAX checkout.

It creates the `feat/phase1-runtime-imports` worktree from the import-family split. Until that split is merged, the base is the local `refactor/hle-import-families` branch. Once it is merged, set `$baseRef = 'origin/main'`. The block then starts the session.

The coordinator and all three subagent roles use **OpenCode Go · DeepSeek V4.1 Flash · max**.

The block also copies the local import listing into the worktree's `target/`. The listing is gitignored, stays local, and is never committed.

Slice K runs in parallel in its own worktree, and the two slices' file sets do not overlap.

```powershell
$baseRef = 'refactor/hle-import-families'
$primary = git rev-parse --show-toplevel
if ($LASTEXITCODE -ne 0 -or -not $primary) { throw "Run from the primary EMAX checkout" }
$registeredPrimary = git worktree list --porcelain | Select-Object -First 1
if ($registeredPrimary -ne "worktree $primary") { throw "Run from the primary EMAX checkout" }
$branch = 'feat/phase1-runtime-imports'
$worktree = Join-Path (Split-Path -Parent $primary) 'emax-phase1-runtime-imports'
$stem = '2026-12-03-phase1-runtime-imports'
$prompt = "docs/superpowers/plans/$stem-opencode-prompt.md"
$briefs = @(
    "docs/superpowers/specs/$stem-design.md"
    "docs/superpowers/plans/$stem.md"
    $prompt
)
$listing = 'target/boot-imports/round2-imports.csv'
if (Test-Path -LiteralPath $worktree) { throw "Worktree path already exists" }
git show-ref --verify --quiet "refs/heads/$branch"
if ($LASTEXITCODE -eq 0) { throw "Feature branch already exists" }
git fetch origin
if ($LASTEXITCODE -ne 0) { throw "Fetch failed" }
$base = git rev-parse --verify "${baseRef}^{commit}"
if ($LASTEXITCODE -ne 0 -or -not $base) { throw "Base could not be resolved" }
git merge-base --is-ancestor 1c1cabe $base
if ($LASTEXITCODE -ne 0) { throw 'Runtime imports base must include the import-family split (1c1cabe)' }
foreach ($item in $briefs + $listing) {
    if (-not (Test-Path -LiteralPath (Join-Path $primary $item) -PathType Leaf)) {
        throw "Missing planning input $item"
    }
}
git worktree add -b $branch $worktree $base
if ($LASTEXITCODE -ne 0) { throw "Worktree setup failed" }
foreach ($item in $briefs + $listing) {
    $destination = Join-Path $worktree $item
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $destination) | Out-Null
    Copy-Item -LiteralPath (Join-Path $primary $item) -Destination $destination
}
Push-Location -LiteralPath $worktree
try {
    git check-ignore -q $listing
    if ($LASTEXITCODE -ne 0) { throw "The import listing would not be ignored in the worktree" }
} finally { Pop-Location }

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
    $message = "Use the instructions under OpenCode prompt in the attached runtime-imports brief. Worktree setup is complete. Branch: $branch. Base SHA: $base. The local import listing is at $listing inside this worktree."
    opencode --standalone run --model $selector --agent build --title 'EMAX 1 - Runtime imports' --file $prompt $message
    if ($LASTEXITCODE -ne 0) { throw "OpenCode run failed" }
} finally {
    $env:OPENCODE_CONFIG_CONTENT = $previousConfig
    Pop-Location
}
```

## OpenCode prompt

Coordinate the EMAX runtime-imports slice (slice R). First read:
- `.opencode/workflow.md` and `.opencode/agents/`
- `.claude/rules/loader-hle.md`, `.claude/rules/rust.md` and `.claude/rules/tests.md`
- the [design](../specs/2026-12-03-phase1-runtime-imports-design.md)
- the [implementation plan](2026-12-03-phase1-runtime-imports.md)

Use the exact rows, counts, exceptions and test cases in that plan. The user's launch authorizes this implementation brief.

### Baseline and roles

1. **Check the worktree.**
   - The working directory is the feature worktree.
   - The branch is `feat/phase1-runtime-imports`.
   - HEAD matches the provided base SHA.
   - In `git status --short`, the only expected changes are the three copied planning documents. The listing under `target/` is ignored and does not appear.
   - Commit the three documents first, with `docs: plan phase 1 runtime imports`.
2. **Check the models.**
   - Verify `opencode-go/deepseek-v4.1-flash#max` in the session metadata.
   - In a fresh session per task, use the named `implementer`, then the `reviewer`. Use a fresh `branch-reviewer` at the end.
   - Pin each role to the same selector, including fixes and re-reviews.
   - Record the effective model and variant. Surface a routing or inference failure before any further implementation.
3. **Brief each subagent.** Pass it:
   - the worktree path and branch
   - the exact base
   - the task and the task's starting SHA
   - the plan's allowed paths
   - the evidence requirements

   Each subagent confirms its directory and branch before running commands. After launch, nothing is read from the primary checkout.

### Work and review

- **Order.** Run Tasks 1–6 in order using subagent-driven development.
  - For each task, record a meaningful red result, a green result, the gate results and the commit SHA.
  - For the fixture task, the missing artifact is setup evidence. The trapped `_configure_narrow_argv` row in the pre-task run is the behavioral control.
- **Review.** The reviewer reads the actual diff, reruns the focused checks and the gate itself, and returns `APPROVE` or `REQUEST_CHANGES`. Give concrete findings to a fresh implementer, and re-review the new SHA.
- **File ownership.** Enforce the plan's ownership. Slice K edits these in parallel, and R must never touch them:
  - `api_core.rs`, `ext_ms.rs` and `kernelx*`
  - `imports/mod.rs`, `platform.rs` and `title.rs`
  - any `Cargo.toml`
  - non-test loader code

  In `bind.rs`, change only the `#[cfg(test)]` cases that name a moved symbol. Switch each to a still-trapped name; never delete a case.
- **Watch these.**
  - The 17 kept traps must stay unbound: the terminating names, and the file names left for slice F.
  - `_CxxThrowException` uses the title's base only when `contains` says so.
  - argv is narrowed with `CP_ACP` and `?` as the default character.
  - The table-wide memory-mutation invariant must stay green untouched.
- **The local listing** (`target/boot-imports/round2-imports.csv`) is input only.
  - Read it to derive the rows.
  - Never commit it, copy it outside `target/`, paste it into a commit message, log or hand-back, or quote its rows.
  - Hand-back reports give counts only.
- **Other inputs.** Use only project-owned synthetic inputs otherwise. Never read a game folder, set `EMAX_GAME_DIR`, or run an A5 observation.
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
cargo fmt --manifest-path test-titles/basic/Cargo.toml -- --check
cargo xtask policy
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
cargo insta pending-snapshots --workspace
git diff --check "${base}...HEAD"
git ls-files target
```

The last command must print nothing. Leave pending snapshots for the owner. Use only the filtered ignored test-title suite, and skip the repo's hardware probes in this slice.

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
- the plan's count check, as numbers only: 259 forwards (128 CRT, 131 msvc), 4 HLE, 4 stubs, 17 kept traps

The owner runs the whole-branch Opus review before any PR. After both R and K merge, the owner runs the next real A5 observation.
