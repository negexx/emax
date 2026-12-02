# A5 observation runbook

**Date** 2026-12-02

**Status** Implementation documentation for one local A5b observation, using the tracked observation tool and the static import census. The real-title attempt is a separate operator action; this page does not authorize it.

**Verification** active: the full gate and the filtered `test_title` suite pass at code HEAD `9180fbe`, and the inspect v2 snapshot accepted in `b3085c9` is unchanged. The later runbook and comment-only commits add no behavior. See [Verification](#verification).

## Prerequisites

- One supplied x64 title EXE, already on disk and readable. This runbook does not acquire, extract, decrypt or copy a title; it consumes a file the operator already has. The EXE must sit directly under the title root: the tool's `-TitleExe` takes a bare file name at the title root, and a nested EXE is not selectable.
- A launch account with read-only access to the title directory, including create, write and delete denial, and the same for any copy used. The release binaries are built first in the operator account; the launch account only reads the workspace and `target\release`, and must not run `cargo` or write `target\`. Run the entire launch PowerShell session as that account, without elevation. The account needs write access only to the evidence and scratch directories.
- One writable private evidence root under `%LOCALAPPDATA%`, outside the repository and the title directory. The tool defaults to `%LOCALAPPDATA%\emax` and creates a timestamped `evidence\` and `scratch\` pair under it; `-EvidenceRoot` overrides the root. `%LOCALAPPDATA%` is per-user; if its ACLs allow other accounts, restrict the root to the launch account before use. Do not use a share, a mapped drive, a repository subdirectory or a title subdirectory.
- Windows 11 x64, Rust stable with the MSVC x64 toolchain, PowerShell 7+, `cargo-nextest` and `cargo-insta`, and a tree at `9180fbe` or later with the tracked observation tool, the census command and the accepted inspect v2 snapshot (`b3085c9`). Do not start the real attempt on a gate with a pending snapshot.
- Evidence, logs and scratch stay local. No game data, raw report, path or import list enters the repository, an issue, a chat or a CI artifact.

The launch account may read the granted title, evidence and scratch folders without being able to browse their parents. In that session PowerShell's `Set-Location` and `Resolve-Path` fail with access denied, and so does any command that lists a parent. Work from full paths with the .NET APIs (`[IO.Directory]`, `[IO.File]`, `[IO.Path]::GetFullPath`); the tracked tool already does this and never resolves or enters a granted folder. If a manual command fails with an access-denied error on a parent, it is the browsing rule, not a missing folder.

## Select the EXE

Set `-TitleExe` to the bare file name of the selected EXE at the title root. The tool inspects and runs the same `-TitleDir` and `-TitleExe`; if a copy is used, it must be a byte-for-byte copy with the same read-only ACL, and inspect and run the copy, never the original. Do not change either value between commands.

The inspected image must be the run image because `inspect` is the only static eligibility check for layout, preferred base, unwind/load-config support and the A5a caps. Running another image bypasses that check, and the D6 record would describe an image that was never inspected.

After `inspect`, exactly one report entry whose `path` equals `-TitleExe` must have `result: "ok"`. A nested EXE is not eligible: a path is refused, so a run would join the name to the title root and either fail or run a different file.

## Build first (operator account)

Run from the workspace root before switching to the launch account. The build writes `target\`; do not run it as the launch account.

```powershell
cargo build -p emax-launcher --release --bins
if ($LASTEXITCODE -ne 0) { throw "launcher build failed" }
```

Both binaries come from this build: the launcher locates `emax-host.exe` beside itself. Do not mix a debug host with a release launcher or copy only one binary.

## Run the observation tool

Run the tracked tool as the launch account. Every path is a parameter; the placeholders below stand for private values that never enter this page or the repository.

```powershell
<workspace>\tools\a5-observe.ps1 `
    -TitleDir '<full path to the granted title folder>' `
    -TitleExe '<bare EXE name at the title root>' `
    -ExpectedAccount '<launch account name>'
```

| Parameter | Meaning |
|---|---|
| `-TitleDir` | Mandatory. Full path to the granted title folder. A real observation refuses a folder inside the repository. |
| `-TitleExe` | Mandatory. Bare EXE file name at the title root; a path or a non-EXE name is refused. |
| `-ExpectedAccount` | Optional. Local account name without the domain. The tool stops when the current identity differs. Without it, the tool prints the identity and continues. |
| `-LauncherDir` | Optional. Folder holding `emax-launcher.exe` and `emax-host.exe`; defaults to `target\release` in the workspace. |
| `-EvidenceRoot` | Optional. Writable private root outside the repository and title folder; defaults to `%LOCALAPPDATA%\emax`. |
| `-TimeoutSeconds` | Optional. Positive integer from 1 to 3600, default 120. |
| `-Rehearsal` | Synthetic only. Accepts only the freshly generated `target\test-titles\basic\basic.exe`, skips the read-only checks, and may take `-TitleArgs`. |
| `-TitleArgs` | String array passed after the host's ` -- `. Only with `-Rehearsal`; a real observation refuses a non-empty list. |
| `-ShowFirstStop` | Also print the first trap's `dll!import` names, labelled local only. Off by default. |

The tool runs these steps in order and stops on the first failed pre-condition:

1. Refuses an elevated session, a missing title folder, a `-TitleExe` that is a path or does not have the EXE extension, and a mismatched `-ExpectedAccount`.
2. In a real observation, refuses a title folder inside the workspace and a non-empty `-TitleArgs`. It reads `icacls`, requires a visible deny ACE for the launch identity that covers delete (`D`, `DE` or `DC`) as well as add-file/write (`WD`, `W`, `M` or `F`), then creates a uniquely named probe in the title folder and stops unless the write is denied. A non-permission probe failure throws with its reason; a probe removal failure warns before stopping. A rehearsal skips this check and prints that write protection was not checked.
3. Creates `evidence\<timestamp>` and `scratch\<timestamp>` under the evidence root after checking both are outside the workspace and the title folder, and points `TEMP` and `TMP` at the scratch folder.
4. Requires `emax-launcher.exe` and `emax-host.exe` in the launcher folder.
5. Runs `inspect`, then applies the inspect stop rule below. A non-zero exit or any failed check stops before census and run.
6. Runs `census` and requires census schema 1. The tool asks for `census.json` only; it never writes the local detail listing.
7. Runs `run` with `--require-preferred --timeout <TimeoutSeconds>` and requires a produced run report. A real observation passes no title arguments.
8. Runs `summarize` and warns when it fails or writes no summary; the raw report is read either way.
9. Requires run report schema 2 and a `title_exe` equal to `-TitleExe`, then computes the D6 predicate from the raw report.
10. Cross-checks the summary and census against the raw report and prints the D6 line. The finding labels are in [Summary v2 and cross-checks](#summary-v2-and-cross-checks).

The tool prints the outcome, the refusal token (or `none`), whether D6 is met, one fixed-label census line, one fixed-token summary line, and the evidence folder. The first stop's `dll!import` text is printed only with `-ShowFirstStop` and is local only.

### Inspect stop rule

`inspect` can exit `0` while an individual image is reported with `result: "error"`, so the tool checks the selected entry, not only the exit code. `result: "ok"` means the headers parsed, not that the image is eligible: `loader_readiness` decides that. The tool also requires the selected entry's `machine` to be `0x8664`.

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

If any blocker is present, the tool stops before the run. Preserve `report.json` and `inspect.log`, record D6 open with the loader readiness blocker, and stop. Do not retry with `--relocate`, a different timeout or a different EXE.

A preferred-base reservation failure appears only after the host starts. It is a boot-time refusal, not an inspect result; the host refuses before native execution. Keep the refusal report, summarize it, and apply row 2 of the decision table. Do not rerun to force a different base.

### Run report

`--require-preferred` is mandatory for this observation; `--relocate` conflicts with it and the CLI rejects the combination. The tool always passes the timeout value and the explicit `--out` path; the launcher's default timeout is 120 seconds.

The host command line is `<host> -- <title args>`. The title's `GetCommandLineW` sees that whole line, so the argument after `--` is what the title reads; do not assume the title sees its own EXE as `argv[0]`. A real observation passes no title arguments, so the line ends at the host's ` -- ` separator; the tool refuses a non-empty `-TitleArgs` rather than pass one. The generated fixture parses its mode after that ` -- ` separator.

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

### Summary v2 and cross-checks

Run `summarize` on every produced report, including a partial one. Its default output is `a5-summary.json` beside the input, and it refuses to overwrite the input; the tool keeps an explicit `--out` under the evidence folder. Summary v2 carries `outcome`, `verified`, `incomplete`, `exit_code`, `child_exit_code`, `mapped`, `relocated`, `protocol_complete`, `timed_out`, `saturation_possible`, `exception_like_exit`, `import_count`, `stub_total`, `traps`, `first_trap_kind`, `first_unresolved`, `rules` and `modules`.

`rules` counts `hle`, `system_dll`, `stub`, `passthrough_unavailable`, `trap` and `other`. `modules` has 14 fixed buckets, in output order: `kernel32.dll`, `kernelbase.dll`, `kernelx.dll`, `xgameruntime.dll`, `d3d12_x.dll`, `d3d12_xs.dll`, `xaudio2_9.dll`, `api_set_core`, `api_set_crt`, `api_set_other`, `ext_ms`, `d3d12_other`, `msvc_runtime`, `other`. An input DLL keeps an exact label only on a case-insensitive whole-name match with one of the seven `.dll` labels. Otherwise the name is lowercased and must consist only of `[a-z0-9._-]` and end in `.dll`; a fixed prefix then selects the family, checked in order: `api-ms-win-core-`, `api-ms-win-crt-`, `api-ms-`, `ext-ms-`, `d3d12`, then `vcruntime`, `msvcp`, `ucrtbase` or `concrt`. Anything else, including a path, suffix, lookalike or non-`.dll` name, is `other`. Only the bucket label is written; unknown strings are never copied. `first_unresolved` is the fixed bucket label of the first unresolved trap, present only for a verified unresolved trap.

The no-report branch throws with the launcher exit code; record that as a protocol blocker and do not hand-write a report. If `summarize` exits non-zero, writes no summary, or the summary cannot be read, keep the raw report local and record the summary failure as a protocol finding. The tool compares the summary's outcome, incomplete, exit, child-exit, mapped, relocated, protocol, timeout, exception-like, saturation and first-trap-kind fields with the raw report, plus `verified` and `first_unresolved` when D6 is met, and requires summary schema 2. A mismatch warns and is a tooling finding. The tool also compares the census's default `import_count` and per-rule tallies with the raw report's rows; a mismatch there is a tooling finding too. In every case the raw report still decides D6. Do not rerun to change a result. If a second attempt is authorized, use a new timestamped evidence folder and record it separately.

## Static census

`emax-launcher census` reads one root image, lists its normal and delay-import tables, and resolves every row through the shipped default rule table. It runs no title code and maps nothing; it loads only fixed host DLLs from the shared rule table to probe their exports, never the title image. The observation tool runs it automatically before the run; to run it alone:

```powershell
emax-launcher census '<title folder>' --exe '<bare EXE name>' --out '<evidence folder>\census.json'
```

The census report is `schema_version: 1` and holds `binding`, `import_count`, `delay_import_count`, `rules` and `families`. `rules` counts `hle`, `system_dll`, `stub`, `passthrough_unavailable` and `trap`. `families` uses the same 14 fixed bucket labels as the summary — `kernel32.dll`, `kernelbase.dll`, `kernelx.dll`, `xgameruntime.dll`, `d3d12_x.dll`, `d3d12_xs.dll`, `xaudio2_9.dll`, `api_set_core`, `api_set_crt`, `api_set_other`, `ext_ms`, `d3d12_other`, `msvc_runtime`, `other` — with an `imports` count and a per-rule tally for each label, classified by the fixed rule described in [Summary v2 and cross-checks](#summary-v2-and-cross-checks).

`binding: "default"` records that the census used the shipped default rule table — the binding a run gets when it passes no `--overlay`. It does not model overlay file hooks: under an overlay, hooked `kernelbase` rows resolve through the overlay, while the default rule table reads those rows as `trap`. The observation tool never passes `--overlay`, so `default` describes this runbook's run. The command's default output is `census.json` in the current working directory; keep an explicit `--out` under the evidence folder. The census is a static preview, not evidence: it runs no title code, cannot observe the call order, and cannot produce the terminal event D6 requires. A census never replaces a run for D6.

A manual `--detail` accepts only the fixed `census-detail.json` basename and writes it at the chosen evidence path; the file lists every row's DLL and import names and is local only. The observation tool does not ask for it.

## D6 predicate

D6 is the intermediate loader gate and is open before the attempt. It stays open until one complete run report satisfies all three:

1. **Mapped image.** The report is `schema_version: 2`, `protocol_complete: true`, `protocol_fault: null`, `incomplete: null`, `timed_out: false`, `exception_like_exit: false`, `damage: null` and `refusal: null`. It says the image was mapped: `mapped: true`, `relocated: false`, `preferred_base` equals `actual_base`, and `import_count` equals the manifest row count.
2. **Verified `unresolved_import` terminal event.** `outcome: "trapped"`, `first_trap.kind: "unresolved_import"`, and `first_trap.import` names a row in the complete `imports[]` whose `rule` is `"trap"`. When the summary exists, `verified: true` and a non-null `first_unresolved` are the expected cross-check; a disagreement is a tooling finding, and the raw report still decides D6. A raw status code or a claimed trap without the complete row is not evidence.
3. **Matching host exit status.** `child_exit_code` equals `exit_code` equals `0xE0A00002`, the reserved unresolved-import status; the launcher returns that status and the report preserves the raw child code.

An inspect-only result, a summary aggregate, a census, a partial report or a raw status code is not sufficient evidence for any of the three. D6 stays open until a complete report satisfies all three. The first D3D12.X call and the phase 1 menu gate are later milestones and are not assessed here.

## Decision table

| Observation | Record |
|---|---|
| Complete manifest and snapshot, mapped image, first unresolved-import terminal event, matching child status | D6 met |
| Unsupported feature, bad layout or preferred-base reservation failure | D6 open, loader readiness blocker |
| Timeout, panic, early or exception-like exit, no matching terminal evidence, or incomplete report | D6 open, verified outcome or protocol blocker |
| Title returns without an unresolved-import event | D6 open, return observed |

Only the first row is D6 met; the tool's D6 line is that row's check. Rows 2–4 keep D6 open and preserve the local evidence:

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

The filtered suite is 41/41 at `9180fbe`, with the inspect v2 snapshot accepted in `b3085c9`. See [Verification](#verification). A pending snapshot would leave the gate not green; leave `.snap.new` files for the owner's `cargo insta review` and never accept one. Run the gate on Windows with the default WARP adapter; the A5 loader path does not need the hardware adapter.

An optional rehearsal exercises the tool itself on the generated fixture:

```powershell
<workspace>\tools\a5-observe.ps1 -Rehearsal `
    -TitleDir '<workspace>\target\test-titles\basic' `
    -TitleExe basic.exe `
    -LauncherDir '<workspace>\target\debug' `
    -EvidenceRoot '<temp folder>' `
    -TitleArgs '--emax-mode=trap-entry'
```

The explicit `-LauncherDir` selects the dev-profile binaries the gate built, and `-EvidenceRoot` keeps the rehearsal evidence out of the real observation root. `-Rehearsal` accepts only the freshly generated `target\test-titles\basic` folder and `basic.exe`, skips the read-only checks, and prints that write protection was not checked. The mode is passed after the host's ` -- `; `--emax-mode=trap-entry` satisfies the D6 predicate on synthetic input, while a bare rehearsal takes the fixture's happy path, returns `0x45` and records `D6 open, return observed`. A rehearsal verdict is synthetic evidence from the fixture: it proves the tool's command shape and checks, not the historical observed verdict, and it establishes nothing about D6 on the real title. The historical observed verdict comes from the authorized real-title observation and the owner's confirmation, not from a rehearsal. Use the filtered selection for the authoritative trap, timeout and TLS coverage.

## Evidence handling

The tool creates `$evidenceDir` (`<evidence root>\evidence\<timestamp>`) and `$scratchRoot` (`<evidence root>\scratch\<timestamp>`); the table uses those names.

| Artifact | Location | Handling |
|---|---|---|
| Inspect v2 report | `$evidenceDir\report.json` | Local only; contains title details |
| Inspect console output | `$evidenceDir\inspect.log` | Local only |
| Census v1 summary | `$evidenceDir\census.json` | Local; fixed labels and numbers; shareable at the operator's discretion |
| Census console output | `$evidenceDir\census.log` | Local only |
| Census detail listing | `$evidenceDir\census-detail.json` | Local only; row names; written only by a manual `census --detail`, never by the tool; rejected by policy |
| Run v2 report | `$evidenceDir\run-report.json` | Local only; may be partial; contains import, trap and diagnostic text |
| Run console output | `$evidenceDir\run.log` | Local only |
| Summary v2 | `$evidenceDir\a5-summary.json` | Local; fixed labels and numbers; shareable at the operator's discretion |
| Summary console output | `$evidenceDir\summary.log` | Local only |
| Launcher scratch | `$scratchRoot\emax-run\<pid>-<nonce>-<counter>` | Local; contains `emax-boot.json` and the TLS carrier; remove after the record is reviewed |

Do not stage or commit any report, summary, census listing, log or scratch file. `cargo xtask policy` rejects the inspect report, run-report, summary, boot-descriptor, census and census-detail names at any depth, including a force-added file. Do not paste raw reports, paths, EXE names, module or import lists, first-stop names, logs or `emax-boot.json` into an issue, PR, chat, CI artifact or snapshot.

The summary and the census summary are constructed from fixed labels and numeric aggregates. Read either locally before sharing it, at the operator's discretion. After the authorized attempt, the committed record is prose only: the date, the D6 verdict and the blocker category. No report, summary, log or scratch file is added.

## Verification

Active result: measured on 2026-12-02 at code HEAD `9180fbe`. The later runbook and comment-only commits add no behavior. The owner-accepted inspect v2 snapshot is committed in `b3085c9`.

| Gate | Result |
|---|---|
| `cargo check --workspace --all-targets` | pass |
| `cargo nextest run --workspace` | 1225/1225 passed, 49 skipped |
| `cargo test --doc --workspace` | pass |
| `cargo clippy --workspace --all-targets -- -D warnings` | pass |
| `cargo fmt --all -- --check` | pass |
| `cargo xtask policy` | `0 finding(s)` |
| `cargo xtask gen-test-title` | pass; wrote `target\test-titles\basic\basic.exe` |
| filtered `test_title` | 41/41 passed, 1233 skipped |

Dated history: the earlier measurement on 2026-11-29 at code HEAD `bf39f82` was 961/961 workspace tests with 30 skipped, 22/22 filtered with 969 skipped, and `0 finding(s)` from policy; the owner-accepted inspect v2 snapshot is in `b3085c9`, and that branch head also contained the user's concurrent A3 commits, which are out of scope for the A5 slice. The earlier measurement on 2026-11-28 at code HEAD `4031acc` was 898/898 workspace tests and 21/22 filtered, with the one failure being the then-pending inspect v2 snapshot; that snapshot was later accepted in `b3085c9`, and the `bf39f82` result superseded it.

The synthetic commands were:

```powershell
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
```

Dated history at `4031acc`: the filtered result was exit `100`; `22 tests run: 21 passed, 1 failed, 906 skipped`, with `emax-launcher::inspect_test_title inspect_test_title_matches_snapshot` pending. That snapshot was accepted in `b3085c9`. Manual rehearsals with the same dev-profile binaries: `-- --emax-mode=trap-entry` produced `outcome: "trapped"`, `first_trap.kind: "unresolved_import"`, `exit_code`/`child_exit_code` `0xE0A00002`, and the D6 line met; a bare run produced `outcome: "returned"` and exit `0x45`.

The committed boot-slice evidence records the stub-traffic measurement:

| workload | startup_frames | wire_bytes | retained_bytes (capacity charge) | hot row `emax_synthetic_delay.dll!DelayProbe` | stub_total | saturation_possible |
|---|---|---|---|---|---|---|
| `--emax-mode=stub1` | 16 | 1379 | 229771 | 1 | 5 | false |
| `--emax-mode=stub100k` | 16 | 1379 | 229771 | 100000 | 100004 | false |

The difference between the two workloads is exactly 99,999 calls. The manifest rows, ids and rules are identical across the two workloads; startup traffic is constant at 16 frames, 1379 wire bytes and 229771 retained bytes; `saturation_possible` is false in both, so no counter saturation occurred.

All synthetic results, including the manual rehearsals, use the test/dev-profile binaries; no release binary was run in this verification. The release binaries are built separately for the real attempt. Only the trap-mode fixtures satisfy D6; every negative fixture leaves D6 open.

The inspect v2 snapshot was reviewed and accepted by the owner in `b3085c9`; no `.snap.new` is outstanding for the active `9180fbe` result.
