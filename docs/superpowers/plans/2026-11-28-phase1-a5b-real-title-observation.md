# A5b local real-title observation implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking. The real run is a later operator action.

**Goal** Record the loader prerequisites and the first unresolved import or earlier blocker from one bounded local real-title attempt.

**Architecture** Inspect v2 reuses the loader's PE validation. A separate summarizer consumes run v2 and emits only fixed labels and numeric aggregates. The operator keeps raw evidence local and records the D6 outcome once A5a and synthetic A5b verification are green.

**Tech stack** Rust stable edition 2024, Windows 11 x64, current launcher, serde, nextest, insta and `cargo xtask policy`.

**Spec** [Loader hardening and A5 observation](../specs/2026-11-28-loader-hardening-and-a5-observation-design.md)

**Prerequisite** [A5a loader hardening plan](2026-11-28-phase1-a5a-loader-hardening.md). Execute on a branch that contains the verified A5a result.

## Global constraints

- Use the Windows workspace toolchain and reuse A5a's 2 GiB file/mapping caps, bounded parse and typed readiness errors. Keep typed library errors and documented unsafe invariants.
- Collect evidence for one supplied and already accessible x64 title EXE. Use the preferred base and the 120-second default timeout. The title directory is read-only under the launch account, including for a copy.
- Use synthetic files in tests and CI. Keep the real title, raw reports, boot descriptor, logs, captures, paths and import/module lists local. Write evidence and scratch outside the repository and title directories. Leave snapshot changes pending for the owner.
- D6 needs a complete report with a mapped image, verified `unresolved_import` terminal event and the matching host exit code. Unsupported PE features, an unconfirmed exit, an incomplete report or timeout leave it open. The first D3D12.X call and phase 1 menu gate remain later milestones.

## Review focus

- A malformed optional directory leaves the remaining inspect data useful and marks readiness as blocked or unavailable (Task 1).
- A case-folded genuine platform module matches its canonical bucket, while a path or lookalike lands under `other` and never leaks through output (Task 2).
- Oversized input, missing terminal evidence, a rule mismatch or count overflow cannot make a plausible false gate pass (Task 2).
- A report force-added from a nested folder still fails policy, while synthetic artifacts in `target` remain local (Task 3).
- A preflight blocker or timeout still yields an actionable local record and no D6 pass, and the runbook points at the same image inspected (Task 4).

## File responsibilities and order

| Task | Paths | Responsibility |
|---|---|---|
| 1 | `crates/emax-launcher/src/{inspect,report,cli}.rs`, `crates/emax-launcher/tests/inspect_test_title.rs`, test fixtures | Versioned metadata and shared parser/readiness behavior |
| 2 | `crates/emax-launcher/src/{summary,cli,lib,run}.rs` | Bounded run v2 input and sanitized summary v1 |
| 3 | `.gitignore`, `xtask/src/policy.rs`, `xtask/src/files.rs` tests where needed | Local-only artifact policy |
| 4 | `docs/runbooks/a5-observation.md`, `docs/reports/<run-date>-a5-observation.md` after a real attempt | Operator steps, pass rule and sanitized gate record |

Tasks 1–3 consume A5a and can be reviewed independently if changes to CLI are sequenced. Task 4 follows synthetic verification of all three.

### Task 1 — Extend inspect to v2 using the loader parsers

**Consumes** A5a's `MAX_IMAGE_BYTES`, `PeImage::layout`, `exception_table`, `load_config`, `LoadConfig::boot_support`, and shared relocation walk.

**Produces** `Report::schema_version == 2`. Each existing `ImageReport` carries `layout`, `exception_table`, `load_config` and `loader_readiness` outcomes. The report adds PE/DLL characteristics, stack/heap reserve and commit, header/image size and alignments, IAT RVAs and TLS locations. The existing `exception_functions` count is replaced by `exception_table.functions` and accompanied by entry coverage.

- [ ] Add `inspect_v2_reports_all_a5_prerequisites` with a synthetic PE carrying a known entry inside an unwind range, both IAT kinds, stack and heap values, TLS index and callbacks, and ordinary load config. Assert exact RVAs, sizes and counts. Add `inspect_keeps_other_fields_when_a_directory_is_malformed` and `inspect_and_boot_agree_on_readiness` covering guarded, bad layout and over-cap relocation directories. Assert a normal image's readiness is only static eligibility and a malformed directory is a field error. Keep the existing generated-title schema snapshot as an owner-reviewed pending change.
- [ ] Run `cargo nextest run -p emax-launcher -E 'test(/inspect|report/)'`; expect v2 assertions to fail with the v1 schema.
- [ ] Populate inspect from the shared PE functions. Keep typed readiness categories stable, independent of raw parse text. Express backed VAs as RVAs where applicable, with explicit representation of outside-image values in the local raw report. Follow current CLI output-path checks and keep the default output `report.json`.
- [ ] Re-run the filtered command, then generate the title and run `cargo nextest run -p emax-launcher --run-ignored only -E 'test(/inspect_test_title/)' --no-tests=fail`. Expect new tests to pass and obtain owner review if the schema snapshot changes.
- [ ] Review the readiness/error cases and commit with `feat: report A5 loader prerequisites in inspect v2`.

### Task 2 — Generate a bounded, sanitized summary

**Consumes** A5a's persisted run v2 schema. Reuse its `Outcome` semantics and import IDs.

**Produces** `summarize<R: Read>(reader: R) -> Result<A5Summary, SummaryError>`; CLI `summarize <run-report.json> [--out <path>]` defaults to `a5-summary.json` beside the input. Output v1 includes only the verified/partial outcome, status bits, numeric counts, mapped/relocated and completeness/timeout/saturation flags, counts by fixed rule and module bucket, and the first unresolved bucket when present.

- [ ] Add `summary_never_copies_title_strings` with a secret path, image name, module, rule, import, ordinal and trap text. Test canonicalization of an exact platform label in mixed case, and put full paths, trailing text and DLL lookalikes in `other`. Assert forbidden fixture strings appear in neither JSON nor CLI stdout. Add `summary_keeps_incomplete_and_unverified_runs_separate` for raw trap exit code alone, bad import ID, a panic, timeout and a verified unresolved trap. Add `summary_rejects_unsupported_version_oversize_and_count_overflow`, plus cases for explicit and default output paths. Assert refusal to overwrite the input path.
- [ ] Run `cargo nextest run -p emax-launcher -E 'test(/summary|summarize/)'`; expect the command or new assertions to fail.
- [ ] Decode bounded JSON with a 64 MiB stored-input cap and the A5a row cap; check counts and reject unsupported schema before summarizing. Construct output using stable status/rule enums and the fixed module labels `kernel32.dll`, `kernelbase.dll`, `kernelx.dll`, `xgameruntime.dll`, `d3d12_x.dll`, `xaudio2_9.dll`, and `other`. Match the whole label case-insensitively and never copy unknown strings into output or summary diagnostics. Iterate in stable bucket order, use checked aggregation, and write via the launcher's output helper only after the input/alias check. Print a short line from the summary's safe fields.
- [ ] Re-run the filtered command and `cargo nextest run -p emax-launcher`; expect all new tests and prior run/inspect tests to pass, subject to pending schema snapshot review.
- [ ] Review the data-flow allowlist and commit with `feat: summarize A5 observations with fixed buckets`.

### Task 3 — Enforce local report filenames in version control

**Consumes** The launcher artifact names and `xtask::files::tracked_files`, which already lists cached and nonignored candidates.

**Produces** A distinct policy finding for tracked or candidate artifacts named `report.json`, `run-report.json`, `a5-summary.json` or `emax-boot.json`, including nested variants and case-insensitive matching on Windows. Ignore these artifacts by name in local workspaces.

- [ ] Add `local_a5_artifact_names_are_rejected_at_any_depth`. Check all filenames, a mixed-case nested filename, and similarly named benign files. Verify an ignored-but-force-added file remains visible to the policy listing using a synthetic temporary Git repository. Verify the existing `target` exclusion for nontracked synthetic artifacts.
- [ ] Run `cargo nextest run -p xtask -E 'test(/artifact|tracked_files/)'`; expect missing policy assertions to fail.
- [ ] Add the filename matcher and ignore rules and reuse the existing cached/nonignored listing. Keep boot descriptor naming aligned with A5a.
- [ ] Re-run the filtered tests and `cargo xtask policy`; expect synthetic policy cases and the project scan to pass.
- [ ] Commit with `chore: guard local A5 evidence filenames`.

### Task 4 — Verify the runbook and collect the local observation

**Consumes** Verified A5a plus Tasks 1–3.

**Produces** `docs/runbooks/a5-observation.md`, and after the authorized real attempt a dated prose record for D6 or the earlier blocker. The runbook is implementation documentation. The real run is a separate action by the operator.

- [ ] Write the runbook with explicit prerequisites, same-EXE selection, read-only verification under the actual launch identity, writable off-tree evidence and scratch regardless of output basename, and the decision table below. Include a dry run with the generated title covering a confirmed trap and a bounded timeout or refusal.
- [ ] Verify the ordinary Windows workspace gate, then generate the fixture and run the filtered ignored synthetic title suite. Expect the exact D6 predicate for the fixture trap and an open gate for each negative fixture. Require owner review of any affected snapshot before treating the synthetic gate as green.
- [ ] Have the operator run the commands locally after confirming off-tree paths and title-directory write denial. Stop before executing native code on a static readiness blocker. Run `summarize` on a produced run report, including partial reports. Keep console logs local as well. Follow the row for the observed outcome. Record only date, gate verdict and blocker category in the committed prose. A sanitized summary can be shared at the operator's discretion.
- [ ] Review the runbook and record against the policy and snapshot rules. Commit the runbook and later, separately, the actual observation with neutral names. Keep the intermediate gate open until there is verified evidence.

#### Operator command sequence

Run from the workspace root after assigning `$titleDir` and `$titleExe` privately. `$titleExe` is the selected EXE's filename. The evidence directory must be writable, private, and outside the repo and title directory. Use the Windows launcher from both built binaries. Redirect output from real-title commands to local files and read those files locally only.

```powershell
cargo build -p emax-launcher --release --bins
$evidenceDir = Join-Path $env:LOCALAPPDATA ('emax\evidence\' + (Get-Date -Format 'yyyy-MM-dd-HHmmss'))
New-Item -ItemType Directory -Path $evidenceDir
$launcher = Join-Path (Get-Location) 'target\release\emax-launcher.exe'
$inspectReport = Join-Path $evidenceDir 'report.json'
$runReport = Join-Path $evidenceDir 'run-report.json'
$summaryReport = Join-Path $evidenceDir 'a5-summary.json'
& $launcher inspect $titleDir --out $inspectReport *> (Join-Path $evidenceDir 'inspect.log')
```

Confirm the selected EXE's reported layout, preferred base and readiness locally. If eligible, use the same title root and EXE. Add `--` followed by title arguments only if needed.

```powershell
& $launcher run $titleDir --exe $titleExe --require-preferred --timeout 120 --out $runReport *> (Join-Path $evidenceDir 'run.log')
if (Test-Path -LiteralPath $runReport) {
    & $launcher summarize $runReport --out $summaryReport *> (Join-Path $evidenceDir 'summary.log')
}
```

| Observation | Record |
|---|---|
| Complete manifest and snapshot, mapped image, first unresolved-import terminal event, matching child status | D6 met |
| Unsupported feature, bad layout or preferred-base reservation failure | D6 open, loader readiness blocker |
| Timeout, panic, early or exception-like exit, no matching terminal evidence, or incomplete report | D6 open, verified outcome or protocol blocker |
| Title returns without an unresolved-import event | D6 open, return observed |

### Synthetic A5b gate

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

Record the actual command outputs before scheduling the local attempt. Synthetic success certifies the tooling and its gates. The real-title result is measured separately.
