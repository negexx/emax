# Phase 1 C4 stage two: per-lane structuring without loops

**Date** 2026-12-02
**Status** Approved in design discussion with the owner on 2026-12-02. ADR 0008, written in task 1, was accepted by the owner on 2026-12-03.
**Baseline** `origin/main` at `ddc7d8a` (C4 stage one merged in #27).
**Builds on** `2026-12-02-phase1-c4-structurizer-design.md` (stage one, rules P1–P12) and ADR 0007.

## Intent

Stage one compiles any reducible CFG whose branches are uniform. Real shaders branch per lane: lanes of one RDNA wave take different sides of an `if`, and the hardware runs both sides under a narrowed EXEC mask. Today only one hand-proved 5-block EXEC `if/else` compiles. Stage two adds one general proof and lowering for acyclic per-lane control flow; the canonical EXEC `if/else` keeps its hand lowering only while the generic path is larger (see "Instruction counts"). That is the next step toward compiling real compute shaders, which Phase 1's shader track needs.

## The idea

A DXIL invocation is one RDNA lane, so it only needs **its own bit** of every lane mask. Bitwise mask operations act lane by lane, so each becomes a boolean operation on that bit:

| RDNA | Per invocation |
|---|---|
| Entry EXEC | `true` (the invocation is live) |
| `v_cmp_<op>` writing VCC or an SGPR (pair) | `exec_bit ∧ cmp`. Inactive lanes write 0. The builder confirms this against the AMD RDNA2 ISA text for VOPC. |
| `v_cmpx_<op>` | EXEC := `exec_bit ∧ cmp`. The compare result is the same value. |
| `s_and/or/xor/andn2/orn2/not/mov_b32` and `_b64` on masks | the boolean op on bits. A mask-touching `_b32` form is valid only in wave32 and a mask-touching `_b64` form only in wave64, where it is the pair; a mismatch is marked invalid and Q4 refuses it. |
| `s_<op>_saveexec_b{32,64} sD, sS`, `<op>` ∈ `and, or, xor, andn1, andn2, orn1, orn2, nand, nor, xnor` | sD := old exec bit; EXEC := `<op>(sS_bit, old exec bit)` with the ISA's operand order. *(Builder-check call: every bitwise saveexec form is one boolean op, so all are accepted; `s_*_wrexec` forms are refused with a control.)* |
| constant `0` / all-ones | `false` / `true`. Any other constant is lane-indexed: the evaluator marks it invalid and Q4 refuses it. |
| `s_cbranch_execz` | branch taken iff `¬exec_bit`, under rule Q13 |
| `s_cbranch_execnz` | refused in stage two (Q3) |

Values a masked-off lane keeps become, for that invocation, the value the destination register held **just before the instruction**: its reaching definition. That is `Inst::preserved` when the IR records it, and otherwise the SSA value the instruction reads for that register (the IR leaves a destination that is also a source out of `preserved`, as in `v_add_u32 v1, v1, v2` or `v_fmac`). A destination with no reaching definition at all is refused. On a branch this is the CFG phi on the skip edge. Without a branch it is a `select`.

**Why execz needs a rule (builder-check call).** Hardware takes `s_cbranch_execz` only when the whole wave's EXEC is zero; otherwise an off lane walks the skipped region masked. Treating it as "this lane skips iff its bit is off" is sound only when nothing on the skipped region has an effect for an off lane before control reaches the target. Q13 states that condition. `s_cbranch_execnz` has the mirror problem (its fall-through runs only when every lane is off), and its acyclic uses are early-out shapes, so stage two refuses it; it returns with loops in stage three.

The width only matters to operations that look at the whole wave (`s_bcnt1`, `s_ff1`, `v_readfirstlane`, `v_readlane`, DPP, `ds_swizzle`, `s_cbranch_vccz/vccnz`, a mask used as data). Those stay refused. The width rule is strict: a mask-touching `_b64` bitwise or saveexec form is valid only in wave64, where it is the mask pair, and a mask-touching `_b32` form only in wave32; a mismatched width, such as `s_mov_b64 s8, vcc` in wave32, is marked invalid and Q4 refuses it. A `_b64` operation that touches no mask stays an ordinary scalar in wave32. So bitwise `_b64` mask pairs work exactly like `_b32` masks, and stage two handles wave32 and wave64 alike.

## Goals

1. **One proof and one lowering** for any acyclic per-lane control flow:
   - EXEC narrowing entered through `s_cbranch_execz` skips (including the early-out execz to an end-only block);
   - narrowed regions with no skip, which LLVM produces when it removes short skips;
   - nested `if`s;
   - `if` without `else`;
   - VCC or an SGPR as the mask source;
   - wave32 and wave64.
2. **Compares.** `v_cmp`/`v_cmpx` grow from `eq_u32` to `eq, ne, lt, le, gt, ge` × `u32, i32`, in both VOPC and VOP3 encodings, producing masks.
3. **`v0`** is the group-local invocation X (`dx.op.threadIdInGroup`, already used by the EXEC path) and the first per-lane value source.
4. **Retire the hand-written EXEC path where the generic path is no larger.** Measure both counts on the existing wave32 and wave64 EXEC `if/else` fixtures and delete `recognize_exec`, `build_exec` and their helpers if generic ≤ hand. The measurement is 25 vs 22 at both widths, so the canonical EXEC `if/else` keeps the hand path for now and closing the three-instruction gap is a follow-up (below). Both counts are recorded in this spec and pinned in a test.
5. **Keep everything green.** Every existing `c4_*` differential test stays unchanged and green, and stage one's uniform programs still take stage one's path with unchanged instruction counts.
6. **Negative controls.** Every new proof rule gets a named negative control, and at least one control per rule is exclusive to it: disabling the rule makes that control fail. A few `q<n>_` controls are also refused by another rule; the task report lists those overlaps instead of claiming every control isolates its rule. The recorded overlaps are `q4_unequal` by Q9; `q5_s_bcnt1` and `q5_a_mask_as_store_data` by Q2; `q2_vcc_as_data_is_unsupported` by Q5; `q9_an_exec` by Q4; `q7_a_data_write_to_exec_on_a_cycle_is_unsupported` by Q4; and `q8_salu_in_a_divergent_block_read_after_the_join` by Q13(a) when Q8 is disabled. Q8's exclusive control is `q8_scc_branch_in_a_divergent_block_is_unsupported`: its execz target is the join, so Q13 passes and only Q8 refuses the inner SCC branch.
7. **ADR 0008:** it narrows ADR 0007's stage four (below).

## Non-goals

- Divergent loops: a per-lane branch, or a mask write, in a block on a cycle (stage three).
- VCC or SGPR branches (`s_cbranch_vccz/vccnz`), whole-wave observations, wave-width classification, `[WaveSize(64)]` emission, irreducible input and multiple loop exits (stage four, with C6).
- Float compares (NaN ordering), C5's memory-ordering contract, vertex and pixel stages.
- New dependencies. AMD hardware runs.

## Anti-goals

- A per-lane value treated as uniform anywhere. That is a silent miscompile, and it fails the slice even if every test passes.
- Approximating a refused form instead of refusing it with a typed `ShaderError`.

## Approaches considered

| Approach | Decision |
|---|---|
| **Per-invocation branches on stage one's back end**: execz/execnz become `CondBr` on the invocation's bit, and joins use stage one's phi emission. Narrowed instructions without a skip are guarded: VALU with `select`, memory with a small `if` block. | **Picked by the owner.** This is the route ADR 0007 set. The DXIL is close to hand-written code, and it reuses a proved back end. |
| Full predication: never branch, run both arms, `select` every result | Rejected. Every arm always runs, the code is larger and slower, it fights the instruction-count gate, and it does not match ADR 0007. |
| More hand-written shapes (nested EXEC `if`, `s_and_saveexec` variants) | Rejected. Hand-written proofs drift from their tests; that is why stage one exists. |

Two scope choices were made by the owner in the discussion:

- **Skip-branch and skipless regions are both accepted.** Accepting only regions entered through skips would refuse much of real compiler output.
- **Wave64 bitwise mask pairs are handled now**, so one general path covers both widths; the hand EXEC path survives only for the canonical `if/else`, where it is three instructions smaller. The cost is ADR 0008.

## Contract

### Routing

`try_build` keeps the 1-D group guard first. A program that reads or writes no mask beyond the entry EXEC input, has no execz/execnz branch, **and does not read `v0`**, goes to stage one's `uniform::build`, unchanged. Every other multi-block program, and a single-block program with narrowed instructions, goes to the stage two proof. *(Builder-check call: stage one calls `dominate_inputs` with `local = false` and refuses `v0`, so a `v0` program without masks must route to stage two to compile.)* If that proof refuses, its typed error is returned. The single-block C3 path stays as it is for programs with no mask writes.

The canonical EXEC diamond stays routed to the hand path when both its recognizer and its emitter accept the shape. A shape the recognizer accepts but the hand emitter refuses is offered to the stage two proof. That fallback is defensive: no decodable shape is known to be recognizer-accepted, hand-emitter-refused and stage-two-lowered, so it is not a second general path. The IR-level `a_recognized_exec_shape_the_hand_emitter_refuses_routes_to_stage_two` test remains the routing pin.

### Terms

- **Mask value:** an SSA value, or for wave64 a pair of dword values, whose per-invocation meaning is one bit. It is built only from entry EXEC, compare results, `0`/all-ones constants and the bitwise operations in the table.
- **Guard of an instruction:** the bit of its `exec_mask` value.
- **Path condition of a DXIL block:** the condition true on every incoming path, i.e. the OR of the incoming edge conditions (equivalently, the intersection of the bit sets each path knows true). Entry is `true`; an ordinary edge and an execz taken edge carry the predecessor's condition; an execz not-taken edge carries the predecessor's condition AND the branch's exec bit. A join is that OR, never an AND of its incoming edges.
- **Divergent block:** a block that lies on a path from a per-lane branch (execz/execnz) to that branch's immediate post-dominator, excluding both ends.

### Mask evaluation

Masks are evaluated symbolically into a canonical boolean form over leaves, so that equality is decidable. The leaves are entry EXEC and each compare result, ordered by SSA id. The builder picks the canonical form; a reduced ordered BDD with a fixed node cap is recommended. Exceeding the cap is `Unsupported` at the instruction that crossed it.

**Wave64 pairs (corrected after the builder check).** The IR keeps a wave64 mask as two independent dword values, and a join gets one phi per dword, so "both dwords from the same instruction" cannot hold at a phi. Instead the evaluator gives each dword its own canonical expression, and a pair is a valid mask only where the low and high expressions are canonically equal: at every definition, and pairwise on every incoming edge of the two dword phis. Per invocation, a lane lives in one half, and a bitwise operation or compare writes the same per-lane predicate into both halves, so equal halves mean one bit. Unequal halves, a `_b32` operation on one half of a wave64 mask, and a mask-touching `_b64` operation in wave32 (where no pair exists) are marked invalid by the evaluator and refused by Q4.

**Who refuses (amended 2026-12-03).** `mask::evaluate` classifies; it does not refuse domain violations. It returns `Err` only for the node cap. A lane-indexed constant used as a mask, a `_b32` operation on one half of a wave64 mask, and unequal wave64 halves where a single bit is required are recorded in the `MaskMap` as invalid, with the instruction that produced them. Q4, at its place in the rule order, refuses at the first such instruction that is read as a mask. This keeps Q1–Q3 refusing first, and makes Q4 load-bearing: disabling Q4 makes its `q4_…` controls fail.

**Uniformity (amended 2026-12-03 after the branch review).** `ir/uniformity.rs` today reports every `S0..105` value as uniform, including saveexec destinations and VOP3 compare results written to SGPRs. Stage two fixes it: any SGPR value that the mask evaluator classifies as a mask, and any value computed from one, is per-lane. Stage one's results must not change for programs without masks (pinned by its existing tests).

The proof does **not** consult this analysis. Q5 and Q8 use the mask map's direct mask classification: Q5 refuses a mask value read by a non-mask consumer and the SCC of a mask operation; Q8 exempts only actual mask operations. The uniformity analysis remains the Task 3 contract — mask-derived SGPRs and SCC are per-lane — but it is a must-analysis that cannot bootstrap loop-carried scalars and would refuse valid uniform loops, such as a counted loop with a scalar induction variable. The direct mask map is sound and is what the proof uses.

**`ir::without_skips`** is left alone: stage two neither calls nor changes it, since any change would touch `ir/mod.rs`.

### Proof rules

Stage two's proof runs these rules in this order before anything is emitted. Stage one's P1–P7 and P12 apply unchanged, by calling the same checks. P8–P11 are replaced or extended as shown. Each rule's error is `Unsupported` at the named instruction unless stated otherwise. Each rule gets a named negative control `q<n>_…`.

| # | Rule |
|---|---|
| Q1 | P1–P7 hold (shared code with stage one). |
| Q2 | Registers: no read or write of `S(code >= 106)`, except VCC (106/107) and EXEC (126/127) used as masks. M0, trap temporaries and other system registers stay refused. |
| Q3 | Every conditional exit is `s_cbranch_scc0/1` per P10, or `s_cbranch_execz`. `s_cbranch_execnz`, `s_cbranch_vccz/vccnz`, `s_*_wrexec` and anything else is refused at the instruction. |
| Q4 | Mask domain: every value read as a mask (`exec_mask`, a `v_cmpx`/`saveexec`/bitwise-mask source, the EXEC an execz/execnz reads) evaluates to a mask value. Refused at the first instruction that breaks it, including non-`0`/all-ones constants and split wave64 pairs. |
| Q5 | No whole-wave observation: a mask value read by anything other than a mask operation or an `exec_mask` is refused at that reader. That covers VALU or SALU arithmetic, `s_cmp`, `s_bcnt1`, `s_ff1`, a memory address or store data, and `v_readlane`/`v_readfirstlane`/DPP/`ds_swizzle`. It also covers the **SCC written by a mask operation or saveexec** (`writes_scc`), which is a whole-wave "any lane set" test: any reader of that SCC (`s_cbranch_scc*`, `s_cselect`, `s_cmov`, `s_addc`, `s_subb`, …) is refused. |
| Q6 | Compares: only `v_cmp`/`v_cmpx` with `eq, ne, lt, le, gt, ge` on `u32` or `i32`, in VOPC or VOP3 form. Other compares are refused. |
| Q7 | Acyclic divergence: no execz/execnz branch, and no mask write other than the entry, in a block on a cycle. Stage one's uniform loops are still accepted where their blocks carry no mask activity. |
| Q8 | Scalars in divergent blocks: no SALU or SMEM instruction whose written values are read outside the divergent region, and no `s_cbranch_scc*` inside a divergent block. Mask operations are exempt. Hardware runs scalar work whenever any lane is active, which one invocation cannot know. The Q13 region-local SALU exception does not widen this: a scalar value read outside the divergent set is still refused, and Q8's SCC-branch control remains Q8-exclusive. |
| Q9 | Mask joins: at a join, every phi over a mask value that is read in any way — through `reads`, `exec_mask` or `preserved` — has canonically equal incoming expressions. The expected case is the standard EXEC restore: absorption makes `(e ∧ c) ∨ e = e`. Anything else is refused at the join's first reader. (Stage one's `live_phis` counts only `reads`, by design; stage two uses its own liveness, below.) |
| Q10 | Memory under a guard: a `global_load_dword`/`global_store_dword` whose guard is not implied by its block's path condition, or that sits in a divergent block, must have a lane-private static address range. Generalize the existing EXEC path's `prove_memory` (base + `v0`-indexed, bounded by the group). The implication runs per invocation: the entry EXEC bit is true for a live invocation, so the entry EXEC leaf is cofactored to true - an instruction whose path condition is the entry's and whose guard is the entry EXEC is unconditional, while a narrowed guard is still checked. The memory instruction's execution condition (block path condition AND EXEC guard) must also imply every address producer's block condition and guard: otherwise a storing lane reads the producer's preserved value, not its arithmetic result, and the proved range is wrong. Shared addresses are refused until C5. |
| Q11 | P11 holds: with more than one invocation, no memory instruction in a block on a cycle. |
| Q12 | P12 holds: every block reaches an end. |
| Q13 | Execz skips: for each `s_cbranch_execz` in block B with taken target T, (a) T is B's immediate post-dominator, and (b) every instruction on every path from B's not-taken successor to T has a guard that implies B's exec bit and writes no EXEC bit that is not implied by it (EXEC is not widened before T). The restore that widens EXEC must be in T or after it. An early-out execz to an end-only block satisfies this when that block is the post-dominator. Refused at the branch. A non-mask SALU in the skipped region is exempt from the guard implication only when it is an ordinary C3 scalar ALU op with no side effect (no memory, message, trap or `s_setreg`) and no mask-register write; none of its SGPR or SCC writes is read outside the region (a join phi counts as outside, and as live at the target); and every reader inside the region is itself accepted by Q13. A higher-level SALU reader is checked recursively; an EXEC-writing reader must pass the widening test. This is the region-local SALU case; ordinary scalar work and every EXEC write are still checked. |

### Emission

- **Layout.** Stage one's back end does the layout: reverse postorder, phis, shared return. Root inputs and `v0` are materialized in the entry (`dominate_inputs` with `local = true` where `v0` is read). A VGPR live-in that only a masked-lane `preserved` read requests has no value at shader start; it is materialized as `undef` in the entry, on both per-lane paths (stage two and the hand EXEC diamond). The hand path's 22-instruction count is unchanged; `a_preserved_only_vgpr_live_in_is_undef_on_the_hand_path` pins it.
- **Liveness (corrected after the builder check).** Stage two computes its own phi liveness, in which a phi is live when read through `reads`, `exec_mask` (as a mask) or `preserved` / the reaching definition (as a `select` else-value or a skip-edge phi). Mask phis become `i1` phis; data phis stay `i32`. Stage one's `live_phis`, and its pinned test `a_phi_read_only_as_a_preserved_value_is_not_materialized`, are untouched.
- **Branches.** An execz exit becomes `CondBr(¬bit, taken, not_taken)`. (`s_cbranch_execnz` is refused by Q3, so it never reaches emission.) Taking the not-taken edge of an execz adds the bit to the target's path condition.
- **Mask operations** lower to `i1` operations. Masks are never materialized as integers.
- **Guarded VALU.** A VALU instruction whose guard is implied by the path condition lowers as stage one does. The implication runs per invocation: the entry EXEC leaf is cofactored to true, because the entry EXEC bit is always true for a live invocation, so an entry-EXEC guard on the entry path is implied; a narrowed guard is still checked. Otherwise the instruction is computed unconditionally, and each written dword becomes `select(guard, new, old)`, where `old` is the reaching definition defined under "The idea". It is never treated as undefined.
- **Guarded memory.** A memory instruction whose guard is not implied (under the same entry-EXEC cofactor; a narrowed guard is still checked) splits the DXIL block into `if (guard) { op }` plus a join, with a phi for a load's result against its preserved value.
- **Compares** lower to `icmp` with the matching signed or unsigned predicate, and are ANDed with the current guard.

The proof and emitter are atomic: Q1–Q13 run before anything is emitted, but the emitter can still return a typed `ShaderError` before `finish` for a VALU modifier the unmodified lowering would drop, a guarded destination with no reaching definition (the `select`/join-phi site), and an opcode outside the C3 subset. "A destination with no reaching definition at all is refused" names the emitter, not a proof rule.

### Instruction counts

Task order measures the hand path's optimized instruction count for the existing wave32 and wave64 EXEC `if/else` fixtures before any routing changes, and writes it here. The generic path is then measured on the same fixtures, and both pairs are pinned in `stage_two_instruction_counts_are_pinned`.

**If the generic path is larger (owner decision, 2026-12-02: pick the best-performing outcome).** The owner pre-approves changes to `crates/emax-shader/src/dxil/opt.rs` only, limited to passes that shrink the generic path's output: folding empty or pass-through blocks, merging a block into its single predecessor, removing trivial phis (all incoming equal) and folding a `CondBr` on a constant. Each pass gets its own unit test, must keep every existing `c4_*` count no larger and every `dxil.dll` validation green, and is pinned by the count test. If the generic path is still larger after that, `recognize_exec`/`build_exec` stay, routed only for the exact shape where they are smaller, and the gap is recorded here as a follow-up. The slice never ships the larger code for a shape. Other files under `dxil/**` still need approval.

| Fixture | Hand path | Generic |
|---|---|---|
| EXEC `if/else`, wave32 | 22 | 25 |
| EXEC `if/else`, wave64 | 22 | 25 |

The generic path is three instructions larger at both widths: it emits the negated execz condition and the transition select/xor, and none of the four pre-approved passes removes them. `recognize_exec`/`build_exec` therefore stay, routed only for this shape, and a `try_build` test pins the routed count at 22 for both widths so a regression to the generic 25 fails. Closing the gap is a follow-up.

While the hand path stays, its mask vocabulary and its separate hand `prove_memory` are duplicated in stage two's mask evaluator and `guarded_memory`; a future mask-opcode or address-shape fix must update both paths until the hand path retires. Inside stage two the vocabulary is now shared in `lanes/common.rs`: `is_compare`, `is_saveexec`, `is_bitwise`, `source_operands`, `constant_bits`, `is_mask_register`, `is_mask_code` and `operand_register` have one definition used by `mask.rs`, `prove.rs` and `build.rs`. The mask-touch predicates (`touches_mask` and the two `is_mask_operation` forms) and the hand/stage-two memory proofs remain separate recorded follow-ups. The compare encoding and modifier check is shared: `control_flow::plain_compare` serves the hand recognizer and emitter, stage two's Q6 and stage two's mask emitter, so an encoding or a modifier has one refusal site. The hand path's lane VGPR plus integer constant operand shape stays separate, in `compare_operands`, because it is the hand projection's requirement and not stage two's: Q6 and the stage two emitter lower VGPR, SGPR and constant sources alike.

## Tests

All inputs are synthetic programs built with the encoder in the test. The oracle shares no code with the lowering (ADR 0005).

- **Unit tests** in `control_flow` for:
  - the mask evaluator (each operation, the absorption case, the node cap, split pairs);
  - each rule's negative control;
  - routing: uniform programs still take stage one's path;
  - the hand path's preserved-only VGPR `undef`.
- **`lower_validate`** against the pinned `dxil.dll`:
  - skipped `if/else`, skipless `if` and nested `if`s, in wave32 and wave64;
  - a VCC-sourced `s_and_saveexec`;
  - the LLVM if/else idiom (`s_and_saveexec`, `s_xor` of EXEC for the else, `s_or` restore);
  - an early-out execz to an end-only block;
  - a guarded `v_add_u32 v1, v1, v2` (destination is also a source);
  - a signed `lt_i32`;
  - a guarded load and store.

  Each out-of-scope form is refused with no module: a mask in a cycle, `vccz`, `execnz`, a `*_wrexec`, `s_bcnt1` of EXEC, `s_cselect` on the SCC of a saveexec, EXEC widened before an execz target, unequal wave64 halves, a shared store address.
- **`differential_c4`** against the HLSL oracle on WARP, at 1, 8 and 64 invocations, each fixture in wave32 and wave64:
  - divergent `if/else` on `v0`;
  - a `v0`-indexed program with no masks (routing);
  - a guarded read-modify-write VALU (`v_add_u32 v1, v1, v2`);
  - nested `if`s;
  - skipless `if`;
  - a VCC-sourced mask;
  - a signed compare with negative inputs;
  - a uniform SCC diamond mixed with a per-lane `if`;
  - lane-private stores in both arms;
  - a region-local SALU `if` body.

  The existing `c4_*` tests stay unchanged.
- **IR `insta` snapshots** change only where intended. Agents never accept snapshots.

## ADR 0008 (written in task 1, Accepted 2026-12-03)

ADR 0008 narrows ADR 0007's stage list:
- **Stage two:** takes bitwise wave64 `_b64` mask pairs and VCC/SGPR compare results as mask sources.
- **Canonical EXEC `if/else`:** keeps the hand-written path at both widths while it is three instructions smaller (22 vs 25: the execz negation plus the transition select/xor); closing the gap is a follow-up.
- **Stage four, with C6:** keeps VCC branches, whole-wave observations, width classification and `[WaveSize(64)]`, irreducible input, and multiple exits inside loops.

The reason: per invocation, a bitwise mask operation is width-independent, so width only matters to whole-wave observations, which stay refused. The hand path stays because no pre-approved pass closes its three-instruction gap; that is a recorded follow-up, not a second general path. ADR 0007 is not edited.

## Constraints

- Errors are typed `ShaderError` with a dword PC, and nothing is emitted on refusal.
- No new dependency. No `EMAX_*` switch.
- Files are limited to:
  - `crates/emax-shader/src/lower/**`
  - `crates/emax-shader/src/ir/uniformity.rs`
  - `crates/emax-shader/tests/**`
  - `crates/emax-shader-tests/**`
  - this spec, its plan and `.claude/docs/decisions/0008-*`
  - `crates/emax-shader/src/dxil/opt.rs`, only for the size passes pre-approved under "Instruction counts"
- Changes to `crates/emax-shader/src/ir/mod.rs` or any other file under `crates/emax-shader/src/dxil/**` need the owner's approval first.
- It runs alongside the boot census (`emax-launcher`, `emax-core`, `xtask`) and the frame-log slice (`emax-diag`, `emax-gpu`), and touches none of their files.

## Acceptance

- The done gate is green, plus the `shader-oracle` nextest and clippy runs.
- Every Q rule has a named negative control, and at least one control per rule is exclusive to it, so disabling the rule makes that control fail. Q8's is `q8_scc_branch_in_a_divergent_block_is_unsupported`; the `q8_salu_…` control is also refused by Q13(a) when Q8 is disabled. The task report lists the controls an earlier rule also refuses.
- The new differential and validator cases pass, and every existing `c4_*` case is unchanged and green.
- The hand-path and generic instruction counts are recorded above and pinned. Generic is larger at both widths (25 vs 22), so `recognize_exec` and `build_exec` stay routed only for the canonical EXEC `if/else`, and the three-instruction gap is recorded as a follow-up.
- ADR 0008 is Accepted (owner, 2026-12-03).

## Left to the builder

- The canonical mask form and its node cap.
- Exact helper boundaries between `uniform.rs` and a new `control_flow/lanes.rs`, or similar.
- How `preserved` reads map to `select` operands in code.
- Test names other than the rule controls.

## Open risks

- **The C5 memory-ordering hazard is unchanged.** Q10 adds no new shared-address cases.
- **VOPC inactive-lane semantics.** The "inactive lanes write 0" reading of RDNA2 VOPC must be confirmed against AMD's ISA document. If it is wrong, the compare row of the mask table changes.
- **All-ones EXEC and partial waves.** An all-ones EXEC is treated as true. In a partial wave (for example, a group of 8 in wave32), hardware also runs phantom lanes 8..31 under `s_mov exec, -1`; DXIL has no such invocations. Real titles should not depend on this.
- **Runaway uniform loops** (from stage one) remain the owner's open decision.
