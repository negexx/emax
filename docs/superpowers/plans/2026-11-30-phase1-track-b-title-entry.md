# Phase 1 Track B Synthetic Title-Side Graphics Entry Implementation Plan

> **For agentic workers** Use superpowers:subagent-driven-development to execute one task at a time in OpenCode. Each task has a failing test, a scoped implementation, and a fresh independent review.

**Status** Draft for owner approval.

**Goal** Prove a generated title reaches the exact named Xbox Series device-create entry, receives `E_NOTIMPL`, and records one call through the existing loader and launcher protocol.

**Architecture** Add a single HLE table row for the existing returning diagnostic stub. Build a separate graphics variant of the current no-CRT synthetic title and run it through the existing launcher and host. The negative mode verifies a neighboring unknown import still traps.

**Tech stack** Stable Rust, edition 2024, Windows x64 MSVC, existing `raw-dylib`, `xtask`, and nextest.

**Spec** [Synthetic title-side graphics entry design](../specs/2026-11-30-phase1-track-b-title-entry-design.md)

## Scope and file ownership

Use a dedicated `codex/phase1-track-b-title-entry` worktree. Resolve `origin/main` when starting and pin its full SHA. The design was checked at `84f13e15c18e` (full SHA in the execution ledger). Reconcile any new changes to the files below before starting. Keep the active C2b and memory-budget worktrees independent. This slice needs only generated inputs, existing dependencies, and existing loader configuration.

| Task | Files | Responsibility |
| --- | --- | --- |
| 1 | `test-titles/basic/Cargo.toml`, `test-titles/basic/src/main.rs`, new `test-titles/basic/src/graphics.rs`, `xtask/src/gen_test_title.rs`, `xtask/src/main.rs`, `crates/emax-launcher/tests/inspect_test_title.rs` | Feature-gated fixture, third generated artifact, and import isolation test |
| 2 | `crates/emax-hle/src/imports.rs`, `crates/emax-launcher/tests/run_test_title.rs` | Exact device-entry rule and end-to-end positive and negative acceptance |

## Review focus

- Check the compiled import descriptors for all three artifacts. Feature unification and a reused output path could otherwise leak graphics imports into an existing fixture.
- Confirm one exact name and Series module match. Explicitly exercise an Xbox One or desktop module, a suffixed lookalike, a case mismatch on the symbol, and an ordinal.
- Require the title to verify the signed failing HRESULT and output canary. The bind report alone cannot prove the call executed or returned correctly.
- On the negative path, require a verified terminal event and the matching host and launcher statuses. A crash or missing result should fail the test.
- Inspect the diff for changes to thunk generation, report schemas, runtime settings, or graphics resource initialization. The one existing stub path covers this slice.

## Task 1 — Generate the isolated graphics fixture

**Consumes** `gen_test_title::build(root, feature, build_dir, name)`, the fixture's existing `command_line`, `next_argument`, and `matches_at` helpers, the launcher's `program -- <title arguments>` shape, and the launcher test package's existing `emax-pe` dependency.

**Produces** `gen_test_title::Artifacts::graphics: PathBuf`, the artifact `target/test-titles/graphics/basic.exe`, and two graphics fixture modes for Task 2.

- [ ] Add ignored `graphics_imports_are_isolated_to_the_graphics_test_title` in `inspect_test_title.rs`. Open the generated `basic`, `overlay`, and `graphics` executables and use `PeImage::parse`, `imports()`, and `delay_imports()` to verify isolation. Require one normal `d3d12_xs.dll` descriptor with exactly `D3D12XboxCreateDevice` and `EmaxSyntheticUnknownGraphicsImport` by name in the graphics image. Require the module to be absent from the two existing variants and from the delay tables of all three. Compare module names case-insensitively. A missing artifact fails with the generator command in the diagnostic.
- [ ] Run `cargo xtask gen-test-title`, then `cargo nextest run -p emax-launcher --run-ignored only -E 'test(graphics_imports_are_isolated_to_the_graphics_test_title)' --no-tests=fail`. Expect failure because the graphics artifact is absent.
- [ ] Add `graphics-fixture = []` and gate `mod graphics` and its entry dispatch in `basic/src/main.rs`. Implement `graphics::selected_mode() -> Option<u32>`. Skip the executable token without decoding it. For a quoted executable, start after its closing quote. For an unquoted executable, start at the first space or tab. Use `next_argument` to require a standalone `--` followed by an exact length and byte-for-UTF-16 match to either graphics mode. An absent, oversized, or unmatched token returns `None`. Leave other modes' parsing alone.
- [ ] Declare the known import in `graphics.rs` as `unsafe extern "system"` with arguments `*mut c_void`, `*const c_void`, `*const c_void`, and `*mut *mut c_void`, returning `i32`. Use a `raw-dylib` link for `d3d12_xs` and declare the synthetic unknown name in the same import block with no parameters and a `u32` return. The known mode uses a null adapter, live opaque local parameter and IID storage, and a valid local output slot initialized with a pointer to a live fixture canary. Check `0x8000_4001u32 as i32` and that the slot is unchanged, then return `0x55`. Return `0x56` on HRESULT mismatch and `0x57` on output mutation. The unknown mode calls only the synthetic import and returns `0x58` if it gets control back. Add `SAFETY` comments for the native calls. Calls are reachable only from the graphics variant and its explicitly selected modes.
- [ ] In `gen_test_title.rs` call `build` with `Some("graphics-fixture")`, `target/test-titles-build-graphics`, and name `graphics`. Keep the existing delay-patching and atomic install path for each artifact. Report the graphics artifact as the third path in `run_gen_test_title` after the existing two. No workflow change is needed because CI already generates artifacts before selecting tests named `test_title`.
- [ ] Rerun the red commands and run `cargo nextest run -p emax-launcher --run-ignored only -E 'test(/inspect_test_title/)' --no-tests=fail`. Expect the isolation test and existing baseline snapshot to pass. Run fixture format and graphics-feature Clippy from the final gate below. Commit `test: generate a title-side graphics fixture` after review.

## Task 2 — Bind the named refusal and prove the outcomes

**Consumes** `emax_hle::imports::lookup`, `Rule::Stub`, `E_NOTIMPL`, and the two modes from Task 1. Reuse the existing `RunOptions`, `RunReport`, and `Scratch` integration helpers.

**Produces** The single `d3d12_xs!D3D12XboxCreateDevice` row, with the existing `stub` reporting semantics.

- [ ] Add `graphics_probe_matches_only_the_series_named_entry` in `emax-hle/src/imports.rs`. Assert `lookup("D3D12_XS.DLL", ImportKey::Name("D3D12XboxCreateDevice"))` yields `RuleKind::Stub` with `Rule::Stub { ret: E_NOTIMPL }`, and the suffixless spelling yields the same result. Assert no rule for that symbol under `d3d12_x.dll`, `d3d12.dll`, or `d3d12_xs.dll.extra`, or for `D3D12CreateDevice`, `d3d12xboxcreatedevice`, `D3D12ConsCreateDevice`, the synthetic unknown name, and ordinal 1 under `d3d12_xs.dll`.
- [ ] Add ignored `run_test_title_graphics_entry_returns_a_counted_refusal`, `run_test_title_graphics_unknown_import_traps`, and `run_test_title_graphics_mode_requires_an_exact_argument` in `run_test_title.rs`. Use `run_title` with the graphics artifact's directory, the existing host binary, a distinct scratch directory per run, and a 30-second timeout. Share the existing helper shape if it avoids duplication without changing the baseline callers' behavior.
  - In the positive test run `--emax-mode=graphics-entry` with both `AllowRelocate` and `ForceRelocate`. Assert `mapped`, `protocol_complete`, `incomplete.is_none()`, outcome `returned`, exit `0x55`, child exit `Some(0x55)`, and no terminal trap. Assert `relocated` for the forced run. Match the exact graphics manifest rows by DLL/symbol, assert known `stub` and one call in both the manifest and `stub_calls`, and assert unknown `trap` with zero calls.
  - In the negative test run `--emax-mode=graphics-unknown` with `AllowRelocate`. Assert `mapped`, `protocol_complete`, `incomplete.is_none()`, outcome `trapped`, both exits equal to `emax_loader::ExitCode::UnresolvedImport as u32`, and `first_trap.kind == "unresolved_import"`. Require the trap ID to resolve to the exact `d3d12_xs.dll!EmaxSyntheticUnknownGraphicsImport` manifest row with rule `trap`. Assert the known row is bound as a `stub` with zero calls.
  - In the mode test run `--emax-mode=graphics-entry-extra` and `--note=--emax-mode=graphics-unknown` in separate children. Assert a complete `returned` report, the ordinary fixture status `0x45`, no terminal trap, and zero calls on both graphics rows in each run.
- [ ] Run `cargo nextest run -p emax-hle -E 'test(graphics_probe_matches_only_the_series_named_entry)' --no-tests=fail` and `cargo nextest run -p emax-launcher --run-ignored only -E 'test(/run_test_title_graphics_/)' --no-tests=fail`. Expect the new rule assertion and positive fixture to fail. The negative test's known-row assertion can also fail before the rule exists. Inspect the negative report for its expected unresolved terminal event.
- [ ] Add exactly one `ImportRule` with `dll: "d3d12_xs"`, `Key::Name("D3D12XboxCreateDevice")`, and `Rule::Stub { ret: E_NOTIMPL }`. Comment that it is a counted refusal and touches no title arguments. Existing lookup, IAT binding, and telemetry do the remaining work.
- [ ] Rerun both focused commands and run `cargo nextest run -p emax-launcher -p emax-hle -p emax-loader`. Verify the persisted report with the launcher CLI check below. Commit `feat: observe the Xbox Series graphics entry through the loader` after review.

## Windows gate and handoff

Run on the exact final candidate in PowerShell. The fixture itself needs no GPU. Keep WARP for the existing workspace GPU tests. If the local cold SDK cache cannot run the pinned LLVM MC test, follow the repository CI split and record the dedicated check's status.

```powershell
$env:EMAX_TEST_ADAPTER = 'warp'
cargo check --workspace --all-targets
cargo xtask gen-test-title
cargo build -p emax-gpu --examples
cargo nextest run --workspace
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --manifest-path test-titles/basic/Cargo.toml --target-dir target/test-titles-build-graphics --features graphics-fixture -- -D warnings
cargo fmt --all -- --check
cargo fmt --manifest-path test-titles/basic/Cargo.toml -- --check
cargo xtask policy
cargo insta pending-snapshots --workspace
```

Check the persisted report with the shipped binaries, using the exact candidate and a unique synthetic output path outside the fixture directory. The launcher deliberately propagates the fixture's nonzero success sentinel for this check.

```powershell
cargo build -p emax-launcher --bins
if ($LASTEXITCODE -ne 0) { throw 'building the launcher and host failed' }
$trackReportPath = Join-Path (Resolve-Path target) "graphics-entry-$([guid]::NewGuid()).json"
& .\target\debug\emax-launcher.exe run .\target\test-titles\graphics --out $trackReportPath --timeout 30 -- --emax-mode=graphics-entry
if ($LASTEXITCODE -ne 0x55) { throw "unexpected graphics fixture status $LASTEXITCODE" }
$trackReport = Get-Content -LiteralPath $trackReportPath -Raw | ConvertFrom-Json -AsHashtable
if (-not $trackReport.mapped -or -not $trackReport.protocol_complete -or
    $trackReport.outcome -ne 'returned' -or $trackReport.child_exit_code -ne 0x55 -or
    $null -ne $trackReport.first_trap -or
    $trackReport.stub_calls['d3d12_xs.dll!D3D12XboxCreateDevice'] -ne 1) {
    throw 'missing verified graphics entry evidence in the persisted report'
}
```

Use OpenCode Go DeepSeek V4.1 Flash at max effort (`opencode-go/deepseek-v4.1-flash#max`) for the coordinator, fresh task workers and reviewers, and a fresh read-only whole-branch reviewer. Check the effective model and variant for each role. Give the final reviewer the pinned base, exact candidate, command exits, test counts, and the positive, forced-relocation, and unknown-import outcomes. Require approval on the exact candidate before handing back to the owner for independent Codex review. Keep work local and leave push, PR, merge, and snapshot decisions to the owner.
