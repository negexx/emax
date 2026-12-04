# ADR 0009 — G1 title-memory windows and copy measurements

**Status:** Proposed
**Date:** 2026-11-29 (drafted), 2026-12-04 (committed)

Drafted on 2026-11-29 as ADR 0006, before that number went to the launch-protocol ADR. The G1 design and plan (`docs/superpowers/specs/2026-11-27-emax-gpu-g1-memory-submission-design.md`, `docs/superpowers/plans/2026-11-27-gpu-g1-memory-submission.md`) call it ADR 0005, and the A2–G1 lifetime spec (`docs/superpowers/specs/2026-11-29-phase1-a2-g1-memory-lifetime-design.md`) calls it ADR 0006. Both mean this ADR.

## Context

[ADR 0003](0003-memory-model-probe-results.md) selected address-backed heaps and a 4 GiB stride. Its aligned-base follow-up proposed committing an interior span of a larger reservation. G1 can place a whole allocation at an aligned base. It can also measure private parts and section views, through separate test-only paths. A2 must supply the production range registry that keeps title pages valid while a window is open.

The G1 design (`docs/superpowers/specs/2026-11-27-emax-gpu-g1-memory-submission-design.md`) leaves three questions to measurement:
- the rules of `OpenExistingHeapFromAddress1`
- whether an aligned base works
- the copy bandwidth of each memory home, which sets G2's move threshold

## Evidence

The four release measurements used:
- GPU: AMD Radeon RX 6650 XT, driver `32.0.21045.29003`
- OS: Windows `10.0.26300.9974`
- Runtime: Agility SDK `1.620.2` (SDK version 620)

The measured source was `be619f74be3b`, whose tree equals main at `c1a8598`. The tool was `cargo run -p emax-gpu --example g1_measure`. JSON filenames and timestamps use UTC.

- **Address rules.** `OpenExistingHeapFromAddress` opened a whole allocation. It refused the tested non-base address with `E_INVALIDARG` (`0x80070057`). `ID3D12Device13` was available, and `OpenExistingHeapFromAddress1` opened the tested committed private part. [Address rules](probes/2026-11-28-hw-g1-from_address_rules.json)
- **Aligned window.** A whole allocation of 4,294,901,760 bytes at 16 GiB opened in 1,334.7 ms and passed the 64 MiB copy verification. [Aligned window](probes/2026-11-28-hw-g1-aligned_window.json)
- **File-mapping heaps.** The earlier probe reported 265,854,976 bytes of commit still charged after a 256 MiB section and its process were gone. That evidence is for `OpenExistingHeapFromFileMapping`. The separate G1 `section_view` measurement, using `OpenExistingHeapFromAddress1`, was not run for this record. [File-mapping probe](probes/2026-11-26-hw-agility-only-file_mapping_commit_leak.json)
- **Submit latency.** Over 10,000 submissions, in a release build with the debug layer on: 0.2 µs p50, 0.8 µs p99, 75.1 µs maximum. This is the enqueue cost. The workload reports percentiles only when every sampled submission completes successfully. The G1 gate is 50 µs p99. [Submit latency](probes/2026-11-28-hw-g1-submit_latency.json)

Copy bandwidth in GB/s, over five 256 MiB transfers per home and direction. Read is home to DEFAULT staging, and write is DEFAULT staging to home. The debug layer was off. [Home bandwidth](probes/2026-11-28-hw-g1-home_bandwidth.json)

| Home | Read median | Read min | Write median | Write min |
|---|---:|---:|---:|---:|
| Imported title allocation | 14.18 | 14.14 | 14.11 | 14.09 |
| CUSTOM WRITE_BACK L0 | 14.18 | 14.13 | 14.13 | 14.12 |
| DEFAULT (VRAM) | 121.38 | 120.85 | 121.12 | 120.65 |
| GPU_UPLOAD | 120.96 | 120.43 | 121.31 | 121.03 |

Changes to `crates/emax-gpu/src/memory/measure.rs` since `c1a8598` are ownership and lint changes. They don't change what is measured or how.

## Decision

1. **Window shape.** Use whole, committed, uniformly protected private allocations for shipping G1 windows. For the aligned layout, place the allocation itself at the 4 GiB boundary. Keep the 4 GiB stride and the 4,294,901,760-byte cap from ADR 0003. Check commit headroom before allocating. Open windows off the title's render thread.
2. **Pinning.** Acquire the title range and its backing atomically against free, decommit, reprotect, remap and close. Hold the pin through the last GPU use and through heap teardown. A2's range registry supplies this contract.
3. **Measuring-only paths.** Keep the private-part and section-view paths behind the measuring policy. Keep ADR 0003's restriction on file-mapping heaps. Shipping a section-view path needs evidence for the exact open API, plus a demonstrated lifetime and commit behaviour.
4. **Addressing.** Use the exact window base for CPU-side range lookup and offsets. The high 32 bits can select a candidate window in the regular aligned layout. Title addresses below 4 GiB need a separately validated mapping. Track C owns the shader ABI that selects the window and subtracts its base. Support for 32-bit title memory stays open until that contract and its tests land.
5. **Placement.** Keep CPU-written and streamed title memory in place. The bandwidth gap supports measuring fence-ordered VRAM moves in G2. Choose placement from replay measurements of the real workload, including the cost of migration.

## Alternatives considered

- **An interior span of a larger reservation** (ADR 0003's follow-up): not needed. Placing the whole allocation at the aligned base meets the layout with the API ADR 0003 already measured.
- **Shipping windows over committed parts via `OpenExistingHeapFromAddress1`:** it works, but A2's registry is designed around whole allocations. Parts stay on the measuring path until a slice needs them.
- **Placing streamed memory in VRAM by default:** VRAM copies are about 8.5 times faster here, but the cost of migration is not measured yet. G2 decides that from replay.

## Consequences

- Positive:
  - G2's move threshold has a measured input on the AMD card.
  - The aligned-base follow-up is closed without a new probe.
  - Enqueue cost is far under the 50 µs p99 gate.
- Negative:
  - One aligned window took 1,334.7 ms to open, more than ADR 0003's figures. Boot must open windows ahead of first use.
  - Imported memory copies at 14.18 GB/s, about an eighth of VRAM's speed.
- Neutral:
  - One card, one driver and one preview OS build, as in ADR 0003.
  - The section-view measurement is still unrun.

## How to revisit

Repeat the non-destructive measurements on a new Windows build, driver or Agility pin before relying on these limits there. Revisit the shipping window policy when A2 can pin the intended ranges and track C has validated the shader ABI. If an accepted decision changes, write a superseding ADR.
