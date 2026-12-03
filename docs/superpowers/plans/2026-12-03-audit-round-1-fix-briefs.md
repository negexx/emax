# Audit round 1: fix briefs

Sources: data-leak audit (A), emax-gpu `unsafe`/FFI audit (B) and test-quality audit (C), all run 2026-12-03 against `main` at c3e313b. C's tooling lives on the unmerged branch `chore/test-quality-tooling-opus` (worktree `../emax-test-quality-opus`).

Every finding from all three audits is covered below exactly once. The ID in brackets is the audit's own ID (A-n, B-Mn/Ln, C-…).

There are seven slices. S1–S6 touch disjoint files, so they can run in parallel. S7 builds on C's branch.

| Slice | Area | Tier (global CLAUDE.md) | Model | Depends on |
|---|---|---|---|---|
| S1 | Policy, CI guardrails, scrub of the account name | Medium | Sonnet high | Decision D1 |
| S2 | Launcher and host output hygiene | Medium | Sonnet high | Decision D3 |
| S3 | Path- and name-free error chains | Medium | Sonnet high | – |
| S4 | Bounded emax-diag layers | Medium | Haiku xhigh | – |
| S5 | emax-gpu probe soundness | Large / risky | Sonnet high + Opus review | – |
| S6 | emax-gpu memory window and lease soundness | Large / risky | Sonnet high + Opus review | Decision D2 |
| S7 | Test gaps left by audit C | Medium | Sonnet high | C's branch merged |

## Decisions the owner has to make first

- **D1 (S1): account name already committed on `main`.** Option (a): scrub the 7 files in a new commit only, leaving history as it is. Option (b): also rewrite history. That means a force push, which is irreversible for anyone who has cloned. If the repo is public, (b) only helps together with GitHub's cache purge. S1 does (a) only; (b) is never done by an agent.
- **D2 (S6, B-M3): exposure of `BufferLease::gpu_va()`.** Option (a): put `gpu_va` only inside `WindowRecordJob`, so it travels with the managed hold. Option (b): route the lease's drop through `Spine::retire`. Option (c): accept the current rule ("submit before close") and document it as an `unsafe` contract. An earlier branch review may already have accepted this; check `.claude/docs/decisions/` and the G1 ADRs first.
- **D3 (S2, A-3): should `run` print title import names on the terminal?** The census design keeps names local. Option (a): print only codes, counts, the trap kind and the fixed `ModuleBucket`, and keep names in `run-report.json`. Option (b): keep printing them, behind an explicit `--show-names` flag.

## Common rules (every slice)

- Read `.claude/CLAUDE.md`, `.claude/docs/conventions.md` and the path-scoped `.claude/rules/` first. Use the codebase-memory graph for code discovery.
- Work in a new worktree on its own branch cut from current `main`: `git worktree add ../emax-<slice> -b fix/<slice-name> main`. S7 instead starts from `chore/test-quality-tooling-opus`. Never touch `main`, never push, never open a PR.
- Never read game files, never set `EMAX_GAME_DIR`, never open a title folder. Don't touch the A5 real-title observation path.
- Never write absolute user paths (`C:\Users\<name>\…`) into any file. Use relative paths or `<checkout>`.
- Use test-driven development: for each finding, first write a test that fails on the current code (a marker test, Miri, or WARP), then fix it. If a failing test is impossible (for example a compiler-optimisation hazard), say why and what stands in for it.
- Every `unsafe` block you touch keeps an accurate `// SAFETY:` comment directly above it.
- Make one conventional commit per finding or tight group, each ending with your model's Co-Authored-By trailer. Justify any new dependency in its commit message.
- Run the full gate before reporting:
  - `cargo check --workspace --all-targets`
  - `cargo nextest run --workspace`
  - `cargo test --doc --workspace`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo fmt --all -- --check`
  - `cargo xtask policy`

  If Git Bash's `/usr/bin/link` hides MSVC `link.exe`, run cargo from PowerShell.
- Report:
  1. The branch and its commits.
  2. Per finding ID: fixed / partly fixed / not fixed, with file:line and the covering test.
  3. The gate counts.
  4. Anything skipped, and why.

---

## S1: Policy, CI guardrails, scrub of the account name

Files: `xtask/src/policy.rs` (+ `files.rs`, `allow.rs`), `.gitignore`, `.github/workflows/*`, `docs/superpowers/plans/*` (scrub only), `.claude/docs/conventions.md` (hook docs).

- **[A-1] Account name in tracked docs.**
  - Replace the absolute `C:\Users\<account>\…` paths with relative paths or `<checkout>` in these files:
    - `docs/superpowers/plans/2026-11-28-phase2-g1-submission-opencode-prompt.md`
    - `…2026-11-29-phase1-a2-g1-memory-lifetime-opencode-prompt.md`
    - `…a3-overlay-integration-opencode-prompt.md`
    - `…c4-control-flow-opencode-prompt.md`
    - `…track-b-first-frame-opencode-prompt.md`
    - `…2026-11-30-phase1-c2b-shader-container-opencode-prompt.md`
    - `…track-b-title-entry-opencode-prompt.md`
  - Grep the whole tracked tree for any other occurrence.
  - Option (a) of D1 only. Never rewrite history.
- **[A policy gap] User paths aren't detected.** Add a content rule that flags `[A-Za-z]:[\\/]Users[\\/]<name>` and `/home/<name>`. Allow placeholder names (`someone`, `<user>`, `runneradmin` if CI needs it). Test it with synthetic probe files.
- **[A policy gap] Artifact names match exactly.**
  - Match by prefix or pattern instead: `report*.json`, `run-report*`, `census-detail*`, `census*.json`, `a5-summary*`, `emax-boot*`.
  - Add a content rule for the launcher's private JSON schema keys: `"local_only": true`, `"imports"` rows with `"dll"`/`"import"`, and `"host_diagnostic"`.
  - Mirror the patterns in `.gitignore`.
  - Keep the existing tests that check harmless names (`my-census.json`, `census.json.md`) still pass, or update them on purpose and say why.
- **[A-7] Temp files left by interrupted writes.** Add `.emax-summary-*.tmp` to `.gitignore` and to the policy's private-artifact patterns.
- **[A policy gap] `.snap` files with title strings pass.** Require `.snap` files to sit under the synthetic-test paths, or check them against the synthetic-title DLL name allowlist. Choose one, explain the choice, and test it.
- **[A policy gap] A UTF-8 binary without NUL bytes passes.** This is low priority. Add a cheap heuristic (an `MZ`/`PE\0\0` or ELF magic check on any file), or document that it's accepted.
- **[A policy gap] The workflow filter check reads only `.yml`, and only checks that `-E` is present.** Accept `.yaml` too, and reject nextest filters that don't name `test_title` or `game_data_`, such as `-E 'all()'`.
- **[A CI gap] Self-hosted guardrails are enforced only by comments.** Add a policy check: any workflow that uses a `self-hosted` runner label must have no `upload-artifact`, `actions/cache` or `rust-cache` steps, and only `push: main`, `schedule` and `workflow_dispatch` triggers.
- **[A CI gap] Game-data test naming.** Add a policy or unit check that no test named `game_data_*` has `test_title` in its path or name.
- **[A policy gap] The policy runs only after a push.**
  - Add a versioned hook script, `tools/hooks/pre-push` or `pre-commit`, that runs `cargo xtask policy`, and document its one-time install in `conventions.md` and the CLAUDE.md "How to run" table.
  - Move the Policy step first in the hosted CI job.
  - Don't install the hook into `.git/hooks` yourself.

## S2: Launcher and host output hygiene

Files: `crates/emax-launcher/src/{cli.rs, run.rs, inspect.rs, boot.rs}`, `crates/emax-launcher/src/bin/emax-host.rs`. Don't touch `census.rs`; it belongs to S3.

- **[A-2] `host_diagnostic` carries user paths.**
  - Give `BootError::Io` and `BootError::Relative` the same file-name-only Display as `LoaderError::Read` (`emax-loader/src/error.rs:106-111`).
  - Have `host_message` (`run.rs:540-565`) replace anything that looks like a drive or UNC path with `<path>`.
  - Marker test: a host started with a bad `EMAX_BOOT` under a `zzsecret` directory must not show the marker on the launcher's stderr or in `run-report.json`.
  - Confirm the unconfirmed second case: a synthetic stub that panics inside a registry crate. If the default panic hook's `panicked at <registry path>` line reaches the diagnostic, cover it with the same path scrub, or a host panic hook that prints only the message without the location.
- **[A-3] `run` prints title import names** (`cli.rs:536-550`, `trap: {dll}!{import}`, `title_exe`). Implement the D3 choice. Add a marker test like the census stdout test.
- **[A-6] Absolute paths in `CliError` and run/inspect errors.**
  - Show operator paths as their last component only in:
    - `cli.rs:78, 300-303, 328-331, 345, 393-395, 461-479`
    - `run.rs:272-273, 279-280, 461-464`, which also lists every `.exe` name in the title folder; show the count instead
    - `inspect.rs:28`
  - Add a marker test across these error variants.
- **[A table, untested] `inspect` stdout prints the title folder's relative file list.** Decide whether that's intended. Either print counts only, or keep it and add a test that locks the format down to relative names with no absolute paths.
- **[A-8] Title-written stderr reaches the terminal unescaped** (`run.rs:549-564`). Escape control characters the way `emax_diag::ring::BoundedText` does. Reuse that function if the dependency direction allows it; otherwise use a small local copy and add a test that the two agree. Test: ESC/ANSI bytes in the title's stderr come out escaped.

## S3: Path- and name-free error chains

Files: `crates/emax-loader/src/error.rs`, `crates/emax-loader/src/overlay/error.rs`, `crates/emax-launcher/src/census.rs`.

- **[A-4] `source()` chains expose what Display hides.**
  - Make `OverlayError`'s Display path-free (`overlay/error.rs:151-176`) and `BindError::SystemDll`'s Display name-free (`error.rs:175-178`), keeping the detail only in fields. Alternatively, have `LoaderError::Overlay` and `CensusError::Classify` (`census.rs:182-184, 202`) stop returning `source()`.
  - Make the `Debug` of `LoaderError::Read` drop the full path, or implement it by hand.
  - Add a shared test helper that walks the whole `source()` chain and `{:?}` of every public error enum in emax-loader and the launcher's census and summary, and asserts no marker path or name appears.
  - Coordinate with S2: S2 owns `BootError` and `CliError`. This slice owns only the loader and census errors.

## S4: Bounded emax-diag layers

Files: `crates/emax-diag/src/{init.rs, ring.rs}` and any new module.

- **[A-5] Only the crash ring is bounded.**
  - Route the stderr `fmt` layer and the `TracyLayer` (`init.rs:57,63`) through the same bounded, escaping field visitor as the ring, or set a field-length limit.
  - First confirm whether the pinned `tracing-tracy` version caps fields itself. Check its docs with ctx7 and record the answer.
  - Marker test: a 1 MiB field with control characters, emitted at info, comes out bounded and escaped from every layer. Tracy can be checked through the visitor unit, without a running Tracy.

## S5: emax-gpu probe soundness (large / risky)

Files: `crates/emax-gpu/src/probe/*`, `crates/emax-gpu/src/device.rs`, `crates/emax-gpu/src/memory/measure.rs` (comments only), `crates/emax-gpu/src/memory/heap_from_address.rs` (comment only). Don't touch `memory/window.rs`, `memory/test_memory.rs`, `submit/*` or `tests/g1_*`; they belong to S6.

Process: write a short plan first, in the plan file or inline. It must cover M1's new view type, because that is an API change to the probes. Get an Opus review when done.

- **[B-M1, confirmed unsound] The `&[u8]` view is live while the GPU writes.**
  - Locations:
    - `probe/heap_common.rs:697` (parameter), `:843`
    - `probe/stress_copy.rs:260`, `:454`, `:470`
    - the source is `probe/memory.rs:48-53, 159-165` via `HeapSource::view` (`heap_common.rs:70, 103`)
  - Replace the slice parameter with a raw view type, either `MappedView { ptr, len }` or `*const u8` plus a length, offering `unsafe fn bytes_after_fence(&self) -> &[u8]`. Build each slice only after its fence wait, and rebuild it for the final pass. Alternatively, copy out with `ptr::copy_nonoverlapping` or `read_volatile`.
  - Make `VirtualRegion::as_slice` and `PagefileMapping::as_slice` `unsafe fn` with a `# Safety` section, or have them return a copy.
  - Evidence: a test cannot reliably show the optimiser hazard. Instead:
    1. Keep the existing probe tests green on WARP.
    2. Add a release-mode WARP test that injects a deliberate overlap (a later chunk written over chunk 0) and asserts that `final_view_verified_chunks` detects it.
    3. Note in ADR 0003 whether past evidence was produced in a release build, and so might be affected.
- **[B-L2] An event handle is closed while a fence registration is outstanding.**
  - Locations: `device.rs:214-221`; the same pattern at `probe/heap_common.rs:784-791` and `probe/compute.rs:445-450`.
  - Register the event only after `Signal` or the cast succeeds, or `mem::forget` the event on those error paths, matching `spine.rs:724-726`.
  - Test with a fault seam if one exists. Otherwise say so, and explain the reasoning in the SAFETY comment.
- **[B-L3] `AgsDevice::device()` is safe with an unenforced lifetime** (`probe/ags.rs:487-496`). Make it `unsafe fn`, or return a guard that borrows `&self`. If it's a guard, add a `compile_fail` doctest.
- **[B-L4, unconfirmed] `from_raw_parts` is called on possibly null blob pointers** (`probe/dxc.rs:139, 168`, `probe/compute.rs:197`). Return an empty slice when the length is 0 or the pointer is null. To confirm whether DXC can return null, compile an empty shader in a probe test; record the result either way.
- **[B, vague SAFETY comments in this slice] Rewrite them as checkable invariants:**
  - `probe/compute.rs:213, 395` and `probe/stress_copy.rs:127` (`transmute_copy` into `ManuallyDrop<Option<I>>`): switch to the `ManuallyDrop::new(Some(x.clone()))` plus explicit drop pattern from `presentation.rs:467-484`, so the crate uses one pattern.
  - `memory/heap_from_address.rs:26-28`: name the mechanism. `OpenHeap` declares `backing` after `heap`, and `release_in_order` releases the heap before the backing drops.
  - `memory/measure.rs:757` and `:868`: move each comment directly above its `unsafe` expression, and give the `CloseHandle` block its own comment.
- Add `clippy::undocumented_unsafe_blocks = "warn"`, or `deny` if it's clean after S5 and S6, to the emax-gpu lints. Coordinate with S6: whichever slice merges second turns it on.

## S6: emax-gpu memory window and lease soundness (large / risky)

Files: `crates/emax-gpu/src/memory/{window.rs, test_memory.rs, range.rs}`, `crates/emax-gpu/src/submit/{record.rs, spine.rs}`, `crates/emax-gpu/tests/g1_test_memory.rs` and the other `tests/g1_*` files. Don't touch `probe/*` or `device.rs`; they belong to S5.

Process: memory ownership counts as complex by default (project CLAUDE.md). Brainstorm the M2 and M3 design, then write a plan, then implement with test-driven development, then get an Opus review.

- **[B-M2, unconfirmed] The G1 section view is unmapped while a lease may keep the heap alive.**
  - Locations: `memory/window.rs:198-213` (`release_view`), `:341-364` (`Window::drop`), and the lease at `:381-396, 405-409, 845-851`.
  - Confirm it first with a WARP test under `test-memory`:
    1. Open a section-view window under `WindowPolicy::measuring()` and take `table.buffer(id)`.
    2. Call `close_without_spine_for_test`.
    3. Record a copy through `lease.with_resource`.
    4. Check `removed_reason()` and `validation_errors()`.
  - If it's confirmed, make the view's unmap belong to the last owner of the pin, not to the `Window`. For example, move `view` into `RangePin` or into an `Arc` the lease also holds. Alternatively, forbid leases on section windows.
  - Fix the SAFETY comment at `:202` either way.
- **[B-M3] Safe code can cause a GPU use-after-free through `BufferLease::gpu_va()`** (`memory/window.rs:367-415, 840-851`). Implement the D2 choice. Add a test showing the misuse sequence is now impossible: a compile_fail doctest, or a runtime refusal, or the documented `unsafe` contract under D2(c).
- **[B-L1] The SAFETY comment on `unsafe impl TitleMemory for TestTitleMemory` overclaims** (`memory/test_memory.rs:336-343`).
  - Make these seams `unsafe fn` with `# Safety` sections, and update the callers in tests: `lie_next_range` (`:313, 352-356`), `lie_next` (`:305, 391`), `adopt_stride` (`:126-131`).
  - Tie `adopt_stride` to a borrow, or make it take ownership of the `Stride`.
  - Make `Drop` (`:413-437`) refuse or leak instead of freeing pinned allocations in release-mode tests. The guard is currently only a `debug_assert`.
  - Rewrite the SAFETY comment to state what is really guaranteed.
- **[B-L5] Jobs receive a `&ID3D12GraphicsCommandList` that can be cloned** (`submit/record.rs:35`, `memory/window.rs:88`). Pass a borrowed wrapper that isn't `Clone`, exposing only the recording methods jobs need. Add a compile_fail doctest showing it can't be cloned or kept.
- **[B, vague SAFETY comments in this slice] Rewrite them as checkable invariants:**
  - `memory/window.rs:599-601, 610, 623` (`OpenExistingHeapFromAddress`): the range came from a successful `try_pin` with `Backing::WholeAllocation`; the trait contract keeps it committed, uniformly protected and unfreed until `unpin`; `RangePin::drop` runs only after `Window::drop` has released this heap. Adjust this if M2 moves the unmap.
  - `submit/spine.rs:884-887` (`ExecuteCommandLists`): the lists come from recorders admitted for this device with the matching list type; they were closed by their worker; the allocators and holds are already retired against `value`, which is signalled after the lists.
  - `submit/record.rs:418-421`: write the owner contract on `Allocator` (`:435`): drop only after every queue has passed the fence covering its last list, retired by the spine in `execute` step 2. Reference it from the SAFETY comment.
  - `tests/g1_test_memory.rs:163, 314`: move each comment directly above its `unsafe` expression.
- **[B rule note] Indirect-argument release bound.** There is no `ExecuteIndirect` path yet, so no code change. Add a line to `.claude/rules/` (the gpu-d3d12 rule file) saying the first `ExecuteIndirect` or `CreateCommandSignature` must land together with the release bound and its test.

## S7: Test gaps left by audit C

Branch: start from `chore/test-quality-tooling-opus`, or from `main` once that branch is merged. Files: `crates/emax-pe/src/*` and `crates/emax-formats/src/*` tests, `.cargo/mutants.toml`, proptest regression files.

- **[C, 64 untriaged emax-pe survivors]** imports 14, load_config 10, tls 9, relocs 8, exports 7, image `mapped_tail`/`name_at` 5, sections 2.
  - Triage each one as a real gap, equivalent or out of scope, with a reason.
  - Kill the real gaps with boundary or property tests.
  - Confirm each new test fails with its mutant applied.
  - Record the remaining equivalents in a `.cargo/mutants.toml` exclude list or a short `docs/testing/mutants-triage.md`.
- **[C, emax-formats gaps that need an addrlib reference]** `z_order → false` (the Z_X tail fix for 1- and 2-byte elements), MSAA block dimensions (`layout.rs:382`), thick-volume tail rules (`:430-455`), tail-mip pitch (`:552-553`).
  - Get expected values from a source you're allowed to use: AMD addrlib (MIT), checked against its licence, or documented formulas.
  - Encode a handful of reference cases as fixed tests. Cite the source of each expected value in a comment.
  - If no allowed reference is available, leave these open and say so. Never invent expected values.
- **[C, unstable kill] `layout.rs:430:38` is killed only by some proptest seeds.** Add a deterministic unit test for the case, and commit the proptest regression file if the crate uses one.
- **[C, other real gaps]**
  - `parse_work` budget arithmetic (`emax-pe` around line 250): add boundary tests at budget −1, budget and budget +1.
  - The 2 Mi-row cap boundary (around line 421): test it with a small cap through a test-only constructor or parameter, so no 24 MiB table is needed.
  - The cached chain-depth boundary (around line 540): add a boundary test.
- **[C, equivalents and out of scope] Leave the code alone.** Record the 37 `copy.rs` equivalents, the `address.rs`/`layout.rs`/`exceptions.rs`/`image.rs`/`headers.rs` equivalents and the 5 `Display` mutants in the triage doc or the mutants exclude list, so later runs don't re-report them.
- **[C, tooling follow-ups]**
  - The `syn` 2 and `syn` 3 duplicate warning in `cargo deny`: record which dependencies pull each one. No action unless a direct dependency can drop one.
  - The `quality.yml` jobs have never run on GitHub; that is checked at the PR, not here.
  - Local fuzzing needs the MSVC INCLUDE and LIB paths set by hand: document the `vcvars64` step in the fuzz command docs.
- Rerun cargo-mutants on emax-pe and emax-formats, and report the before/after missed counts against 82 and 69.

---

## Launcher prompt (paste this one; it starts S1–S6 in parallel)

> Read `docs/superpowers/plans/2026-12-03-audit-round-1-fix-briefs.md`. The owner's decisions are: D1 = <a>, D2 = <a|b|c>, D3 = <a|b>. Start six subagents **in parallel**, in a single message, one per slice S1–S6. Pass each subagent its slice's full text plus the "Common rules" and the decisions, and nothing else from the file.
> - Before starting each subagent, create its worktree from `main` as Common rules describes.
> - Use Sonnet (high) for S1, S2, S3, S5 and S6, and Haiku (xhigh) for S4.
> - When S5 and S6 finish, run one Opus review of each branch.
> - Start S7 only after `chore/test-quality-tooling-opus` is merged, or start it from that branch.
>
> Don't do any slice's work yourself. When all of them finish, give me one combined report: per finding ID, its status, its branch, and the gate counts. Never push, open a PR, or touch `main`.
