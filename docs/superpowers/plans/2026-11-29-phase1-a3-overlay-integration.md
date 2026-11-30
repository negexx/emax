# Phase 1 A3 Overlay Integration Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Status:** Proposed for owner review.

**Goal:** Boot a generated title through the launcher with a persistent copy-on-write overlay and prove install integrity across two child processes.

**Architecture:** Transport one opt-in profile directory to the dedicated host. The loader mounts the existing core, binds the supported KERNELBASE imports, and keeps file handles and leases together for the life of the title.

**Tech Stack:** Rust stable edition 2024, Windows 11 x64, local NTFS, workspace `windows` bindings, nextest, existing PE generator and startup manifest.

**Spec:** [A3 overlay integration design](../specs/2026-11-29-phase1-a3-overlay-integration-design.md).

## Global constraints

- Base the work on `7fb5390` or a deliberately refreshed `origin/main` with the design reconciled. Use `codex/phase1-a3-overlay-integration` in an isolated Windows worktree.
- Use local synthetic data. Follow the repository's Windows verification gate and snapshot workflow. Run real-title observation under its own runbook and authorization.
- Keep the launcher, loader, and baseline generated title behavior compatible when `--overlay` is omitted. Preserve the startup/report budgets, symbols, and manifest binding order. No new dependencies or environment switches are expected.
- Reuse the core's root verification, relative identity, file resolution, copy-up, leases and whiteouts. Keep native ownership with `OverlayFile`, and restrict the title-facing ABI to the approved operation matrix.

## Review focus

| Risk | Regression owner |
|---|---|
| An aliased report or scratch path writes inside the overlay or vice versa, or canonicalization hides a reparse component. | Tasks 1 and 3 check alias refusals and transport of original path spelling. |
| A rejected path or option reaches a native open or publishes a copy-up. | Tasks 2 and 4 test off-root sentinel protection and unchanged merged/base bytes on failures. |
| A close races I/O and a stale reference reaches a replacement handle or drops the lease too early. | Task 2 uses a deterministic barrier and controlled entry lifecycle. |
| A mount or binding refusal lets a TLS callback or the entry point run, or alters default import routing. | Tasks 3 and 4 check refusal ordering, opted-in bindings, and default behavior. |
| A fixture passes with writable install permissions or proves host-side core calls in place of title imports. | Task 4 probes the ACL as the launch identity and checks IAT decisions plus title-observed results. |

---

## File ownership and sequence

| Task | Files owned | Dependency |
|---|---|---|
| 1. Transport | `crates/emax-launcher/src/{cli,run,boot}.rs`, the bootstrap entry in `crates/emax-launcher/src/bin/emax-host.rs`, and `crates/emax-launcher/tests/launch_contract.rs` if needed | Base |
| 2. Hook bridge | New `crates/emax-loader/src/file_hooks.rs`, loader `lib.rs`, and narrowly scoped `overlay/{path,resolve}.rs` accessors | Base |
| 3. Host activation | `crates/emax-launcher/src/bin/emax-host.rs`, `crates/emax-loader/src/{bind,run,error,events}.rs` and `crates/emax-launcher/src/protocol.rs` if needed | 1 and 2 |
| 4. Generated-title acceptance | `test-titles/basic/{Cargo.toml,src/main.rs,src/imports.rs,src/overlay.rs}`, `xtask/src/{main,gen_test_title}.rs`, and new `crates/emax-launcher/tests/overlay_test_title.rs` | 1–3 |

Run one writer per checkout. Keep Tasks 1 and 2 independent in the code. If they run concurrently in separate checkouts, integrate and reverify both before Task 3. Each task gets the focused red/green run, the required Windows gate, and a fresh read-only task review on its recorded range before dependents proceed. Commands below run from the Windows worktree root.

## Task 1 — Carry the overlay root through launcher bootstrap

**Consumes** Existing `run_title`, `RunOptions`, and `BootDescriptor::new`.

**Produces** Optional `BootDescriptor::overlay_root: Option<PathBuf>`, `BootDescriptor::with_overlay_root(self, root: &Path) -> Self`, and crate-private `run_title_with_overlay` with the existing `run_title` arguments plus `overlay_root: Option<&Path>`. Task 3 consumes the descriptor field.

- [ ] Add `descriptor_overlay_schema_round_trips` and `descriptor_rejects_invalid_overlay_schema_pairings` in `boot.rs`. Assert v1 output omits the field, v1 absent or null decodes with `None`, and v2 round-trips an absolute path including spaces. Reject v1 with a root, v2 absent or null, relative or invalid UTF-16/NUL inputs where representable, unsupported versions, and oversized encoding within the existing budget tests.
- [ ] Add `overlay_option_is_launcher_only` and `overlay_paths_cannot_overlap_run_outputs` to cover a duplicate/missing option, the `--` boundary, an absolute existing root, report paths under it, scratch both ways, and a Windows case alias. Check that rejection precedes scratch or report creation and that accepted descriptor transport retains the provided root spelling.
- [ ] Run `cargo nextest run -p emax-launcher -E 'test(/descriptor_overlay_schema|descriptor_rejects_invalid_overlay|overlay_option_is_launcher_only|overlay_paths_cannot_overlap/)'`. Expect the option, transport and checks to be absent.
- [ ] Add `--overlay` to CLI parsing and help. Reuse the launcher output and canonical scratch guards for cross-root checks. Run comparisons before launcher writes. Preserve the original absolute path in the descriptor. Keep the public launcher API and descriptor constructor defaults and route them through the new code with `None`. Leave title argv, inherited handle setup, and environment construction on the existing path. In this intermediate commit, the host rejects a configured root before title execution with a short overlay-unavailable diagnostic. Task 3 replaces that branch with the mount and structured refusal.
- [ ] Rerun the focused selection and `cargo nextest run -p emax-launcher --test launch_contract`. Confirm an ordinary CLI command and existing descriptor budget boundary still pass. Review and commit `feat: transport an opt-in title overlay root`.

## Task 2 — Implement the synchronous KERNELBASE hook bridge

**Consumes** `Overlay`, `OverlayPath::parse`, `OverlayFile`, `open_read`, `open_write`, `delete_file` and the spec's operation/error matrix.

**Produces** A crate-visible `file_hooks::FileHooks::new(overlay: Overlay) -> FileHooks`, `file_hooks::install(hooks: FileHooks) -> bool` for one dedicated-host publication, and `file_hooks::lookup(dll: &str, key: ImportKey<'_>) -> Option<RuleSource>` for the six exact rules. Share the core's maximum path-unit constant within the loader. Expose the raw file handle only crate-internally as a borrow from `OverlayFile`, with the owner kept alive across each native call.

- [ ] Add tests `file_hooks_dispositions_and_access`, `file_hooks_rejects_paths_and_flags_before_mutation`, `file_hooks_close_waits_for_admitted_io`, and `file_hooks_never_consumes_foreign_handles`. Cover the complete accepted tuple list, create-new collision, unsupported disposition/overlapped I/O with the exact error and zero count, EOF, and a write through a read-only handle. Assert `..`, absolute paths, ADS and a case-alias lease conflict, and check off-root/base sentinels and absent failed creates. Use a barrier around one admitted operation, observe close waiting and the logical lease held, then release and join with bounded assertions. Test that a reference to a closed entry stays closed when its registry key is reused, using a deterministic unit seam rather than depending on a Windows reuse schedule. Verify the native foreign handle and its owner remain usable after rejection.
- [ ] Run `cargo nextest run -p emax-loader -E 'test(/file_hooks/)' --no-tests=fail`. Expect the missing bridge to fail compilation or its first behavioral assertions.
- [ ] Implement the six `extern "system"` wrappers and the lookup data in `file_hooks.rs`. Use the core for pathname operations. Capture owned registry entries before dropping the map lock, and check entry liveness under the per-entry lock. Synchronize close with admitted operations and release the core owner exactly once. Use the native synchronous Read/Write ABI with raw caller output pointers and the documented buffer/count contract. Validate argument shapes before touching core state, preserve native errors across cleanup, set last error last, and document every unsafe invariant. Test stateful handlers with local state. In an isolated `file_hooks_abi_reports_last_error` test child, install the global state once and exercise the exported ABI through lookup, including a failure followed by `GetLastError` on the same thread. Clean up the fixture after the child releases its process-lifetime session. Compile the bridge and its new internal accessor only for tests until Task 3.
- [ ] Rerun the focused selection and `cargo nextest run -p emax-loader --test overlay_core`. Confirm existing overlay leases, recovery and persistence tests remain green. Review and commit `feat: bridge synchronous kernelbase file imports`.

## Task 3 — Mount and bind in the dedicated child

**Consumes** `BootDescriptor::overlay_root`, `FileHooks::new`, `file_hooks::install` and `file_hooks::lookup`.

**Produces** `unsafe fn boot_with_channels_and_overlay(options: BootOptions<'_>, sink: &'static dyn EventSink, channels: BootChannels, overlay_root: Option<&Path>) -> Result<Infallible, LoaderError>`. Existing boot entry points select `None`. Add `LoaderError::Overlay(OverlayError)` and `RefusalReason::OverlayUnavailable` with wire token `overlay_unavailable`.

- [ ] Add `overlay_boot_binding_is_explicit` to loader binding tests. Exercise normal and delay planning, mixed-case `KERNELBASE.dll`, the exact six names, an ordinal and an unknown symbol, and the same supported name under a different DLL or without an overlay. Assert the hook addresses and `hle` rules for opted-in rows and existing fallback diagnostics elsewhere.
- [ ] Add `overlay_boot_refuses_unavailable_root` close to loader boot tests. Exercise overlap, a traversed reparse component where supported, and an already locked overlay using a synthetic base. Verify a complete `Refused` frame with `overlay_unavailable`, no `Mapped` frame, no session publication on failure, and no writable changes to the base or rejected overlay. Exercise launcher decoding of the emitted reason through the normal protocol, either here or in Task 4's child test.
- [ ] Run `cargo nextest run -p emax-loader -p emax-launcher -E 'test(/overlay_boot|refusal_reason/)' --no-tests=fail`. Expect the missing conditional binding or refusal.
- [ ] Enable the bridge and its accessor in production. Select `file_hooks::lookup` only for an opted-in boot and chain to the existing HLE lookup. Keep the existing single binding plan for normal and delay imports. After image preparation and before publishing `Mapped`, call `Overlay::open` with the image parent and original overlay root. Route failure through the startup refusal and keep diagnostics bounded without the overlay path. Publish the owned hook state on successful mount before `Mapped`, treating unexpected duplicate installation as a boot failure. Replace Task 1's temporary host rejection with the new entry point. The direct boot continues to call the previous entry point.
- [ ] Rerun the focused selection and `cargo nextest run -p emax-loader -p emax-launcher`. Verify the report fold treats the new token as a mapped-false, complete readiness refusal. Review and commit `feat: mount the title overlay during host boot`.

## Task 4 — Prove the shipped path with two generated-title launches

**Consumes** `emax-launcher run <title-dir> --overlay <absolute-dir>` and the six supported imports.

**Produces** The ordinary `cargo xtask gen-test-title` output plus `target/test-titles/overlay/basic.exe`, generated with the `overlay-fixture` feature in a distinct build directory. The feature includes `--emax-mode=overlay-write` and `--emax-mode=overlay-reopen` and real KERNELBASE declarations. The baseline artifact keeps its current build options.

- [ ] Add `run_test_title_overlay_persists_with_read_only_install` and `run_test_title_overlay_mount_failure_precedes_title` in `overlay_test_title.rs`. Follow the repository's ignored generated-title convention; when selected, a missing overlay artifact or unenforced ACL is an explicit failure. Stage an off-tree disposable install and overlay. Reuse or share the existing test-local ACL approach, prereq-check native write/create/delete access denial under the launch identity, and restore the fixture ACL on cleanup. Keep scratch and outputs outside both roots. Capture all install paths and file bytes before each child and after both.
- [ ] Build the feature fixture and route both modes through actual KERNELBASE imports. Use `input.dat` containing `ABCD`, `untouched.dat` containing `READ`, and `retire.dat` containing `OLD`. First run reads `READ`, opens `input.dat` for update and writes `XY` at offset zero, creates `new.dat` containing `NEW`, and deletes `retire.dat`. Exercise an unsupported `CreateFileW` tuple and path rejection in the title and assert the wrapper return plus `GetLastError`. Second run reads `XYCD`, `READ`, and `NEW` and sees `ERROR_FILE_NOT_FOUND` for `retire.dat`. Each returns `0x45` only after all expected checks. Keep failure codes distinct enough to diagnose the stage.
- [ ] Run `cargo xtask gen-test-title`, then `cargo nextest run -p emax-launcher --run-ignored only -E 'test(/run_test_title_overlay/)' --no-tests=fail`. Capture a failing acceptance oracle before finishing the fixture. Prove the negative control in a disposable worktree or fixture by withholding the overlay option and observing the expected failure at the file import, without changing production defaults.
- [ ] Complete assertions for both normal runs: `mapped`, complete report, title return `0x45`, six `hle` decisions, full install manifest equality, overlay persistence and whiteout. For the unavailable-profile child, request an existing root that aliases the base. Assert `overlay_unavailable`, complete protocol, `mapped == false`, and the reserved host failure status. Keep the base and off-root sentinel unchanged throughout.
- [ ] Rerun both targeted acceptance tests, then the full Windows gate below. Review and commit `test: prove title overlay persistence through kernelbase imports`.

## Windows verification gate

```powershell
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
git diff --check
```

Record command exit codes and test counts. The generated-title result includes the existing A5 cases and the A3 child runs with ACL evidence. A blocked check stays explicit in the handoff. Once every task is approved, run the fresh DeepSeek whole-branch review, then hand the exact approved commit and evidence to Codex for its independent Sol review. [Execution and review prompts](2026-11-29-phase1-a3-overlay-integration-opencode-prompt.md)
