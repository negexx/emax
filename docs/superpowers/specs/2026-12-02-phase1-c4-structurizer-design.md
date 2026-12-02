# Phase 1 C4 — toward the structurizer: generic uniform control flow

**Date** 2026-12-02
**Status** Proposed. Stage one is ready for OpenCode; ADR 0007 (written by stage one, task 2) needs the owner's acceptance before the branch merges.
**Baseline** `origin/main` at `eec32e9`.
**Supersedes in part** the loop refusal in `2026-11-29-phase1-c4-control-flow-design.md`.

## Intent

The C4 slices since then lower three exact shapes, each with its own hand-written proof: the uniform SCC diamond, one EXEC `if/else` and one counted uniform loop. Every new shape would need another proof. This slice starts the general pass. Stage one replaces the two uniform proofs with one generic lowering. It accepts any reducible CFG whose branches are all uniform, and every proof rule it adds has a test that fails if the rule is removed.

## Implementation source

Write the structurizer independently from the AMD RDNA2 ISA, DXIL constraints, emax’s IR and synthetic tests. ADR 0007 records that decision for this slice. Earlier compiler components still contain adapted code and tests.

## Goals (stage one)

1. Add one lowering, `lower/control_flow/uniform.rs`, for any reducible IR CFG whose conditional branches are `s_cbranch_scc0/1` on an `s_cmp_eq_u32` in the same block, with no EXEC/VCC/M0/trap-register access. It writes one DXIL block per IR block, one `i32` phi per live IR phi and one shared return.
2. Route every multi-block program that is not the EXEC form through it. Delete `lower/control_flow/counted.rs` and the uniform-diamond recognizer. The EXEC `if/else` keeps its hand proof until stage two.
3. Keep the existing C4 programs as differential cases on WARP, unchanged and green: `c4_uniform_diamond_*`, `c4_uniform_empty_arm_*`, `c4_counted_loop_*` and `c4_exec_diamond_*`. Add nested-loop differential cases for 1 and 8 invocations.
4. Give every proof rule a mutation-style negative control (table below). This also settles the open review finding against `counted.rs`: those rules either move into the generic proof with a reachable test, or disappear along with the shape-specific code.
5. Set `rust-version = "1.88"`. The workspace already uses let chains (for example in `counted.rs`'s tests), and they need 1.88.

## Non-goals (stage one)

Per-lane branches and EXEC regions (stage two), divergent loops (stage three), VCC branches, wave64 mask pairs and wave-wide observations (stage four / C6), new instructions or compare opcodes, C5's memory model, the container `HASH` follow-up, and AMD hardware runs.

## Approaches considered

| Approach | Decision |
|---|---|
| Write the full structurizer fresh in one slice (EXEC removal, divergent loops, irreducible input) | Rejected for stage one. Unsettled design, wave-width coupling (C6) and memory ordering (C5) are too much for one reliable implementation pass by a fast model. |
| Another hand-proved shape (nested loop) | Rejected. It adds a fourth bespoke proof, and the review already showed such proofs drift from their tests. |
| **Generic uniform CFG lowering, staged toward EXEC removal** | **Pick.** This is the back end every later stage targets: the structurizer's output is a reducible CFG with branch conditions, and this pass emits it. On uniform input it needs no mask algebra, so its proof is a short ordered rule list that can be tested rule by rule. It removes two bespoke proofs instead of adding one. |

## Contract

**Why uniform is enough here.** On this path every value is invocation-uniform. The only sources are constants, user-SGPR root constants and loads through uniform addresses. Nothing reads `v0`, a lane index, VCC or EXEC. Each DXIL invocation therefore takes the path the whole RDNA wave takes, so no separate uniformity proof is needed. Stage two, which admits per-lane values, has to add one.

**Proof rules, checked in this order before anything is emitted.** Each rule reports the error shown. An earlier rule never depends on a later one, so a fixture that breaks only rule *k* yields rule *k*'s exact error.

| # | Rule | Error |
|---|---|---|
| P1 | Every exit target is inside the function. | `Malformed` "a conditional branch target past the function" (at the branch) / "a branch target past the function" (at the block's last instruction, or the block's pc if it is empty) |
| P2 | `Exit::Indirect` is refused. A conditional branch's two ways differ. | `Unsupported` at the last instruction / `Malformed` "a conditional branch whose two ways are one block" |
| P3 | No exit targets block 0, because a DXIL entry block cannot be a loop header. | `Unsupported` at the jumping block's last instruction |
| P4 | Each block's `preds` equals, as a multiset, the blocks whose exits name it. | `Malformed { pc: block.pc, what: "predecessors that do not match the branches" }` |
| P5 | Every block is reachable from block 0. | `Malformed { pc: block.pc, what: "a block the entry does not reach" }` |
| P6 | No irreducible edge, checked with the IR's own dominator walk. | `Malformed { pc: target.pc, what: "an irreducible loop" }` |
| P7 | Each phi has exactly one argument per predecessor. | `Malformed { pc: block.pc, what: "a phi whose incoming values do not match its predecessors" }` |
| P8 | No instruction reads or writes `S(code >= 106)` (VCC, trap temporaries, M0, EXEC). | `Unsupported` at the instruction |
| P9 | Every implicit `exec_mask` value is the function's entry EXEC input. | `Unsupported` at the instruction |
| P10 | A conditional exit is `s_cbranch_scc0/1`. Its SCC read is defined in the same block, by an `s_cmp_eq_u32`. | `Unsupported` at the branch (other opcode, or SCC defined elsewhere) / at the producer (another opcode) |
| P11 | With more than one invocation (`threads != [1, 1, 1]`), no `global_load_dword`/`global_store_dword` sits in a block on a cycle. | `Unsupported` at the memory instruction |
| P12 | Every block reaches an `Exit::End` block. Controls: `p12_a_loop_with_no_end_is_refused` (no end at all) and `p12_a_spin_beside_an_end_is_refused` (a cycle beside an end). | `Unsupported` at the block's last instruction, or `Malformed` at its pc when it is empty |

The 1-D group guard in `try_build` is checked first.

**Emission.**
- Lay the blocks out in reverse postorder from block 0.
- Materialize root inputs in the entry (`dominate_inputs`, `local = false`).
- An IR phi is live if an instruction reads it, or if a live phi uses it as an argument. Each live IR phi gets one `i32` DXIL phi, created before any block is lowered. Dead phis are the masked-lane background and are skipped.
- Lower each block with `lower_checked`. Skip the terminator instruction. Lower the recognized compare with `lower_compare`.
- Before terminating a block, convert the argument of each successor phi for this edge to `i32` inside the block. Look the argument up by the position of this block in the successor's `preds`.
- Terminators:
  - `scc1`: `CondBr(cmp, taken, not_taken)`.
  - `scc0`: `CondBr(xor(cmp, true), taken, not_taken)`.
  - `Jump`: `Br`.
  - One `End` block is left open for `finish`. With several, each branches to one new shared block, which `finish` closes.
- A live phi argument with no lowered value is `Unsupported` at the predecessor's last instruction, or at the successor's first instruction if the predecessor is empty.

## Stages after this one

1. **Stage two: acyclic per-lane structuring.** EXEC becomes a per-lane `i1` SSA value. Mask writes (`v_cmpx`, `s_and_saveexec`, `s_andn2`, restores) are evaluated symbolically. `s_cbranch_execz/execnz` skips are projected onto per-lane branches, with joins emitted by this stage's back end. The EXEC `if/else` proof is retired onto it. `v0` becomes the group-local ID, which brings in per-lane values and a real uniformity rule.
2. **Stage three: divergent loops.** Back edges taken while any lane is active, exit masks, break/continue, and the RDNA loop idioms (`s_cbranch_execnz` back edges).
3. **Stage four, with C6:** VCC branches, wave64 `_b64` mask pairs, wave-wide observations, irreducible input after the IR's node splitting, multiple exits inside loops.
4. **With C5:** a memory-ordering contract for loops, and the cross-invocation RAW/WAW hazard noted below.

Stages two to four add new emax fixtures for divergent branches and loops, irreducible control flow and wave64 register pairs.

## Constraints

Inputs are synthetic and built with the encoder. The oracle shares no code with the lowering (ADR 0005). Errors are typed `ShaderError` with a dword PC, and nothing is emitted on refusal. No new dependency. Snapshots are never accepted by an agent. Files are limited to `crates/emax-shader`, `crates/emax-shader-tests`, the root `Cargo.toml`, these docs and `.claude/docs/decisions`.

## Acceptance (stage one)

- The full done gate is green, plus the `shader-oracle` nextest and clippy runs.
- `differential_c4` keeps its four existing tests unchanged and green, and adds `c4_nested_uniform_loops_match_hlsl` (1 and 8 invocations).
- Each of P1–P12 has a named negative control. The task report records, per rule, that disabling the rule makes its control fail.
- The generic path's optimized instruction counts for the uniform diamond and counted loop fixtures are no larger than the hand paths' counts, and are pinned in a test.
- `counted.rs` and the uniform-diamond recognizer are deleted. The C4 spec carries a pointer to this design. ADR 0007 is Proposed.

## Instruction counts

Measured at `c02752d`, before both hand paths were deleted: the hand-written uniform diamond emitted 15 optimized instructions and the hand-written counted loop 16. `uniform_instruction_counts_are_pinned` in `crates/emax-shader/src/lower/control_flow/uniform.rs` pins the generic path at the same 15 and 16.

## Open risk recorded for the owner

C3, the uniform diamond and now this path all assume that one wave's memory operations keep their order across DXIL invocations. A load of an address that another invocation stores to, or two differing stores to one address, can give a different result than on RDNA. P11 keeps loops from adding to this. The hazard itself predates this slice and belongs to C5.

- The generic uniform path accepts loops bounded only by a root constant, up to about 2^32 iterations. The deleted hand path bounded the same source loop with `& 63`. Running the source program's own bound is not a miscompile, but a very long dispatch is a TDR and a removed device. No code bound is added here; stage two or the owner decides between a release-build iteration guard and accepting source semantics.
