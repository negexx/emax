# Phase 0 Foundations Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A compiling, tested, CI-guarded emax workspace: crates, `cargo xtask policy`, nextest config, `emax-diag` ring buffer, a WARP device smoke test, and two workflows.

**Architecture:** Cargo workspace (edition 2024, resolver 3) with fixed crate boundaries under `crates/`, a std-only `xtask`, D3D12 through the `windows` crate. Hosted CI on WARP for everything; a self-hosted AMD job that only runs from `main`/schedule/dispatch.

**Tech Stack:** Rust stable 1.96, `windows` 0.62, `tracing` 0.1, `tracing-subscriber` 0.3, `tracing-tracy` 0.12 (optional), cargo-nextest, GitHub Actions.

**Spec:** `docs/superpowers/specs/2026-11-25-phase0-foundations-design.md`

## Global Constraints

- Edition 2024, stable toolchain, no nightly features; `license = "GPL-3.0-or-later"` on every crate.
- Every crate root: `#![deny(unsafe_op_in_unsafe_fn)]`; every `unsafe` block has a `// SAFETY:` comment.
- Dependencies only: `windows`, `tracing`, `tracing-subscriber`, `tracing-tracy` (optional). Declared in `[workspace.dependencies]`, used with `workspace = true`. No version pins beyond the major/minor caret.
- `windows` features in `emax-gpu` only: `Win32_Foundation`, `Win32_Graphics_Direct3D`, `Win32_Graphics_Direct3D12`, `Win32_Graphics_Dxgi`, `Win32_Graphics_Dxgi_Common`, `Win32_System_Threading`.
- Library crates: typed error enum per crate, no `.unwrap()`/`.expect()` outside tests except documented invariants. No `println!` outside `xtask` and tests.
- Env switches used: `EMAX_TEST_ADAPTER` (`warp` default | `hw`), `EMAX_GAME_DIR` — both registered in `emax-core`.
- Never accept insta snapshots; none are introduced in this plan.
- Repo guard: `github.repository == 'negexx/emax'`.

## Review Focus

- CRLF files and files without a trailing newline: policy line numbers and regexes must still work.
- A UTF-8 file with a BOM or a non-UTF-8 filename: reported (non-UTF-8 content) or handled, never a panic.
- The real repo (audit markdown, `Cargo.lock`, workflows with pinned SHAs) must produce zero findings.
- `EMAX_TEST_ADAPTER` set to an unknown value or `hw` on a machine with no hardware adapter: a clear typed error, not a panic or silent WARP.
- Ring buffer hit from many threads while snapshotting: no deadlock, bounded size.

---

### Task 1: Workspace skeleton, emax-core switch registry, nextest config

**Files:**
- Create: `Cargo.toml`, `rust-toolchain.toml`, `.cargo/config.toml`, `.config/nextest.toml`, `LICENSE`, `README.md`
- Create: `crates/emax-{core,diag,pe,loader,hle,gpu,shader,formats}/{Cargo.toml,src/lib.rs}`, `crates/emax-launcher/{Cargo.toml,src/main.rs}`, `xtask/{Cargo.toml,src/main.rs}`
- Create: `crates/emax-core/src/switches.rs`

**Interfaces:**
- Produces: `emax_core::switches::{Switch, SWITCHES, TestAdapter, SwitchError}`;
  `pub struct Switch { pub name: &'static str, pub owner: &'static str, pub expires: &'static str, pub purpose: &'static str }`;
  `pub enum TestAdapter { Warp, Hardware }` with `TestAdapter::parse(value: Option<&str>) -> Result<TestAdapter, SwitchError>` and `TestAdapter::from_env() -> Result<TestAdapter, SwitchError>`;
  `pub enum SwitchError { InvalidValue { switch: &'static str, value: String } }` (impl `Display` + `Error`).

- [ ] **Step 1:** Root `Cargo.toml`: `[workspace] members = ["crates/*", "xtask"]`, `resolver = "3"`; `[workspace.package] edition = "2024", license = "GPL-3.0-or-later", rust-version = "1.85"`; `[workspace.dependencies]` with the four deps (`tracing-subscriber` features `env-filter`, `fmt`, `registry`); `[workspace.lints.rust] unsafe_op_in_unsafe_fn = "deny"`; each crate `[lints] workspace = true`. `rust-toolchain.toml`: `channel = "stable"`, components `rustfmt`, `clippy`. `.cargo/config.toml`: `[alias] xtask = "run --package xtask --"`.
- [ ] **Step 2:** Write failing tests in `switches.rs`: `registry_names_are_unique_and_prefixed` (all start with `EMAX_`, no duplicates), `registry_lists_test_switches` (contains `EMAX_TEST_ADAPTER`, `EMAX_GAME_DIR`, each with non-empty owner/expires), `adapter_defaults_to_warp` (`parse(None) == Ok(Warp)`), `adapter_parses_hw_and_warp_case_insensitively` (`"hw"`, `"HW"`, `"warp"`), `adapter_rejects_unknown_value` (`parse(Some("nvidia"))` → `InvalidValue { switch: "EMAX_TEST_ADAPTER", value: "nvidia" }`). Run `cargo nextest run -p emax-core` → FAIL.
- [ ] **Step 3:** Implement. Registry entries: owner `"tests"`, expires `"phase 1 gate review"`.
- [ ] **Step 4:** `.config/nextest.toml`: default profile `slow-timeout = { period = "30s", terminate-after = 4 }`, `fail-fast = false`; `[test-groups] gpu = { max-threads = 1 }`; `[[profile.default.overrides]] filter = 'package(emax-gpu)'`, `test-group = "gpu"`, `slow-timeout = { period = "60s", terminate-after = 2 }`; `[profile.ci] fail-fast = false`, `retries = 0`, `[profile.ci.junit] path = "junit.xml"`.
- [ ] **Step 5:** Run `cargo check --workspace --all-targets`, `cargo nextest run --workspace` → PASS; `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check` clean.
- [ ] **Step 6:** Commit `chore: scaffold workspace, switch registry and nextest config`.

### Task 2: `cargo xtask policy`

**Files:** Create `xtask/src/policy.rs` (checks, pure functions), `xtask/src/files.rs` (file listing); modify `xtask/src/main.rs` (subcommand dispatch).

**Interfaces:**
- Produces: `policy::Finding { path: PathBuf, line: Option<usize>, kind: FindingKind }`, `enum FindingKind { Binary, ForbiddenExtension(String), BcpackTable, HexRun { len: usize }, Base64Run { len: usize } }`; `policy::check_file(path: &Path, bytes: &[u8]) -> Vec<Finding>`; `files::tracked_files(root: &Path) -> io::Result<Vec<PathBuf>>`.

- [ ] **Step 1:** Failing unit tests in `policy.rs`: `flags_nul_byte_as_binary`, `flags_invalid_utf8_as_binary`, `flags_game_extension` (`foo.xvd`, `a/b.DLL` case-insensitive), `flags_bcpack_named_data_file` (`bcpack_v2.dat`) and `allows_bcpack_in_source_file` (`bcpack.rs`), `flags_32_hex_run` with line number on a CRLF file, `allows_31_hex_run`, `allows_cargo_lock_checksum` (`Cargo.lock`, `checksum = "<64 hex>"`), `allows_pinned_action_sha` (`.github/workflows/ci.yml`, `uses: actions/checkout@<40 hex>`), `flags_64_char_base64_run`, `allows_long_lowercase_identifier` (64 `[a-z]` chars — no upper/digit), `handles_bom_prefixed_utf8`. Run `cargo nextest run -p xtask` → FAIL.
- [ ] **Step 2:** Implement `check_file`. Extensions: `xvd xvc xex xbe xcp msixvc pak rpf bk2 dds dxbc dxil cso bin tbl dmp etl tracy exe dll sys pdb`. Binary = NUL in first 8 KiB or invalid UTF-8 (then skip text checks). Hex/base64 via a hand-written scanner (no regex crate).
- [ ] **Step 3:** Implement `tracked_files`: `git ls-files -z --cached --others --exclude-standard` in `root`; if git fails or `root` isn't a repo, walk `root` skipping `target`, `.git`. Paths relative to root.
- [ ] **Step 4:** `main.rs`: `xtask policy` prints each finding as `path:line: reason`, a summary count, exits 1 if any; unknown subcommand → usage, exit 2. Test `repo_has_no_findings` runs the full check from `CARGO_MANIFEST_DIR/..` and asserts empty.
- [ ] **Step 5:** `cargo nextest run -p xtask` PASS; `cargo xtask policy` exits 0; manually drop a `x.xvd` file → exits 1, then delete it.
- [ ] **Step 6:** Commit `feat: add cargo xtask policy check for game data`.

### Task 3: `emax-diag` subscriber and ring-buffer layer

**Files:** Create `crates/emax-diag/src/{ring.rs,init.rs,error.rs}`; modify `lib.rs`, `Cargo.toml` (feature `tracy = ["dep:tracing-tracy"]`).

**Interfaces:**
- Produces: `RingBuffer` (`Clone`, shared `Arc<Mutex<VecDeque<RecordedEvent>>>`): `RingBuffer::new(capacity: usize)`, `snapshot(&self) -> Vec<RecordedEvent>`, `dump_to(&self, w: &mut impl io::Write) -> io::Result<()>`, `layer(&self) -> RingBufferLayer`;
  `RecordedEvent { timestamp: SystemTime, level: tracing::Level, target: String, spans: Vec<String>, message: String }`;
  `DiagConfig { filter: String /* default "info" */, ring_capacity: usize /* default 4096 */, stderr: bool /* default true */ }` with `Default`;
  `init(cfg: DiagConfig) -> Result<DiagGuard, DiagError>`; `DiagGuard::ring(&self) -> &RingBuffer`; `enum DiagError { InvalidFilter(String), AlreadyInitialised }`.

- [ ] **Step 1:** Failing tests in `ring.rs` (use `tracing::subscriber::with_default` with `Registry::default().with(ring.layer())`): `records_message_and_fields` (`info!(frame = 3, "present")` → message contains `present` and `frame=3`), `evicts_oldest_beyond_capacity` (capacity 2, three events → last two), `records_span_path` (event inside `outer` > `inner` → `spans == ["outer","inner"]`), `concurrent_writers_stay_bounded` (8 threads × 1000 events, capacity 64 → snapshot len 64, no panic), `dump_writes_one_line_per_event`. Failing test in `init.rs`: `rejects_invalid_filter` (`filter: "[[["` → `InvalidFilter`). Run → FAIL.
- [ ] **Step 2:** Implement `RingBufferLayer: Layer<S> where S: Subscriber + for<'a> LookupSpan<'a>`; a field visitor formats `message` plus `k=v` pairs. Mutex poisoning: recover with `into_inner()` (a panic elsewhere must not lose the crash log).
- [ ] **Step 3:** Implement `init` with `try_init`/`set_global_default` → `AlreadyInitialised` on second call; under `feature = "tracy"` add `tracing_tracy::TracyLayer::default()`.
- [ ] **Step 4:** Add a doctest on `RingBuffer` showing `with_default` usage. `cargo nextest run -p emax-diag`, `cargo test --doc -p emax-diag`, `cargo check -p emax-diag --features tracy` PASS.
- [ ] **Step 5:** Commit `feat: add emax-diag subscriber with ring-buffer layer` (message justifies `tracing`, `tracing-subscriber`, `tracing-tracy`).

### Task 4: `emax-gpu` WARP smoke test

**Files:** Create `crates/emax-gpu/src/{device.rs,error.rs}`, `crates/emax-gpu/tests/warp_smoke.rs`; modify `lib.rs`, `Cargo.toml`.

**Interfaces:**
- Consumes: `emax_core::switches::TestAdapter`.
- Produces: `create_device(kind: TestAdapter) -> Result<GpuDevice, GpuError>`; `GpuDevice { device: ID3D12Device, adapter_desc: AdapterInfo }` with `adapter(&self) -> &AdapterInfo`, `fence_round_trip(&self) -> Result<(), GpuError>`, `removed_reason(&self) -> windows::core::HRESULT`; `AdapterInfo { name: String, is_software: bool, vendor_id: u32 }`; `enum GpuError { DebugLayerUnavailable(windows::core::Error), NoHardwareAdapter, Dxgi(windows::core::Error), CreateDevice(windows::core::Error), Fence(windows::core::Error) }`.

- [ ] **Step 1:** Failing integration test `warp_smoke.rs`: `device_on_selected_adapter_round_trips_a_fence` — `kind = TestAdapter::from_env()?`, `dev = create_device(kind)?`; if `Warp` assert `dev.adapter().is_software`; if `Hardware` assert `!is_software`; `dev.fence_round_trip()` is `Ok`; `dev.removed_reason() == S_OK`. Run `cargo nextest run -p emax-gpu` → FAIL (compile).
- [ ] **Step 2:** Implement `create_device`: `D3D12GetDebugInterface::<ID3D12Debug1>` → `EnableDebugLayer` + `SetEnableGPUBasedValidation(true)` (failure → `DebugLayerUnavailable`); `CreateDXGIFactory2(DXGI_CREATE_FACTORY_DEBUG)`; WARP via `EnumWarpAdapter::<IDXGIAdapter1>`; hw via `EnumAdapterByGpuPreference(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)` skipping `DXGI_ADAPTER_FLAG_SOFTWARE`, none → `NoHardwareAdapter`; `D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_12_0)`. `fence_round_trip`: direct queue, fence value 1, `Signal`, `SetEventOnCompletion` with a `CreateEventW` handle, `WaitForSingleObject` 5,000 ms, close handle. Fetch `windows` 0.62 docs with ctx7 before writing.
- [ ] **Step 3:** `cargo nextest run -p emax-gpu` PASS on WARP; `EMAX_TEST_ADAPTER=hw cargo nextest run -p emax-gpu` result recorded (pass or the typed error).
- [ ] **Step 4:** Commit `test: add WARP device smoke test` (message justifies `windows`).

### Task 5: CI workflows

**Files:** Create `.github/workflows/ci.yml`, `.github/workflows/gpu-amd.yml`.

- [ ] **Step 1:** Resolve full commit SHAs for `actions/checkout` (v5 latest), `taiki-e/install-action` (latest), `Swatinem/rust-cache` (v2 latest), `dtolnay/rust-toolchain` (stable branch head) via `git ls-remote`; pin with `# vX.Y.Z` comments.
- [ ] **Step 2:** `ci.yml` per spec: `on: [push, pull_request]`, top-level `permissions: contents: read`, `concurrency` cancel-in-progress per ref, job `hosted` `runs-on: windows-latest`, steps: checkout → toolchain (rustfmt, clippy) → install Graphics Tools if `C:\Windows\System32\d3d12SDKLayers.dll` missing (`DISM /Online /Add-Capability /CapabilityName:Tools.Graphics.DirectX~~~~0.0.1.0`) → nextest install → rust-cache → `cargo check --workspace --all-targets` → `cargo nextest run --workspace --profile ci` → `cargo test --doc --workspace` → clippy → fmt → `cargo xtask policy`.
- [ ] **Step 3:** `gpu-amd.yml`: triggers only `push: branches: [main]`, `schedule: cron "0 3 * * *"`, `workflow_dispatch`; `permissions: contents: read`; job `amd`: `runs-on: [self-hosted, windows, amd-gpu]`, `if: github.repository == 'negexx/emax' && github.event_name != 'pull_request'`; env `CARGO_TARGET_DIR: ${{ github.workspace }}\target`, `EMAX_TEST_ADAPTER: hw`; steps: checkout (`persist-credentials: false`) → `cargo nextest run --workspace --profile ci` → game-data step that runs `--run-ignored only` only when `EMAX_GAME_DIR` is non-empty (checked in PowerShell without echoing it) and writes only pass/fail counts to `$env:GITHUB_STEP_SUMMARY`. No cache, no artifacts, no secrets.
- [ ] **Step 4:** Line-by-line check against `.claude/rules/ci-workflows.md`; `cargo xtask policy` still exits 0 (pinned SHAs exempt).
- [ ] **Step 5:** Commit `chore: add hosted WARP and self-hosted AMD workflows`.

### Final: `/verify` with output shown; `reviewer` per task.
