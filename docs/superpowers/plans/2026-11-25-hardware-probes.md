# Hardware Probes and ADRs Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Measure six driver facts on the RX 6650 XT and on WARP using committed, re-runnable probe code, and record them in ADRs 0003 (memory model) and 0004 (shader target), both with Status: Proposed.

**Architecture:** `cargo xtask fetch-sdks` puts pinned, hash-checked Agility, DXC and AGS binaries in `target/sdks/`. Probe functions live in `emax-gpu::probe`; the shader probes sit behind the `probe-shaders` feature. `crates/emax-gpu/examples/probe.rs` runs one probe per process and prints JSON. `cargo xtask probe` stages the DLLs, runs every probe in its own process, and merges the results into `target/probes/`. A sanitised copy of each run is committed next to the ADRs.

**Tech Stack:** Rust stable 1.96, the `windows` 0.62 crate (D3D12, DXGI, Dxc, Memory), Agility SDK ≥ 1.613, DXC, AMD AGS 6.x, serde/serde_json (dev-dependencies of `emax-gpu`), and `curl.exe`/`tar.exe` invoked from xtask.

**Spec:** `docs/superpowers/specs/2026-11-25-hardware-probes-design.md`

## Global Constraints

- Stable toolchain only. `emax-gpu`'s default build never references DXC, AGS or `dxcompiler`. Those are reachable only through `--features probe-shaders` and the example.
- New crates: only `serde` (derive) and `serde_json`, as **dev-dependencies of `emax-gpu`**. xtask stays std-only. `windows` features may be added to `emax-gpu`, and each one is justified in that task's report.
- Nothing from an SDK is committed: no DLLs, no headers, no DXIL blobs, no hash-like literals. The only exceptions are reviewed exact-path allowlist entries for `xtask/sdk-pins.txt` and the SHA-256 test-vector file.
- Every `unsafe` block has a `// SAFETY:` comment naming the invariant. Raw FFI is wrapped in safe functions inside `emax-gpu`. No unwrap/expect/print outside tests and the example's `main`, and the example may print JSON only on stdout.
- **TDR safety, the user's decision:**
  - By default the heap-size search only opens and closes heaps, GPU copies are at most 64 MiB, and each dispatch is a single small group.
  - Full-size copies run only under `--stress`, which also requires `--yes-i-closed-gpu-apps`. Stress mode never runs in CI.
- Every probe runs in its own process. A crash or device removal becomes a recorded `Failed` or `DeviceRemoved` outcome. The debug layer is on unless it blocks the feature under test; in that case the outcome records `debug_layer: false` and the reason.
- The committed probe JSON contains only adapter, driver, OS and SDK *versions* plus probe outcomes. It contains no hashes and no title memory.
- Git Bash: run `export PATH="/c/Program Files (x86)/Microsoft Visual Studio/18/BuildTools/VC/Tools/MSVC/14.52.36615/bin/Hostx64/x64:$PATH"` before cargo, and pass `MSYS_NO_PATHCONV=1` for Windows-style flags.

## Review Focus

- **Probe failure modes.** A probe that leaks a `VirtualAlloc`, file mapping or heap must not affect the next probe, which holds because each runs in its own process. A probe that hangs is killed by an xtask timeout, 120 s per probe, and recorded as `Failed { stage: "timeout" }`.
- **Stale downloads.** A corrupted or partial download in `target/sdks/` is detected by its hash and re-fetched. A pin whose URL now serves different bytes is a hard error.
- **Missing SDKs.** If a stress or shader probe runs without its DLLs staged, the result is a clear `Unsupported { reason }`. It must not panic and must not print a dialog box: Windows' DLL-not-found popup is suppressed with `SetErrorMode`.
- **WARP limits.** On WARP, heap-from-address may be unsupported or capped low. That is a valid result, not a CI failure.
- **Sanitising.** The sanitised JSON must not leak usernames or paths, for example in the SDK staging path or the exe path.

## Model per task

| Task | Implementer | Why |
|---|---|---|
| 1 `fetch-sdks` + SHA-256 + pins | Sonnet 5.5, high | needs real release URLs and hashes, network handling, a crypto implementation |
| 2 Probe framework + probes 1, 2, 6 + example | Sonnet 5.5, high | unsafe memory and heap APIs, D3D12, process-safe design |
| 3 Agility runtime + probe 3 + `--runtime` | Sonnet 5.5, high | Agility SDK export from a Rust exe, DLL staging, upload heaps |
| 4 `probe-shaders`: DXC + probes 4, 5 | Sonnet 5.5, high | AGS FFI layouts, DXC COM, compute dispatch |
| 5 `xtask probe` orchestrator + sanitiser | Haiku 5.5, xhigh | process orchestration and JSON merging over Task 2–4 interfaces |
| 6 CI step + cache | Haiku 5.5, xhigh | small workflow edit |
| 7 Run probes, write ADRs 0003/0004 | Opus 5.5, medium | architecture decisions drawn from measured data |

Every implementation task gets a Sonnet 5.5 `reviewer` pass. Task 1 and Task 2 can run in parallel. Tasks 3 and 4 need 1 and 2, and can run in parallel with each other because they touch different probe files. Task 5 needs 2–4. Task 6 needs 5. Task 7 needs everything, plus the user's one-off stress run.

---

### Task 1: `cargo xtask fetch-sdks`

**Files:** Create `xtask/src/sdks.rs`, `xtask/src/sha256.rs`, `xtask/sdk-pins.txt`, `xtask/tests-data/sha256-vectors.txt` (or inline vectors built at runtime, builder's choice). Modify `xtask/src/main.rs` and `xtask/policy-allow.txt`.

**Interfaces:**
- Produces:
  - `sha256::digest(bytes: &[u8]) -> [u8; 32]` and `sha256::hex(&[u8;32]) -> String`
  - `sdks::Pin { name: String, version: String, url: String, sha256: String, extract: Vec<(String /*archive path*/, String /*dest relative*/)> }`
  - `sdks::load_pins(path) -> Result<Vec<Pin>, Box<dyn Error>>`
  - `sdks::fetch_all(root) -> Result<Vec<PathBuf>, Box<dyn Error>>`, which returns each `target/sdks/<name>-<version>/` directory
  - the `cargo xtask fetch-sdks` subcommand, exiting 0 on success
  - a layout contract for later tasks: `target/sdks/agility-<v>/bin/x64/{D3D12Core.dll,d3d12SDKLayers.dll}`, `target/sdks/dxc-<v>/bin/x64/{dxcompiler.dll,dxil.dll}`, `target/sdks/ags-<v>/{amd_ags_x64.dll,amd_ags.h}`, plus any AGS shader-intrinsics HLSL include under `target/sdks/ags-<v>/hlsl/`

- [ ] **Step 1: SHA-256 tests.** Write `sha256_matches_nist_vectors`, covering "", "abc", the 448-bit message, and 1,000,000 × 'a'. Write `sha256_streams_across_block_boundaries`, covering lengths 55, 56, 63, 64 and 65. Run them and expect FAIL. Implement `sha256.rs` (std-only, FIPS 180-4) and expect PASS.
- [ ] **Step 2: pins file.** Use one record per line: `name<TAB>version<TAB>url<TAB>sha256<TAB>extract-spec`. `#` comments name each licence: Agility SDK EULA, DXC NCSA/LLVM, AGS MIT.
  - Resolve the current stable releases. Agility is the NuGet `Microsoft.Direct3D.D3D12`, at least 1.613. DXC is the NuGet `Microsoft.Direct3D.DXC`. AGS is the GPUOpen `AGS_SDK` GitHub release asset.
  - Download each one once to the scratchpad and compute its hash with your own `sha256`.
  - Add one `hex-run` allowlist entry each for `xtask/sdk-pins.txt` and the vectors file, with reasons.
- [ ] **Step 3: tests for `fetch_all`.** These use a local `file://` URL fixture built at runtime in a temp dir; curl supports `file://`.
  - `fetch_verifies_hash_before_extracting`: a wrong hash returns an error and leaves the destination empty.
  - `fetch_is_noop_when_present_and_matching`.
  - `fetch_refetches_corrupted_archive`.
  - `pins_parse_rejects_malformed_lines`.

  Run them and expect FAIL.
- [ ] **Step 4: implement.**
  - Download with `curl.exe -fL --proto =https --proto-redir =https -o <tmp>`. Allow `file:` only when a `cfg(test)` flag is set.
  - Verify the hash.
  - Extract with `tar.exe -xf <archive> -C <tmpdir> <paths>`, then copy into the layout contract above.
  - Write a `.complete` marker that holds the pin's hash. Every error names the pin and the path.
- [ ] **Step 5: verify.**
  - `cargo xtask fetch-sdks` succeeds, and `ls target/sdks/*` shows the layout.
  - `cargo nextest run -p xtask` passes.
  - Clippy and fmt are clean.
  - `cargo xtask policy` reports 0 findings.
  - Paste the pins, minus hashes, and the directory listing.
- [ ] Leave the work uncommitted.

### Task 2: Probe framework, probes 1, 2 and 6, and the example runner

**Files:** Create `crates/emax-gpu/src/probe/{mod.rs,outcome.rs,context.rs,heap_from_address.rs,heap_from_file_mapping.rs,feature_matrix.rs,memory.rs}` and `crates/emax-gpu/examples/probe.rs`. Modify `crates/emax-gpu/src/lib.rs`, `crates/emax-gpu/Cargo.toml` (windows features; serde/serde_json dev-deps), and root `Cargo.toml` if the workspace deps need `serde` / `serde_json` entries; they already exist.

**Interfaces:**
- Produces, in `emax_gpu::probe`:
  - `ProbeName` enum: `HeapFromAddress`, `HeapFromFileMapping`, `GpuUploadHeap`, `AgsLoadDwordAtAddr`, `WaveSize64`, `FeatureMatrix`. It has `as_str()` / `FromStr`, using `snake_case` names exactly as in the spec.
  - `ProbeStatus`: `Supported`, `Unsupported { reason: String }`, `Failed { stage: String, hresult: i32 }`, `DeviceRemoved { reason_hresult: i32 }`.
  - `MeasuredValue`: `Bool(bool)`, `U64(u64)`, `Bytes(u64)`, `Millis(f64)`, `Text(String)`, `Hresult(i32)`.
  - `ProbeOutcome { name: ProbeName, status: ProbeStatus, debug_layer: bool, measurements: Vec<(String, MeasuredValue)> }`.
  - `ProbeContext { adapter: TestAdapter, stress: bool }`, with `ProbeContext::device(&self) -> Result<GpuDevice, GpuError>`. This reuses the existing `create_device`; extend it if a probe needs the debug layer off.
  - `run(name: ProbeName, ctx: &ProbeContext) -> Result<ProbeOutcome, GpuError>`.
  - `MachineInfo { adapter_name, vendor_id, device_id, driver_version: String /* UMD, via CheckInterfaceSupport */, dedicated_vram: u64, os_build: String, runtime: String }`.
  - Safe wrappers in `probe/memory.rs`: `VirtualRegion::commit(bytes) -> Result<VirtualRegion, GpuError>`, with `Drop` → `VirtualFree`, and `PagefileMapping::create(bytes, sec_commit: bool) -> Result<PagefileMapping, GpuError>` (view plus handle, with `Drop`).
- The example's CLI: `probe --adapter hw|warp --probe <name> [--stress]`. It prints exactly one JSON object `{ "machine": MachineInfo, "outcome": ProbeOutcome }` on stdout, and calls `SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX)` first.

- [ ] **Step 1: failing tests.** All run on WARP, with no `test_title`/`game_data_` in their names.
  - `probe_names_round_trip`.
  - `virtual_region_commits_and_frees`.
  - `pagefile_mapping_sec_commit_and_reserve`.
  - `feature_matrix_on_warp_reports_shader_model_and_machine_info`. It asserts `Supported`, a shader model of 6.0 or higher, and a non-empty driver version.
  - `heap_from_address_on_warp_returns_a_status` and `heap_from_file_mapping_on_warp_returns_a_status`. Each asserts it returns `Ok`, with any status, within the safe limits.
  - `default_mode_never_copies_more_than_64_mib`. Count copy bytes through a test hook or a returned measurement.

  Run with `cargo nextest run -p emax-gpu` and expect FAIL.
- [ ] **Step 2: `heap_from_address`.**
  - Requires `ID3D12Device3`.
  - Bisect from 64 MiB to 4,096 MiB on 64 KiB granularity with open/close only: `VirtualAlloc` reserve+commit, `OpenExistingHeapFromAddress`, then release.
  - Record `max_bytes`, `ok_4095_mib`, `ok_4096_mib`, `fail_hresult_above_max` and `open_ms`.
  - Then place a buffer and GPU-copy `min(max_bytes, 64 MiB)` from an upload buffer, CPU-verify a pattern and record `copy_verified`.
  - Under `--stress`, copy `max_bytes` and record `stress_copy_ms` and `stress_device_ok`.
  - After every step check `GetDeviceRemovedReason`.
- [ ] **Step 3: `heap_from_file_mapping`.** Do the same with `PagefileMapping::create(size, true)` and `OpenExistingHeapFromFileMapping`. Also try `sec_commit: false` and record `sec_reserve_works`.
- [ ] **Step 4: `feature_matrix`.** Record:
  - the highest shader model (`D3D12_FEATURE_SHADER_MODEL`, from the highest down)
  - mesh shader tier, raytracing tier, `WaveOps`, `WaveLaneCountMin/Max`
  - resource binding tier, the 64-bit atomics options, root signature 1.1+
  - every `D3D12_OPTIONS16` field the runtime returns (`Unsupported` text if the query fails)
  - `MachineInfo`
- [ ] **Step 5: the example.** Parse arguments by hand. Map any `GpuError` from `run` to a `Failed` outcome and still print JSON. Exit 0 if JSON was printed, 2 on usage errors.
- [ ] **Step 6: verify.**
  - `cargo nextest run -p emax-gpu` passes on WARP.
  - `EMAX_TEST_ADAPTER=hw cargo nextest run -p emax-gpu` passes. This is safe-default mode only.
  - Run `cargo run -p emax-gpu --example probe --release -- --adapter hw --probe heap_from_address` once on the RX 6650 XT, in the default safe mode, and paste the JSON.
  - Clippy and fmt are clean; `cargo xtask policy` reports 0 findings.
- [ ] Leave the work uncommitted.

### Task 3: Agility runtime, probe 3 and `--runtime`

**Files:** Create `crates/emax-gpu/src/probe/gpu_upload_heap.rs` and `crates/emax-gpu/build.rs`, or an example-specific link argument (builder's call). Modify `examples/probe.rs`, `probe/mod.rs` and `Cargo.toml` features.

**Interfaces:**
- Consumes: Task 1's layout contract and Task 2's framework.
- Produces:
  - Two example binaries: `probe` (OS runtime) and `probe_agility` (exports `D3D12SDKVersion: u32` and `D3D12SDKPath: *const u8 = b".\\D3D12\\\0"`). Alternatively, one binary whose Agility exports sit behind a feature `agility`, built twice. The builder picks; xtask only needs two exe paths.
  - `MachineInfo.runtime` reports the loaded runtime: `"os"`, or `"agility <SDKVersion>"`, confirmed through `ID3D12DeviceFactory`/`D3D12GetInterface(CLSID_D3D12SDKConfiguration)` where available, or by checking which `D3D12Core.dll` module is loaded.
  - `gpu_upload_heap` probe: reads `OPTIONS16.GPUUploadHeapSupported`. If it is supported, it creates a 1 MiB `D3D12_HEAP_TYPE_GPU_UPLOAD` buffer, maps it, writes, GPU-copies to readback and verifies. It then tries a 512 MiB upload-heap buffer, creation only with no GPU work. It records `dedicated_vram` and `large_buffer_ok`. On the OS runtime without support, it returns `Unsupported`.

- [ ] **Step 1: failing tests.**
  - `gpu_upload_heap_on_warp_returns_a_status`.
  - `agility_example_exports_sdk_version`: build the example, then check the PE export table with `emax_pe::PeImage::exports()`. Add `emax-pe` as an `emax-gpu` dev-dependency; it's a workspace crate, so no approval is needed.
- [ ] **Step 2: implement the export.** It must work on stable Rust. Use `#[unsafe(no_mangle)] pub static D3D12SDKVersion: u32` plus a `/EXPORT:D3D12SDKVersion,DATA` link arg for that example only, and the same for `D3D12SDKPath`. Then implement the probe.
- [ ] **Step 3: verify.**
  - Stage the Agility DLLs by hand into `target/release/examples/D3D12/` for this check (Task 5 automates it).
  - Run `probe_agility --adapter hw --probe gpu_upload_heap` and `--probe feature_matrix`, and paste the JSON for both runtimes.
  - nextest, clippy, fmt and policy all pass.
- [ ] Leave the work uncommitted.

### Task 4: `probe-shaders`, DXC and probes 4 and 5

**Files:** Create `crates/emax-gpu/src/probe/{dxc.rs,ags.rs,ags_load_dword.rs,wave_size_64.rs,compute.rs}`. Modify `probe/mod.rs` and the `Cargo.toml` feature `probe-shaders = []` plus any windows features. The HLSL sources live as `&str` constants in the `.rs` files: they are source, not blobs.

**Interfaces:**
- Consumes: Task 1's layout, Task 2's framework and Task 3's examples.
- Produces:
  - `dxc::compile(source: &str, entry: &str, profile: &str, defines: &[(&str,&str)], include_dirs: &[PathBuf]) -> Result<Vec<u8>, GpuError>`. It loads `dxcompiler.dll` with `LoadLibraryW` from the exe dir, uses `DxcCreateInstance`, and turns compile errors into `GpuError` with the compiler log as text.
  - `compute::run_once(device, dxil, root_layout, buffers) -> Result<Vec<u8>, GpuError>`: one small group, then a readback.
  - `ags` safe wrapper: `Ags::init() -> Result<Ags, GpuError>` (it loads `amd_ags_x64.dll`), `Ags::create_device(adapter) -> Result<(ID3D12Device, AgsExtensions), GpuError>`, and `Drop` → deinit. The FFI structs are written by hand from the fetched `amd_ags.h` version, with the version noted in a comment and the field layout checked by size asserts.
  - `ags_load_dword_at_addr` probe. On a non-AMD adapter it returns `Unsupported`. Otherwise it records the AGS, driver and intrinsics versions and support bits, compiles a shader using AMD's raw-address dword load (the exact intrinsic from the fetched AGS HLSL include; the builder confirms the name) on a buffer's GPU VA, dispatches it and verifies the value.
  - `wave_size_64` probe: records `WaveLaneCountMin/Max`, compiles `cs_6_6` with `[WaveSize(64)]` writing `WaveGetLaneCount()`, then the same without the attribute. It records `wave_size_attr_lanes` and `natural_lanes`; `Supported` means 64 when the attribute is set.
- [ ] **Step 1: failing tests.** These need `--features probe-shaders` and the staged DLLs, so mark them `#[ignore = "needs cargo xtask fetch-sdks and staged DLLs"]`.
  - `dxc_compiles_a_trivial_compute_shader`.
  - `wave_size_64_on_hw_reports_64`.
  - `ags_probe_is_unsupported_on_warp`, which is not ignored: on WARP, a missing DLL also gives `Unsupported`.
  - `ags_struct_sizes_match_header`, a const assert.
- [ ] **Step 2: implement.** Each `unsafe` FFI call gets its own `// SAFETY:` comment. Use `SetErrorMode` so a missing DLL never shows a dialog.
- [ ] **Step 3: verify.**
  - Run both probes on the RX 6650 XT in safe mode and paste the JSON.
  - Confirm the default build has no DXC or AGS: `cargo build -p emax-gpu` followed by `cargo tree -p emax-gpu -e features` shows no `probe-shaders`, and a grep of the default lib shows no `dxcompiler`.
  - nextest, clippy (with and without `--features probe-shaders`), fmt and policy all pass.
- [ ] Leave the work uncommitted.

### Task 5: `cargo xtask probe` orchestrator and sanitiser

**Files:** Create `xtask/src/probe.rs`. Modify `xtask/src/main.rs`.

**Interfaces:**
- Consumes: Task 1's `fetch_all` and layout, and the example binaries from Tasks 2–4.
- Produces:
  - `cargo xtask probe [--adapter hw|warp] [--only <name>] [--runtime os|agility|both] [--stress --yes-i-closed-gpu-apps] [--commit-copy]`
    - The defaults are `--adapter hw` and `--runtime both`. Under `--runtime both`, `feature_matrix` runs on both runtimes and every other probe runs on Agility only.
    - `--stress` without `--yes-i-closed-gpu-apps` exits 2 after printing a warning that explains what a TDR is.
  - Output goes to `target/probes/<adapter-slug>-<runtime>.json`: `{ schema_version: 1, run_at (ISO 8601 UTC), pins: [{name, version}], machine, outcomes: [...] }`.
  - `--commit-copy` also writes the sanitised copy to `.claude/docs/decisions/probes/<YYYY-MM-DD>-<adapter-slug>-<runtime>.json`. It strips any path, any username and any string that matches the policy's hex/base64 rules, then runs `policy::check_content` on the result before writing.
- [ ] **Step 1: failing tests.**
  - `stress_requires_confirmation_flag`.
  - `sanitiser_strips_paths_and_usernames`, given a `MachineInfo` containing `C:\Users\someone\...`.
  - `sanitised_copy_passes_policy`.
  - `merge_records_crashed_probe_as_failed`: a fake child exits with a non-zero code and no JSON.
  - `merge_records_timeout`: a fake child sleeps past a 1 s test timeout.
- [ ] **Step 2: implement.**
  - Build both examples with `--release --features probe-shaders`.
  - Stage the DLLs per the layout: `D3D12/` subdir for the agility exe; `dxcompiler.dll`, `dxil.dll` and `amd_ags_x64.dll` next to both.
  - Run one child per probe with a 120 s timeout, parse its stdout and merge.
  - Print one status line per probe.
- [ ] **Step 3: verify.**
  - Run `cargo xtask probe --adapter warp` and `cargo xtask probe --adapter hw` (safe mode), and paste the summaries.
  - nextest, clippy, fmt and policy all pass.
- [ ] Leave the work uncommitted.

### Task 6: CI step

**Files:** Modify `.github/workflows/ci.yml`.

- [ ] **Step 1:** Add `actions/cache`, pinned by full SHA (resolve it via `git ls-remote`), for `target/sdks`. Key it on `sdks-${{ hashFiles('xtask/sdk-pins.txt') }}`; this is hosted only. Then add a step that runs `cargo xtask probe --adapter warp --runtime both`.
  - The step fails only on a `Failed`/`DeviceRemoved` outcome for a feature WARP reports as supported. Encode that rule in xtask as `--ci`: exit 1 on such outcomes, 0 otherwise.
  - Append the status lines to `$GITHUB_STEP_SUMMARY`.
  - Never use `--stress`. No artifact uploads.
- [ ] **Step 2: verify.** actionlint (in the scratchpad) and `cargo xtask policy` are both clean. `cargo xtask probe --adapter warp --runtime both --ci` exits 0 locally. Implement `--ci` in Task 5's file if it isn't there yet, and say so.
- [ ] Leave the work uncommitted.

### Task 7: Run the probes and write ADRs 0003 and 0004

**Files:** Create `.claude/docs/decisions/0003-memory-model-probe-results.md`, `.claude/docs/decisions/0004-shader-target-probe-results.md` and `.claude/docs/decisions/probes/*.json` (the sanitised copies).

- [ ] **Step 1: safe runs, by the coordinator.** Run `cargo xtask probe --adapter hw --commit-copy` and `cargo xtask probe --adapter warp --commit-copy`.
- [ ] **Step 2: stress run, by the user, once.** The user closes GPU apps and runs `cargo xtask probe --adapter hw --only heap_from_address --stress --yes-i-closed-gpu-apps --commit-copy`, then the same for `heap_from_file_mapping`. The coordinator waits for the user's go-ahead before this step and never runs it itself.
- [ ] **Step 3: write the ADRs.** Use the template `.claude/docs/decisions/0001-template.md`, with Status: Proposed. Each ADR states:
  - the machine: GPU, driver, OS build, and the Agility/DXC/AGS versions
  - a table of measured values that cites the JSON file and its `run_at`
  - a decision with its reasoning for each item the spec lists
  - alternatives, consequences, and "How to revisit": re-run `cargo xtask probe`

  Never state a number that isn't in a committed JSON file.
  - ADR 0003 covers the heap window size (from `max_bytes`, both modes), file mapping vs address heaps, and upload heaps for descriptors and constants.
  - ADR 0004 covers the AGS fast path, the wave64 compute strategy, the shader model target, and which tests are WARP vs hardware-only, based on the OS-runtime WARP row.
- [ ] **Step 4:** Update `.claude/docs/architecture.md` only where a measured number changes a stated assumption, such as the 4,095 MiB figure, citing the ADR. The `reviewer` checks every number in the ADRs against the JSON.
- [ ] Leave the work uncommitted.

### Final

- [ ] Run `/verify` and show its output.
- [ ] Run `cargo xtask probe --adapter warp --runtime both --ci`.
- [ ] Get the `branch-reviewer` pass.
- [ ] The user reviews the Proposed ADRs.
- [ ] Commit on `refs/heads/feat/hardware-probes` and open the PR. The ADRs flip to Accepted in that PR, on the user's word, before merge.
