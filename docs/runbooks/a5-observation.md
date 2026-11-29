# A5 observation runbook

**Date** 2026-11-28

**Status** Implementation documentation for one local A5b observation. The real-title attempt is a separate operator action; this page does not authorize it.

**Verification** active: the owner accepted the inspect v2 snapshot in `b3085c9`, and the filtered `test_title` suite is 22/22 at `bf39f82`. The earlier `4031acc` 21/22 result is retained as dated history. See [Verification](#verification).

## Prerequisites

- One supplied x64 title EXE, already on disk and readable. This runbook does not acquire, extract, decrypt or copy a title; it consumes a file the operator already has. The EXE must sit directly under the title root: `--exe` takes a bare file name at the title root, and a nested EXE is not selectable.
- A launch account with read-only access to the title directory, including create, write and delete denial, and the same for any copy used. The release binaries are built first in the operator account; the launch account only reads the workspace and `target\release`, and must not run `cargo` or write `target\`. Run the entire launch PowerShell session as that account, without elevation, and use the same identity for `inspect` and `run`; the checks below are only meaningful under the identity that runs the launcher. The account needs write access only to the evidence and scratch directories.
- Two writable private directories under `%LOCALAPPDATA%`, outside the repository and the title directory: one for evidence and one for scratch. `%LOCALAPPDATA%` is per-user; if its ACLs allow other accounts, restrict both directories to the launch account before use. Do not use a share, a mapped drive, a repository subdirectory or a title subdirectory.
- Windows 11 x64, Rust stable with the MSVC x64 toolchain, PowerShell 7+, `cargo-nextest` and `cargo-insta`, and a tree at `bf39f82` or later with the A5b implementation and the accepted inspect v2 snapshot (`b3085c9`). Do not start the real attempt on a gate with a pending snapshot.
- Evidence, logs and scratch stay local. No game data, raw report, path or import list enters the repository, an issue, a chat or a CI artifact.

## Select the EXE

Set `$titleExe` to the bare file name of the selected EXE at the title root. Inspect and run the same `$titleDir` and `$titleExe`; if a copy is used, it must be a byte-for-byte copy with the same read-only ACL, and inspect and run the copy, never the original. Do not change either value between commands.

After `inspect`, require exactly one report entry whose `path` equals `$titleExe` and whose `result` is `ok`. A nested EXE is not eligible: `--exe` rejects a path, so `run` would join the name to the title root and either fail or run a different file.

The inspected image must be the run image because `inspect` is the only static eligibility check for layout, preferred base, unwind/load-config support and the A5a caps. Running another image bypasses that check, and the D6 record would describe an image that was never inspected.

## Prepare the session

### Build first (operator account)

Run from the workspace root before switching to the launch account. The build writes `target\`; do not run it as the launch account.

```powershell
cargo build -p emax-launcher --release --bins
if ($LASTEXITCODE -ne 0) { throw "launcher build failed" }
```

### Launch-account session

Start a dedicated, non-elevated PowerShell session as the launch account. `$titleDir` and `$titleExe` are assigned privately and never recorded. The release binaries from the build above must be readable here.

```powershell
$stamp = Get-Date -Format 'yyyy-MM-dd-HHmmss'
$evidenceDir = Join-Path $env:LOCALAPPDATA ('emax\evidence\' + $stamp)
$scratchRoot = Join-Path $env:LOCALAPPDATA ('emax\scratch\' + $stamp)

$launcher = Join-Path (Get-Location) 'target\release\emax-launcher.exe'
$hostExe = Join-Path (Split-Path -Parent $launcher) 'emax-host.exe'
if (-not (Test-Path -LiteralPath $launcher)) { throw "missing $launcher" }
if (-not (Test-Path -LiteralPath $hostExe)) { throw "missing $hostExe; build --bins" }

$inspectReport = Join-Path $evidenceDir 'report.json'
$runReport = Join-Path $evidenceDir 'run-report.json'
$summaryReport = Join-Path $evidenceDir 'a5-summary.json'
$inspectLog = Join-Path $evidenceDir 'inspect.log'
$runLog = Join-Path $evidenceDir 'run.log'
$summaryLog = Join-Path $evidenceDir 'summary.log'

$env:TEMP = $scratchRoot
$env:TMP = $scratchRoot
```

Both binaries come from the operator-account build: the launcher locates `emax-host.exe` beside itself. Do not mix a debug host with a release launcher or copy only one binary. The run's scratch is a unique subdirectory of `$scratchRoot\emax-run\` named with the launcher pid, a nonce and a counter; the host writes `emax-boot.json` and the TLS carrier there. Always pass the `--out` paths above; do not use the command defaults (`report.json` for inspect, `run-report.json` for run, and `a5-summary.json` beside the input for summarize). If an output basename is changed, keep it under `$evidenceDir`.

Check that both writable directories are outside the repository and the title directory. Then, under the launch identity, verify the title directory's effective ACL before creating any probe: run `icacls $titleDir` and require a `(DENY)` entry for the launch identity that covers delete (`D`, or `DE`/`DC`) as well as add-file/write (`WD`, `W`, `M` or `F`). If either deny is absent or unreadable, stop before creating the probe; do not create a file in a directory where delete denial is not backed by an ACL-verified add-file/write denial.

```powershell
function Test-Inside([string]$Path, [string]$Root) {
    $p = [IO.Path]::GetFullPath($Path).TrimEnd('\')
    $r = [IO.Path]::GetFullPath($Root).TrimEnd('\')
    return ($p -ieq $r) -or $p.StartsWith($r + '\', [StringComparison]::OrdinalIgnoreCase)
}

$repo = (Get-Location).Path
$titleFull = (Resolve-Path -LiteralPath $titleDir).Path
foreach ($dir in @($evidenceDir, $scratchRoot)) {
    if (Test-Inside $dir $repo) { throw "evidence or scratch is inside the repository: $dir" }
    if (Test-Inside $dir $titleFull) { throw "evidence or scratch is inside the title directory: $dir" }
}
[void][IO.Directory]::CreateDirectory($evidenceDir)
[void][IO.Directory]::CreateDirectory($scratchRoot)

whoami
$acl = icacls $titleDir
$acl
$identity = [Security.Principal.WindowsIdentity]::GetCurrent().Name
$denyLine = $acl | Where-Object {
    $_.IndexOf($identity, [StringComparison]::OrdinalIgnoreCase) -ge 0 -and
    $_.IndexOf('(DENY)', [StringComparison]::OrdinalIgnoreCase) -ge 0
}
if (-not $denyLine) { throw "no visible deny ACE for $identity; verify delete denial before probing" }
if (-not ($denyLine -match '\((DENY|I)\)(?:\(I\))?\([^)]*\b(D|DE|DC|M|F)\b')) {
    throw "the visible deny ACE does not list delete for $identity; stop before probing"
}
if (-not ($denyLine -match '\((DENY|I)\)(?:\(I\))?\([^)]*\b(WD|W|M|F)\b')) {
    throw "the visible deny ACE does not deny add-file/write for $identity; stop before probing"
}

$probe = Join-Path $titleDir ('.emax-write-probe-' + [guid]::NewGuid().ToString('N'))
$denied = $false
try {
    [IO.File]::WriteAllText($probe, '')
} catch [System.UnauthorizedAccessException] {
    $denied = $true
} catch {
    throw "write probe failed for a non-permission reason: $($_.Exception.Message)"
}
if (-not $denied) {
    try {
        Remove-Item -LiteralPath $probe -Force -ErrorAction Stop
    } catch {
        Write-Warning "probe file remains at $probe; remove it under an account that can delete, then stop"
    }
    throw "the launch account can create/write in the title directory; stop"
}
```

`icacls` and the probe output stay local. The printed deny ACE is the delete and add-file/write check; the probe is the final create/write check. If effective access differs and create/write succeeds, the removal warns when a delete denial leaves the file, and the script stops. A non-permission probe failure throws with its reason; do not continue. `inspect` below is the read check; it must succeed under the same identity.

## Inspect and stop rule

```powershell
& $launcher inspect $titleDir --out $inspectReport *> $inspectLog
$inspectStatus = $LASTEXITCODE
if ($inspectStatus -ne 0) { throw "inspect failed with $inspectStatus; see $inspectLog" }

$inspect = Get-Content -LiteralPath $inspectReport -Raw | ConvertFrom-Json
if ($inspect.schema_version -ne 2) { throw "unexpected inspect schema version" }
$selected = @($inspect.images | Where-Object { $_.path -ieq $titleExe })
if ($selected.Count -ne 1) { throw "the selected EXE is not exactly one root image" }
if ($selected[0].result -ne 'ok') { throw "the selected image did not parse; stop" }
if ($selected[0].machine -ne '0x8664') { throw "the selected image is not x64; stop" }

$readiness = $selected[0].loader_readiness
if ($readiness.state -ne 'static_eligible') {
    $readiness.blockers | ConvertTo-Json -Compress
    throw "the selected image is not statically eligible; stop"
}
```

`inspect` can exit `0` while an individual image is reported with `result: "error"`, so check the selected entry, not only the exit code. `result: "ok"` means the headers parsed, not that the image is eligible: `loader_readiness` decides that. Confirm the selected entry's `machine` is `0x8664`, its `layout` is present, and its preferred base is reported.

Inspect v2 is `schema_version: 2`. `loader_readiness` is static eligibility only: it replays the checks `boot` makes from the image bytes before it needs the address space. Reservation, commit, export binding, section protection, unwind registration and the TLS carrier remain for the run. A directory error is reported on its own field; when the loader consumes that directory, the same failure also appears as a readiness blocker.

Do not run the title if `loader_readiness.state` is absent or is not `static_eligible`. The blocker categories are:

- `layout`
- `prefix` (the headers or section table do not fit boot's 64 KiB prefix)
- `load_config`, with an optional nested `feature` object whose own `feature` token is `guard_flags` (with `flags`), `guard_table` (with `field`), `dynamic_relocations`, `hybrid_machine`, or `security_cookie_unbacked` (with `va`)
- `relocations`
- `imports`
- `tls`
- `tls_block`
- `tls_index`
- `tls_callback`
- `unwind`
- `entry_point`

If any blocker is present, do not execute `run`. Preserve `$inspectReport` and `$inspectLog`, record D6 open with the loader readiness blocker, and stop. Do not retry with `--relocate`, a different timeout or a different EXE.

A preferred-base reservation failure appears only after the host starts. It is a boot-time refusal, not an inspect result; the host refuses before native execution. Keep the refusal report, summarize it, and apply row 2 of the decision table. Do not rerun to force a different base.

## Run and summarize

```powershell
& $launcher run $titleDir --exe $titleExe --require-preferred --timeout 120 --out $runReport *> $runLog
$runStatus = $LASTEXITCODE
if (-not (Test-Path -LiteralPath $runReport)) {
    throw "no run report was produced (launcher exit $runStatus); record a protocol blocker"
}

& $launcher summarize $runReport --out $summaryReport *> $summaryLog
$summaryStatus = $LASTEXITCODE
if ($summaryStatus -ne 0) { Write-Warning "summarize failed with $summaryStatus; see $summaryLog" }
if ($summaryStatus -eq 0 -and -not (Test-Path -LiteralPath $summaryReport)) {
    Write-Warning "summarize wrote no summary; record a protocol finding"
}

$run = Get-Content -LiteralPath $runReport -Raw | ConvertFrom-Json
if ($run.schema_version -ne 2) { throw "unexpected run schema version; stop" }
if ($run.title_exe -ine $titleExe) { throw "the run report does not name the selected EXE; stop" }

$trap = $run.first_trap
$trapRow = $null
if ($null -ne $trap) {
    $trapRow = $run.imports | Where-Object { $_.id -eq $trap.import } | Select-Object -First 1
}

# 0xE0A00002, the reserved unresolved-import status; decimal avoids PowerShell's signed Int32 hex literal.
$unresolvedImport = [uint32]3768582146
$d6Checks = @(
    ($run.schema_version -eq 2),
    ($run.protocol_complete -eq $true),
    ($null -eq $run.protocol_fault),
    ($null -eq $run.incomplete),
    ($run.timed_out -eq $false),
    ($run.exception_like_exit -eq $false),
    ($null -eq $run.damage),
    ($null -eq $run.refusal),
    ($run.mapped -eq $true),
    ($run.relocated -eq $false),
    ($run.preferred_base -eq $run.actual_base),
    ($run.import_count -eq @($run.imports).Count),
    ($run.outcome -eq 'trapped'),
    ($null -ne $trap),
    ($trap.kind -eq 'unresolved_import'),
    ($null -ne $trapRow),
    ($trapRow.rule -eq 'trap'),
    ($run.child_exit_code -eq $run.exit_code),
    ($run.exit_code -eq $unresolvedImport)
)
$d6 = -not ($d6Checks -contains $false)
$d6

$summary = $null
if (Test-Path -LiteralPath $summaryReport) {
    try { $summary = Get-Content -LiteralPath $summaryReport -Raw | ConvertFrom-Json }
    catch { Write-Warning "cannot read the summary: $($_.Exception.Message)" }
}
if ($null -ne $summary) {
    $runTrapKind = if ($null -ne $run.first_trap) { $run.first_trap.kind } else { $null }
    $summaryChecks = @(
        ($summary.schema_version -eq 1),
        ($summary.outcome -eq $run.outcome),
        ($summary.incomplete -eq ($null -ne $run.incomplete)),
        ($summary.exit_code -eq $run.exit_code),
        ($summary.child_exit_code -eq $run.child_exit_code),
        ($summary.mapped -eq $run.mapped),
        ($summary.relocated -eq $run.relocated),
        ($summary.protocol_complete -eq $run.protocol_complete),
        ($summary.timed_out -eq $run.timed_out),
        ($summary.exception_like_exit -eq $run.exception_like_exit),
        ($summary.saturation_possible -eq $run.saturation_possible),
        ($summary.first_trap_kind -eq $runTrapKind)
    )
    $summaryAgrees = -not ($summaryChecks -contains $false)
    if ($d6) {
        $summaryAgrees = $summaryAgrees -and ($summary.verified -eq $true) -and ($null -ne $summary.first_unresolved)
    }
    if (-not $summaryAgrees) { Write-Warning "summary disagrees with the raw report; record a protocol finding" }
}
```

`--require-preferred` is mandatory for this observation; `--relocate` conflicts with it and the CLI rejects the combination. The default timeout is 120 seconds; the value must be a positive integer. Append `--` and the private title arguments after `--out` only when the title needs them.

The host command line is `<host> -- <title args>`. The title's `GetCommandLineW` sees that whole line, so the argument after `--` is what the title reads; do not assume the title sees its own EXE as `argv[0]`. The generated fixture parses its mode after the host's ` -- ` separator.

A produced run report is a run result, not automatically a launcher failure. A confirmed outcome returns the verified title/host status; a parent timeout returns `0xE0A00004`; a launcher or protocol failure returns `1`; a usage error returns `2`. `child_exit_code` preserves the raw code the child ended with, even when `exit_code` differs. PowerShell renders a native exit code as a signed `Int32`, so a reserved code above `0x7FFF_FFFF` can appear negative; read the unsigned value from the run report rather than comparing the console number directly.

The run report is `schema_version: 2`. Its fixed fields are:

| Field | Values / use |
|---|---|
| `outcome` | `returned`, `trapped`, `refused`, `timed_out`, `unconfirmed_exit`, `unknown_exit`, `protocol_damage` |
| `refusal` | `preferred_base_unavailable`, `relocation_unavailable`, `image_over_cap`, `tls_block_over_cap`, `unsupported_load_config`, `unsupported_image`, `prefix_changed`, `mapping_failed`, `binding_failed`, `manifest_over_budget`; otherwise `null` |
| `damage` | `manifest_fault`, `missing_terminal_frame`, `missing_snapshot`, `snapshot_too_short`, `unknown_terminal_kind`, `terminal_out_of_range`, `terminal_rule_mismatch`, `return_status_mismatch`, `trap_status_mismatch`, `refusal_status_mismatch`, `refusal_with_runtime_evidence`, `inconsistent_mapping`; otherwise `null` |
| `incomplete` | `null` for a confirmed outcome; otherwise `reason` is `missing_confirmation` or `report_budget`, with `limit` on a budget overrun |
| `first_trap.kind` | `unresolved_import` or `stub_panic`; `first_trap.import` is the zero-based manifest id |
| `imports[].rule` | `hle`, `system_dll`, `stub`, `passthrough_unavailable`, `trap` |
| `protocol_fault` | a short manifest-fault diagnostic with no input text, or `null` |
| `host_diagnostic` | the host's bounded one-line stderr text; local only |

`mapped`, `preferred_base`, `actual_base`, `relocated` and `import_count` describe the mapping; `imports[]` carries `id`, `dll`, `import`, `rule` and `calls`; `stub_total` and `stub_calls` are counts and `saturation_possible` flags a possibly truncated one (a saturated count does not invalidate a verified terminal event); `traps[]` is the local display text for the first trap; `startup_frames`, `wire_bytes` and `retained_bytes` are protocol metrics.

A status code alone cannot establish a trap, a return or a crash. The run report's `outcome`, `first_trap` and raw `child_exit_code` are the evidence.

Run `summarize` on every produced report, including a partial one. Its default output is `a5-summary.json` beside the input, and it refuses to overwrite the input; keep the explicit `--out` above. Summary v1 carries `outcome`, `verified`, `incomplete`, `exit_code`, `child_exit_code`, `mapped`, `relocated`, `protocol_complete`, `timed_out`, `saturation_possible`, `exception_like_exit`, `import_count`, `stub_total`, `traps`, `first_trap_kind`, `first_unresolved`, `rules` and `modules`. The module buckets are `kernel32.dll`, `kernelbase.dll`, `kernelx.dll`, `xgameruntime.dll`, `d3d12_x.dll`, `xaudio2_9.dll` and `other`; unknown strings are never copied. `first_unresolved` is present only for a verified unresolved trap.

The no-report branch throws with the launcher exit code; record that as a protocol blocker and do not hand-write a report. If `summarize` exits non-zero, keep the raw report local and record the summary failure as a protocol finding; the raw report still decides D6. The script reads `$summaryReport` and compares the summary's outcome, incomplete, exit, child-exit, mapped, relocated, protocol, timeout, exception-like, saturation and first-trap-kind fields with the raw report, plus `verified` and `first_unresolved` when `$d6` is true. A mismatch warns and is a protocol finding; the raw report still decides D6. Do not rerun to change a result. If a second attempt is authorized, use a new timestamped evidence directory and record it separately.

## D6 predicate

D6 is the intermediate loader gate and is open before the attempt. It stays open until one complete run report satisfies all three:

1. **Mapped image.** The report is `schema_version: 2`, `protocol_complete: true`, `protocol_fault: null`, `incomplete: null`, `timed_out: false`, `exception_like_exit: false`, `damage: null` and `refusal: null`. It says the image was mapped: `mapped: true`, `relocated: false`, `preferred_base` equals `actual_base`, and `import_count` equals the manifest row count.
2. **Verified `unresolved_import` terminal event.** `outcome: "trapped"`, `first_trap.kind: "unresolved_import"`, and `first_trap.import` names a row in the complete `imports[]` whose `rule` is `"trap"`. When the summary exists, `verified: true` and a non-null `first_unresolved` are the expected cross-check; a disagreement is a protocol finding, and the raw report still decides D6. A raw status code or a claimed trap without the complete row is not evidence.
3. **Matching host exit status.** `child_exit_code` equals `exit_code` equals `0xE0A00002`, the reserved unresolved-import status; the launcher returns that status and the report preserves the raw child code.

An inspect-only result, a summary aggregate, a partial report or a raw status code is not sufficient evidence for any of the three. D6 stays open until a complete report satisfies all three. The first D3D12.X call and the phase 1 menu gate are later milestones and are not assessed here.

## Decision table

| Observation | Record |
|---|---|
| Complete manifest and snapshot, mapped image, first unresolved-import terminal event, matching child status | D6 met |
| Unsupported feature, bad layout or preferred-base reservation failure | D6 open, loader readiness blocker |
| Timeout, panic, early or exception-like exit, no matching terminal evidence, or incomplete report | D6 open, verified outcome or protocol blocker |
| Title returns without an unresolved-import event | D6 open, return observed |

Only the first row is D6 met; `$d6` above is that row's check. Rows 2–4 keep D6 open and preserve the local evidence:

- Row 1: `outcome: "trapped"`, `first_trap.kind: "unresolved_import"`, the row's `rule: "trap"`, and the D6 checks above.
- Row 2: inspect `loader_readiness.state: "blocked"` with one of the categories above; or `outcome: "refused"` with a `refusal` token. A refusal has `mapped: false` and both exit fields at `0xE0A00001`.
- Row 3: `timed_out: true`; `outcome` is `unconfirmed_exit`, `unknown_exit` or `protocol_damage`; `exception_like_exit: true`; `protocol_complete: false`; `incomplete` is non-null (`missing_confirmation` or `report_budget`); `damage` is non-null; or a confirmed `first_trap.kind: "stub_panic"`.
- Row 4: `outcome: "returned"`.

A partial report is still summarized and recorded; do not discard it.

## Dry run and synthetic gate

The dry run is the generated-title part of the gate, not the real title. It uses the synthetic image and the same launcher and host path.

```powershell
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
```

`cargo xtask gen-test-title` builds `target\test-titles\basic\basic.exe`. The filtered generated-title selection covers the preferred and relocated happy paths, the title command line and working directory, the delay-load call, a confirmed unresolved-import trap from entry and from a forwarded thread attach, a bounded hang/timeout with a partial report, the TLS poison controls, and the one-call and 100,000-call stub workloads. The shipped fixture modes are listed in `crates/emax-launcher/tests/run_test_title.rs` (`stub1`, `stub100k`, `trap-entry`, `trap-attach`, `hang`, and the TLS poison modes); do not invent a mode. These tests and the manual rehearsal use the test/dev-profile binaries built by Cargo/nextest, not `target\release`; the release binaries are built in the operator account for the real attempt. Only the trap-mode fixtures (`trap-entry` and `trap-attach`) satisfy the D6 predicate; every negative fixture leaves D6 open.

A loader refusal is not a generated-title mode in this filtered suite. The inspect readiness stop rule above covers the static refusal path; the ordinary suite's bad-image tests cover the unconfirmed path.

The filtered suite is 22/22 at `bf39f82`, with the inspect v2 snapshot accepted in `b3085c9`. See [Verification](#verification). A pending snapshot would leave the gate not green; leave `.snap.new` files for the owner's `cargo insta review` and never accept one. Run the gate on Windows with the default WARP adapter; the A5 loader path does not need the hardware adapter.

A manual rehearsal of the operator commands against the generated title is optional and uses the writable `target\` title for command shape only; it is exempt from the real title's read-only prerequisite. A bare run takes the fixture's default happy path and returns `0x45` without an unresolved import, so it records `D6 open, return observed`; it proves only the `inspect` → `run` → `summarize` shape and the off-tree paths. To select a mode manually, pass it after `--`, for example `run ... -- --emax-mode=trap-entry`; the fixture parses after the host's ` -- `. Use the filtered selection for the authoritative trap, timeout and TLS coverage.

## Evidence handling

| Artifact | Location | Handling |
|---|---|---|
| Inspect v2 report | `$evidenceDir\report.json` | Local only; contains title details |
| Inspect console output | `$evidenceDir\inspect.log` | Local only |
| Run v2 report | `$evidenceDir\run-report.json` | Local only; may be partial; contains import, trap and diagnostic text |
| Run console output | `$evidenceDir\run.log` | Local only |
| Summary v1 | `$evidenceDir\a5-summary.json` | Local; the only shareable form, at the operator's discretion |
| Summary console output | `$evidenceDir\summary.log` | Local only |
| Launcher scratch | `$scratchRoot\emax-run\<pid>-<nonce>-<counter>` | Local; contains `emax-boot.json` and the TLS carrier; remove after the record is reviewed |

Do not stage or commit any report, summary, log or scratch file. `cargo xtask policy` rejects the report, run-report, summary and boot-descriptor names at any depth, including a force-added file. Do not paste raw reports, paths, EXE names, module or import lists, logs or `emax-boot.json` into an issue, PR, chat, CI artifact or snapshot.

The summary is constructed from fixed labels and numeric aggregates. Read it locally before sharing it, at the operator's discretion. After the authorized attempt, the committed record is prose only: the date, the D6 verdict and the blocker category. No report, summary, log or scratch file is added.

## Verification

Active result: measured on 2026-11-29 at code HEAD `bf39f82`. The owner-accepted inspect v2 snapshot is committed in `b3085c9`; the branch head later contains the user's concurrent A3 commits, which are out of scope for the A5 slice.

| Gate | Result |
|---|---|
| `cargo check --workspace --all-targets` | pass |
| `cargo nextest run --workspace` | 961/961 passed, 30 skipped |
| `cargo test --doc --workspace` | pass |
| `cargo clippy --workspace --all-targets -- -D warnings` | pass |
| `cargo fmt --all -- --check` | pass |
| `cargo xtask policy` | `0 finding(s)` |
| `cargo xtask gen-test-title` | pass; wrote `target\test-titles\basic\basic.exe` |
| filtered `test_title` | 22/22 passed, 969 skipped |

Dated history: the earlier measurement on 2026-11-28 at code HEAD `4031acc` was 898/898 workspace tests and 21/22 filtered, with the one failure being the then-pending inspect v2 snapshot. That snapshot was later accepted in `b3085c9`; the 22/22 result above supersedes the 21/22 history.

The synthetic commands were:

```powershell
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
```

Dated history at `4031acc`: the filtered result was exit `100`; `22 tests run: 21 passed, 1 failed, 906 skipped`, with `emax-launcher::inspect_test_title inspect_test_title_matches_snapshot` pending. That snapshot was accepted in `b3085c9`; the active result above is 22/22. Manual rehearsals with the same dev-profile binaries: `-- --emax-mode=trap-entry` produced `outcome: "trapped"`, `first_trap.kind: "unresolved_import"`, `exit_code`/`child_exit_code` `0xE0A00002`, and `$d6 = True`; a bare run produced `outcome: "returned"` and exit `0x45`.

The committed Task 7 evidence records the stub-traffic measurement:

| workload | startup_frames | wire_bytes | retained_bytes (capacity charge) | hot row `emax_synthetic_delay.dll!DelayProbe` | stub_total | saturation_possible |
|---|---|---|---|---|---|---|
| `--emax-mode=stub1` | 16 | 1379 | 229771 | 1 | 5 | false |
| `--emax-mode=stub100k` | 16 | 1379 | 229771 | 100000 | 100004 | false |

The difference between the two workloads is exactly 99,999 calls. The manifest rows, ids and rules are identical across the two workloads; startup traffic is constant at 16 frames, 1379 wire bytes and 229771 retained bytes; `saturation_possible` is false in both, so no counter saturation occurred.

All synthetic results, including the manual rehearsals, use the test/dev-profile binaries; no release binary was run in this verification. The release binaries are built separately for the real attempt. Only the trap-mode fixtures satisfy D6; every negative fixture leaves D6 open.

The inspect v2 snapshot was reviewed and accepted by the owner in `b3085c9`; no `.snap.new` is outstanding for the active `bf39f82` result.
