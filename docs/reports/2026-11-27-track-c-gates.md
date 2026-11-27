# Track C (shader compiler, slices C1-C3) — gate record

Branch `feat/track-c`, head after the merge with `main` (current merge-base with `origin/main`
`c5143e5`; `9b7d33e` was the earlier review base). This page is the
PR body's measured record: the decoder corpus, the IR snapshots, the C3 differential counts, the
command results and the deviations from ADR 0005. Snapshots are pending user acceptance, not
accepted here.

## C1 — decoder against LLVM's MC encodings

- Pinned corpus: 16 `llvm/test/MC/AMDGPU/gfx10*` files, LLVM tag `llvmorg-23.1.6`
  (Apache-2.0 WITH LLVM-exception), 26,238 `GFX10:` encoding check lines.
- Pinned ISA source: AMD machine-readable ISA XML, label `2026-08`, pinned by SHA-256 in
  `xtask/sdk-pins.txt` (the generated decoder's header carries the digest);
  `amdgpu_isa_rdna2.xml` → `rdna2.xml`.
- **25,541 of 25,541 lines that name an RDNA2 instruction decoded to their mnemonic (100%)**;
  0 failures.
- 697 lines naming 93 gfx10-only mnemonics the RDNA2 XML does not define are excluded, verified
  absent in `rdna2.xml`, and printed by the test as `LLVM MC ABSENT LINE <file>:<line>
  <mnemonic>`. By file: `gfx10-constant-bus.s` 1, `gfx10_asm_dpp16.s` 2, `gfx10_asm_dpp8.s` 2,
  `gfx10_asm_ds.s` 186, `gfx10_asm_smem.s` 263, `gfx10_asm_sop.s` 1, `gfx10_asm_vop2.s` 128,
  `gfx10_asm_vop3.s` 114. Raw coverage including them is 25,541/26,238 = 97.35%; the gap is the
  corpus/ISA mismatch, not a decode failure.
- `cargo xtask gen-isa --check` exit 0: the committed generated decoder matches the pinned XML.

## C2 — IR snapshots

Three `insta` snapshots, left pending for the user:

```
crates/emax-shader/tests/snapshots/ir_snapshots__ir_of_straight_line_alu.snap.new
crates/emax-shader/tests/snapshots/ir_snapshots__ir_of_a_divergent_if.snap.new
crates/emax-shader/tests/snapshots/ir_snapshots__ir_of_a_loop.snap.new
```

## C3 — straight-line compute to validated DXIL

Differential tests on WARP, run under `--profile ci` (10/10 pass: the three differential tests,
the four lowering-plus-validator tests, the two validator module tests and the crate self-test):

- `hand_computed_results_match_both_paths` — **32 hand-computed programs**, every expected value
  written from AMD's ISA text; the lowering and the independent HLSL oracle both must equal it.
- `every_subset_instruction_matches_the_oracle` — **28 per-instruction rows**, one per subset
  mnemonic, fixed-seed operands, output windows identical.
- `the_oracle_shares_no_code_with_the_lowering` — structural independence check.
- Six validator-backed containers: `lower_validate` (4 tests: empty program, root constants and a
  store, a load and a store, every ALU instruction) and `validate` (2 tests: a minimal compute
  module, shared-memory pointer operations) all pass the pinned `dxil.dll`.

Instruction counts of the C3 test programs, pinned by
`crates/emax-shader/src/lower/mod.rs::c3_program_instruction_counts_are_pinned`:

| Program | `Translated.instruction_count` |
|---|---|
| straight-line ALU result stored to memory | 5 |
| global load then store | 5 |
| two stores | 4 |
| `s_endpgm` only | 0 (there is nothing but the terminator; no ALU is emitted) |

## ADR 0005 — accepted test-only oracle

Accepted 2026-11-27. The accepted boundary: one test-only crate `crates/emax-shader-tests`,
`publish = false`, no shipping crate depends on it, the oracle and validator are behind the
`shader-oracle` feature (off by default), and `cargo xtask policy` enforces all three. Hosted CI
runs the oracle after `cargo xtask fetch-sdks`.

## Deviations recorded

1. **ADR 0005 §3's VIctory VALU ground-truth set was not reused.** The oracle's semantics are
   written from AMD's RDNA2 ISA text and the hand values are ISA-derived; no VIctory test case
   was used as ground truth, so no credit comment is owed. The controller has ruled this is a
   scope choice, not a breach of the conditional credit instruction; it is recorded here for the
   user's final review (a credited subset would need the VIctory file and commit
   `4c60466140f4`, with hand-derived or hardware-measured values only).
2. **`crates/emax-shader-tests` also depends on the optional workspace crate `emax-core`**
   (behind `shader-oracle`, for the registered `TestAdapter` switch that `emax_gpu::create_device`
   takes), beyond the two dependencies ADR 0005 names (`emax-shader`, `emax-gpu`). No shipping
   dependency and no change to the DXC boundary; policy still finds no shipping crate depending
   on `emax-shader-tests`.

## Done gate at this head

| Command | Result |
|---|---|
| `cargo check --workspace --all-targets` | `Finished` dev profile in 0.72s |
| `cargo nextest run --workspace` | 670 run: 664 passed, **6 failed**, 21 skipped — exactly the six pending snapshots below |
| `cargo test --doc --workspace` | `test result: ok` (all crates) |
| `cargo clippy --workspace --all-targets -- -D warnings` | `Finished` dev profile in 1.37s |
| `cargo fmt --all -- --check` | exit 0 |
| `cargo xtask policy` | `policy: 0 finding(s)` |
| `cargo nextest run -p emax-shader-tests --features shader-oracle --profile ci` | 10 run: 10 passed, 0 skipped |
| `cargo clippy -p emax-shader-tests --all-targets --features shader-oracle -- -D warnings` | `Finished` dev profile in 0.47s |
| `cargo xtask gen-test-title` then `cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail` | 13 run: 13 passed, 678 skipped |

## Pending snapshots — for the user's `cargo insta review`

```
crates/emax-shader/src/dxil/snapshots/emax_shader__dxil__bitcode__tests__written_bytes_unchanged_64x64.snap.new
crates/emax-shader/src/dxil/snapshots/emax_shader__dxil__bitcode__tests__written_bytes_unchanged_128x256.snap.new
crates/emax-shader/src/isa/snapshots/emax_shader__isa__sp3__tests__disassembly_of_an_encoder_built_program_matches_snapshot.snap.new
crates/emax-shader/tests/snapshots/ir_snapshots__ir_of_straight_line_alu.snap.new
crates/emax-shader/tests/snapshots/ir_snapshots__ir_of_a_divergent_if.snap.new
crates/emax-shader/tests/snapshots/ir_snapshots__ir_of_a_loop.snap.new
```
