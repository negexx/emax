# Phase 1 C4 stage two OpenCode prompt

## Launch this session

Run this block in PowerShell from the primary EMAX checkout. It can run alongside the boot census and the frame-log session. It creates `feat/phase1-c4-stage-two` from `origin/main`, which must contain `ddc7d8a` (C4 stage one), and copies in the approved spec, the plan and this prompt. The coordinator and all three subagent roles use **OpenCode Go · DeepSeek V4.1 Flash · max**.

```powershell
$baseRef = 'origin/main'
$primary = git rev-parse --show-toplevel
if ($LASTEXITCODE -ne 0 -or -not $primary) { throw "Run from the primary EMAX checkout" }
$registeredPrimary = git worktree list --porcelain | Select-Object -First 1
if ($registeredPrimary -ne "worktree $primary") { throw "Run from the primary EMAX checkout" }
$branch = 'feat/phase1-c4-stage-two'
$worktree = Join-Path (Split-Path -Parent $primary) 'emax-c4-stage-two'
$stem = '2026-12-02-phase1-c4-stage-two'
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
if ($LASTEXITCODE -ne 0) { throw "Base lacks C4 stage one (ddc7d8a)" }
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
    $message = "Use the instructions under OpenCode prompt in the attached C4 stage two brief. Worktree setup is complete. Branch: $branch. Base SHA: $base."
    opencode --standalone run --model $selector --agent build --title 'EMAX 3 - C4 stage two' --file $prompt $message
    if ($LASTEXITCODE -ne 0) { throw "OpenCode run failed" }
} finally {
    $env:OPENCODE_CONFIG_CONTENT = $previousConfig
    Pop-Location
}
```

## OpenCode prompt

Implement the EMAX C4 stage two slice. Design and planning are finished and approved. Do not brainstorm, redesign or re-plan. Read `.opencode/workflow.md`, `.opencode/agents/`, the [design](../specs/2026-12-02-phase1-c4-stage-two-design.md), the [implementation plan](2026-12-02-phase1-c4-stage-two.md), ADR 0005, ADR 0007 and the repo rules under `.claude/rules/`. The launch authorizes Tasks 1–9 of the plan. Where the plan and the design disagree, the design wins: stop and report the conflict instead of choosing.

### Baseline and roles

1. Confirm that the session is in the `feat/phase1-c4-stage-two` worktree, that `HEAD` equals the supplied base SHA, and that `git status --short` shows only the three copied planning documents. Commit them first with `docs: add the C4 stage two spec and plan`.
2. Use `opencode-go/deepseek-v4.1-flash#max` for the coordinator, every fresh `implementer` and `reviewer`, and the `branch-reviewer`, including fix rounds. Record the effective model and variant from session metadata. Surface any routing or inference failure before going on.
3. Give each subagent the worktree, branch, base SHA, task number, starting SHA, the plan's allowed paths for that task, and its verification commands. Each one confirms its working directory and branch before it runs anything.

### Work and review

- Run Tasks 1–9 in order, one fresh implementer per task. For each task, capture: the red run, the green run, the restored-mutation evidence (for Tasks 4 and 5: disabling each Q rule makes its `q<n>_…` control fail), the task's verification output, and a commit with the plan's message.

  A fresh reviewer then checks the task diff against the design and reruns the task's verification. Resolve `REQUEST_CHANGES` with a fresh implementer and a fresh reviewer.
- Stay inside the plan's file ownership:
  - `crates/emax-shader/src/lower/**`
  - `crates/emax-shader/src/ir/uniformity.rs`
  - `crates/emax-shader/tests/**`
  - `crates/emax-shader-tests/**`
  - the spec, the plan
  - `.claude/docs/decisions/0008-*`
  - `crates/emax-shader/src/dxil/opt.rs`, only in Task 9 and only for the four pre-approved size passes

  Stop and report if any task seems to need `ir/mod.rs`, another `dxil/**` file, or a file owned by the parallel slices (`emax-launcher`, `emax-core`, `xtask`, `docs/runbooks`, `tools`, `emax-diag`, `emax-gpu`).
- Task 2 must confirm the VOPC "inactive lanes write 0" reading in AMD's RDNA2 ISA document before relying on it. If the document disagrees, stop and report.
- Never edit an existing `c4_*` test, `uniform_instruction_counts_are_pinned`, or `a_phi_read_only_as_a_preserved_value_is_not_materialized`.
- The slice must never ship the larger code for a shape. Task 9 retires the hand path when generic ≤ hand. Otherwise it keeps the hand path only for the smaller shape and records the gap in the spec.
- Commit only on this feature branch, using conventional commits and the project's DeepSeek co-author trailer. Do not push, open a PR or merge.

### Never

- Accept `insta` snapshots. Leave `.snap.new` files for the owner.
- Add a dependency or an `EMAX_*` switch.
- Run `cargo xtask probe --stress`, the file-mapping probes, or `--run-ignored all`.
- Use game files, dumps or captured title memory. All shader inputs are synthetic and built with the encoder.
- Approximate a refused form instead of returning a typed `ShaderError`.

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
cargo nextest run -p emax-shader-tests --features shader-oracle
cargo +1.88 check --workspace --all-targets
cargo insta pending-snapshots --workspace
git diff --check "${base}...HEAD"
```

### Hand back

Ask the branch reviewer to review `${base}..HEAD` against the design and to rerun the gate. Then report:

- the base, the branch, the reviewed SHA, and a clean `git status`;
- each task's commit and its number of review rounds;
- the Q-rule mutation table (rule → control → fails when disabled: yes/no);
- the instruction-count table (hand vs. generic, wave32 and wave64), and whether `recognize_exec`/`build_exec` were deleted or kept for a named shape;
- whether `opt.rs` changed, with the before and after counts for every pinned fixture;
- the source and section for the VOPC inactive-lane reading;
- the tail of each gate command's output, and any pending snapshots;
- the effective role settings;
- the branch reviewer's closest-look list.

ADR 0008 stays Proposed for the owner. The owner runs the Opus whole-branch review before any PR.
