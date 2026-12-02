# Phase 1 C4 shader structurizer OpenCode prompt

## Launch this session

Run this block in PowerShell from the primary EMAX checkout. It opens a fresh OpenCode session in its own worktree on `feat/phase1-c4-structurizer`. The branch starts from fetched `origin/main` with the counted-loop merge from PR #25. This session can run independently of the two boot sessions.

```powershell
$baseRef = 'origin/main'
$primary = git rev-parse --show-toplevel
if ($LASTEXITCODE -ne 0 -or -not $primary) { throw "Run from the primary EMAX checkout" }
$registeredPrimary = git worktree list --porcelain | Select-Object -First 1
if ($registeredPrimary -ne "worktree $primary") { throw "Run from the primary EMAX checkout" }
$branch = 'feat/phase1-c4-structurizer'
$worktree = Join-Path (Split-Path -Parent $primary) 'emax-c4-structurizer'
$stem = '2026-12-02-phase1-c4-structurizer'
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
git merge-base --is-ancestor 856bf56 $base
if ($LASTEXITCODE -ne 0) { throw 'C4 base must include the counted-loop merge from PR #25' }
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
    $message = "Use the instructions under OpenCode prompt in the attached C4 structurizer brief. Worktree setup is complete. Branch: $branch. Base SHA: $base."
    opencode --standalone run --model $selector --agent build --title 'EMAX - C4 shader structurizer' --file $prompt $message
    if ($LASTEXITCODE -ne 0) { throw "OpenCode run failed" }
} finally {
    $env:OPENCODE_CONFIG_CONTENT = $previousConfig
    Pop-Location
}
```

## OpenCode prompt

Coordinate **stage one** of the C4 shader structurizer in EMAX. Read `.opencode/workflow.md`, the three `.opencode/agents/` profiles, `.claude/rules/shader-compiler.md`, `.claude/rules/tests.md`, `.claude/rules/rust.md`, the [design](../specs/2026-12-02-phase1-c4-structurizer-design.md), and the [implementation plan](2026-12-02-phase1-c4-structurizer.md). Use the design's proof rules and emission contract and run the plan's six tasks in order. The user's launch authorizes this implementation brief.

### Baseline and roles

1. Confirm the working directory is the feature worktree, the current branch is `feat/phase1-c4-structurizer`, and the provided base SHA matches `HEAD`. Check `git status --short`. The only expected initial changes are the three copied planning documents. Commit any changes to those documents first with `docs: plan C4 structurizer stage one`.
2. Require `opencode-go/deepseek-v4.1-flash#max` for the coordinator and every named `implementer`, `reviewer` and `branch-reviewer`, including fixes. Record the effective model and variant from session metadata. Surface routing or inference failures before continuing.
3. Give each subagent the worktree, branch, exact base, task, starting SHA, owned paths and required verification. Each one confirms its location before running commands.

### Work and review

- Follow the six tasks in the plan. Declare the actual Rust minimum and draft ADR 0007 as Proposed. Prove P1–P11 before switching the uniform path, measure instruction counts against both old hand paths while they are available, then route the generic path and run the nested-loop oracle.
- Resolve the P8 wording difference before Task 3. The design specifies pre-emission refusal for both direct special-SGPR reads and writes. Keep the plan's write fixtures and add a focused `prove` test by injecting a special-SGPR read into a synthetic IR arithmetic instruction. Check the exact error and instruction PC. Keep the existing lowering refusal as a separate check.
- The implementer records red, green and restored mutation results and commits with the plan's messages and the project DeepSeek co-author trailer. Tasks 3 and 4 include the plan's mutation tables. For Task 6, use the deliberate wrong-expected-value assertion as the negative control.
- Fresh reviewers are read-only. They inspect the actual diff, independently rerun focused checks and the gate, and audit the mutation evidence. If a repeat is needed, ask an implementer to run that mutation and restore it. A reviewer returns `APPROVE` or `REQUEST_CHANGES`; resolve findings with a fresh implementer and reviewer.
- For Tasks 3 and 5, record the test name and exact old and new error for any expectation change the coordinator approves under the plan. Keep existing differential fixtures and the EXEC path green. Stage one handles reducible uniform control flow. EXEC removal, divergent loops, wave64 and C5 memory ordering are later work.
- Use encoder-built synthetic inputs and the independent pinned HLSL oracle. Use the AMD ISA, DXIL constraints and EMAX interfaces as implementation sources. Keep third-party emulator code, real shader captures, new dependencies and new environment switches outside this slice.
- Commit only on the feature branch. Leave the primary checkout untouched and keep all changes within the plan's file map. Do not push or open a PR.

### Gate

Run in Windows PowerShell from the feature worktree. Check exit status independently for each command. Use the recorded base SHA for `$base`. Prepare the pinned DXC and validator via `cargo xtask fetch-sdks` if missing.

```powershell
$env:INSTA_UPDATE = 'no'
$env:CARGO_TARGET_DIR = Join-Path (Get-Location).Path 'target'
$env:EMAX_TEST_ADAPTER = 'warp'
Remove-Item Env:EMAX_GAME_DIR -ErrorAction SilentlyContinue
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo nextest run -p emax-shader-tests --features shader-oracle --profile ci
cargo clippy -p emax-shader-tests --all-targets --features shader-oracle -- -D warnings
cargo insta pending-snapshots --workspace
git diff --check "${base}...HEAD"
```

Leave pending snapshots for the owner. Skip hardware and file-mapping probes and use the repository's filtered selection if the branch reviewer runs the generated test-title suite from `.opencode/workflow.md`.

### Hand back

After Task 6, have a fresh branch reviewer compare the candidate against the recorded base SHA and independently rerun the gate. Resolve any findings and review the new candidate. Report the worktree and branch, exact base and final SHA, clean status, task commits, review rounds, mutation evidence, expectation changes, generic and hand-path instruction counts, tool output tails, pending snapshots, any new unsafe code, and effective model routing. Include the branch reviewer's closest-look list, with particular attention to phi liveness, predecessor order, shared return emission and the retained EXEC path. The owner handles ADR 0007 acceptance and the whole-branch Opus review before any PR.
