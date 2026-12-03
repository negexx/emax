# Phase 1 boot census and observation tooling — implementation plan

**Spec** [2026-12-02-phase1-boot-census-design](../specs/2026-12-02-phase1-boot-census-design.md) · **Branch** `feat/phase1-boot-census` starts from the approved startup-imports SHA or its merge on `origin/main`. Run Tasks 1–8. Task 9 records the historical observation upon owner confirmation.

**Goal** Report rule coverage for one root image and rehearse the A5 workflow on a generated title. The shared startup classifier supplies the same rule vocabulary as a default boot.

## Global constraints

- **Owned paths** `crates/emax-launcher/**` except the existing startup fixture test file `tests/run_test_title.rs`, `crates/emax-core/**`, `tools/a5-observe.ps1`, `docs/runbooks/a5-observation.md`, the conditional D6 report, `xtask/src/policy.rs` and the two census entries in `.gitignore`.
- **Dependencies** Use the existing launcher dependencies. Startup imports owns the shared classifier and export probing.
- **Hygiene:** no game data, real reports, real paths, executable names or import lists anywhere. Test fixtures are synthetic. Secret markers use the `zzsecret`/`ZzSecret…4f1a` style that `tests/summary.rs` already uses.
- **Snapshots:** no snapshot should change. The inspect output is untouched. If a `.snap.new` appears, stop and report it; never accept one.
- **Conventions:** typed errors, no `unwrap`/`expect` outside tests, a `// SAFETY:` comment on every `unsafe` block, `tracing` rather than `println!` in library code (the CLI already writes through the injected `stdout`), and `test_title` in the name of every test that needs the generated title.
- **Negative controls:** each task names one. Break the rule it names, run the named test, see it **fail**, then restore the code. Report the failing output in the task report. Never commit the broken state.

## Review focus

1. **No title string leaves through shareable output.** Secret markers never reach `census.json`, the summary, or the stdout of `census` or `summarize`. `census-detail.json` does carry them, which proves the markers were in the input.
2. **Family classification is fixed and ordered.** Exact labels stay exact. Paths, suffixes, whitespace, uppercase lookalikes with extra text, and names that do not end in `.dll` go to `other`. `api-ms-win-core-`/`api-ms-win-crt-` are checked before `api-ms-`, and `d3d12_x(s).dll` before `d3d12`.
3. **The census agrees with the binder.** On the generated title the census rows equal the run report's rows: same order, ids, DLLs, imports and rules.
4. **The detail listing is fenced.** It is written only under the exact name `census-detail.json`, never to the same file as `--out`, never inside the title folder, and policy rejects both census names at any depth.
5. No switch expires at a published passed gate. `EMAX_BOOT` stays scrubbed. The tool has no personal defaults, rehearses only with the generated basic fixture, and matches the Rust schema versions. A rehearsal verdict is synthetic evidence.

---

## Task 1 — Summary family buckets (summary schema 2)

**Files** `crates/emax-launcher/src/summary.rs`, `crates/emax-launcher/tests/summary.rs`

**Interfaces**
- `pub const SUMMARY_SCHEMA_VERSION: u32 = 2;`
- `ModuleBucket` variants, in this order: `Kernel32, KernelBase, KernelX, XGameRuntime, D3d12X, D3d12Xs, XAudio2_9, ApiSetCore, ApiSetCrt, ApiSetOther, ExtMs, D3d12Other, MsvcRuntime, Other`. `ALL: [Self; 14]` lists them in the same order.
- `as_str` labels: `kernel32.dll`, `kernelbase.dll`, `kernelx.dll`, `xgameruntime.dll`, `d3d12_x.dll`, `d3d12_xs.dll`, `xaudio2_9.dll`, `api_set_core`, `api_set_crt`, `api_set_other`, `ext_ms`, `d3d12_other`, `msvc_runtime`, `other`.
- `ModuleCounts` gains the fields `d3d12_xs`, `api_set_core`, `api_set_crt`, `api_set_other`, `ext_ms`, `d3d12_other` and `msvc_runtime`, each with a `#[serde(rename = "<label>")]`. `other` stays the last field. `get` and `get_mut` cover every variant.
- `ModuleBucket::classify(dll)`:
  1. A whole-string, case-insensitive match against the seven exact labels returns that label.
  2. Otherwise lowercase the name. If any byte falls outside `[a-z0-9._-]`, or the name does not end with `.dll`, return `Other`.
  3. Otherwise test the prefixes in order: `api-ms-win-core-` → `ApiSetCore`; `api-ms-win-crt-` → `ApiSetCrt`; `api-ms-` → `ApiSetOther`; `ext-ms-` → `ExtMs`; `d3d12` → `D3d12Other`; `vcruntime`, `msvcp`, `ucrtbase` or `concrt` → `MsvcRuntime`. Anything else is `Other`.
- Update the module doc comment so it describes the family rule.

**Failing tests first** (add to `tests/summary.rs`)
- `summary_family_buckets_classify_api_sets_and_d3d12`: a table of `(input, expected label)` pairs. It must include `API-MS-WIN-CORE-SYNCH-L1-2-0.DLL`→`api_set_core`, `api-ms-win-crt-runtime-l1-1-0.dll`→`api_set_crt`, `api-ms-win-eventing-provider-l1-1-0.dll`→`api_set_other`, `ext-ms-win-foo-l1-1-0.dll`→`ext_ms`, `d3d12_xs.dll`→`d3d12_xs.dll`, `D3D12_X.DLL`→`d3d12_x.dll`, `d3d12core.dll`→`d3d12_other`, `vcruntime140.dll`/`ucrtbase.dll`→`msvc_runtime`, and these as `other`: `C:\x\api-ms-win-core-a.dll`, `api-ms-win-core-a.dll.zz`, `api-ms-win-core-a b.dll`, `api-ms-win-core-a`, `d3d12_x.dll.zz`, `ucrtbase.exe` and the empty string.
- `summary_v2_reports_family_counts_without_copying_names`: a trapped, verified report whose rows have the DLLs `api-ms-win-core-zzsecret-4f1a.dll` (trap, first trap), `api-ms-win-crt-zzsecret-4f1a.dll` and `d3d12_xs.dll`. Assert `schema_version == 2`, `modules.api_set_core.imports == 1`, `first_unresolved == Some(ApiSetCore)`, the JSON keys `api_set_crt` and `d3d12_xs.dll` exist, and `assert_no_forbidden` holds after adding the new marker to `FORBIDDEN`.
- Change the three `schema_version == 1` assertions (around lines 215, 703 and 778) to `SUMMARY_SCHEMA_VERSION`, and add an `assert_eq!(SUMMARY_SCHEMA_VERSION, 2)`.

Run `cargo nextest run -p emax-launcher -E 'test(/summary/)' --no-tests=fail`. First write red checks against public JSON values and string labels so they compile on schema 1 and fail with the existing schema or `other` bucket. Add typed enum assertions after defining the new variants.

**Minimal change** Make the edits listed under **Interfaces** above. `summary_never_copies_title_strings` must stay green unchanged: its three lookalikes must still land in `other`.

**Negative control** Drop the `.dll` suffix check. `summary_family_buckets_classify_api_sets_and_d3d12` must then fail on `api-ms-win-core-a.dll.zz`. Separately, move the `api-ms-` prefix ahead of `api-ms-win-core-`: the same test must fail on the `api_set_core` row.

**Commit** `feat: bucket summary imports by fixed API-set and D3D12 families`

## Task 2 — Census core

**Files** add `crates/emax-launcher/src/census.rs` and export it from `crates/emax-launcher/src/lib.rs`.

**Consumes** `emax_loader::bind::classify_default_import(&str, &ImportEntry) -> Result<BindRule, BindError>` from startup imports.

**Interfaces**
```rust
pub const CENSUS_SCHEMA_VERSION: u32 = 1;
pub const CENSUS_DETAIL_FILE_NAME: &str = "census-detail.json";
pub struct CensusRow { pub id: u32, pub dll: String, pub import: String, pub rule: BindRule, pub family: ModuleBucket, pub delay: bool }
pub struct Census { rows: Vec<CensusRow> }           // fn rows(&self) -> &[CensusRow]; fn summary(&self) -> Result<CensusSummary, CensusError>; fn line(&self) -> String
#[derive(Serialize)] pub struct RuleTally { pub hle: u64, pub system_dll: u64, pub stub: u64, pub passthrough_unavailable: u64, pub trap: u64 }
#[derive(Serialize)] pub struct FamilyTally { pub imports: u64, #[serde(flatten)] pub rules: RuleTally }
pub struct FamilyTallies([FamilyTally; 14]);     // manual Serialize: a map keyed by ModuleBucket::ALL[i].as_str(), in ALL order
#[derive(Serialize)] pub struct CensusSummary { pub schema_version: u32, pub binding: &'static str /* "default" */, pub import_count: u64, pub delay_import_count: u64, pub rules: RuleTally, pub families: FamilyTallies }
#[derive(Serialize)] pub struct CensusDetail<'a> { pub schema_version: u32, pub local_only: bool /* true */, pub rows: &'a [CensusRow] }  // CensusRow derives Serialize; rule and family serialise as their fixed tokens
pub enum CensusError {
    Read(std::io::Error), TooLarge { limit: u64 }, Parse(emax_pe::PeError),
    Classify(emax_loader::BindError), TooManyImports { count: usize, limit: usize },
    MetadataOverBudget { limit: usize }, Overflow,
}
fn census_modules(normal: &[ImportModule], delay: &[ImportModule],
    classify: impl Fn(&str, &ImportEntry) -> Result<BindRule, emax_loader::BindError>,
) -> Result<Census, CensusError>;
pub fn census_image(path: &Path) -> Result<Census, CensusError>;
```
- Open the root image once and read up to `emax_pe::MAX_IMAGE_BYTES + 1` to detect overrun. Parse its normal and delay imports. Preserve this order and zero-based IDs. By-name rows retain their name and ordinal rows use `#<n>` to match the binder.
- Call the shared classifier in production. Serialize `BindRule::as_str()` and `ModuleBucket::as_str()` as the fixed tokens. Give classifier failures a fixed message for CLI output and retain the typed source for local diagnosis.
- If the normal and delay rows together exceed `emax_loader::events::MAX_IMPORT_ROWS`, return `TooManyImports`, as the binder's `check_import_rows` does.
- Before cloning row names, charge `size_of::<CensusRow>()` and the copied DLL and formatted import string lengths for each retained row. Use checked arithmetic and `MAX_BIND_RETAINED_BYTES` as the census collection limit. Use a low-budget fixture for repeated long names to exercise rejection without a large allocation.
- All aggregation uses checked arithmetic, and an overflow returns `Overflow`. `Display` for `CensusError` never prints row text.
- `line()` returns `census: <n> imports (<d> delay): hle <a>, system_dll <b>, stub <c>, passthrough_unavailable <e>, trap <f>`.

**Failing tests first** (`#[cfg(test)] mod tests` in `census.rs`; build each `ImportModule` by hand with `iat_rva: Rva(0x2000)`)
- `census_maps_every_rule_in_binder_order` injects a classifier yielding the five rule kinds over three normal rows and two delay rows, including a named and an ordinal row. Assert IDs 0–4, delay flags, rules, families and totals. Task 5 covers the shared classifier against a binder run on synthetic data.
- `census_summary_never_copies_names`: rows that carry `zzsecret-module-4f1a.dll`, `api-ms-win-core-zzsecret-4f1a.dll` and `ZzSecretImport4f1a`. Serialise `summary()` and `line()`. Walk the JSON as `tests/summary.rs::assert_no_forbidden` does, and assert that no marker appears and that every one of the 14 family keys is present. Then serialise `CensusDetail` and assert that it **does** contain the markers.
- `census_refuses_more_rows_than_the_binder`: a normal module whose `entries` length is `MAX_IMPORT_ROWS + 1` returns `TooManyImports`. Build the entries with a cheap `ByOrdinal(1)` repeat.
- `census_rejects_metadata_over_budget` passes a small retained-byte budget to the private census implementation. Repeated DLL names charge every copied row, and the limit applies before cloning or classifying.

Run `cargo nextest run -p emax-launcher -E 'test(/census/)' --no-tests=fail`. **Expected failure:** the module does not compile yet.

**Negative control** Have `census_modules` iterate only the normal table. `census_maps_every_rule_in_binder_order` must fail on the row count and on the delay row.

**Commit** `feat: add a static import census from the shipped rule table`.

## Task 3 — `census` command

**Files** `crates/emax-launcher/src/cli.rs`, `crates/emax-launcher/src/run.rs` (make `resolve_image` `pub(crate)`; nothing else changes)

**Interfaces**
- `USAGE` gains the line `emax-launcher census <title-dir> [--exe <file>] [--out <path>] [--detail <path>]`. `DEFAULT_CENSUS_OUT = "census.json"`.
- Add `Command::Census(CensusArgs { title_dir, exe: Option<String>, out: PathBuf, detail: Option<PathBuf> })`. `parse_census` follows the shape of `parse_inspect`: a repeated flag or a stray `-…` is a usage error.
- `CliError::Census(CensusError)`: `exit_code` 1, plus `Display` and `source` arms.
- `census_title`:
  1. Refuse a path that is not a folder, as `inspect_title` does.
  2. Run `check_out(title_dir, out)`.
  3. When `detail` is set, require its filename to match `CENSUS_DETAIL_FILE_NAME` case-insensitively and use a fixed usage error otherwise. Run `check_out(title_dir, detail)`. Compare the canonical destinations with the existing Windows-aware `same_path` helper before writing either.
  4. Pick the image with `run::resolve_image(title_dir, exe)`. Refuse a selected image that is a symlink or reparse point using `symlink_metadata` and the existing helper before reading. Keep operational error text and input paths out of stdout. Do not change `run` image selection behavior.
  5. Call `census_image`, write the summary with `write_json_replacing(out, ...)`, write the detail when it was asked for, and print `census.line()`.

**Failing tests first** (`cli.rs` tests module; the fixture is `test_support::a5_prerequisite_image()` written as `probe.exe` in a `ScratchDir`)
- `census_command_writes_fixed_label_counts`: run `census <dir> --out <scratch>/census.json` and assert exit 0. The JSON must show `import_count == 3`, `delay_import_count == 1`, `families["kernelx.dll"].hle == 2`, and `families["xaudio2_9.dll"].imports == 1` with its one row under `system_dll` or `passthrough_unavailable`. No detail file is created.
- `census_command_keeps_names_out_of_shareable_output`: search the image bytes for `xaudio2_9.dll\0` and overwrite it in place with `zzsecret-4f1a.dll\0`. That fits, because the name slot has 24 bytes before the next field. Overwrite `XAudio2Create\0` with `ZzSecretImp4f1a\0` the same way. Run with `--detail <scratch>/census-detail.json`. Neither marker may appear in `census.json` or in stdout, and both must appear in `census-detail.json`.
- `census_command_refuses_a_misnamed_or_aliased_detail` checks `rows.json`, the same path for both outputs, and differing Windows case spellings of a missing output. Require usage exit 2 and no written output. Also add a reparse-point image refusal using the Windows fixture mechanism available to the tests.
- `census_command_refuses_output_inside_the_title_folder`: the same refusal as `out_inside_title_dir_is_refused`, for both `--out` and `--detail`.
- Extend the existing usage test (around lines 1385–1400) with `assert!(USAGE.contains("emax-launcher census <title-dir>"))`.

Run `cargo nextest run -p emax-launcher -E 'test(/census_command|usage/)' --no-tests=fail`. **Expected failure:** usage error 2, because `census` is not a command yet.

**Negative control** Remove the detail-name check. `census_command_refuses_a_misnamed_or_aliased_detail` must fail.

**Commit** `feat: add the census command with a guarded local detail listing`

## Task 4 — Policy and ignore rules for census outputs

**Files** `xtask/src/policy.rs`, `.gitignore`

- Append `"census.json"` and `"census-detail.json"` to `A5_ARTIFACT_NAMES`, and update its doc comment. In `.gitignore`, add both names under `# Local A5 evidence`.
- **Failing test first:** extend `local_a5_artifact_names_are_rejected_at_any_depth`. Add both names to `artifacts`, and add `census.json.md`, `my-census.json` and `census-detail.jsonl` to `benign`. Run `cargo nextest run -p xtask -E 'test(/local_a5_artifact/)' --no-tests=fail`. **Expected failure:** an empty findings vector for `census.json`.
- **Negative control:** remove `"census-detail.json"` from the list. The test must fail.
- Run `cargo xtask policy` and expect `0 finding(s)`.

**Commit** `chore: reject census outputs in the no-game-data policy`

## Task 5 — Census agrees with the binder on the generated title

**Files** add `crates/emax-launcher/tests/census_test_title.rs`

- `census_test_title_agrees_with_the_binder` (`#[ignore = "needs cargo xtask gen-test-title"]`):
  1. Run `census_image` on `target/test-titles/basic/basic.exe`.
  2. Run the same title with `run::run_title(dir, None, Path::new(env!("CARGO_BIN_EXE_emax-host")), scratch, RunOptions { base_policy: BasePolicy::AllowRelocate, timeout: Duration::from_secs(30), title_args: &[] })`. Use a private `Scratch` type copied from `run_test_title.rs`, under the system temp folder and removed on drop.
  3. Assert `report.protocol_complete`.
  4. Assert that the two row lists match exactly as `(id, dll, import, rule)` tuples, where the run side's id is `ImportId::get()`.
  5. Assert that `census.summary()?.rules` equals the rule counts of `report.imports`.
- Do not hard-code the row count or the title's import names: the startup-imports slice may change both.
- Run `cargo xtask gen-test-title` then `cargo nextest run -p emax-launcher --run-ignored only -E 'test(/census_test_title/)' --no-tests=fail`. **Expected first result:** pass, because the census is complete. This task is a guard, so its red evidence is the negative control.
- **Negative control:** in `census_modules`, process the delay table before the normal table. The test must fail on the `(id, …)` comparison. The generated title has a delay import, so the order shows.

**Commit** `test: check the census against the binder on the test title`

## Task 6 — `EMAX_BOOT` becomes a launch-protocol variable

**Files** `crates/emax-core/src/switches.rs`, `crates/emax-launcher/src/boot.rs` (doc comments only)

**Interfaces**
```rust
pub struct ProtocolVariable { pub name: &'static str, pub owner: &'static str, pub purpose: &'static str }
pub const PROTOCOL_VARIABLES: &[ProtocolVariable] = &[ /* BOOT, owner "emax-launcher", purpose as today */ ];
/// Gates already passed; a switch may not name one as its expiry.
pub const PASSED_GATES: &[&str] = &[]; // add confirmed gates in their publication task
```
- Remove `BOOT` from `SWITCHES` and keep the `BOOT` constant. Update the module doc. Switches are operator configuration and expire. Protocol variables are launcher↔host plumbing, set only by the launcher, scrubbed by the host before title code, and never read as configuration.
- In `boot.rs`, `BOOTSTRAP_VARIABLE`'s doc comment changes from "registered bootstrap switch" to "registered launch-protocol variable".

**Failing tests first** (`switches.rs` tests)
- `no_switch_expires_at_a_passed_gate` checks every expiry against `PASSED_GATES`. A positive control uses an injected passed-gate list containing an existing expiry and verifies detection before Task 9 fills the registry.
- `the_bootstrap_variable_is_a_launch_protocol_variable`: `BOOT` is in `PROTOCOL_VARIABLES` with owner `emax-launcher`, and it is not in `SWITCHES`.
- `protocol_variables_and_switches_share_one_namespace`: every name in both lists starts with `EMAX_`, and no name appears twice across the two lists.
- Delete `the_bootstrap_switch_is_registered_with_its_d6_expiry`.
- Run `cargo nextest run -p emax-core --no-tests=fail`. **Expected failure:** compile errors for `PASSED_GATES` and `PROTOCOL_VARIABLES`.

**Negative control** Put `BOOT` back into `SWITCHES` and verify `the_bootstrap_variable_is_a_launch_protocol_variable` fails. Exercise the expiry invariant with the injected passed-gate control. Run `cargo nextest run -p emax-launcher -E 'test(/launch_contract|boot/)'` to verify the host still scrubs the variable.

**Commit** `refactor: register EMAX_BOOT as a launch-protocol variable`. Explain that this is protocol transport, independent of the historical D6 verdict.

## Task 7 — Tracked observation tool

**Files** add `tools/a5-observe.ps1` and `crates/emax-launcher/tests/observe_script.rs`. Transcribe the behavior from the tracked A5 runbook and use new synthetic smoke evidence.

**Script contract** (`#requires -Version 7.0`, `$ErrorActionPreference = 'Stop'`)
- **Parameters:** `[Parameter(Mandatory)][string]$TitleDir`; `[Parameter(Mandatory)][string]$TitleExe`; `[string]$ExpectedAccount`, optional, which compares the part of the identity after `\` and otherwise prints the identity name to the local console; `[string]$LauncherDir`, default `<repo>\target\release`, with `<repo> = Split-Path -Parent $PSScriptRoot`; `[string]$EvidenceRoot`, default `Join-Path $env:LOCALAPPDATA 'emax'`; `[ValidateRange(1,3600)][int]$TimeoutSeconds = 120`; `[switch]$Rehearsal`; `[string[]]$TitleArgs = @()`; `[switch]$ShowFirstStop`. No other default may name a user, a folder or an account.
- **Guards:**
  - Refuse an elevated window.
  - `$TitleExe` must be a bare `.exe` name.
  - Use full paths and `[IO.Path]`/`[IO.Directory]`/`[IO.File]` calls only. Never call `Resolve-Path` anywhere, and never `Set-Location` anywhere except into `$evidenceDir`. Explain why in a comment: the launch account cannot browse the granted folders' parents.
  - Evidence and scratch must lie outside the repository and the title folder.
  - Without `-Rehearsal`, the title folder must lie outside the repository, `$TitleArgs` must be empty, and the deny-ACE check plus the write probe run as in the runbook.
  - With `-Rehearsal`, accept only the full expected path to the freshly generated `target/test-titles/basic/basic.exe` with the selected basename `basic.exe`. Refuse alternate executables and linked/reparse-point fixture path components. Skip the ACL and probe steps, print `rehearsal: write protection not checked`, and pass `$TitleArgs` after `--`.
- **Steps:**
  1. Write protection.
  2. `inspect`, with the same selection and `static_eligible` stop rule as the runbook.
  3. `census` into `census.json`, without `--detail`.
  4. `run` with `--require-preferred --timeout $TimeoutSeconds`.
  5. `summarize`.
  6. Run the existing D6 predicate from the tracked runbook against the complete raw run report. Treat a census or summary mismatch as a tooling finding.
  7. Print the outcome, the refusal token, whether the D6 predicate was satisfied, and the fixed-label summary and census. Label rehearsal results synthetic. Print the first stop names only with `-ShowFirstStop` and label that line local-only.
  8. Print the evidence folder.
- **Schema checks:** `inspect` is `2`, `run` is `2`, summary is `2` and census is `1`. Write each as the literal `schema_version -ne <n>`.

**Failing tests first** (`tests/observe_script.rs`; it reads `concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/a5-observe.ps1")`)
- `observe_script_has_no_user_paths_or_accounts`: case-insensitively, the text holds none of `\users\`, `/users/`, `downloads`, `$account = '`, or `emax-runner`.
- `observe_script_never_resolves_or_enters_granted_folders`: no `Resolve-Path`; every `Set-Location` line contains `$evidenceDir`.
- `observe_script_schema_checks_match_the_launcher`: the text contains `schema_version -ne {SUMMARY_SCHEMA_VERSION}`, `-ne {RUN_REPORT_SCHEMA_VERSION}`, `-ne {CENSUS_SCHEMA_VERSION}` and the inspect `report::SCHEMA_VERSION`. Build each string from the public constants with `format!`.
- `observe_script_requires_title_parameters`: the `param(` block holds `[Parameter(Mandatory)]` before `$TitleDir` and before `$TitleExe`.
- Run `cargo nextest run -p emax-launcher -E 'test(/observe_script/)' --no-tests=fail`. **Expected failure:** the file is missing.

**Negative control** Add a `$TitleDir = 'C:\Users\someone\game'` default. `observe_script_has_no_user_paths_or_accounts` must fail.

**Rehearsal check** (synthetic only; record the output tail in the task report)
```powershell
cargo build -p emax-launcher --bins
cargo xtask gen-test-title
pwsh -NoProfile -File tools/a5-observe.ps1 -TitleDir (Join-Path (Get-Location) 'target\test-titles\basic') -TitleExe basic.exe -LauncherDir (Join-Path (Get-Location) 'target\debug') -EvidenceRoot (Join-Path $env:TEMP 'emax-rehearsal') -Rehearsal -TitleArgs '--emax-mode=trap-entry'
pwsh -NoProfile -File tools/a5-observe.ps1 -TitleDir (Join-Path (Get-Location) 'target\test-titles\basic') -TitleExe basic.exe -Rehearsal -TitleArgs '--emax-mode=trap-entry' -LauncherDir (Join-Path (Get-Location) 'target\debug') -EvidenceRoot (Join-Path $env:TEMP 'emax-rehearsal') -ExpectedAccount 'no-such-account'
```
Expect `D6 met  : True` from the first command, with a census line and a summary at schema 2. Expect the second command to throw before inspect. Run rehearsal mode only on the generated title, with evidence under `$env:TEMP\emax-rehearsal`, and run the tool against nothing else.

**Commit** `feat: add a parameterised A5 observation tool`

## Task 8 — Runbook and synthetic rehearsal

**Files** `docs/runbooks/a5-observation.md`.

- **Runbook changes:**
  - Bump **Date** and **Status**.
  - Add a prerequisite: the launch account may read the granted title and evidence folders without being able to browse their parents. PowerShell `Set-Location` and `Resolve-Path` then fail with access denied, so work with full paths and .NET calls.
  - Replace the hand-pasted **Prepare the session**, **Inspect** and **Run and summarize** blocks with one section, **Run the observation tool**. It gives the `tools/a5-observe.ps1` invocation and its parameters, and says what each step checks. The stop rule, the readiness blocker list, the D6 predicate and the decision table stay in prose.
  - Add a **Static census** section covering the command, the fixed families, the `binding: default` meaning (no `--overlay` hooks), and the fact that a census never replaces a run for D6.
  - Summary v2: list the 14 bucket labels and the family rule.
  - Evidence table: add `census.json` (local; shareable at the operator's discretion, like the summary) and `census-detail.json` (local only; rejected by policy). Remove any guidance to paste the first stop.
  - Rehearsal: describe `-Rehearsal` on `target\test-titles\basic` with `--emax-mode=trap-entry`.
  - **Verification:** add an active dated entry for this branch's head, with the counts from the full gate and the filtered `test_title` suite as this run measured them. Keep the earlier entries as dated history.
- Check the runbook preserves the D6 predicate and distinguishes fixture rehearsal from the historical observed verdict.
- **Check:** `cargo xtask policy` reports `0 finding(s)`. Searching both files for `\Users\`, `.exe` (other than `basic.exe` and the tool and launcher names), `api-ms-win-` (allowed only in the family-rule description) and digits next to "imports" shows nothing tied to the title.

**Commit** `docs: document boot census and the A5 observation tool`.

## Task 9 — Publish the confirmed historical D6 result

**Files** `docs/reports/2026-12-02-a5-d6-observation.md` and `crates/emax-core/src/switches.rs`.

- Proceed when the owner confirms the earlier run met the documented D6 predicate and authorizes the prose record. Tasks 1–8, review and rehearsal can finish independently. Do not open the historical evidence in an OpenCode session.
- Record only the date, owner-confirmed verdict and broad blocker category in three prose sentences. For the existing draft those values are 2 December 2026, D6 met and an unresolved import during CRT startup. Verify them against the owner’s confirmation.
- Add `"D6 review"` to `PASSED_GATES`. Temporarily add a switch expiring at D6 to prove the invariant fails. Restore it, run the focused core tests and full gate, and run a fresh branch review on the final SHA.
- Commit `docs: record the confirmed D6 observation`.

## Dependencies and follow-ups

- Start after startup imports supplies `classify_default_import`. Record the exact base SHA and compare census branch changes against it. Rerun parity on the combined head after rebasing or merging.
- Keep `binding: default` in the output and report what would bind in default mode. Overlay resolution, IAT eligibility and dynamic call order are outside the census contract.
