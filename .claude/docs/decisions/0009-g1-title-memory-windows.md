# ADR 0009 — G1 title-memory windows and copy measurements

**Status:** Accepted
**Date:** 2026-11-29 (drafted), 2026-12-04 (committed, accepted 2026-12-04)
**Amends:** ADR 0003 decision 1, in two places: the aligned-base follow-up, and the shader addressing rule

Drafted on 2026-11-29 as ADR 0006, before that number went to the launch-protocol ADR. The G1 design and plan (`docs/superpowers/specs/2026-11-27-emax-gpu-g1-memory-submission-design.md`, `docs/superpowers/plans/2026-11-27-gpu-g1-memory-submission.md`) call it ADR 0005, and the A2–G1 lifetime spec (`docs/superpowers/specs/2026-11-29-phase1-a2-g1-memory-lifetime-design.md`) calls it ADR 0006, as do other specs and plans of 28–29/11 that mention the memory ADR. All mean this ADR.

## Context

[ADR 0003](0003-memory-model-probe-results.md) selected address-backed heaps and a 4 GiB stride. Its aligned-base follow-up proposed committing an interior span of a larger reservation. G1 can place a whole allocation at an aligned base. It can also measure private parts and section views, through separate test-only paths. A2 must supply the production range registry that keeps title pages valid while a window is open.

The G1 design (`docs/superpowers/specs/2026-11-27-emax-gpu-g1-memory-submission-design.md`) leaves three questions to measurement:
- the rules of `OpenExistingHeapFromAddress1`
- whether an aligned base works
- the copy bandwidth of each memory home, which sets G2's move threshold

## Evidence

The four measurements used:
- GPU: AMD Radeon RX 6650 XT, driver `32.0.21045.29003`
- OS: Windows `10.0.26300.9974`
- Runtime: Agility SDK `1.620.2` (SDK version 620)

The author records the measured source as `be619f74be3b`, whose tree equals main at `c1a8598`. The tool was `g1_measure --adapter hw <subcommand>` (`crates/emax-gpu/examples/g1_measure.rs`), with the Agility runtime staged by `cargo xtask probe`. The JSON does not record the build profile. JSON filenames and timestamps use UTC.

- **Address rules.** `OpenExistingHeapFromAddress` opened a whole allocation. It refused the tested non-base address with `E_INVALIDARG` (`0x80070057`). `ID3D12Device13` was available, and `OpenExistingHeapFromAddress1` opened the tested committed private part. [Address rules](probes/2026-11-28-hw-g1-from_address_rules.json)
- **Aligned window.** A whole allocation of 4,294,901,760 bytes at 16 GiB opened in 1,334.7 ms and passed the 64 MiB copy verification. [Aligned window](probes/2026-11-28-hw-g1-aligned_window.json) This `open_ms` is the end-to-end time of `WindowTable::open` (`crates/emax-gpu/src/memory/measure.rs`). It includes:
  - the first start of the window-open worker thread
  - the channel round trip
  - the pin
  - creating the placed buffer

  ADR 0003's `open_ms` timed the bare `OpenExistingHeapFromAddress` call, so the two figures are not directly comparable.
- **File-mapping heaps.** The earlier probe reported 265,854,976 bytes of commit still charged after a 256 MiB section and its process were gone. That evidence is for `OpenExistingHeapFromFileMapping`. The separate G1 `section_view` measurement, using `OpenExistingHeapFromAddress1`, was not run for this record. [File-mapping probe](probes/2026-11-26-hw-agility-only-file_mapping_commit_leak.json)
- **Submit latency.** Over 10,000 submissions, with the debug layer on (build profile not recorded): 0.2 µs p50, 0.8 µs p99, 75.1 µs maximum. This is the enqueue cost. The workload reports percentiles only when every sampled submission completes successfully. The G1 gate (50 µs p99) is defined on WARP. This hw run is recorded, not gated, as the G1 design's check R1 says. [Submit latency](probes/2026-11-28-hw-g1-submit_latency.json)

Copy bandwidth in GB/s, over five 256 MiB transfers per home and direction. Read is home to DEFAULT staging, and write is DEFAULT staging to home. The debug layer was off. [Home bandwidth](probes/2026-11-28-hw-g1-home_bandwidth.json)

| Home | Read median | Read min | Write median | Write min |
|---|---:|---:|---:|---:|
| Imported title allocation | 14.18 | 14.14 | 14.11 | 14.09 |
| CUSTOM WRITE_BACK L0 | 14.18 | 14.13 | 14.13 | 14.12 |
| DEFAULT (VRAM) | 121.38 | 120.85 | 121.12 | 120.65 |
| GPU_UPLOAD | 120.96 | 120.43 | 121.31 | 121.03 |

Since `c1a8598`, `g1_measure.rs` is unchanged, and `measure.rs` has only ownership and lint changes; the timed regions are the same. The window and submission code those routines call has changed since (`memory/window.rs`, `submit/`). So the window open time and the submit percentiles describe the `c1a8598` code, not current main. The bandwidth figures are copy-engine bound.

## Decision

1. **Window shape.** Use whole, committed, uniformly protected private allocations for shipping G1 windows. For the aligned layout, place the allocation itself at the 4 GiB boundary. This replaces ADR 0003's aligned-base follow-up, which would reserve 8 GiB and commit at an aligned offset inside it. That interior address is not an allocation base, and `OpenExistingHeapFromAddress` refuses such an address.
   - Keep the 4 GiB stride and the 4,294,901,760-byte cap from ADR 0003.
   - Keep the stride's last 64 KiB reserved, as an allocation of its own (`MEM_RESERVE`, `PAGE_NOACCESS`; `crates/emax-gpu/src/memory/stride.rs`).
   - Check commit headroom before allocating.
   - Open windows off the title's render thread.
   - ADR 0003's per-adapter startup check becomes the runtime's own: placing or opening an aligned window fails loudly, with a typed error and a report entry, never a silent fallback.
2. **Pinning.** Acquire the title range and its backing atomically against free, decommit, reprotect, remap and close. Hold the pin through the last GPU use and through heap teardown. A2's range registry supplies this contract.
3. **Measuring-only paths.** Keep the private-part and section-view paths behind the measuring policy. Keep ADR 0003's restriction on file-mapping heaps. Shipping a section-view path needs evidence for the exact open API, plus a demonstrated lifetime and commit behaviour. It also needs the precondition in `.claude/rules/gpu-d3d12.md`: the unmap moves to the last pin owner.
4. **Addressing.** This amends ADR 0003's rule (window = the address's high 32 bits, no bounds arithmetic). Use the exact window base for CPU-side range lookup and offsets. The high 32 bits can select a candidate window in the regular aligned layout. Title addresses below 4 GiB need a separately validated mapping. Track C owns the shader ABI that selects the window and subtracts its base. Support for 32-bit title memory stays open until that contract and its tests land.
5. **Placement.** Keep CPU-written and streamed title memory in place. The bandwidth gap supports measuring fence-ordered VRAM moves in G2. Choose placement from replay measurements of the real workload, including the cost of migration.

## Alternatives considered

- **An interior span of a larger reservation** (ADR 0003's follow-up): refused. An interior commit's address is not the allocation base, and `OpenExistingHeapFromAddress` refuses a non-base address with `E_INVALIDARG` (`non_base_hresult`, [address rules](probes/2026-11-28-hw-g1-from_address_rules.json)). `OpenExistingHeapFromAddress1` could open such a span, but A2's registry is designed around whole allocations.
- **Shipping windows over committed parts via `OpenExistingHeapFromAddress1`:** it works, but A2's registry is designed around whole allocations. Parts stay on the measuring path until a slice needs them.
- **Placing streamed memory in VRAM by default:** VRAM copies are about 8.5 times faster here, but the cost of migration is not measured yet. G2 decides that from replay.

## Consequences

- Positive:
  - G2's move threshold has a measured input on the AMD card.
  - The aligned-base follow-up is settled: the allocation is placed at the boundary, and the runtime fails loudly where it cannot be.
  - On hw, the enqueue p99 (0.8 µs) is far under the 50 µs that G1 gates on WARP.
- Negative:
  - Opening one aligned window took 1,334.7 ms end to end. Boot must open windows ahead of first use.
  - Imported memory copies at 14.18 GB/s, about an eighth of VRAM's speed.
  - An opened heap pins every page of its window, so a whole 4 GiB window is about 4 GB resident. The working set and locked pages it costs were not measured.
- Neutral:
  - One card, one driver and one preview OS build, as in ADR 0003.
  - The section-view measurement is still unrun.

## How to revisit

Repeat the non-destructive measurements on a new Windows build, driver or Agility pin before relying on these limits there. Stage the runtime with `cargo xtask probe` first. It builds the `emax-gpu` examples in release and copies the Agility runtime into a `D3D12\` folder next to them; `g1_measure` refuses to run without that folder beside its own executable. Then run `cargo run -p emax-gpu --release --example g1_measure -- --adapter hw <subcommand>`, one run per subcommand, for `from_address_rules`, `aligned_window`, `home_bandwidth` and `submit_latency`. Record the build profile beside the JSON. Re-run `submit_latency` on the final A2–G1 tree, since the submission code changed after these figures. `section_view` costs up to 512 MiB of commit until reboot and runs only with `--accept-commit-loss`. Revisit the shipping window policy when A2 can pin the intended ranges and track C has validated the shader ABI. If an accepted decision changes, write a superseding ADR.
