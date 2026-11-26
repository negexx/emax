# ADR 0004 — Shader target: probe results for shader model, wave64, AGS and WARP coverage

**Status:** Accepted
**Date:** 2026-11-26 (accepted 2026-11-26)

## Context

ADR 0002 chose an RDNA2 → DXIL compiler that writes DXIL directly, recognises whole-wave regions, and keeps HLSL + DXC as a test oracle only. It depends on driver facts that documentation doesn't settle:
- the shader model and features that the card and WARP offer
- whether `[WaveSize(64)]` gives real 64-lane waves
- whether AMD's AGS raw-address load (`AmdExtD3DShaderIntrinsics_LoadDwordAtAddr`) works
- what WARP, the CI GPU, can run

The phase 0 probes (spec `docs/superpowers/specs/2026-11-25-hardware-probes-design.md`) measured them. Every number below is copied from a committed JSON file in `.claude/docs/decisions/probes/`. The machine is the one in ADR 0003's Machine table, which this ADR shares. Feature support depends on GPU generation and driver, so these results should carry over to other RDNA2 cards. RDNA3/4 and NVIDIA are unmeasured.

## Measured values

**Feature matrix.** The table covers `feature_matrix` in `2026-11-26-hw-os.json` and `2026-11-26-hw-agility.json` (run_at 2026-11-26T08:16:48Z), and in `2026-11-26-warp-os.json` and `2026-11-26-warp-agility.json` (run_at 2026-11-26T08:17:01Z). Both runtimes report identical values on each adapter.

| Key | hw (OS and Agility) | WARP (OS and Agility) |
|---|---|---|
| `shader_model` (`shader_model_raw`) | 6.8 (104) | 6.8 (104) |
| `root_signature_highest`, `resource_binding_tier` | 1.2, 3 | 1.2, 3 |
| `mesh_shader_tier`, `raytracing_tier` | 1.0, 1.1 | 1.0, 1.1 |
| `wave_lane_count_min` / `max` | 32 / 64 | **4 / 4** |
| `atomic_int64_typed_resource` / `_group_shared` / `_descriptor_heap` | true / true / true | true / true / true |
| `max_gpu_va_bits_per_resource` | 47 | 32 |

**Wave size.** The table covers `wave_size_64`, Agility runtime only, in `2026-11-26-hw-agility.json` and `2026-11-26-warp-agility.json`.

| Key | hw | WARP |
|---|---|---|
| status | supported | unsupported: "[WaveSize(64)] was rejected: pipeline creation failed with 0x80070057 (natural lanes 4)" |
| `wave_size_attr_lanes`, `_lane_index_max`, `_first_lanes`, `_active_bits` | **64**, 63, 1, 64 | — (refused, `wave_size_attr_validation_errors` 1) |
| `natural_lanes`, `_lane_index_max`, `_first_lanes`, `_active_bits` | 32, 31, 2, 32 | 4, 3, 16, 4 |

`first_lanes` counts lanes whose lane index is 0, so it is the number of waves the dispatched group ran as. On the card, `[WaveSize(64)]` turned 2 waves of 32 into 1 wave of 64, with all 64 lanes active. For the OS-runtime WARP row, the only evidence is `wave_lane_count_max` 4. That WaveSize(64) is refused there too is inferred, not measured.

**AGS.** The table covers `ags_load_dword_at_addr` in `2026-11-26-hw-agility.json`, run_at 2026-11-26T08:16:48Z.

| Key | Value |
|---|---|
| `ags_version`, `ags_asic_family`, `ags_device_count` | 6.3.1, RDNA2, 1 |
| `ags_driver_version` / `ags_radeon_software_version` | 25.10.45.29-261112a-206089C-AMD-Software-Adrenalin-Edition / 26.11.2 |
| `extensions_supported` (`extensions_supported_bits` 6135) | intrinsics16, intrinsics17, userMarkers, UAVBindSlot, intrinsics19, baseVertex, baseInstance, getWaveSize, floatConversion, readLaneAt, shaderClock |
| `source_gpu_va_high` | 3 |
| `load_value` / `load_expected` / `load_verified` | 604,680,548 / 604,680,548 / true |
| `ags_device_refs_after_destroy` | 2 |
| `ags_init_after_device_creation` | true |

The load read through an address whose high word was 3, so the full 64-bit path was exercised. On WARP (`2026-11-26-warp-agility.json`) the probe was unsupported: "adapter is not AMD (vendor id 0x1414)". The cause of `ags_device_refs_after_destroy` = 2 is unknown. `ags_init_after_device_creation` is a fact about the probe's call order, recorded by the harness, not a measurement.

## Decision

1. **Emit Shader Model 6.6 as the minimum, with root signature 1.1 and resource binding tier 3.**
   - SM 6.6 brings `[WaveSize]`, `ResourceDescriptorHeap` indexing (needed for the rule that waterfall loops become non-uniform heap indexing) and 64-bit atomics on raw and structured buffers.
   - The optional 64-bit atomic cases (typed resources, group shared memory, descriptor-heap resources) are reported by all three `atomic_int64_*` caps on hw and WARP, so AGS is not needed for atomics.
   - Both adapters report 6.8. Anything above 6.6 is used only behind `CheckFeatureSupport` with a 6.6 fallback.
   - Root signature 1.2 and binding tier 3 are reported everywhere. 1.1 is the floor, and the absence of tier 3 is a startup refusal.
2. **Wave64.**
   - Translated compute that is width-dependent gets `[WaveSize(64)]`. On RDNA2 this gives 64 lanes (`wave_size_attr_lanes` 64), where the driver would pick 32 (`natural_lanes` 32).
   - Mesh/NGG work is translated as compute + mesh. Vertex and pixel shaders run at the driver's width, which was not probed; width-dependent code there waits for the phase 6 split pass.
   - On NVIDIA (phase 6), the split pass lowers wave64 regions to 32 lanes, and the attribute is never emitted.
   - A program is **width-dependent** if, after the whole-wave pass, it still has any of these:
     - DPP or permlane operations
     - lane masks used as data (ballot, VCC or EXEC values read as integers)
     - `readfirstlane` or other SGPR-uniformity assumptions
     - arithmetic on the lane id
     - group-shared memory exchange within a 64-thread group that relies on wave lockstep instead of a barrier

     Any group-shared exchange the pass can't prove is barrier-protected counts as width-dependent. Other programs are emitted without the attribute, so they run at any width, including WARP's 4. The whole-wave pass owns this flag, and the DXIL writer only reads it (`.claude/rules/shader-compiler.md`).
3. **AGS fast path only behind AMD vendor detection, with a non-AGS path as the default.**
   - AGS `LoadDwordAtAddr` is enabled only when all of these hold:
     - vendor_id is 4098
     - `agsInitialize` and `agsDriverExtensionsDX12_CreateDevice` succeed
     - a one-dispatch startup self-test reads back a known value
   - The non-AGS path is the correctness reference, and it is what WARP tests exercise. It selects the window from the address's high 32 bits, as in ADR 0003's window scheme, then does a descriptor-heap `ByteAddressBuffer` load.
   - AGS is a phase 4 performance item. Before it ships, the reference count and the init order are re-measured with AGS creating the only device.
4. **WARP vs hardware-only tests**, based on the OS-runtime WARP row. Per `xtask/src/probe.rs` (the `plan` function), only `feature_matrix` runs on the OS runtime; every other probe runs on Agility only.

| Area | Runs on WARP | Hardware-only (AMD) |
|---|---|---|
| `feature_matrix` | yes, **OS runtime** (also Agility) | — |
| `heap_from_address` (open/close, 64 MiB copy) | yes, **Agility only** | `--stress` full-size write, manual |
| `heap_from_file_mapping`, `file_mapping_commit_leak` | never (destructive) | manual leak gate, Agility only (ADR 0003) |
| `gpu_upload_heap` | yes, **Agility only** (the OS-runtime cap bit is true) | — |
| `ags_load_dword_at_addr` | no (not AMD) | yes, Agility only |
| `wave_size_64` | natural-width part, **Agility only**; the 64-lane request is refused | yes, Agility only |
| Compiler, programs that are not width-dependent | yes, OS runtime (nextest) | also on hw |
| Compiler, width-dependent programs and AGS variants | no, until the phase 6 split pass | yes, self-hosted AMD runner |

5. **DXC is a probe tool only, for now.**
   - Today DXC is reachable only through the probes: the `probe-shaders` feature of `emax-gpu`, which `cargo xtask probe` turns on by passing `--features probe-shaders` when it builds the probe example. It is not enabled by an `[[example]]` entry.
   - `cargo xtask policy` fails if another manifest names that feature or puts it in default features.
   - The shipping path writes DXIL directly. The DXC version (1.9.2609.5) is pinned in `xtask/sdk-pins.txt`.
   - The HLSL test oracle that `.claude/rules/shader-compiler.md` requires will need its own ADR, and a policy change for where DXC may live.

## Alternatives considered

- **SM 6.8 minimum:** every probed device reports it, but nothing we need requires more than 6.6. A higher floor would turn older drivers into refusals. Rejected.
- **SM 6.5 and natural width only:** RDNA2 would run wave32 (`natural_lanes` 32), and every wave64 program would need the split pass now. Rejected.
- **`[WaveSize(64)]` on every translated compute program:** nothing translated would run on WARP (lane maximum 4). Rejected in favour of the width-dependence rule.
- **AGS as the main memory path:** AMD-only, loads only (per the audit), and untestable on WARP. Kept as a gated fast path.
- **Moving tests to the Agility WARP runtime:** both runtimes report identical features, so nothing is gained now. Not done (spec).

## Consequences

- Positive:
  - One emitted target that the CI device and the card both accept.
  - Wave64 means 64 real lanes on RDNA2.
  - The AGS load works with a full 64-bit address.
  - WARP covers mesh, RT 1.1, 64-bit atomics and bindless.
- Negative:
  - WARP's 4-lane waves make every width-dependent program hardware-only until phase 6. Most real RDNA code is width-dependent, so hosted CI covers little of the compiler, and the self-hosted AMD runner (`.claude/docs/ci-runner.md`, not yet registered) becomes required for shader gates.
  - A program wrongly classified as width-independent could run as wave32 on RDNA2 and be wrong. The classification needs its own hw differential tests.
  - The AGS reference count is unexplained and must be resolved before AGS ships.
- Neutral:
  - Only compute was probed. Graphics-stage widths, NVIDIA and RDNA3/4 are unmeasured.

## How to revisit

ADRs are immutable once committed. If a decision is wrong, write a superseding ADR that cites fresh probe JSON:

- `cargo xtask probe --adapter hw --commit-copy` and `cargo xtask probe --adapter warp --commit-copy`
- `cargo xtask probe --adapter hw --runtime agility --only wave_size_64`
- `cargo xtask probe --adapter hw --runtime agility --only ags_load_dword_at_addr`
- `cargo xtask probe --adapter warp --runtime os --only feature_matrix`
- CI: `cargo xtask probe --adapter warp --runtime both --ci`

Reopen any of these decisions when one of the following happens:
- WARP's OS row reports a lane maximum of 64.
- A target driver reports below SM 6.6, or lacks binding tier 3 or the 64-bit atomic caps.
- The AGS self-test fails on a supported AMD driver.
- The phase 6 split pass lands.
- NVIDIA or RDNA3/4 hardware is probed.
