# Phase 0 Foundations — design

**Status:** draft, awaiting approval · **Date:** 2026-11-25

## Intent

Lay the ground every later phase builds on: a workspace whose crate boundaries are fixed now (the audit's lesson from XCL's single crate), a guard that keeps game data out of the tree from the first commit, a test runner set up for crash-prone GPU/loader tests, the diagnostics plumbing, a proof that D3D12 on WARP works in tests, and CI that cannot leak the game copy on the self-hosted AMD runner.

## Goals / non-goals / anti-goals

- **Goals:** items (1)–(6) of the phase 0 task; `/verify` green locally; workflows match `.claude/rules/ci-workflows.md` line by line.
- **Non-goals (later in phase 0 or phase 1):** the hardware probes (`OpenExistingHeapFromAddress` 4,095 MiB, `FromFileMapping`, upload heaps, AGS, `[WaveSize(64)]`), the hand-built test title, `inspect`/`report.json`, switch-registry design beyond what tests need.
- **Anti-goals:** a policy check so noisy people learn to bypass it; any self-hosted trigger reachable from a PR; a GPU test that passes because it silently fell back to no debug layer.

## Approaches considered (policy check — the only part with a real choice)

1. **Scan what git would commit** (`git ls-files --cached --others --exclude-standard`), falling back to a directory walk that skips `target/` and `.git/` when not in a repo. *Picked:* matches exactly what could leak, ignores build output, no dependency.
2. Walk the whole tree with the `ignore` crate. Rejected: extra dependency for the same result.
3. A pre-commit hook only. Rejected: not enforceable in CI.

Everything else has one sensible way, given the spec.

## Design

**Workspace.** Root `Cargo.toml`, `resolver = "3"`, edition 2024, `license = "GPL-3.0-or-later"`, shared `[workspace.package]`, `[workspace.dependencies]`, `[workspace.lints]` (`unsafe_op_in_unsafe_fn = "deny"`, plus `#![deny(unsafe_op_in_unsafe_fn)]` in each crate root as the rule asks). Crates under `crates/`: `emax-core`, `emax-diag`, `emax-pe`, `emax-loader`, `emax-hle`, `emax-gpu`, `emax-shader`, `emax-formats` (libs), `emax-launcher` (bin). `xtask/` bin, invoked through `.cargo/config.toml` alias `xtask = "run --package xtask --"`. `rust-toolchain.toml` pins `channel = "stable"` (no version pin). `Cargo.lock` committed. `LICENSE` = GPL-3.0 text.

**`emax-core`.** Minimal switch registry: a `const SWITCHES: &[Switch]` with `name`, `owner`, `expires`, `purpose`. Entries: `EMAX_TEST_ADAPTER` and `EMAX_GAME_DIR` (both test-harness, owner "tests", expiry "review at phase 1 gate"). `emax-gpu` tests read the adapter switch through a typed `TestAdapter::{Warp, Hardware}` parser. *(My call: smallest thing that keeps the "no switch without registry" rule true.)*

**`cargo xtask policy`.** Rejects, with file:line and reason, exit code 1:
- **binaries:** any file containing a NUL byte in its first 8 KiB, or not valid UTF-8;
- **game/console file extensions:** `.xvd .xvc .xex .xbe .xcp .msixvc .pak .rpf .bk2 .dds .dxbc .dxil .cso .bin .tbl .dmp .etl .tracy .exe .dll .sys .pdb`;
- **BCPack tables:** any path whose file name contains `bcpack` (case-insensitive) other than source files (`.rs`, `.md`, `.toml`);
- **long hex runs:** ≥ 32 consecutive hex digits (128-bit keys and up), except a 64-hex `checksum = "…"` line in `Cargo.lock` and a 40-hex SHA after `uses: …@` in `.github/workflows/*.yml`;
- **long base64 runs:** ≥ 64 consecutive `[A-Za-z0-9+/]` (optional `=` padding) containing an upper, a lower and a digit.
Unit tests (TDD) per rule, plus one that runs the checker over the real repo and expects zero findings. *(Thresholds and extension list are my calls; they're easy to tune.)*

**`.config/nextest.toml`.** Default profile: `slow-timeout = { period = "30s", terminate-after = 4 }`, `fail-fast = false`. `[test-groups] gpu = { max-threads = 1 }`, override `filter = 'package(emax-gpu)'` → `test-group = "gpu"`, `slow-timeout = { period = "60s", terminate-after = 2 }`. A `ci` profile adds `retries = 0` and JUnit output to `target/nextest/ci/junit.xml`.

**`emax-diag`.** `init(DiagConfig) -> Result<DiagGuard, DiagError>` installs a `tracing_subscriber::Registry` with an `EnvFilter` (default `info`), a fmt layer to stderr, and a `RingBufferLayer`. The ring buffer is a bounded `VecDeque<RecordedEvent>` (capacity by event count, default 4,096) behind a `Mutex`; `RecordedEvent` keeps timestamp, level, target, formatted fields, current span path. `RingBuffer::snapshot()` returns a copy for crash reports; `dump_to(writer)` writes it as text. Tracy layer behind cargo feature `tracy` (`tracing-tracy`, off by default). Tests: capacity eviction, field capture, span path, snapshot under concurrent writers.

**`emax-gpu` WARP smoke test.** Safe wrapper `create_test_device(TestAdapter) -> Result<TestDevice, GpuError>`: enable `ID3D12Debug` + `SetEnableGPUBasedValidation(true)`, `CreateDXGIFactory2(DXGI_CREATE_FACTORY_DEBUG)`, `EnumWarpAdapter` (or the first non-software adapter by `EnumAdapterByGpuPreference(HIGH_PERFORMANCE)` for `hw`), `D3D12CreateDevice` at `D3D_FEATURE_LEVEL_12_0`. Missing debug layer is an error, not a silent fallback. Integration test `warp_device_creates_and_reports_software_adapter`: device exists, adapter flags include `SOFTWARE` on WARP, a direct command queue + fence round-trip completes, `GetDeviceRemovedReason` is `S_OK`. Dependency `windows` with only `Win32_Graphics_Direct3D12`, `Win32_Graphics_Direct3D`, `Win32_Graphics_Dxgi`, `Win32_Graphics_Dxgi_Common`, `Win32_Foundation`, `Win32_System_Threading` features.

**CI.**
- `.github/workflows/ci.yml` — `on: push, pull_request`; top-level `permissions: contents: read`; job `hosted` on `windows-latest`: checkout (SHA-pinned), install the Graphics Tools optional capability (for the debug layer) if `d3d12SDKLayers.dll` is missing, install nextest via a SHA-pinned `taiki-e/install-action`, `Swatinem/rust-cache` (SHA-pinned; keys only from `Cargo.lock`), then check → nextest (`--profile ci`) → doctests → clippy → fmt → `cargo xtask policy`.
- `.github/workflows/gpu-amd.yml` — `on: push: branches: [main]`, `schedule`, `workflow_dispatch` only; `permissions: contents: read`; job `amd` with `runs-on: [self-hosted, windows, amd-gpu]` and `if: github.repository == '<owner>/emax' && github.event_name != 'pull_request'`; no secrets, no `actions/cache`, no `upload-artifact`; runs `EMAX_TEST_ADAPTER=hw cargo nextest run --workspace`, then the game-data suite only if `EMAX_GAME_DIR` is set in the runner environment (never echoed), writing pass/fail counts to `$GITHUB_STEP_SUMMARY`. `CARGO_TARGET_DIR` inside `_work` so the cleanup hook wipes it.

## Dependencies to add (need the user's OK)

`windows` (D3D12/DXGI bindings — ADR 0002), `tracing`, `tracing-subscriber` (features `env-filter`, `fmt`, `registry`), `tracing-tracy` (optional, feature `tracy`). No others; xtask is std-only. `insta` is deferred until a crate has snapshot-shaped output.

## Left to the builder

Internal module layout; exact error variants; doc examples for the doctest step.
