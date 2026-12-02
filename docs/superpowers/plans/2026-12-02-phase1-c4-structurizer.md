# Phase 1 C4 structurizer, stage one — Implementation Plan

**Spec:** `docs/superpowers/specs/2026-12-02-phase1-c4-structurizer-design.md` (read it first; the rule table P1–P11 and the emission contract are normative).
**Goal:** one generic lowering for reducible, all-uniform control flow replaces the hand-proved uniform diamond and counted loop; every proof rule has a mutation-style negative control.
**Base:** `origin/main` (`eec32e9` at planning). **Branch:** `feat/phase1-c4-structurizer`.

## Global constraints

- Write the structurizer independently from the ISA, DXIL constraints, emax’s IR interfaces and synthetic fixtures.
- Library code returns `ShaderError`; no `unwrap`/`expect`/`panic!` outside `#[cfg(test)]`. No new dependency. No `EMAX_*` switch.
- Inputs are encoder-built synthetic programs. Never accept snapshots (`INSTA_UPDATE=no`).
- Tests assert the **exact** error (`ShaderError::Unsupported { pc, mnemonic }` or `Malformed { pc, what }`), never just `is_err()`.
- **Mutation evidence (tasks 3 and 4):** for each rule, temporarily disable only that rule (`if false && …` or comment the check), run its negative control, confirm it FAILS, restore, confirm it passes. Record a table `rule → test → failed when disabled: yes` in the task report. Never commit a disabled rule.
- Helpers already available: `crate::lower::test_support::{with, mov_s, mov_v, sop2, vop2, global, function, program, iface}`; `Item`/`assemble`/`item_pc`/`item_index`/`label_index`/`set_field` exist in `lower/control_flow/counted.rs` tests (lines 653–795) — copy them into the new test module (they are emax code).

## File map

| File | Change |
|---|---|
| `Cargo.toml` | `rust-version = "1.88"` |
| `.claude/docs/decisions/0007-c4-structuring-written-fresh.md` | new, Proposed |
| `docs/superpowers/specs/2026-11-29-phase1-c4-control-flow-design.md`, `docs/superpowers/specs/2026-11-27-track-c-shader-compiler-design.md` | one status/pointer line each |
| `crates/emax-shader/src/ir/mod.rs` | two `pub(crate)` wrappers |
| `crates/emax-shader/src/lower/control_flow/uniform.rs` | new: `prove`, `build`, tests |
| `crates/emax-shader/src/lower/control_flow.rs` | routing; delete uniform-diamond recognizer; docs |
| `crates/emax-shader/src/lower/control_flow/counted.rs` | deleted (task 5) |
| `crates/emax-shader/src/lower/mod.rs` | module docs only |
| `crates/emax-shader-tests/tests/lower_validate.rs`, `crates/emax-shader-tests/tests/differential_c4.rs` | tests |

---

### Task 1: Declare the real minimum Rust version

- [ ] In the root `Cargo.toml` change `rust-version = "1.85"` to `rust-version = "1.88"` (let chains in edition 2024 need 1.88; `counted.rs` tests and `control_flow.rs` tests already use them). No `Cargo.lock` change is expected; if `cargo check` rewrites it, commit the result.
- [ ] Verify: `cargo metadata --format-version 1 --no-deps` shows `"rust_version":"1.88"` for every workspace crate; run the full gate.
- [ ] Commit `chore: declare rust-version 1.88 for let chains`.

### Task 2: Record the structuring decision for the owner

- [ ] Create `.claude/docs/decisions/0007-c4-structuring-written-fresh.md` using the ADR 0001 template. Record Proposed status and the date 2026-12-02. Specify an independent, staged structurizer using the AMD RDNA2 ISA, DXIL rules, existing emax interfaces and synthetic fixtures. Document why the generic uniform path precedes EXEC and wave64 support. Earlier compiler components are outside this slice. Ask the owner to approve the staged approach before merge.
- [ ] Under the C4 spec's `**Status**` line add: `**Update 2026-12-02** Loops and nesting under uniform control flow move to `2026-12-02-phase1-c4-structurizer-design.md`; the refusal of loops below applies to the EXEC form only.` Under the Track C spec's component-6 table row, add one line after the table: `C4 structuring uses an independent implementation. See proposed ADR 0007.` Change nothing else in either spec.
- [ ] Commit `docs: propose writing C4 structuring fresh (ADR 0007)`.

### Task 3: Prove uniform control flow before lowering

**Files:** `ir/mod.rs`, new `lower/control_flow/uniform.rs`, `lower/control_flow.rs` (`mod uniform;` and the gate), `counted.rs` (one expectation).

**Interfaces:**
- `ir`: `pub(crate) fn block_order(f: &Function) -> Vec<usize>` (wraps `reverse_postorder(&f.blocks)`; empty `Vec` for an empty function) and `pub(crate) fn irreducible_edge_in(f: &Function) -> Option<(usize, usize)>` (builds `index` with `usize::MAX` for blocks outside the order, calls `irreducible_edge`). Both require exits in range (callers check P1 first); say so in their doc comments.
- `uniform`: `pub(super) struct Proof { pub(super) order: Vec<usize>, pub(super) compares: HashMap<usize, usize> /* block -> index of its s_cmp_eq_u32 */, pub(super) ends: Vec<usize> }` and `pub(super) fn prove(function: &ir::Function, iface: &ComputeInterface) -> Result<Proof, ShaderError>` checking P1–P11 **in order**, with the exact error strings of the spec. P8 is writes only (a read of a mask or system SGPR is already refused by `Lowerer::value` at that instruction, so a read clause would have no reachable control). There is no separate compare-uniformity rule (spec "Why uniform is enough").
- Gate: in `try_build`, after the 1-D group guard and before `loop_candidate`, for programs whose entry does not end in `s_cbranch_execz`, call `uniform::prove(function, iface)?;` and discard the result. The hand paths stay for now.

Test fixtures (in `uniform.rs` `#[cfg(test)] mod tests`): `nested_items()` — exactly the nested-loop listing of Task 6 below (entry, `outer` header, inner preheader, `inner` header, body, `latch`, `exit`); `single()` iface `{ wave64: false, vgprs: 4, user_sgprs: 4, threads: [1,1,1] }`; `group()` = same with `[8,1,1]`. Look blocks up by label pc, not by hard-coded index.

- [ ] **Failing tests first** (`uniform::tests`, calling `prove` directly on `function(&assemble(..), &iface)` after the listed IR or item mutation), one per rule, each mutating only what is listed:

| Rule | Test | Mutation | Expected |
|---|---|---|---|
| — | `nested_uniform_loops_are_proved` | none; also with `group()` | `Ok`, `order[0] == 0`, one end |
| P1 | `a_jump_past_the_function_is_malformed` | entry `exit = Jump(99)` | `Malformed` "a branch target past the function" at entry's last pc |
| P1 | `a_conditional_target_past_the_function_is_malformed` | outer header `exit = Branch{taken:99, ..}` | "a conditional branch target past the function" at its branch pc |
| P2 | `an_indirect_exit_is_unsupported` | exit block `exit = Indirect` | `Unsupported` at `s_endpgm` |
| P2 | `two_ways_to_one_block_are_malformed` | inner header `Branch{taken:b, not_taken:b}` (b = body) | "a conditional branch whose two ways are one block" |
| P3 | `a_jump_to_the_entry_is_unsupported` | latch `exit = Jump(0)` | `Unsupported` at the latch `s_branch` |
| P4 | `inconsistent_predecessors_are_malformed` | `preds.push(0)` on the body | "predecessors that do not match the branches" at body pc |
| P5 | `an_unreachable_block_is_malformed` | push a clone of the latch block (exit `Jump(outer)`), push its index to `outer.preds` and, for every outer phi, push a copy of its latch-position arg | "a block the entry does not reach" at the clone's pc |
| P6 | `an_irreducible_edge_is_malformed` | on `diamond_items()` (entry `s_cmp_eq_u32 s0,s1; s_cbranch_scc1 T`, fall arm `v_mov v1,5; s_branch J`, `T: v_mov v1,2`, `J: v_mov v4,0; v_mov v5,1; global_store v[4:5],v1; s_endpgm`): fall arm `exit = Jump(T)`, T `exit = Branch{taken: fall, not_taken: J}`, then recompute every block's `preds` from the exits | `Malformed { what: "an irreducible loop", .. }` |
| P7 | `a_phi_arity_mismatch_is_malformed` | pop the last arg of one outer-header phi | "a phi whose incoming values do not match its predecessors" at outer pc |
| P8 | `a_mask_write_is_unsupported` | insert `mov_s(126, 128)` before `outer` (EXEC) and, separately, `sop2(SAndB32, 106, 0, 1)` (VCC) and `mov_s(124, 128)` (M0) | `Unsupported` at the inserted pc |
| P9 | `a_foreign_exec_mask_is_unsupported` | first exit `v_mov`: set its `exec_mask[0].1 = ir::Value(u32::MAX)` | `Unsupported` at that `v_mov` |
| P10 | `a_compare_other_than_eq_is_unsupported` | outer compare → `s_cmp_lg_u32` | `Unsupported` at the compare |
| P10 | `a_branch_reading_a_foreign_scc_is_unsupported` | inner branch SCC read value → `ir::Value(u32::MAX)` | `Unsupported` at that branch |
| P10 | `a_non_scc_branch_is_unsupported` | inner branch → `s_cbranch_vccz` (same label) | `Unsupported` at that branch |
| P11 | `memory_in_a_loop_needs_a_single_invocation` | insert `global(GlobalStoreDword, 2, 0)` after the `inner` body's first add; check `group()` and `single()` | `group()`: `Unsupported` at the store; `single()`: `Ok` |

- [ ] Run `cargo nextest run -p emax-shader -E 'test(/uniform::/)'` → FAIL (does not compile: `uniform` missing). Implement `block_order`, `irreducible_edge_in`, `prove`, the gate. Run again → PASS.
- [ ] The gate changes one existing expectation: in `counted.rs` `counted_loop_refuses_unproven_control_flow`, the "extra edge into the body" case now expects `Malformed { pc: <body pc>, what: "predecessors that do not match the branches" }`. Change only that assertion. Every other existing test must pass unchanged. If one fails only because an earlier P-rule now reports first, report the old and new error to the coordinator, who may approve changing that single assertion when the new error is the one the spec's rule order requires; any other failure is a bug to debug.
- [ ] Mutation evidence for every row above (Global constraints).
- [ ] Full gate. Commit `feat: prove uniform control flow before lowering`.

### Task 4: Emit proved uniform control flow

**Files:** `uniform.rs` only.

**Interfaces:** `pub(super) fn build(function: &ir::Function, iface: &ComputeInterface) -> Result<Lowerer, ShaderError>` (calls `prove`, then emits per the spec's Emission paragraph; the caller applies `Lowerer::finish`). Mark it `#[cfg_attr(not(test), expect(dead_code, reason = "routed in task 5"))]`. Reuse `super::{dominate_inputs, lower_checked, lower_compare, unsupported}`. Steps inside `build`:
1. `Lowerer::new`, `inputs` map, `dominate_inputs(&mut l, function, false)`.
2. DXIL block per IR block in `proof.order` (block 0 is the lowerer's existing block; `m.new_block()` for the rest); `HashMap<usize /*ir*/, usize /*dx*/>`.
3. Live phis: fixpoint over "read by an instruction operand (`inst.reads`) or an arg of a live phi". For each live phi, `m.phi(dx, types.i32)` and insert `Typed { kind: I32 }` into `values`; keep `incoming: HashMap<ir::Value, Vec<(V, usize)>>`.
4. For each IR block in order: set `l.block`; lower every instruction except the terminator (`s_branch`, `s_cbranch_*`) and the proved compare, which goes through `lower_compare`; then for each successor `s` and each live phi of `s`, take `phi.args[position of this block in s.preds]`, `l.value(context, arg)` then `as_kind(.., Kind::I32)` (context = this block's last instruction, else `s`'s first, else `Malformed` "a block without instructions"), push `(v, this_dx)`; then terminate (`scc1`: `CondBr(cmp, taken, not_taken)`; `scc0`: `CondBr(xor(cmp, i1 true), taken, not_taken)`; `Jump`: `Br`; `End`: see 5; anything else: `ShaderError::internal`).
5. Ends: with one end block, leave it unterminated and set `l.block` to it at the very end. With several, create one shared `ret_dx`, terminate each end with `Br(ret_dx)`, and set `l.block = ret_dx`.
6. `set_phi` for every live phi; return `l`.

- [ ] **Failing tests first** (`uniform::tests`, calling `build(..).and_then(Lowerer::finish)`):
  - `nested_loops_emit_one_dx_block_per_ir_block` — block count = IR block count; each loop header has exactly its live `i32` phis (`outer`: i, acc, j; `inner`: i, acc); each phi has one incoming per emitted predecessor; exit holds the three `rawBufferStore` calls.
  - `counted_loop_uses_two_i32_header_phis_on_real_edges` — move the body of the `counted.rs` test of that name, building with `uniform::build` (same fixture and assertions).
  - `scc0_branch_inverts_the_compare` — the diamond with `s_cbranch_scc0`: entry condition is `Bin::Xor(cmp, true)`.
  - `phi_args_follow_predecessor_positions` — reverse `outer.preds` and every outer phi's `args` together (same meaning); the `i` phi's incoming on the entry edge is the constant 0. Mutation evidence: index args by RPO position instead → this test fails.
  - `two_program_ends_share_one_return` — entry `s_cmp_eq_u32 s0,s1; s_cbranch_scc1 T`, fall arm `…store; s_endpgm`, `T: …store; s_endpgm`: exactly one `Term::Ret`; both arm blocks `Br` to it.
  - `a_value_undefined_on_one_path_is_unsupported` — `diamond_items()` with `T`'s `v_mov v1,2` replaced by `v_mov v2,2`: `Unsupported` at that `v_mov`.
  - `a_system_sgpr_live_in_is_unsupported` — in `nested_items()` the acc add reads `s20` instead of `s2`: `Unsupported` at that add.
  - `generic_lowering_is_no_larger_than_the_hand_shapes` — for the uniform diamond (control_flow's `diamond(SCbranchScc1)` fixture, copied) and the counted fixture: `uniform::build(..)?.finish()?.instruction_count <= super::try_build(..)` (hand path) `.instruction_count`; print both numbers (`println!` is allowed in tests) and copy them into the task report.
- [ ] Run → FAIL (`build` missing). Implement. Run → PASS. Mutation evidence for `phi_args_follow_predecessor_positions` and the scc0 inversion.
- [ ] Full gate. Commit `feat: emit proved uniform control flow as DXIL`.

### Task 5: Route uniform control flow through the generic lowering

**Files:** `control_flow.rs`, `uniform.rs`, `lower/mod.rs`, `lower_validate.rs`; delete `counted.rs`.

- [ ] **Failing test first:** in `lower_validate.rs`, replace `a_branch_back_inside_an_arm_is_refused` with `a_uniform_loop_inside_an_arm_validates`: same `instrs`, `translates_and_validates(&instrs, 8, "a uniform loop inside an arm")`. Run `cargo nextest run -p emax-shader-tests --features shader-oracle --profile ci -E 'test(/uniform_loop_inside/)'` → FAIL (`Unsupported` at pc 4).
- [ ] Routing: in `try_build`, the non-EXEC branch becomes `uniform::build(function, iface).and_then(Lowerer::finish).map(Some)`. Delete `mod counted;`, `loop_candidate`, `Diamond`, `recognize`, the uniform `build`, `lower_arm`, `arm_inst` and any helper clippy then reports dead (keep everything the EXEC path uses). Remove the `expect(dead_code)` from `uniform::build`. Delete `counted.rs`; before deleting it, move into `uniform::tests` the two cases from `counted_loop_refuses_unproven_control_flow` that still hold: the out-of-range `s_branch` keeps its `DecodeError::BranchOutOfRange`, and the dropped `s_waitcnt` hint still lowers. Drop the rest (shape-specific rules that no longer exist; their rule-level equivalents are the P-controls).
- [ ] Replace `generic_lowering_is_no_larger_than_the_hand_shapes` with `uniform_instruction_counts_are_pinned`: `assert_eq!` each count to the generic number recorded in task 4, with a comment giving the old hand-path number.
- [ ] Rewrite the module docs of `control_flow.rs` and the multi-block paragraph of `lower/mod.rs` (and `translate_compute`'s doc) to describe: the generic uniform path (P1–P11, pointer to the spec) and the EXEC `if/else`. Do not mention removed shapes as supported.
- [ ] Every remaining test in `control_flow.rs`, `uniform.rs`, `lower_validate.rs` and `differential_c4.rs` passes **unchanged** (the uniform-diamond tests now exercise the generic path). The same coordinator-approval rule as task 3 applies to an expectation change; never loosen an exact error to a pattern.
- [ ] Run the focused test → PASS; full gate including the two `shader-oracle` commands. Commit `refactor: lower uniform control flow through one generic path`.

### Task 6: Compare nested uniform loops against the HLSL oracle

**Files:** `differential_c4.rs`, `lower_validate.rs`.

Program (`Asm` + labels as in `counted_program`; `128 + n` is inline `n`):
```
s_and_b32 s6, s0, 63      ; bound
s_and_b32 s8, s3, 7       ; outer count
s_mov_b32 s9, 0           ; j
s_mov_b32 s4, 0           ; i
s_mov_b32 s7, s1          ; acc = seed
outer:  s_cmp_eq_u32 s9, s8 ; s_cbranch_scc1 exit
        s_mov_b32 s4, 0
inner:  s_cmp_eq_u32 s4, s6 ; s_cbranch_scc1 latch
        s_add_u32 s7, s7, s2 ; s_add_u32 s4, s4, 1 ; s_branch inner
latch:  s_add_u32 s9, s9, 1 ; s_branch outer
exit:   v_mov v2, 0 ; v_mov v3, 1
        v_mov v0, s7 ; global_store v[2:3], v0 off:0
        v_mov v0, s4 ; global_store v[2:3], v0 off:4
        v_mov v0, s9 ; global_store v[2:3], v0 off:8
        s_endpgm
```
HLSL (`numthreads(N,1,1)`, `N` = 1 or 8, both through one `format!`): `bound = root[0][0] & 63u; outer = root[0][3] & 7u; acc = root[0][1]; i = 0u; j = 0u; for (; j != outer; ++j) { for (i = 0u; i != bound; ++i) { acc += root[0][2]; } }` then `Store(0, acc); Store(4, i); Store(8, j)` to heap window 1.

- [ ] **Failing test first:** `c4_nested_uniform_loops_match_hlsl` for `threads` `[1,1,1]` and `[8,1,1]` (`vgprs: 4, user_sgprs: 4`), roots `[raw, seed, step, outer_raw]` → expected `(acc, i, j)`: `[5,7,3,2]` → `(37,5,2)`; `[64,1,9,3]` → `(1,0,3)`; `[u32::MAX,0xFFFF_FFF0,1,8]` → `(0xFFFF_FFF0,0,0)`; `[63,0xFFFF_FFFF,2,7]` → `(881,63,7)`. Assert `lowered == oracle` and `lowered == expected` over the whole window. Task 5 already enabled this program, so the test is expected to pass on its first run; prove it can fail by temporarily changing one expected `acc`, seeing the assertion fail, and restoring it (record this in the report).
- [ ] Add `nested_uniform_loops_validate` to `lower_validate.rs` (same program, `translates_and_validates`; `iface(4)` has 64 threads and the stores are outside the loops, so P11 holds).
- [ ] Run `cargo nextest run -p emax-shader-tests --features shader-oracle --profile ci -E 'test(/nested_uniform/)'` → PASS; full gate. Commit `test: compare nested uniform loops against the HLSL oracle`.

## After the last task

Report per the OpenCode prompt. Highest-risk files: `uniform.rs` (phi liveness, predecessor positions, end handling), `control_flow.rs` (routing and deletions), `ir/mod.rs` wrappers.
