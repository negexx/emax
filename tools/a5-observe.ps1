#requires -Version 7.0
#
# The launch account may read the granted title, evidence and scratch folders without being able to browse their
# parents. Work from full paths with the .NET APIs: shell path resolution and directory changes would be denied there.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$TitleDir,
    [Parameter(Mandatory)][string]$TitleExe,
    [string]$ExpectedAccount,
    [string]$LauncherDir = (Join-Path (Split-Path -Parent $PSScriptRoot) 'target\release'),
    [string]$EvidenceRoot = (Join-Path $env:LOCALAPPDATA 'emax'),
    [ValidateRange(1, 3600)][int]$TimeoutSeconds = 120,
    [switch]$Rehearsal,
    [string[]]$TitleArgs = @(),
    [switch]$ShowFirstStop
)
$ErrorActionPreference = 'Stop'

function Test-Inside([string]$Path, [string]$Root) {
    $p = [IO.Path]::GetFullPath($Path).TrimEnd('\')
    $r = [IO.Path]::GetFullPath($Root).TrimEnd('\')
    return ($p -ieq $r) -or $p.StartsWith($r + '\', [StringComparison]::OrdinalIgnoreCase)
}

function Assert-NotLinked([string]$Path) {
    $full = [IO.Path]::GetFullPath($Path)
    $root = [IO.Path]::GetPathRoot($full)
    $current = $root
    foreach ($segment in ($full.Substring($root.Length) -split '[\\/]')) {
        if (-not $segment) { continue }
        $current = Join-Path $current $segment
        $attributes = [IO.File]::GetAttributes($current)
        if (($attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "refusing a linked or reparse-point fixture path: $current"
        }
    }
}

$repo = [IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot))
$titleFull = [IO.Path]::GetFullPath($TitleDir).TrimEnd('\')
$launcherDirFull = [IO.Path]::GetFullPath($LauncherDir)
$evidenceRootFull = [IO.Path]::GetFullPath($EvidenceRoot)

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$identityName = $identity.Name
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'refusing to run elevated; start a non-elevated launch session'
}

if ($TitleExe -ine [IO.Path]::GetFileName($TitleExe) -or
    -not $TitleExe.EndsWith('.exe', [StringComparison]::OrdinalIgnoreCase)) {
    throw 'TitleExe must be a bare .exe file name at the title root'
}

if (-not [IO.Directory]::Exists($titleFull)) {
    throw "not a title folder: $titleFull"
}

if ($Rehearsal) {
    $expectedDir = [IO.Path]::GetFullPath((Join-Path $repo 'target\test-titles\basic')).TrimEnd('\')
    $expectedExe = [IO.Path]::GetFullPath((Join-Path $expectedDir 'basic.exe'))
    if ($TitleExe -ine 'basic.exe') {
        throw 'rehearsal accepts only the freshly generated basic.exe'
    }
    if ($titleFull -ine $expectedDir) {
        throw 'rehearsal accepts only the freshly generated target\test-titles\basic folder'
    }
    if (-not [IO.File]::Exists($expectedExe)) {
        throw "missing $expectedExe; run cargo xtask gen-test-title first"
    }
    Assert-NotLinked $expectedExe
    Write-Host 'rehearsal: write protection not checked'
} else {
    if (Test-Inside $titleFull $repo) {
        throw 'the title folder is inside the repository; a real observation uses a read-only folder outside it'
    }
    if (@($TitleArgs).Count -ne 0) {
        throw 'TitleArgs must be empty for a real observation; stop'
    }
}

$accountName = $identityName.Substring($identityName.LastIndexOf('\') + 1)
if ($ExpectedAccount) {
    if ($accountName -ine $ExpectedAccount) {
        throw 'the launch identity is not the expected account for this observation; stop'
    }
} else {
    Write-Host "identity: $identityName (local only)"
}

if (-not $Rehearsal) {
    $acl = & icacls $titleFull 2>&1
    if ($LASTEXITCODE -ne 0) {
        throw 'icacls could not read the title folder ACL; stop'
    }
    Write-Host ($acl | Out-String).TrimEnd()
    $denyLine = $acl | Where-Object {
        $_.ToString().IndexOf($identityName, [StringComparison]::OrdinalIgnoreCase) -ge 0 -and
        $_.ToString().IndexOf('(DENY)', [StringComparison]::OrdinalIgnoreCase) -ge 0
    }
    if (-not $denyLine) {
        throw 'no visible deny ACE for the launch identity; verify delete denial before probing'
    }
    if (-not ($denyLine -match '\((DENY|I)\)(?:\(I\))?\([^)]*\b(D|DE|DC|M|F)\b')) {
        throw 'the visible deny ACE does not list delete for the launch identity; stop before probing'
    }
    if (-not ($denyLine -match '\((DENY|I)\)(?:\(I\))?\([^)]*\b(WD|W|M|F)\b')) {
        throw 'the visible deny ACE does not deny add-file/write for the launch identity; stop before probing'
    }

    $probe = Join-Path $titleFull ('.emax-write-probe-' + [guid]::NewGuid().ToString('N'))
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
        throw 'the launch account can create and write in the title folder; stop'
    }
}

$stamp = Get-Date -Format 'yyyy-MM-dd-HHmmss'
$evidenceDir = [IO.Path]::GetFullPath((Join-Path $evidenceRootFull ('evidence\' + $stamp)))
$scratchRoot = [IO.Path]::GetFullPath((Join-Path $evidenceRootFull ('scratch\' + $stamp)))
foreach ($dir in @($evidenceDir, $scratchRoot)) {
    if (Test-Inside $dir $repo) {
        throw "evidence or scratch is inside the repository: $dir"
    }
    if (Test-Inside $dir $titleFull) {
        throw "evidence or scratch is inside the title directory: $dir"
    }
}
[void][IO.Directory]::CreateDirectory($evidenceDir)
[void][IO.Directory]::CreateDirectory($scratchRoot)

$launcher = Join-Path $launcherDirFull 'emax-launcher.exe'
$hostExe = Join-Path $launcherDirFull 'emax-host.exe'
if (-not [IO.File]::Exists($launcher)) { throw "missing $launcher" }
if (-not [IO.File]::Exists($hostExe)) { throw "missing $hostExe; build --bins" }

$inspectReport = Join-Path $evidenceDir 'report.json'
$runReport = Join-Path $evidenceDir 'run-report.json'
$summaryReport = Join-Path $evidenceDir 'a5-summary.json'
$censusReport = Join-Path $evidenceDir 'census.json'
$inspectLog = Join-Path $evidenceDir 'inspect.log'
$censusLog = Join-Path $evidenceDir 'census.log'
$runLog = Join-Path $evidenceDir 'run.log'
$summaryLog = Join-Path $evidenceDir 'summary.log'

$env:TEMP = $scratchRoot
$env:TMP = $scratchRoot

& $launcher inspect $titleFull --out $inspectReport *> $inspectLog
$inspectStatus = $LASTEXITCODE
if ($inspectStatus -ne 0) {
    throw "inspect failed with $inspectStatus; see $inspectLog"
}

$inspect = Get-Content -LiteralPath $inspectReport -Raw | ConvertFrom-Json
if ($inspect.schema_version -ne 2) {
    throw 'unexpected inspect schema version'
}
$selected = @($inspect.images | Where-Object { $_.path -ieq $TitleExe })
if ($selected.Count -ne 1) {
    throw 'the selected EXE is not exactly one root image'
}
if ($selected[0].result -ne 'ok') {
    throw 'the selected image did not parse; stop'
}
if ($selected[0].machine -ne '0x8664') {
    throw 'the selected image is not x64; stop'
}
$readiness = $selected[0].loader_readiness
if ($readiness.state -ne 'static_eligible') {
    $readiness.blockers | ConvertTo-Json -Compress
    throw 'the selected image is not statically eligible; stop'
}

& $launcher census $titleFull --exe $TitleExe --out $censusReport *> $censusLog
$censusStatus = $LASTEXITCODE
if ($censusStatus -ne 0) {
    throw "census failed with $censusStatus; see $censusLog"
}
$census = Get-Content -LiteralPath $censusReport -Raw | ConvertFrom-Json
if ($census.schema_version -ne 1) {
    throw 'unexpected census schema version'
}

$runArguments = @(
    'run', $titleFull, '--exe', $TitleExe, '--require-preferred',
    '--timeout', [string]$TimeoutSeconds, '--out', $runReport
)
if ($Rehearsal -and @($TitleArgs).Count -gt 0) {
    $runArguments += '--'
    $runArguments += $TitleArgs
}
& $launcher @runArguments *> $runLog
$runStatus = $LASTEXITCODE
if (-not [IO.File]::Exists($runReport)) {
    throw "no run report was produced (launcher exit $runStatus); record a protocol blocker"
}

& $launcher summarize $runReport --out $summaryReport *> $summaryLog
$summaryStatus = $LASTEXITCODE
if ($summaryStatus -ne 0) {
    Write-Warning "summarize failed with $summaryStatus; see $summaryLog"
}
if ($summaryStatus -eq 0 -and -not [IO.File]::Exists($summaryReport)) {
    Write-Warning 'summarize wrote no summary; record a protocol finding'
}

$run = Get-Content -LiteralPath $runReport -Raw | ConvertFrom-Json
if ($run.schema_version -ne 2) {
    throw 'unexpected run schema version; stop'
}
if ($run.title_exe -ine $TitleExe) {
    throw 'the run report does not name the selected EXE; stop'
}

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

$summary = $null
if ([IO.File]::Exists($summaryReport)) {
    try {
        $summary = Get-Content -LiteralPath $summaryReport -Raw | ConvertFrom-Json
    } catch {
        Write-Warning "cannot read the summary: $($_.Exception.Message)"
    }
}
if ($null -ne $summary) {
    $summarySchemaOk = $true
    if ($summary.schema_version -ne 2) {
        Write-Warning 'unexpected summary schema version; record a tooling finding'
        $summarySchemaOk = $false
    }
    $runTrapKind = if ($null -ne $run.first_trap) { $run.first_trap.kind } else { $null }
    $summaryChecks = @(
        $summarySchemaOk,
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
    if (-not $summaryAgrees) {
        Write-Warning 'summary disagrees with the raw report; record a protocol finding'
    }
} else {
    Write-Warning 'summary unavailable; record a protocol finding'
}

$hleRows = @($run.imports | Where-Object { $_.rule -eq 'hle' }).Count
$systemDllRows = @($run.imports | Where-Object { $_.rule -eq 'system_dll' }).Count
$stubRows = @($run.imports | Where-Object { $_.rule -eq 'stub' }).Count
$passthroughRows = @($run.imports | Where-Object { $_.rule -eq 'passthrough_unavailable' }).Count
$trapRows = @($run.imports | Where-Object { $_.rule -eq 'trap' }).Count
$censusChecks = @(
    ($census.binding -eq 'default'),
    ($census.import_count -eq @($run.imports).Count),
    ($census.rules.hle -eq $hleRows),
    ($census.rules.system_dll -eq $systemDllRows),
    ($census.rules.stub -eq $stubRows),
    ($census.rules.passthrough_unavailable -eq $passthroughRows),
    ($census.rules.trap -eq $trapRows)
)
if ($censusChecks -contains $false) {
    Write-Warning 'census disagrees with the raw report; record a tooling finding'
}

if ($Rehearsal) {
    Write-Host 'rehearsal: synthetic result; this is not a title observation'
}
Write-Host "outcome: $($run.outcome)"
Write-Host "refusal: $(if ($null -ne $run.refusal) { $run.refusal } else { 'none' })"
$d6Label = if ($d6) { 'True' } else { 'False' }
Write-Host "D6 met  : $d6Label"

$censusLine = "census: $($census.import_count) imports ($($census.delay_import_count) delay): " +
    "hle $($census.rules.hle), system_dll $($census.rules.system_dll), stub $($census.rules.stub), " +
    "passthrough_unavailable $($census.rules.passthrough_unavailable), trap $($census.rules.trap)"
Write-Host $censusLine

if ($null -ne $summary) {
    $summaryLine = "a5-summary: $($summary.outcome) $(if ($summary.verified) { 'verified' } else { 'partial' }), " +
        "exit $('0x{0:x8}' -f [uint32]$summary.exit_code), $($summary.import_count) imports, " +
        "$($summary.stub_total) stub calls, $($summary.traps) traps"
    if ($null -ne $summary.first_unresolved) {
        $summaryLine += ", first unresolved $($summary.first_unresolved)"
    }
    Write-Host $summaryLine
} else {
    Write-Host 'a5-summary: unavailable'
}

if ($ShowFirstStop) {
    if ($null -ne $run.first_trap) {
        Write-Host "first stop (local only): $($run.first_trap.dll)!$($run.first_trap.name)"
    } else {
        Write-Host 'first stop (local only): none'
    }
}

Write-Host "evidence: $evidenceDir"
