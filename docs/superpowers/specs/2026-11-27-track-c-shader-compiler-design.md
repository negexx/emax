# Track C — shader compiler v1 — design

**Status:** approved by the user 27/11/2026 · **Date:** 27/11/2026
**Roadmap:** phase 1, track C (`docs/superpowers/specs/2026-11-26-phase1-scope-and-slice-a1-design.md`); rules `.claude/rules/shader-compiler.md`; ADR 0002, ADR 0004.

## Intent

The title's menus draw with the title's own RDNA2 shaders. Track C turns those programs into DXIL that D3D12 runs, on AMD first, correct before fast, with every step checkable without game data. v1 is "enough of the ISA and of the stages that the menus need, proven by differential tests"; full coverage grows in later phases.

## Method (agreed with the user, 27/11/2026)

Part 1 is designed from the audit, the rules and ADR 0004 only, without reading VIctory's code. Part 2 maps VIctory's `victory-shader` component by component and decides, per component, **port**, **adapt** or **write fresh**. Performance rule for that decision: the bitcode writer is performance-neutral (it only encodes); structuring and clean-up passes decide GPU time; resource/descriptor lowering must follow emax's memory model (ADR 0003), not VIctory's.

## Part 1 — independent design

### Fixed by rules and ADRs (not reopened)

Generated decoder from AMD's machine-readable ISA XML → SSA (one value per machine result) → structuring (EXEC removed, lane masks become per-lane booleans) → clean-up passes → DXIL bitcode written directly; no DXC in the shipping path; an HLSL dispatcher (`switch (pc)`) path only as a test oracle; differential tests per instruction class; one whole-wave pass owns all wave-size assumptions and the `[WaveSize(64)]` flag; every required barrier emitted; group-shared memory above 32 KB split or refused loudly; Shader Model 6.6 floor, root signature 1.1, binding tier 3; DXIL kept lean with instruction counts tracked in tests; never snapshot game shaders.

### Components

| # | Component | Responsibility | Interface out |
|---|---|---|---|
| 1 | **ISA source** (`xtask fetch-isa`) | Fetch AMD's RDNA2 XML from GPUOpen pinned by version + SHA-256 into `target/sdks/`, like `fetch-sdks`. The XML is not committed. | `target/sdks/amd-isa-<ver>/…rdna2.xml` |
| 2 | **Decoder + encoder generator** (`xtask gen-isa`) | Reads the XML, writes `crates/emax-shader/src/generated/isa.rs`: encodings, opcodes, operand fields, a `decode(&[u32]) -> Instr` and an `encode(&Instr) -> Vec<u32>` (the encoder lets tests write programs without an external assembler). Header names the generator and XML version. | `Instr`, `Opcode`, `Operand` |
| 3 | **Program input** | A shader arrives as machine code plus an interface description (stage, user-SGPR layout, which SGPRs hold which descriptors, inputs/outputs). The interface comes from track B (D3D12.X pipeline creation); v1 defines the Rust struct and tests fill it by hand. | `ShaderInput { stage, code: &[u32], interface: Interface }` |
| 4 | **CFG builder** | Splits decoded code into basic blocks at branches and branch targets (`s_branch`, `s_cbranch_*`, `s_setpc`/`s_swappc` refused in v1, `s_endpgm`). | `Cfg` |
| 5 | **SSA construction** | Machine registers (SGPR, VGPR, VCC, SCC, EXEC, M0) become typed SSA values; scalar (uniform) vs per-lane is part of the type. | `ir::Function` |
| 6 | **Structuring** | Removes EXEC: lane masks become per-lane booleans, wave-wide mask tests become per-lane branches, guards only where a disabled lane can reach an instruction. Produces a reducible CFG; irreducible input is refused with a diagnostic in v1. | `ir::Function` (structured) |
| 7 | **Whole-wave pass** | Recognises DPP/permlane/readlane reductions and prefix sums and emits native wave ops; classifies the program's width dependence and sets the `[WaveSize(64)]` flag (ADR 0004). | flag + rewritten IR |
| 8 | **Resource lowering** | Buffer descriptors decoded in the shader from the title's own bytes (high bits → heap window, low bits → offset into its raw buffer); texture descriptors through the descriptor-hash slot table; waterfall loops → non-uniform heap indexing; descriptor addresses traced to root parameters. Follows ADR 0003's windows. | lowered IR |
| 9 | **Clean-up passes** | Dead-code elimination, copy propagation, constant folding, guard minimisation; instruction count per test program tracked. | optimised IR |
| 10 | **DXIL writer** | LLVM 3.7-style bitcode for DXIL + the container (DXIL part, signatures, PSV0, root signature where needed) + validation/signing. *Open: whether signing uses the `dxil.dll` validator at run time (it is not the compiler, but it ships with DXC) or a hash-bypass path; part 2 checks what VIctory does.* | DXIL container bytes |
| 11 | **Oracle + differential harness** (tests only) | Emits dispatcher-style HLSL for the same program, compiles it with the pinned DXC (`probe-shaders`-style feature gate), runs both on WARP (and AMD with `EMAX_TEST_ADAPTER=hw`), compares final registers and memory. | test verdicts |

C4 structuring uses an independent implementation. See proposed ADR 0007.

### Slices (each ends in tests on hosted CI unless marked)

- **C1 — decoder:** components 1–2. Validated by round-trip (`encode(decode(x)) == x`) and against LLVM's public AMDGPU MC test encodings for gfx10.3 (fetched pinned like the XML, not committed); decode coverage of a local corpus is a local-only report once the dump is available.
- **C2 — IR:** components 3–5 plus an IR printer; `insta` snapshots of hand-written programs built with the encoder.
- **C3 — straight-line compute to DXIL:** components 9 (minimal) and 10 for scalar/vector ALU and raw buffer load/store; first differential tests on WARP.
- **C4 — control flow:** component 6; branches, loops, EXEC manipulation; differential tests per control-flow shape.
- **C5 — memory and resources:** component 8 and LDS; needs ADR 0003's window layout as a contract.
- **C6 — cross-lane and wave64:** component 7; AMD-only tests for `[WaveSize(64)]` (WARP refuses it, ADR 0004).
- **C7 — graphics stages:** vertex/pixel exports, interpolation, the stages the menus use (exact set known after A5/B).

**Track C v1 is done when** every shader the title's menus use (counted locally from the dump) decodes, compiles, validates, and its instruction classes all have differential tests passing on WARP and AMD.

### Anti-goals

Silent miscompiles (an unsupported instruction or shape is a loud, typed error naming the instruction and PC); DXC at run time; any game shader, corpus or capture in the repo, snapshots or CI logs; wave-width assumptions outside component 7.

## Part 2 — comparison with VIctory

Source: `github.com/fxceless/victory-fork` (GPL-3.0-or-later), crate `crates/victory-shader`, pinned at commit **`4c60466140f4`** (26/11/2026). A component map was made by reading the crate (summary-level for its 547 KB `emit/lower.rs`, of which ~100 KB was read).

### What the comparison changed in part 1

- **Program input is a container, not raw code.** Console shaders arrive as DXBC with console parts: an `XDAT` index, zlib-compressed `XBCH` v3 blobs and an `FSSM` 0x101 stage table carrying stage, wave64, VGPR count, root layout, used resources and I/O. VIctory's `native.rs` parses these (layouts observed in shipped titles, unit-tested with synthetic blobs). Component 3 becomes "container parser + interface", and needs zlib inflate — supplied by `emax-formats` (the formats track), so `emax-shader` depends on `emax-formats` rather than adding a zlib crate.
- **Signing is settled:** shipping DXIL is unsigned with a self-computed container hash (the MD5 variant D3D12 checks); `dxil.dll` validates only in tests and an offline batch. No DXC or validator at run time.
- **VIctory's differential tests need the console SDK's compiler** (`VICTORY_CONSOLE_DXC`), which emax must never use or ship. emax's oracle stays the part-1 design: programs written with our generated encoder, run through the translator and through the dispatcher-HLSL oracle (pinned PC DXC, tests only).
- **VIctory's decoder is not generated from AMD's XML** (hand tables derived from Mesa's ACO opcode list, MIT, Valve notice). emax's rule stands: generate from the XML.

### Decision per component

| # | Component | Decision | VIctory source | Reason |
|---|---|---|---|---|
| 1 | ISA source | **write fresh** | — | VIctory has none. |
| 2 | Decoder + encoder | **write fresh**, adopt two ideas | `gfx10/mod.rs`, `sp3.rs` | Must be generated from AMD's XML (rule). Adopt VIctory's control-flow-following decode (skips inline data, follows far jumps) and port its SP3-syntax disassembler for readable diagnostics and snapshots. |
| 3 | Container parser + interface | **adapt** | `native.rs`, `dxbc.rs`, `dxil.rs` | Format knowledge we would otherwise re-derive from game files; independent of the memory model. Re-typed errors, inflate through `emax-formats`. |
| 4–5 | CFG + SSA | **port** | `ir.rs` | Low coupling (imports only its own crate), 7 tests, handles phis, irreducible-loop splitting and "reports what it cannot express". |
| 6 | Structuring | **port** | `structure.rs`, `emit/threading.rs` | The most performance-critical pass and VIctory's best-tested (15 tests: divergent if/loop, irreducible loops, wave64 pairs); bounded fixpoint. Rewriting it gains nothing. |
| 7 | Whole-wave pass | **adapt** | `emit/wave.rs`, `emit/halves.rs` | Keep the per-lane symbolic simulation of DPP/permlane/readlane sections and the reduction/prefix-sum lowering; restructure so one pass owns all width decisions and the `[WaveSize(64)]` flag (ADR 0004). VIctory's wave64-on-32-lane retry ladder is deferred to phase 6 (NVIDIA). Ballot is unmodelled in VIctory: add it. |
| 8 | Resource lowering | **write fresh**, reuse the tracing algorithm | `resource.rs`, `spill.rs`, `emit/sampler.rs` | VIctory's binding model (its root-parameter-to-user-SGPR layout, `rawBufferLoad` through root SRVs, its title-memory addressing) is its memory model, which ADR 0003 deliberately differs from. Reuse the data-flow tracing of descriptors back to root parameters and the waterfall proofs (with their ~40 tests as cases), and adapt `spill.rs` (user-data spill is the console ABI, not the memory model). |
| — | Instruction lowering | **adapt in pieces** | `emit/lower.rs` (547 KB) | Too large and monolithic to port whole, with `shortcut:` approximations and binding assumptions inside. Port per instruction class as each slice needs it, splitting into per-class modules, each with its differential tests. |
| 9 | Clean-up passes | **port** | `emit/bitcode/opt.rs`, `census.rs` | Exact passes (dead code, folding, reuse, facts, loads) with a 400-random-program interpreter fuzz against the unoptimised program. Default to VIctory's safe set; its fast-math and "wide" switches stay off (one blackened water). Selection by a named profile in `emax-core`, not an env switch. |
| 10 | DXIL writer | **port** | `emit/bitcode.rs`, `emit/container.rs` | Performance-neutral, the slowest part to write, already matching "no DXC". Replace its ~12 panics with typed errors; add `dxil.dll` validation of every test program from day one, because VIctory validated its PSV0/metadata against one title and driver set only. |
| 11 | Oracle + differential harness | **write fresh**, port the interpreter | `opt.rs` interpreter | VIctory's harness depends on the console SDK compiler (forbidden). |
| — | Ray tracing (`bvh.rs`, `emit/intersect.rs`) | **out of v1** | — | Phase 3. |
| — | Pipeline cache glue | **track D** | `victory-gpu/src/shader_cache.rs` | Easy to reimplement; not track C. |

### Porting rules

- Every ported or adapted file starts with: `// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), <original path> @ 4c60466140f4. Changes: <one line>.` Upstream VIctory is credited in `README.md`.
- Ported code meets emax's rules before it merges: typed errors (no `panic!`/`expect` outside tests), `#![deny(unsafe_op_in_unsafe_fn)]` with `// SAFETY:` comments, no `VICTORY_*`/`EMAX_*` env switches (named profiles instead), `windows` features per crate.
- Port the tests with the code; a ported component is done when its ported tests pass plus at least one emax differential test exercising it.
- Nothing from XCL (GPL-2.0-only), and none of VIctory's committed data files.

### Revised slices

- **C1 — decoder:** fetch + generate from AMD XML, encoder, control-flow-following decode, SP3 disassembler (ported). Round-trip and LLVM MC encoding tests.
- **C2 — container and IR:** container parser (adapted; needs `emax-formats` inflate, else C2 waits for formats slice F1), CFG + SSA (ported), IR printer, `insta` snapshots of encoder-built programs.
- **C3 — straight-line compute to DXIL:** DXIL writer (ported) + `dxil.dll` validation in tests, clean-up passes (ported) with the interpreter fuzz, scalar/vector ALU and raw buffer access lowered fresh-for-emax; oracle harness; first differential tests on WARP.
- **C4 — control flow:** structuring (ported); branch/loop/EXEC differential tests.
- **C5 — memory and resources:** resource lowering written for ADR 0003, tracing algorithm and test cases reused; LDS; spill (adapted).
- **C6 — cross-lane and wave64:** whole-wave pass (adapted) + ballot; AMD-only `[WaveSize(64)]` tests.
- **C7 — graphics stages:** vertex/pixel exports, interpolation, the stages the menus use.

## Decisions from the builder check (27/11/2026)

1. **Decoder API and IR — *my call*.** The generated decoder has its own API, with AMD's mnemonics as the opcode spelling (Mesa's lowercase names are the same tokens). Ported files are adapted to it directly, not put behind an adapter layer. The IR is **VIctory's**: untyped SSA, one value per register dword, irreducible loops split by block copying, because the ported structuring and clean-up passes are built on it. Part 1's "uniform vs per-lane in the type" becomes a uniformity *analysis* result, and part 1's "refuse irreducible input" is replaced by VIctory's splitting.
2. **DXC and `dxil.dll` in tests — *my call*, needs an ADR the user accepts.** A test-only crate `crates/emax-shader-tests` (`publish = false`, never a dependency of a shipping crate) owns the oracle and validation, behind a feature `shader-oracle`. It depends on `emax-shader` and `emax-gpu`; neither crate depends on the other today, so depending on both is acyclic (corrected during ADR 0005). C3's first task writes **ADR 0005** (the HLSL oracle and test-time validator, as ADR 0004 §5 requires) and changes `cargo xtask policy` to allow that crate and feature; the ADR needs the user's acceptance before the rest of C3 merges. Hosted CI runs `fetch-sdks` and the oracle tests.
3. **Binding in C3 — *my call*.** Buffers use ADR 0003's real scheme from the start (window = high 32 bits of the address, offset = low 32 bits, `ByteAddressBuffer` from the descriptor heap), so C5 extends rather than replaces it. User SGPRs arrive as root constants in C3; that part is explicitly temporary until track B defines the console root-signature mapping.
4. **Zlib for the container parser.** The container parser moves out of C2 into **C2b**, which follows the formats track's inflate slice. C2 is the IR built from encoder-written programs. (How inflate is provided is decided in the `emax-formats` design.)
5. **Oracle independence — *my call*.** The oracle's instruction semantics are a separate module written from AMD's ISA text; the lowering may not share code or tables with it. A core set of instructions also gets hand-computed expected values, and VIctory's VALU test cases with explicit expected values are reused as ground truth.
6. **AMD ISA XML licence — decided by the user (27/11/2026): commit the generated decoder.** None of AMD's pages states a licence for the XML spec files (the MIT licence found covers only the `isa_spec_manager` tool), no checksum is published, and the download URL is unversioned ("latest"). The user accepted that gray area: `crates/emax-shader/src/generated/isa.rs` is committed; the XML itself is not. The zip is pinned by our own SHA-256 in `xtask/sdk-pins.txt`; when AMD replaces it, the pin fails and is re-pinned deliberately. CI checks the committed file matches the generator's output for the pinned XML.
