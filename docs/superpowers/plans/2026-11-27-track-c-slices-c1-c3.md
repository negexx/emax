# Track C, slices C1–C3 — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A generated RDNA2 decoder/encoder (C1), VIctory's SSA IR ported onto it (C2), and straight-line compute programs translated to validated DXIL that matches an independent oracle on WARP (C3).

**Architecture:** `xtask` fetches AMD's ISA XML (pinned) and generates `crates/emax-shader/src/generated/isa.rs` (committed). `emax-shader` gains decode, SP3 disassembly, IR, clean-up passes, a minimal lowering and the DXIL writer (the last three ported/adapted from VIctory @ `4c60466140f4`). A new test-only crate `emax-shader-tests` owns the HLSL oracle, `dxil.dll` validation and the WARP differential harness.

**Tech Stack:** Rust 1.85 (edition 2024), std-only `xtask`, `windows` 0.62, `insta`, `cargo-nextest`; pinned DXC (`dxcompiler.dll`, `dxil.dll`) in tests only.

**Spec:** `docs/superpowers/specs/2026-11-27-track-c-shader-compiler-design.md` (approved 27/11/2026). Read its "Decisions from the builder check" section first; it overrides part 1 where they differ.

## Global Constraints

- Every ported/adapted file starts with `// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), <original path> @ 4c60466140f4. Changes: <one line>.` Read VIctory files with `gh api -H "Accept: application/vnd.github.raw" "repos/fxceless/victory-fork/contents/<path>?ref=4c60466140f4"`; never vendor its data files; nothing from XCL.
- `emax-shader` returns a typed `ShaderError`; no `panic!`/`unwrap`/`expect` outside tests (ported code is converted). `#![deny(unsafe_op_in_unsafe_fn)]`, `// SAFETY:` on every `unsafe`.
- `xtask` stays std-only: no new dependencies anywhere in this plan.
- No `EMAX_*`/`VICTORY_*` env switches; clean-up pass selection is a named profile constant (`OptProfile::Safe` default), not an env var.
- No DXC or `dxil.dll` in `emax-shader` or any shipping crate. Only `crates/emax-shader-tests` may load them, behind feature `shader-oracle`.
- Never snapshot or commit game shaders; snapshots only of programs built with the generated encoder.
- Generated code lives in `crates/emax-shader/src/generated/` with a header naming the generator, the XML version label and the zip's SHA-256; never edit it by hand.
- Never accept `insta` snapshots in an agent session. Never run `cargo xtask probe` with `--stress` or file-mapping probes.
- Done gate per task: `cargo check --workspace --all-targets`, `cargo nextest run --workspace`, `cargo test --doc --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`, `cargo xtask policy`.

## Review Focus

1. **An encoding the decoder doesn't know** → `DecodeError::UnknownOpcode { pc, word }`, never a guess or a panic. (Task 3 `unknown_opcodes_are_a_typed_error_with_their_pc`.)
2. **Code that runs off the end** (no `s_endpgm`, truncated multi-dword instruction) → `DecodeError::Truncated { pc }`. (Task 3 `a_truncated_literal_is_an_error_not_an_overread`.)
3. **An instruction the C3 lowering doesn't support** → `ShaderError::Unsupported { pc, mnemonic }`, the program is refused, nothing emitted. (Task 9 `an_unsupported_instruction_refuses_the_program`.)
4. **The committed decoder drifts from the generator** → CI fails. (Task 2 `cargo xtask gen-isa --check`.)
5. **Oracle and lowering agree because they share a mistake** → they share no code; a core set has hand-computed expected values. (Task 10 `hand_computed_results_match_both_paths`.)

---

## C1 — decoder

### Task 1: Pin AMD's ISA XML and LLVM's AMDGPU MC test files

**Files:** Modify `xtask/src/sdks.rs`, `xtask/sdk-pins.txt`; Test: `xtask/src/sdks.rs` tests.

**Interfaces:**
- Produces: pins `amd-isa` (zip from `https://gpuopen.com/download/machine-readable-isa/latest/`, version label `2026-08`, our SHA-256, extract the RDNA2 XML member to `rdna2.xml`) and `llvm-mc-amdgpu` (the gfx10.x MC assembler tests at the latest `llvmorg-*` release tag, each to `mc/<file>.s`). After `cargo xtask fetch-sdks`: `target/sdks/amd-isa-2026-08/rdna2.xml`, `target/sdks/llvm-mc-amdgpu-<tag>/mc/*.s`.
- New extract-member token `@download` meaning "the downloaded file itself" (for raw single-file URLs), e.g. `@download=>mc/gfx10_asm_sop1.s`; one pin line per file where needed.
- [ ] **Step 1:** Failing tests `the_download_token_extracts_the_raw_file` (a `file:///` raw file pin with `@download=>x.txt` lands as `x.txt`) and `the_download_token_is_rejected_inside_paths` (`a/@download=>x` → parse error).
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement. Download the AMD zip once, list its members, record the RDNA2 XML member path and the SHA-256 in the pin; choose the LLVM tag, list `llvm/test/MC/AMDGPU/` and pin every `gfx10*` file containing `GFX10` encoding check lines (record the list in the commit message).
- [ ] **Step 4:** `cargo xtask fetch-sdks` succeeds twice (second run is a no-op); tests PASS.
- [ ] **Step 5:** Commit `feat: pin AMD's RDNA2 ISA XML and LLVM's AMDGPU MC tests`.

### Task 2: `xtask gen-isa` — generate the decoder/encoder tables

**Files:** Create `xtask/src/xml.rs` (minimal std-only reader: elements, attributes, text, entities `&lt;&gt;&amp;&quot;&apos;`; no DTD), `xtask/src/gen_isa.rs`, `crates/emax-shader/src/generated/isa.rs`, `crates/emax-shader/src/generated/mod.rs`; Modify `xtask/src/main.rs`, `.github/workflows/ci.yml` (step `cargo xtask gen-isa --check` after the cached `fetch-sdks`).

**Interfaces:**
- Produces in `isa.rs`: `pub enum Encoding { Sop1, Sop2, Sopk, Sopc, Sopp, Smem, Vop1, Vop2, Vop3, Vop3p, Vopc, Ds, Mubuf, Mtbuf, Mimg, Flat, Global, Scratch, Exp, Vintrp, Dpp16, Dpp8, Sdwa, … }` (exactly the RDNA2 encodings the XML defines); `pub enum Opcode` (one variant per RDNA2 instruction, AMD mnemonic in `UpperCamel`, `fn mnemonic(self) -> &'static str` in AMD's lowercase spelling); per-encoding field layouts as `const` tables; `pub(crate) fn lookup(encoding: Encoding, opcode_bits: u32) -> Option<Opcode>`.
- `cargo xtask gen-isa [--check]`: reads `target/sdks/amd-isa-2026-08/rdna2.xml`, writes the file (header: generator `xtask gen-isa`, XML label, zip SHA-256); `--check` exits 1 if the committed file differs.
- [ ] **Step 1:** Failing xtask tests: `the_xml_reader_handles_attributes_text_and_entities`, `generation_is_deterministic` (generate twice from a small fixture XML in `xtask/tests-data/isa-mini.xml`, byte-identical), `check_mode_fails_on_a_stale_file`.
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement; generate from the real XML; commit the output.
- [ ] **Step 4:** Tests PASS; `cargo xtask gen-isa --check` exits 0; done gate green.
- [ ] **Step 5:** Commit `feat: generate the RDNA2 decoder tables from AMD's ISA XML`.

### Task 3: Decode and encode API

**Files:** Create `crates/emax-shader/src/isa/mod.rs`, `crates/emax-shader/src/isa/decode.rs`, `crates/emax-shader/src/isa/encode.rs`, `crates/emax-shader/src/error.rs`; Test: `crates/emax-shader/tests/isa_llvm_mc.rs`.

**Interfaces:**
- Produces: `pub struct Instr { pub opcode: Opcode, pub encoding: Encoding, pub fields: Fields, pub len: u8 /* dwords incl. literal */ }`; `pub enum Operand { Sgpr(u8), Vgpr(u8), Vcc, Exec, Scc, M0, Inline(i32), InlineF32(f32), Literal(u32), … }` with `Fields` accessors per encoding; `pub fn decode_one(code: &[u32], pc: usize) -> Result<Instr, DecodeError>`; `pub fn decode_program(code: &[u32]) -> Result<Program, DecodeError>` following control flow from 0 (branches and their targets; inline data skipped), returning `Program { instrs: BTreeMap<usize /*dword pc*/, Instr> }`; `pub fn encode(instr: &Instr) -> Vec<u32>`.
- `pub enum DecodeError { UnknownOpcode { pc: usize, word: u32 }, Truncated { pc: usize }, BranchOutOfRange { pc: usize, target: i64 } }`; `pub enum ShaderError { Decode(DecodeError), Unsupported { pc: usize, mnemonic: &'static str }, … }`.
- [ ] **Step 1:** Failing tests: `every_xml_opcode_round_trips_through_encode_and_decode` (for each `Opcode`, build a canonical `Instr` with zero/first-legal fields, `decode_one(&encode(i), 0) == i`); `llvm_mc_encodings_decode_to_their_mnemonics` (parse each pinned `.s` line `<asm> // GFX10: encoding: [0x..,...]`, decode the bytes, assert `mnemonic()` equals the asm's first token; skipped with a printed note when the pin is absent; record pass count); `unknown_opcodes_are_a_typed_error_with_their_pc`; `a_truncated_literal_is_an_error_not_an_overread`; `decode_program_follows_branches_and_skips_inline_data` (encoder-built: `s_branch` over two data dwords → data not decoded).
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement (decode strategy after VIctory `gfx10/mod.rs`: control-flow following; written fresh against the generated tables). **Step 4:** PASS; the LLVM MC test passes on ≥ 99% of lines, and every failure is listed in the commit message. **Step 5:** Commit `feat: decode and encode RDNA2 instructions`.

### Task 4: SP3 disassembler (ported)

**Files:** Create `crates/emax-shader/src/isa/sp3.rs` (ported from `crates/victory-shader/src/gfx10/sp3.rs`).

**Interfaces:** Produces `pub fn disassemble(instr: &Instr) -> String` and `pub fn disassemble_program(p: &Program) -> String` (one line per instruction, `pc: mnemonic operands`).
- [ ] **Step 1:** Port VIctory's text-format tests, adapted to `Instr`; add `disassembly_of_an_encoder_built_program_matches_snapshot` (`insta::assert_snapshot!`).
- [ ] **Step 2:** Run → FAIL. **Step 3:** Port and adapt. **Step 4:** PASS (snapshot left pending). **Step 5:** Commit `feat: port VIctory's SP3 disassembler`.

## C2 — IR

### Task 5: SSA IR (ported), printer, uniformity analysis

**Files:** Create `crates/emax-shader/src/ir/mod.rs` (ported from `crates/victory-shader/src/ir.rs`), `crates/emax-shader/src/ir/print.rs`, `crates/emax-shader/src/ir/uniformity.rs`; Test: `crates/emax-shader/tests/ir_snapshots.rs`.

**Interfaces:**
- Consumes: `decode_program`, `Instr`, `Operand`.
- Produces: `pub fn build(program: &isa::Program, wave64: bool, vgprs: u16) -> Result<ir::Function, ShaderError>` (VIctory's untyped dword SSA: explicit phis, implicit SCC/M0/EXEC made explicit, irreducible loops split); `pub fn print(f: &ir::Function) -> String`; `pub fn uniformity(f: &ir::Function) -> Uniformity` with `fn is_uniform(&self, v: ValueId) -> bool` (scalar-register values and values computed only from uniform values are uniform).
- [ ] **Step 1:** Port VIctory's 7 `ir.rs` tests onto encoder-built programs; add snapshot tests `ir_of_straight_line_alu`, `ir_of_a_divergent_if`, `ir_of_a_loop` and unit tests `scalar_results_are_uniform`, `lane_ids_are_not_uniform`.
- [ ] **Step 2:** Run → FAIL. **Step 3:** Port/adapt. **Step 4:** PASS (snapshots pending). **Step 5:** Commit `feat: port VIctory's SSA IR onto the generated decoder`.

## C3 — straight-line compute to DXIL

### Task 6: ADR 0005, policy change, `emax-shader-tests` crate — **user acceptance gate**

**Files:** Create `.claude/docs/decisions/0005-shader-test-oracle.md`, `crates/emax-shader-tests/{Cargo.toml,src/lib.rs}`; Modify `xtask/src/policy.rs`, root `Cargo.toml` (member), `.github/workflows/ci.yml`.

**Interfaces:**
- ADR 0005 (status *Proposed*): the HLSL dispatcher oracle compiled with the pinned DXC and `dxil.dll` validation run only in `crates/emax-shader-tests` behind feature `shader-oracle`; the crate is `publish = false` and no workspace crate depends on it; hosted CI runs `fetch-sdks` then `cargo nextest run -p emax-shader-tests --features shader-oracle`.
- Policy: `shader-oracle` may appear only in `crates/emax-shader-tests/Cargo.toml`, never in its default features; no other crate may depend on `emax-shader-tests`.
- [ ] **Step 1:** Failing policy tests `shader_oracle_outside_its_crate_is_a_finding`, `depending_on_emax_shader_tests_is_a_finding`.
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement the policy, write the ADR, add the crate (empty lib, feature declared, deps `emax-shader`, `emax-gpu`, `windows` with the DXC namespace behind the feature).
- [ ] **Step 4:** PASS; done gate green. **Step 5:** Commit `docs: propose ADR 0005 for the shader test oracle`; **stop and ask the user to accept ADR 0005** before Tasks 7–10 merge.

### Task 7: DXIL bitcode writer and container (ported) with test-time validation

**Files:** Create `crates/emax-shader/src/dxil/{mod.rs,bitcode.rs,container.rs}` (ported from `emit/bitcode.rs`, `emit/container.rs`); `crates/emax-shader-tests/src/validate.rs`; Test: `crates/emax-shader-tests/tests/validate.rs`.

**Interfaces:**
- Produces: `pub struct Module` (VIctory's writer IR), `pub fn write_bitcode(m: &Module) -> Result<Vec<u8>, ShaderError>`, `pub fn container(bitcode: &[u8], meta: &ContainerMeta) -> Result<Vec<u8>, ShaderError>` (PSV0 v2, signatures, self-computed hash); test side `pub fn validate(container: &[u8]) -> Result<(), String>` loading `dxil.dll` from `target/sdks/dxc-<pin>/bin/x64` by full path (same pinned-load rules as `emax-gpu`'s `probe/dll.rs`).
- [ ] **Step 1:** Port VIctory's 5 bitcode tests and the MD5 test (replace `written_bytes_unchanged`'s FNV pin with an `insta` snapshot of the hex); add `a_minimal_compute_module_passes_the_validator` (feature `shader-oracle`).
- [ ] **Step 2:** Run → FAIL. **Step 3:** Port; convert every `panic!`/`expect`/`unreachable!` to `ShaderError::Internal { what }`. **Step 4:** PASS. **Step 5:** Commit `feat: port VIctory's DXIL bitcode writer and container`.

### Task 8: Clean-up passes (ported) with the interpreter fuzz

**Files:** Create `crates/emax-shader/src/dxil/opt.rs`, `crates/emax-shader/src/dxil/census.rs` (ported from `emit/bitcode/opt.rs`, `census.rs`).

**Interfaces:** Produces `pub enum OptProfile { None, Safe }` (`Safe` = VIctory's DEAD|FOLD|REUSE|FACTS|LOADS|FIRST; fast-math and wide are not offered) and `pub fn optimise(m: &mut Module, profile: OptProfile)`, `pub fn instruction_count(m: &Module) -> usize`.
- [ ] **Step 1:** Port VIctory's 12 tests, including the 400-random-program interpreter comparison.
- [ ] **Step 2:** Run → FAIL. **Step 3:** Port. **Step 4:** PASS. **Step 5:** Commit `feat: port VIctory's DXIL clean-up passes`.

### Task 9: Lowering of the C3 subset

**Files:** Create `crates/emax-shader/src/lower/{mod.rs,salu.rs,valu.rs,memory.rs}`; Test: unit tests in those files.

**Interfaces:**
- Consumes: `ir::Function`, `Module`, `container`.
- Produces: `pub fn translate_compute(code: &[u32], iface: &ComputeInterface) -> Result<Translated, ShaderError>` with `ComputeInterface { wave64: bool, vgprs: u16, user_sgprs: u8, threads: [u32; 3] }` and `Translated { dxil: Vec<u8>, instruction_count: usize }`.
- Binding (spec decision 3): user SGPRs `s0..s{n-1}` arrive as root constants (temporary until track B); a 64-bit global address splits into window = high 32 bits, offset = low 32 bits, read/written as `ByteAddressBuffer`/`RWByteAddressBuffer` from the descriptor heap at index = window (ADR 0003).
- Subset (exact): `s_mov_b32, s_add_u32, s_sub_u32, s_and_b32, s_or_b32, s_xor_b32, s_lshl_b32, s_lshr_b32, s_mul_i32, v_mov_b32, v_add_nc_u32, v_sub_nc_u32, v_and_b32, v_or_b32, v_xor_b32, v_lshlrev_b32, v_lshrrev_b32, v_mul_lo_u32, v_add_f32, v_sub_f32, v_mul_f32, v_fma_f32, v_cvt_f32_u32, v_cvt_u32_f32, global_load_dword, global_store_dword, s_waitcnt, s_endpgm`. Anything else → `ShaderError::Unsupported { pc, mnemonic }`.
- [ ] **Step 1:** Failing tests: `an_unsupported_instruction_refuses_the_program` (`v_sin_f32` → `Unsupported`), `each_subset_instruction_lowers_to_a_valid_module` (one encoder-built program per instruction; module builds, container writes), `global_addresses_split_into_window_and_offset`.
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement per-class modules; VIctory's `emit/lower.rs` may be consulted per instruction (credit header where code is adapted). **Step 4:** PASS. **Step 5:** Commit `feat: lower straight-line compute programs to DXIL`.

### Task 10: Independent oracle and WARP differential harness

**Files:** Create `crates/emax-shader-tests/src/oracle/{mod.rs,semantics.rs,hlsl.rs}`, `crates/emax-shader-tests/src/harness.rs`; Test: `crates/emax-shader-tests/tests/differential_c3.rs`.

**Interfaces:**
- `semantics.rs` is written from AMD's RDNA2 ISA text, per instruction of the C3 subset, and must not import anything from `emax-shader`'s lowering (only `isa` types). `hlsl.rs` emits a `switch (pc)` dispatcher program over basic blocks using `semantics.rs`; compiled with the pinned `dxcompiler.dll` (`cs_6_6`).
- `harness.rs`: `pub fn run_both(code: &[u32], iface: &ComputeInterface, input: &[u32]) -> (Vec<u32>, Vec<u32>)` — creates a WARP device (or hw with `EMAX_TEST_ADAPTER=hw`), uploads `input` to one window, dispatches the translated DXIL and the oracle, reads back both output windows.
- [ ] **Step 1:** Failing tests: `hand_computed_results_match_both_paths` (≥ 10 programs with expected outputs written by hand in the test, e.g. `v_fma_f32` on fixed lanes; both paths must equal the hand values), `every_subset_instruction_matches_the_oracle` (one program per subset instruction, randomised inputs with a fixed seed, outputs equal), `the_oracle_shares_no_code_with_the_lowering` (reads `oracle/semantics.rs` source and asserts it has no `use emax_shader::lower`).
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement. **Step 4:** PASS on WARP locally and in hosted CI; record pass counts. **Step 5:** Commit `test: differential tests for straight-line compute on WARP`.

---

## After the last task

Per-task review, then the whole-branch review. The PR records: LLVM MC pass rate, the instruction counts of the C3 test programs, the differential pass counts on WARP (and on AMD if run locally), pending snapshots for the user, and ADR 0005's acceptance.

## Follow-ups

- **C5: bound the heap window, or clamp it to a null descriptor.** `crates/emax-shader/src/lower/memory.rs`'s `heap_handle` takes the high 32 bits of a title global address as an `createHandleFromHeap` window index; the title controls it and it is unbounded (undefined behaviour in SM 6.6, device removal on AMD). At C5, bound it to the descriptor heap the host binds, or clamp an out-of-range window to a null descriptor in the shader, and add a WARP test that stores through window `0xFFFFFFFF` and asserts the device is not lost.
- **C4/C5: decide what the container's `HASH` part holds.** `crates/emax-shader/src/dxil/container.rs` writes a zero-filled 20-byte `HASH` part while the header digest in bytes 4..20 is real. DXC's own writer does the inverse: it fills the part with the bitcode MD5 plus flags and leaves the header digest to the validator, so every disassembly snapshot reads `; shader hash: 0000…`. Whether a driver keys its shader cache off the part is unverified. At C4/C5, either fill the part the way DXC does and re-pin the byte snapshots, or confirm VIctory's upstream behaviour and record the decision.
- **C5: the SADDR address pair's high half aliases VCC at `s105`.** `crates/emax-shader/src/lower/memory.rs` builds the high half of a GLOBAL address with an SGPR base from `base.wrapping_add(1)`, with no range or evenness check (the `v255` pair has a typed refusal; the SADDR form has no twin). A wrap to `s0` cannot happen: `crate::isa::scalar_operand` maps only `0..=105` to `Operand::Sgpr`, and `address()` refuses every other code, while the IR's two-dword scalar span refuses `s127` first. The reachable case is a base at `s105`: `base + 1` is code 106 (`VCC`), the IR lists `Reg::S(106)` in `reads` because `105 + 2 <= 128`, and the lowering therefore uses VCC silently as the window's high dword. **ADDRESSED** in `5afe9f7`: the same typed refusal as the v255 pair is in `lower/memory.rs` and `an_odd_sgpr_base_is_refused` covers a base at `s105`.
- **C4: `psv()` truncation and the phi `u64::MAX`.** `crates/emax-shader/src/dxil/container.rs`'s `psv()` narrows with `as u8`/`as u16` and `crates/emax-shader/src/dxil/bitcode.rs` writes `u64::MAX` for a phi edge from an unlaid-out block. Neither is reachable in C3; both must become typed errors when graphics stages and C4's control flow land.
- **C6 (NVIDIA): re-examine `v_fma_f32`'s fusion.** `v_fma_f32` lowers to DXIL FMad (`dx.op.tertiary`, opcode 46). RDNA2 drivers realise FMad as a fused `v_fma_f32`, but DXIL does not guarantee fusion, so another driver may round the product and the sum separately and a result whose partial product is not exactly representable can differ by an ULP from the console. Measure on the first NVIDIA target and decide whether a strict-fusion path is needed (see the module docs in `crates/emax-shader/src/lower/valu.rs`). **Also at C6: `fptoui`'s out-of-range behaviour is unspecified in DXIL** (NaN and values outside the destination range). RDNA2's `V_CVT_U32_F32` saturates and maps NaN to 0, and `v_cvt_u32_f32 saturates` pins that on WARP; do not "fix" the case to DXIL's unspecified result on NVIDIA — record what the driver does and decide whether the lowering needs an explicit clamp.
