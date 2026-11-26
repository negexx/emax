# Phase 0 close-out, part 2 — hardware probes and ADRs — design

**Status:** draft, awaiting approval · **Date:** 2026-11-25
**Roadmap:** closes phase 0's gate "probes recorded in ADRs" (audit line 287). Part 1 (`emax-pe`, test title, `inspect`) is merged.

## Intent

Phase 1 and 2 make irreversible choices about where title memory lives and what shader target we emit. Each depends on a fact about the real driver that documentation doesn't settle: how big an address-backed heap can be, whether file-mapped heaps work, whether GPU upload heaps exist on this OS/driver, whether AMD's raw-address load intrinsic works through AGS, whether `[WaveSize(64)]` really runs wave64, and what WARP (our CI GPU) supports. This slice measures each one on the user's RX 6650 XT and on WARP, keeps the measuring code so it can be re-run on any machine, and records the numbers and the decisions they drive in two ADRs.

## Goals / non-goals / anti-goals

- **Goals:** six probes, each a typed result; `cargo xtask probe [--adapter hw|warp] [--only <name>]` producing `target/probes/<adapter-slug>.json`; `cargo xtask fetch-sdks` downloading pinned, hash-verified Agility SDK, DXC and AMD AGS into `target/sdks/`; ADR 0003 (memory model) and ADR 0004 (shader target) written from the measured JSON.
- **Non-goals:** the real memory-ownership system, the shader compiler, startup capability checks wired into the launcher (phase 1 reuses the non-shader probe functions for that), a Vulkan comparison, NVIDIA.
- **Anti-goals:** any SDK binary, header, DXIL blob or hash-looking literal committed outside a reviewed allowlist entry; DXC reachable from a shipping crate's normal build; a probe that can take down the user's desktop session (each probe runs in its own process; device removal is a recorded result, not a crash); numbers in ADRs that weren't produced by the committed probe code.

## Constraints

- Probe logic in `emax-gpu` (`src/probe/`), returning `Result<ProbeOutcome, GpuError>`; the runner is `crates/emax-gpu/examples/probe.rs` — examples are never part of a shipping artifact, which keeps DXC off the shipping path (rule: DXC only as a test/oracle tool).
- Shader-dependent probes (AGS, WaveSize) live behind a cargo feature `probe-shaders` on `emax-gpu`, enabled only by the example; the default build of `emax-gpu` never references DXC or AGS.
- New `windows` features for `emax-gpu` are allowed (dependency already approved), each justified: e.g. `Win32_System_Memory` (VirtualAlloc, CreateFileMappingW, MapViewOfFile), `Win32_Graphics_Direct3D_Dxc` (DXC COM API), `Win32_System_LibraryLoader` (LoadLibraryW for AGS/DXC).
- **No new crates** without the user's OK. `serde`/`serde_json` are approved as **dev-dependencies of `emax-gpu`** for the example's JSON output. xtask stays std-only: downloads by shelling out to `curl.exe`, archives unpacked with `tar.exe` (both ship with Windows 10 1803+ and on `windows-latest`), SHA-256 computed by a small std-only implementation in xtask tested against NIST vectors.
- Pins live in `xtask/sdk-pins.txt` (name, version, URL, SHA-256). That file gets one reviewed `hex-run` entry in `xtask/policy-allow.txt`.
- Every GPU probe runs with the debug layer on, consistent with the GPU rules, **except** where the debug layer itself blocks the feature under test — then the probe records `debug_layer: false` and why.
- No game data involved anywhere.

## Approaches (decided)

**SDK binaries:** (A, picked) xtask fetches pinned, hash-checked copies into ignored `target/sdks/` vs (B) user-installed SDKs vs (C) deferring probes 3–5. A gives reproducibility on any machine and on runners, nothing in git.

**Probe structure:** (A, picked) `emax-gpu::probe` library functions + an `examples/probe.rs` runner driven by `cargo xtask probe`, JSON out, ADRs written from the JSON, vs (B) ignored `hw_probe_*` tests printing text. A keeps DXC out of shipping builds, gives structured results, handles the Agility `D3D12SDKVersion` export and DLL placement, and leaves the non-shader probes reusable as phase 1 startup checks.

**ADRs:** one per decision area — 0003 memory (probes 1–3), 0004 shader target (probes 4–6) — not one per probe.

## Design

### SDK fetching — `cargo xtask fetch-sdks`

- Reads `xtask/sdk-pins.txt`. Pinned to the latest stable releases at implementation time:
  - **Agility SDK** — NuGet `Microsoft.Direct3D.D3D12` (≥ 1.613, needed for GPU upload heaps): extract `build/native/bin/x64/D3D12Core.dll` (+ `d3d12SDKLayers.dll` so the debug layer matches the runtime).
  - **DXC** — NuGet `Microsoft.Direct3D.DXC`: `dxcompiler.dll`, `dxil.dll` (signing).
  - **AMD AGS** — GPUOpen `AGS_SDK` GitHub release zip: `amd_ags_x64.dll` and `amd_ags.h` (header read by the builder to write minimal FFI by hand; header not copied into the repo).
- Download with `curl.exe -fL --proto =https`, verify SHA-256 before extracting, extract with `tar.exe -xf`, write to `target/sdks/<name>-<version>/`. Already-present and hash-matching → no-op. Hash mismatch → hard error, nothing extracted.
- Licences: nothing is redistributed (files stay under `target/`); note each licence (Agility SDK EULA, DXC LLVM/NCSA, AGS MIT) in `xtask/sdk-pins.txt` comments.

### Probes — `emax-gpu::probe`

Each probe: `fn <name>(ctx: &ProbeContext) -> Result<ProbeOutcome, GpuError>`; `ProbeOutcome { name, status: Supported | Unsupported { reason } | Failed { hresult, stage } | DeviceRemoved { reason_hresult }, measurements: Vec<(String, MeasuredValue)> }`.

1. **`heap_from_address`** — `ID3D12Device3::OpenExistingHeapFromAddress` on `VirtualAlloc`'d (reserve + commit, `PAGE_READWRITE`) ranges. Largest size that succeeds, found by bisection between 64 MiB and 4,096 MiB at 64 KiB granularity (record whether 4,095 MiB and 4,096 MiB succeed), create a placed buffer over it and do a GPU copy into it, then CPU-verify. Records max bytes, failing HRESULT just above the max, time to open, and whether the device survived.
2. **`heap_from_file_mapping`** — `CreateFileMappingW(INVALID_HANDLE_VALUE, …, PAGE_READWRITE | SEC_COMMIT, …)` → `OpenExistingHeapFromFileMapping`; same bisection and copy check; also tries `SEC_RESERVE` and records that it fails (or not).
3. **`gpu_upload_heap`** — `D3D12_FEATURE_D3D12_OPTIONS16.GPUUploadHeapSupported`; if supported, create a buffer in `D3D12_HEAP_TYPE_GPU_UPLOAD`, map, CPU-write, GPU-copy to a readback buffer, verify; records ReBAR-relevant data (`DXGI_ADAPTER_DESC` dedicated VRAM, whether a > 256 MiB upload-heap buffer can be created). Requires the Agility SDK runtime: the probe example exports `D3D12SDKVersion`/`D3D12SDKPath` (via its build script / `#[unsafe(no_mangle)]` statics with link-time export) and xtask places `D3D12Core.dll` in `<exe dir>/D3D12/`; the probe records which runtime version actually loaded.
4. **`ags_load_dword_at_addr`** (`probe-shaders`) — `agsInitialize` + `agsDriverExtensionsDX12_CreateDevice`; record AGS/driver versions and which intrinsic flags are reported; compile a compute shader using AMD's intrinsic for loading a dword from a 64-bit GPU VA (exact intrinsic and its HLSL include come from the fetched AGS SDK — builder confirms), dispatch it on a buffer's `GetGPUVirtualAddress()`, verify the value. Non-AMD adapter → `Unsupported`.
5. **`wave_size_64`** (`probe-shaders`) — `D3D12_OPTIONS1` `WaveLaneCountMin/Max`; compile `cs_6_6` with `[WaveSize(64)]` writing `WaveGetLaneCount()`; dispatch, verify 64; also run without the attribute and record the natural lane count.
6. **`feature_matrix`** — per adapter: highest shader model, mesh shader tier, raytracing tier, wave ops, `WaveSize` support (SM 6.6 + options), resource binding tier, 64-bit atomics, root signature version, `D3D12_OPTIONS16` fields, plus OS build, driver (UMD) version and adapter name. Run on both WARP and hw.

### Runner — `examples/probe.rs` + `cargo xtask probe`

- The example takes `--adapter hw|warp` and exactly one `--probe <name>`, prints one JSON object (a `ProbeOutcome` plus machine info) on stdout, nothing else on stdout.
- `cargo xtask probe [--adapter hw|warp] [--only <name>]`: ensures `fetch-sdks`, builds the example with `--release --features probe-shaders`, stages `D3D12/D3D12Core.dll`, `D3D12/d3d12SDKLayers.dll`, `dxcompiler.dll`, `dxil.dll`, `amd_ags_x64.dll` next to it, runs **one process per probe** (a crash or device removal kills only that probe; xtask records the exit status as `Failed`/`DeviceRemoved`), and merges results into `target/probes/<adapter-slug>.json` with a run timestamp and the pins used.
- Adapter default `hw`; `warp` is used for probe 6 and for CI.

### ADRs

- `docs/decisions/0003-memory-model-probe-results.md` (probes 1–3) and `0004-shader-target-probe-results.md` (probes 4–6), in the project's ADR template (`.claude/docs/decisions/0001-template.md` — ADRs live in `.claude/docs/decisions/`).
- Each states the machine (GPU, driver, OS build, Agility/AGS/DXC versions), the measured numbers copied from the JSON (with the JSON's run timestamp), the decision, and how to re-run (`cargo xtask probe`). Decisions expected (to be confirmed by the numbers): heap window size; whether file-mapping heaps replace address heaps for streamed data; whether upload heaps are used for descriptors/constants; AGS fast path on/off; wave64 compute strategy; which tests are WARP vs hardware-only.
- The ADRs are written after the probes run, by the coordinator from the JSON — not invented.

### CI

- Hosted `ci.yml`: add `cargo xtask probe --adapter warp` after the existing tests, with `target/sdks` cached by `actions/cache` keyed on `hashFiles('xtask/sdk-pins.txt')` (hosted only — no game paths involved). The step fails only if a probe returns `Failed`/`DeviceRemoved` on WARP for something WARP reports as supported; `Unsupported` is fine. Write the probe JSON's status lines to the job summary.
- `gpu-amd.yml`: not changed in this slice (runner not registered); noted as a follow-up.

## Decisions from the builder check (author's calls — check these)

- **Two runtimes.** The existing nextest GPU tests use the OS D3D12 runtime and OS WARP; the probe example uses the staged Agility runtime. Probe 6 (`feature_matrix`) therefore runs under both: the example takes `--runtime os|agility` (OS = don't export `D3D12SDKVersion`… done by building two example binaries, or by an exe-name switch — builder's call), and xtask runs it both ways on each adapter. ADR 0004 bases its "WARP vs hardware-only tests" decision on the **OS-runtime** WARP row, since that's what tests run on. No WARP NuGet pin and no move of the test harness onto Agility in this slice.
- **ADR status.** ADRs 0003/0004 are committed with **Status: Proposed**, each decision stated with the numbers and the reasoning that led to it. The user reviews them in the PR; they're flipped to **Accepted** in the same PR before merge (ADRs are immutable only once Accepted and merged). The PR is the stop between the hardware run and acceptance.
- **Evidence committed.** A sanitised copy of each run's JSON is committed next to the ADRs at `.claude/docs/decisions/probes/2026-11-25-<adapter-slug>-<runtime>.json`. It holds only adapter, driver, OS and SDK *versions* and the probe outcomes — SDK hashes are stripped (they live only in `sdk-pins.txt`), so the JSON needs no policy allowlist entry. The SHA-256 test vectors in xtask get their own exact-path `hex-run` allowlist entry.

- **TDR safety (user's decision, 2026-11-25): safe by default plus a one-off `--stress` run.**
  - Default runs never do large GPU work. The heap-size bisection only opens and closes heaps; GPU copies are capped at 64 MiB; dispatches are a single small group. A default run should never cause a driver reset (TDR).
  - `cargo xtask probe --stress` (never in CI, never default) additionally does a full-size GPU copy into the largest heap each heap probe found, and records duration and whether the device survived.
  - Before a stress run, xtask prints a warning and requires `--yes-i-closed-gpu-apps` (no interactive prompt, so it fails safe in scripts). The user runs it once, deliberately, with GPU apps closed; ADR 0003 cites both the default and the stress results.

- **File-mapping heaps leak commit (found 2026-11-25, two reboots needed).** On this OS, `OpenExistingHeapFromFileMapping` over a pagefile-backed `SEC_COMMIT` section orphans about the section's size in commit after the process exits, until reboot. Measured: 256 MiB opens lost 284/264/263 MB each, on both WARP and the hw suite. Consequences for this slice: the file-mapping probe is capped at 256 MiB in all modes (no stress search), its suite test is `#[ignore]`d, a dedicated `file_mapping_commit_leak` probe measures the loss across processes, and every heap probe keeps a 2 GiB commit margin and caps its search at `headroom − 2 GiB`. ADR 0003 records the leak as a measured result.

## Dependencies to add (approved by the user 2026-11-25)

- `serde` (derive) + `serde_json` as **dev-dependencies of `emax-gpu`** (example JSON output).
- No other crates. New `windows` features on `emax-gpu` as listed above, each justified in the commit.

## Left to the builder

Bisection bounds/timeouts; exact `windows` feature list; AGS FFI struct layouts (from the fetched header, version-pinned); the exact AGS intrinsic and include mechanism for DXC; how the Agility export is emitted on stable Rust; JSON field names; how `ProbeContext` creates devices (reuse `create_device`); module layout.
