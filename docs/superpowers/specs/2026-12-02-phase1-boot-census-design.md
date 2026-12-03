# Phase 1 boot census and observation tooling — design

**Date** 2026-12-02 · **Status** ready for owner review · **Plan** [2026-12-02-phase1-boot-census](../plans/2026-12-02-phase1-boot-census.md)

## Intent

The existing A5 draft reports a verified D6 observation during CRT startup. Its summary grouped the boot imports under `other`. This slice adds a static census, gives the summary fixed family buckets, builds a tracked observation tool from the runbook, and moves `EMAX_BOOT` into the launch protocol registry. The historical verdict is recorded when the owner confirms it.

## Goals

1. **Static census.** `emax-launcher census <title-dir> [--exe <file>] [--out <path>] [--detail <path>]` reads one root image and says how many imports each bind rule (`hle`, `system_dll`, `stub`, `passthrough_unavailable`, `trap`) would cover, per fixed family label. It runs no title code.
2. **Summary buckets.** The summary gains fixed family buckets: exact `d3d12_xs.dll`, plus `api_set_core`, `api_set_crt`, `api_set_other`, `ext_ms`, `d3d12_other` and `msvc_runtime`. The summary schema moves from 1 to 2.
3. **Tracked tool.** `tools/a5-observe.ps1` replaces the untracked local script. Every path and account is a parameter. A rehearsal mode works only on generated test titles.
4. **D6 record.** `docs/reports/2026-12-02-a5-d6-observation.md` holds the date, the owner-confirmed verdict and the blocker category in prose.
5. **`EMAX_BOOT`.** It leaves the switch registry and becomes the one registered launch-protocol variable.

## Non-goals

- New HLE rows, loader changes or test-title changes. The startup-imports slice owns those.
- Predicting the first trap. Call order is dynamic, so only a run can find it.
- Modelling `--overlay` file hooks. The census models a default run, which is the runbook's run. Hooked `kernelbase` rows would read `trap` in the census.
- Replacing the environment-variable bootstrap with a handle-based transport.

## Approaches considered

**Census source.** Re-reading `inspect` cannot recover rule information. A launcher-local resolver would let the branches land independently, at the cost of duplicating System32 lookup and required-versus-optional failures. The selected design stacks census on startup imports and calls `emax_loader::bind::classify_default_import` in normal-then-delay order. It loads only fixed host DLLs from the shared rule table, never title-named DLLs. A generated-title run checks row-level parity. Counting policy coverage is independent of loader eligibility checks such as mapping and IAT-slot validation.

**Buckets.** (a) Copy DLL names: forbidden. (b) Hash names: unreadable and still title-derived. (c) Picked: a fixed vocabulary. The exact labels stay exact. A family label applies only when the whole lowercased name matches `[a-z0-9._-]+\.dll` and starts with a fixed public prefix, checked in order: `api-ms-win-core-`, `api-ms-win-crt-`, `api-ms-`, `ext-ms-`, `d3d12`, then `vcruntime`, `msvcp`, `ucrtbase` or `concrt`. Anything else goes to `other`. Only the label is ever written.

**`EMAX_BOOT`.** The existing variable carries launcher-to-host protocol state. The selected design keeps the transport and moves the variable to `PROTOCOL_VARIABLES`. Record D6 in `PASSED_GATES` after the owner confirms the historical verdict, then assert no operator switch names a passed gate as its expiry. An inherited handle would entail a separate transport change.

## Data hygiene

- `census.json` and `a5-summary.json` are built only from fixed labels, fixed rule tokens and numbers. Neither holds a title name, a path, a DLL name or an import name. The census and summarize commands print to stdout only from those same fixed tokens.
- `census-detail.json` lists every row by name. It is local only and written only when `--detail` names that basename. Validate both destinations before writing, including Windows case aliases and output paths resolving inside the title folder. `cargo xtask policy` rejects both census names at any depth.
- Retain bounded row metadata, reject a linked or reparse-point root image, and keep OS/parser error text and input paths out of census stdout. The tool rehearses with the freshly generated basic fixture and uses the tracked runbook as its behavioral source.
- The tool prints the first trap's names only with `-ShowFirstStop`. They stay local.
- Documents record only the date, the verdict and the blocker category. They hold no counts tied to a title, paths, executable names or import lists.

## Acceptance

- Secret-marker tests prove that no input string reaches `census.json`, the summary or either command's stdout, and that the detail file does carry them.
- Lookalike, path, suffix, whitespace and non-`.dll` names go to `other`. Prefix order is tested.
- `census_test_title_agrees_with_the_binder` matches a real run of the generated title, row by row, on id, DLL, import and rule.
- Policy rejects `census.json` and `census-detail.json`. The CLI refuses any other detail name.
- No switch expires at a passed gate, and `EMAX_BOOT` is a protocol variable that the host still scrubs.
- The tool has no user path or account default, and its schema checks match the Rust constants. A rehearsal on the generated trap-entry title exercises the D6 predicate on synthetic inputs. The historical D6 record comes from the user's confirmation of the earlier observation.
- The full done gate and the filtered `test_title` suite are green, with no pending snapshots.
