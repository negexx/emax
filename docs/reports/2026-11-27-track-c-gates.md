# Track C (shader compiler, slices C1-C3) — gate record

Branch `feat/track-c`, head after the merge with `main` (current merge-base with `origin/main`
`663be9d`; `c5143e5` and `9b7d33e` were the earlier review bases). This page is the
PR body's measured record: the decoder corpus, the IR snapshots, the C3 differential counts, the
command results and the deviations from ADR 0005. Snapshots are pending user acceptance, not
accepted here. The head measured below is the `fix: make the disassembly blob copy a sound API`
commit on top of `dbcccc1`, the last change before the PR: `disasm::blob_bytes` now takes the
borrowed `&IDxcBlob`, so no safe caller can hand it a raw pointer.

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

Differential tests on WARP, run under `--profile ci` (20 run: 19 pass; the one failure is
`every_hand_computed_program_disassembles_to_its_snapshot` recording its pending snapshots):

- `hand_computed_results_match_both_paths` — **34 hand-computed programs**, every expected value
  written from AMD's ISA text; the lowering and the independent HLSL oracle both must equal it.
- `every_subset_instruction_matches_the_oracle` — **28 per-instruction rows**, one per subset
  mnemonic, fixed-seed operands, output windows identical. The VALU integer, shift, multiply and
  conversion rows take their operands from `global_load_dword` reads of the input window; the
  SALU rows take theirs from the user SGPRs (root constants), so the clean-up folder cannot fold
  an integer, shift or multiply op and each one's DXIL and writer record is executed on WARP.
- `every_hand_computed_program_disassembles_to_its_snapshot` — **one DXIL disassembly per
  hand-computed program (34)**, `insta` snapshots pending below; the test asserts the case count
  so a dropped program cannot shrink the set silently. The set shows, on SSA values rather than
  constants: `and i32 %…, 31` followed by `shl`/`lshr` (the V and S shift forms), `mul` (`v`/`s`),
  `add`, `sub`, `and`, `or` and `xor` (VALU from raw-buffer loads, SALU from cbuffer loads), and
  `fptoui` for both conversions plus the saturation case.
- `the_oracle_shares_no_code_with_the_lowering` — structural independence check.
- Seven validator-backed containers: `lower_validate` (4 tests: empty program, root constants and a
  store, a load and a store, every ALU instruction) and `validate` (3 tests: a minimal compute
  module, shared-memory pointer operations, the container hash against the one `dxil.dll` signs)
  all pass the pinned `dxil.dll`. The hash test now also hands the validator a copy with our
  digest zeroed and asserts the recomputed digest still equals ours (a permanent negative
  control, so the comparison cannot pass vacuously). The two `harness_debug_layer` tests pass too,
  as do the crate self-test, the `IDXC` blob-GUID test, the five disassembly-redaction unit
  tests and `a_zero_length_blob_is_an_empty_copy` (now built from a real pinned `CreateBlob`).

The oracle's root-constant cbuffer is declared as `uint4` rows, not `uint dwords[]`: DXC lays a
scalar cbuffer array out at a 16-byte stride per element, so `root[1]` compiled to row 1, extract
0 — the fifth bound dword. It read the wrong dwords as soon as the SALU rows took their operands
from `s1..s7`; the runtime-operand change is what exposed it.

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

Measured on the `fix: make the disassembly blob copy a sound API` head (`dbcccc1` plus that
commit). The blob-copy change is test-only, so the table was re-measured and every row is
unchanged; the test-title row's skip count reads 723 here against 722 recorded at `dbcccc1`,
with the same 13 tests passing (no test-title file changed).

| Command | Result |
|---|---|
| `cargo check --workspace --all-targets` | `Finished` dev profile |
| `cargo nextest run --workspace` | 715 run: 709 passed, **6 failed**, 21 skipped — exactly the six pending snapshots below |
| `cargo test --doc --workspace` | `test result: ok` (all crates) |
| `cargo clippy --workspace --all-targets -- -D warnings` | `Finished` dev profile |
| `cargo fmt --all -- --check` | exit 0 |
| `cargo xtask policy` | `policy: 0 finding(s)` |
| `cargo nextest run -p emax-shader-tests --features shader-oracle --profile ci` | 20 run: 19 passed, **1 failed** (the pending disassembly snapshots, stopping at the first case, `v_mov_b32`), 0 skipped |
| `cargo clippy -p emax-shader-tests --all-targets --features shader-oracle -- -D warnings` | `Finished` dev profile |
| `cargo xtask gen-test-title` then `cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail` | 13 run: 13 passed, 723 skipped |

The disassembly snapshots are plain UTF-8: `disasm::disassemble` strips DXC's trailing NUL and
`disasm::redact` masks the `; shader hash:` value, so accepting them cannot make
`cargo xtask policy` report a NUL or a 32-hex run. Verified by temporarily copying one regenerated
`.snap.new` to its `.snap` name: `cargo xtask policy` returned `policy: 0 finding(s)`; the `.snap`
was then deleted and no `.snap` from this set remains.

## Pending snapshots — for the user's `cargo insta review`

40 in total, six from C2 and the earlier DXIL work plus 34 C3 disassemblies:

```
crates/emax-shader/src/dxil/snapshots/emax_shader__dxil__bitcode__tests__written_bytes_unchanged_64x64.snap.new
crates/emax-shader/src/dxil/snapshots/emax_shader__dxil__bitcode__tests__written_bytes_unchanged_128x256.snap.new
crates/emax-shader/src/isa/snapshots/emax_shader__isa__sp3__tests__disassembly_of_an_encoder_built_program_matches_snapshot.snap.new
crates/emax-shader/tests/snapshots/ir_snapshots__ir_of_straight_line_alu.snap.new
crates/emax-shader/tests/snapshots/ir_snapshots__ir_of_a_divergent_if.snap.new
crates/emax-shader/tests/snapshots/ir_snapshots__ir_of_a_loop.snap.new
```

Re-running the oracle after the blob-copy fix rewrote the first failing case's `.snap.new`
(`v_mov_b32`); all 40 files were SHA-256 compared before and after and are byte-identical.

The 34 C3 disassemblies all live under `crates/emax-shader-tests/tests/snapshots/` as
`differential_c3__dxil_disassembly_<program>.snap.new`, one per hand-computed program:

```
global_load_dword, global_store_dword_carries_the_window,
global_store_dword_negative_offset, global_store_dword_offset,
global_store_dword_sgpr_base, global_store_dword_sgpr_base_carries, s_add_u32, s_and_b32,
s_lshl_b32_masks_the_shift, s_lshr_b32, s_mov_b32, s_mul_i32, s_or_b32, s_sub_u32, s_xor_b32,
user_sgpr_is_a_root_constant, v_add_f32, v_add_nc_u32_wraps, v_and_b32, v_cvt_f32_u32,
v_cvt_u32_f32, v_cvt_u32_f32_saturates, v_fma_f32, v_fma_f32_exact_larger, v_lshlrev_b32,
v_lshlrev_b32_masks_the_shift, v_lshrrev_b32, v_mov_b32, v_mul_f32, v_mul_lo_u32, v_or_b32,
v_sub_f32, v_sub_nc_u32_wraps, v_xor_b32
```
