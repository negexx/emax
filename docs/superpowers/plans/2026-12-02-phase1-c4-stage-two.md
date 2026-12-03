# C4 stage two: per-lane structuring without loops — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One proof (rules Q1–Q13) and one lowering for acyclic per-lane control flow in RDNA2 compute shaders; the canonical EXEC `if/else` keeps its smaller hand lowering until the recorded three-instruction gap closes.

**Architecture:** Each DXIL invocation tracks only its own bit of every lane mask. A symbolic mask evaluator gives every mask value a canonical boolean form. A proof pass checks Q1–Q13 before anything is emitted. The emitter reuses stage one's layout (reverse postorder, phis, shared return), lowers `s_cbranch_execz` to `CondBr` on the invocation's bit, and guards skipless work with `select` (VALU) or a split `if` block (memory).

**Tech Stack:** Rust 2024 (MSRV 1.88), the crate's own DXIL writer, `cargo-nextest`, `insta`, the HLSL oracle (`shader-oracle` feature) on WARP, and `dxil.dll` validation.

**Spec:** `docs/superpowers/specs/2026-12-02-phase1-c4-stage-two-design.md`. Read it in full before task 1. It is the contract, and this plan only orders it.

## Global Constraints

- Baseline is `origin/main` at `ddc7d8a`.
- Errors are typed `ShaderError` (`Unsupported { pc, mnemonic }`, `Malformed { pc, what }`, `Internal { what }`) with a dword PC. Nothing is emitted on refusal.
- No new dependency and no `EMAX_*` switch.
- Files are limited to `crates/emax-shader/src/lower/**`, `crates/emax-shader/src/ir/uniformity.rs`, `crates/emax-shader/tests/**`, `crates/emax-shader-tests/**`, the spec, this plan, this slice's `docs/superpowers/plans/2026-12-02-phase1-c4-stage-two-opencode-prompt.md` (the launch copies and commits it) and `.claude/docs/decisions/0008-*`.
- `crates/emax-shader/src/dxil/opt.rs` may change only in task 9, only for the four pre-approved size passes. Every other file under `dxil/**`, and `ir/mod.rs`, is off limits. If a task seems to need them, stop and report.
- Never touch `emax-launcher`, `emax-core`, `xtask`, `docs/runbooks`, `tools`, `emax-diag` or `emax-gpu`. Parallel slices own them.
- Every `unsafe` block has a `// SAFETY:` comment. None are expected here.
- Never accept `insta` snapshots. Leave `.snap.new` files for the owner.
- The existing `c4_*` tests, `uniform_instruction_counts_are_pinned` and `a_phi_read_only_as_a_preserved_value_is_not_materialized` stay unchanged and green.
- Every rule's negative control is named `q<n>_…`, and every rule has at least one control exclusive to it. The task report records that disabling the rule makes that control fail, and lists the few controls another rule also refuses (`q4_unequal` by Q9; `q5_s_bcnt1` and `q5_a_mask_as_store_data` by Q2; `q2_vcc_as_data_is_unsupported` by Q5; `q9_an_exec` by Q4; `q7_a_data_write_to_exec_on_a_cycle_is_unsupported` by Q4; `q8_salu_in_a_divergent_block_read_after_the_join` by Q13(a) when Q8 is disabled). Q8's exclusive control is `q8_scc_branch_in_a_divergent_block_is_unsupported`, whose execz target is the join so Q13 passes. The controls themselves are not weakened.
- Use conventional commits.

## Review Focus

1. **A guarded VALU whose destination is also a source** (`v_add_u32 v1, v1, v2` under a narrowed EXEC). An off lane must keep v1's incoming value. This is pinned in tasks 6 and 8.
2. **A per-lane SGPR mask feeding scalar code** (`s_cselect` on a saveexec's SCC, or a saveexec destination used in `s_add`). This must be refused, never compiled as uniform. Pinned in tasks 3 and 4.
3. **An execz whose skipped region widens EXEC before the target.** It must be refused, since hardware would run off lanes there. Pinned in task 5.
4. **Wave64 halves that differ at a join** (one phi edge brings `lo = e∧c`, `hi = e`). This must be refused. Pinned in tasks 2 and 5.
5. **A program that reads `v0` with no masks.** It must compile through stage two, not be refused by stage one. Pinned in tasks 7 and 8.

---

### Task 1: ADR 0008 and the hand path's counts

**Files:**
- Create: `.claude/docs/decisions/0008-c4-stage-two-narrows-stage-four.md`
- Modify: `crates/emax-shader/src/lower/control_flow.rs` (tests module only)
- Modify: the spec's "Instruction counts" table

**Interfaces:**
- Produces: `exec_hand_instruction_counts_are_pinned`, a test that task 9 rewrites into `stage_two_instruction_counts_are_pinned`.

- [ ] **Step 1:** Write ADR 0008 from the spec's "ADR 0008" section, in the format of `0001-template.md`, with status **Proposed**. It narrows ADR 0007's stage four, and ADR 0007 itself is not edited.
- [ ] **Step 2:** Add the test `exec_hand_instruction_counts_are_pinned` to the `control_flow` tests. It builds the existing `exec_items(false, false)` (wave32) and `exec_items(true, false)` (wave64) fixtures and counts optimized instructions exactly as `uniform_instruction_counts_are_pinned` in `uniform.rs` does. Assert the counts with placeholders first, then run the test and read the real numbers from the failure.
- [ ] **Step 3:** Pin the measured numbers. Run `cargo nextest run -p emax-shader exec_hand_instruction_counts_are_pinned`. Expected: PASS.
- [ ] **Step 4:** Write both numbers into the spec table's "Hand path" column.
- [ ] **Step 5:** Commit: `docs: propose ADR 0008 and pin the hand EXEC path's instruction counts`.

### Task 2: Mask evaluator

**Files:**
- Create: `crates/emax-shader/src/lower/control_flow/lanes.rs` (module root: `mod mask; mod prove; mod build;`)
- Create: `crates/emax-shader/src/lower/control_flow/lanes/mask.rs`
- Modify: `crates/emax-shader/src/lower/control_flow.rs` (add `mod lanes;`)

**Interfaces:**
- Produces:
  - `pub(super) struct MaskExpr(NodeId)`, a canonical handle with `Eq + Hash + Copy`. Equal handles mean equal functions.
  - `pub(super) struct Masks`, with:
    - `Masks::new(cap: usize)`;
    - `tru()`, `fals()`, `leaf(ir::Value)`, `and(a, b)`, `or(a, b)`, `xor(a, b)`, `not(a)`, each returning `Result<MaskExpr, MaskCapExceeded>`;
    - `implies(a, b) -> bool`.
  - `pub(super) const MASK_NODE_CAP: usize`, documented. 4096 is suggested.
  - `pub(super) fn evaluate(function: &ir::Function, masks: &mut Masks) -> Result<MaskMap, ShaderError>`. It maps each mask-valued SSA value to its expression: for wave64, a `(lo, hi)` pair. Non-mask values are absent. **Amended 2026-12-03:** it returns `Err` only when the node cap is exceeded. Domain violations (a lane-indexed constant used as a mask, a `_b32` op on one half of a wave64 mask) are recorded as invalid entries carrying the producing instruction's pc, exposed through `pub(super) fn first_invalid_read(map: &MaskMap, function: &ir::Function) -> Option<&ir::Inst>`, which Q4 in task 4 uses to refuse.
  - `pub(super) fn bit(map: &MaskMap, value: ir::Value) -> Option<MaskExpr>`. It returns `Some` only for a wave32 value, or a wave64 pair with `lo == hi`.

- [ ] **Step 1: Write failing unit tests** in `mask.rs`:
  - `absorption_restores_the_entry_mask`: `or(and(e, c), e) == e`.
  - `xor_else_mask_is_entry_and_not_compare`: `xor(e, and(e, c)) == and(e, not(c))`.
  - Each operation agrees with a truth table over two leaves.
  - `implies(and(e, c), e)` is true, and `implies(e, and(e, c))` is false.
  - `the_node_cap_is_reported`: with `Masks::new(8)`, building a chain of 8 leaf xors returns `Err(MaskCapExceeded)`.
  - Every saveexec op (`and, or, xor, andn1, andn2, orn1, orn2, nand, nor, xnor`) gives `EXEC := op(src, old)` in the ISA's operand order, checked against a truth table, with `sD := old`.
  - `v_cmp` gives `old_exec ∧ cmp`, and `v_cmpx` also sets EXEC to the same value.
  - A non-`0`/all-ones constant used as a mask is recorded invalid at its pc, and `evaluate` still returns `Ok` (amended: Q4 refuses it, not the evaluator).
  - `unequal_wave64_halves_have_no_bit`: a pair `(and(e, c), e)` gives `bit == None`.
  - `a_b32_op_on_one_half_of_a_wave64_mask_is_refused`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-shader lanes::mask`. Expected: FAIL (unresolved items).
- [ ] **Step 3: Implement** a reduced ordered BDD with a unique table and a memoized `apply`. Leaves are ordered by SSA id, with entry EXEC first. Before relying on the VOPC row, confirm "inactive lanes write 0" in AMD's RDNA2 ISA document (the VOPC section) and cite the section in a doc comment. If the document disagrees, stop and report.
- [ ] **Step 4:** Run the same command. Expected: PASS.
- [ ] **Step 5:** Commit: `feat: add the per-lane mask evaluator for C4 stage two`.

### Task 3: Uniformity knows about masks

**Files:**
- Modify: `crates/emax-shader/src/ir/uniformity.rs`

**Interfaces:**
- Consumes: none. The rule is syntactic, so the analysis must not depend on `lower`.
- Produces: SGPR values written by `v_cmp*` (VOP3 SGPR destination), any `s_*_saveexec` destination, a bitwise op with such a value as a source, and anything computed from them, including SCC written by those ops, are reported as non-uniform. Use the analysis's existing query function for this.

  The uniformity analysis is the Task 3 contract only (amended 2026-12-03 after the branch review): it must report mask-derived SGPRs and SCC as per-lane, but Q5 and Q8 do not call it. The proof uses the mask map's direct classification instead, because the uniformity analysis is a must-analysis that cannot bootstrap loop-carried scalars and would refuse valid uniform loops.

- [ ] **Step 1: Write failing tests:**
  - `a_saveexec_destination_is_per_lane`;
  - `a_vop3_compare_sgpr_result_is_per_lane`;
  - `scc_from_a_mask_op_is_per_lane`;
  - `an_add_of_a_saveexec_destination_is_per_lane`;
  - `a_plain_root_constant_add_stays_uniform` (stage one's case is unchanged).
- [ ] **Step 2:** Run `cargo nextest run -p emax-shader uniformity`. Expected: the new per-lane tests FAIL.
- [ ] **Step 3: Implement** the propagation in the existing analysis.
- [ ] **Step 4:** Run `cargo nextest run -p emax-shader`. Expected: PASS, and every stage-one test is unchanged.
- [ ] **Step 5:** Commit: `fix: treat mask-derived SGPRs and SCC as per-lane in uniformity`.

### Task 4: Proof rules Q1–Q8

**Files:**
- Create: `crates/emax-shader/src/lower/control_flow/lanes/prove.rs`
- Modify: `crates/emax-shader/src/lower/control_flow/uniform.rs`, only to expose P1–P7 and P12 as `pub(super)` checks that both stages call.

**Interfaces:**
- Consumes: `evaluate` and `bit` from task 2, plus task 3's uniformity contract for stage one's tests. Q5 and Q8 use the mask map's direct classification, not the uniformity query (amended 2026-12-03).
- Produces: `pub(super) fn prove(function: &ir::Function, iface: &ComputeInterface) -> Result<Proof, ShaderError>`, where `Proof` holds the `MaskMap`, each block's path condition, each instruction's guard, the set of divergent blocks and each block's immediate post-dominator. Rules run in spec order. This task adds Q1–Q8. Q9–Q13 come in task 5.

- [ ] **Step 1: Write the failing negative controls,** each asserting the exact `ShaderError` and pc:
  - `q1_an_irreducible_edge_is_malformed` (shared P-check);
  - `q2_m0_read_is_unsupported`, `q2_vcc_as_a_mask_is_accepted`;
  - `q3_execnz_is_unsupported`, `q3_vccz_is_unsupported`, `q3_wrexec_is_unsupported`;
  - `q4_a_lane_indexed_constant_mask_is_unsupported`, `q4_unequal_wave64_halves_are_unsupported`, `q4_a_b32_op_on_one_half_of_a_wave64_mask_is_unsupported` (Q4 refuses through `first_invalid_read`; with Q4 disabled each control must fail);
  - `q5_s_bcnt1_of_exec_is_unsupported`, `q5_a_mask_as_store_data_is_unsupported`, `q5_s_cselect_on_saveexec_scc_is_unsupported`;
  - `q6_lt_f32_compare_is_unsupported`, `q6_each_integer_compare_is_accepted` (12 cases: `eq, ne, lt, le, gt, ge` × `u32, i32`, VOPC and VOP3);
  - `q7_a_mask_write_on_a_cycle_is_unsupported`;
  - `q8_salu_in_a_divergent_block_read_after_the_join_is_unsupported`, `q8_scc_branch_in_a_divergent_block_is_unsupported`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-shader lanes::prove`. Expected: FAIL.
- [ ] **Step 3: Implement** Q1–Q8 as in the spec table.
- [ ] **Step 4:** Run it again. Expected: PASS. Then comment out each rule in turn in a scratch edit and confirm its control fails. Revert, and list the results in the task report.
- [ ] **Step 5:** Commit: `feat: prove C4 stage two rules Q1-Q8`.

### Task 5: Proof rules Q9–Q13

**Files:**
- Modify: `crates/emax-shader/src/lower/control_flow/lanes/prove.rs`

**Interfaces:**
- Produces: `pub(super) fn live_lane_phis(function: &ir::Function) -> HashSet<ir::Value>`. A phi is live when read through `reads`, `exec_mask` or `preserved`, or as the reaching definition of a guarded destination. `prove` then also runs Q9–Q13. Q10's lane-private range check generalizes `prove_memory` and moves it into `prove.rs`, without deleting the old one until task 9. Q10's guard implication runs under the per-invocation fact that the entry EXEC bit is true (`Masks::implies_live`): the entry path condition is true, so an entry-EXEC guard is implied, and a narrowed guard is still checked. Q9–Q13 also use the mask map's direct classification; none consult `ir::uniformity` (amended 2026-12-03).

- [ ] **Step 1: Write the failing controls:**
  - `q9_a_join_with_unequal_mask_edges_is_unsupported`, `q9_absorbed_restore_is_accepted`, `q9_an_exec_phi_read_only_by_exec_mask_is_checked` (it must not be skipped as dead);
  - `q10_a_shared_store_address_under_a_guard_is_unsupported`, `q10_a_v0_indexed_guarded_store_is_accepted`;
  - `q11_memory_in_a_loop_with_eight_invocations_is_unsupported`;
  - `q12_a_spin_beside_an_end_is_refused`;
  - `q13_execz_target_not_the_post_dominator_is_unsupported`, `q13_exec_widened_before_the_target_is_unsupported`, `q13_an_unguarded_instruction_in_the_skipped_region_is_unsupported`, `q13_early_out_to_an_end_only_block_is_accepted`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-shader lanes::prove`. Expected: the new controls FAIL.
- [ ] **Step 3: Implement** Q9–Q13 as in the spec.
- [ ] **Step 4:** Run it. Expected: PASS. Repeat the disable-each-rule check for Q9–Q13 and record it.
- [ ] **Step 5:** Commit: `feat: prove C4 stage two rules Q9-Q13`.

### Task 6: Emission

**Files:**
- Create: `crates/emax-shader/src/lower/control_flow/lanes/build.rs`
- Modify: `crates/emax-shader/src/lower/control_flow/uniform.rs`, only to share the layout helpers (reverse postorder, phi edges, shared return) as `pub(super)`. Stage one's output must not change.

**Interfaces:**
- Consumes: `Proof` and `live_lane_phis` from tasks 4 and 5.
- Produces: `pub(super) fn build(lowerer: &mut Lowerer, function: &ir::Function, proof: &Proof) -> Result<(), ShaderError>`.

  Mask values lower to `i1` and are never materialized as integers.

  An execz exit lowers to `CondBr(¬bit, taken, not_taken)`.

  A VALU instruction whose guard is not implied by the path condition writes `select(guard, new, old)` per dword. `old` is the reaching definition: `preserved` when present, otherwise the read operand's value.

  A memory instruction whose guard is not implied splits into an `if (guard)` block plus a join, and a load's result gets a phi against `old`.

  Compares lower to `icmp` with the right signed or unsigned predicate, ANDed with the guard.

  `v0` comes from `dominate_inputs(…, local = true)` and is materialized in the entry.

- [ ] **Step 1: Write failing unit tests:**
  - `a_guarded_rmw_valu_selects_the_incoming_operand` (`v_add_u32 v1, v1, v2`: the select's false operand is v1's incoming value);
  - `a_guarded_store_splits_into_an_if_block`;
  - `a_guarded_load_joins_with_its_old_value`;
  - `execz_branches_on_the_negated_bit`;
  - `signed_lt_uses_slt_and_unsigned_lt_uses_ult`;
  - `masks_are_never_zext_to_i32`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-shader lanes::build`. Expected: FAIL.
- [ ] **Step 3: Implement** `build`.
- [ ] **Step 4:** Run it. Expected: PASS. `cargo nextest run -p emax-shader` stays green.
- [ ] **Step 5:** Commit: `feat: emit acyclic per-lane control flow for C4 stage two`.

### Task 7: Routing and validation

**Files:**
- Modify: `crates/emax-shader/src/lower/control_flow.rs` (`try_build`)
- Modify: `crates/emax-shader-tests/tests/lower_validate.rs`

**Interfaces:**
- `try_build` keeps the group guard first.

  It routes to `uniform::build` only when the program writes no mask beyond the entry EXEC input, has no execz/execnz branch, and does not read `v0`.

  The existing EXEC hand path stays routed before stage two for now, so counts stay comparable. Task 9 measures both and keeps it where it is smaller.

  Everything else multi-block, or single-block with narrowed instructions, goes to `lanes::prove` then `lanes::build`.

- [ ] **Step 1: Write failing tests.**

  In `control_flow` tests:
  - `uniform_programs_still_take_stage_one` (same module as before for an existing diamond);
  - `a_v0_program_without_masks_routes_to_stage_two`.

  In `lower_validate.rs`, each of these must validate against the pinned `dxil.dll`, in wave32 and wave64:
  - a skipped if/else;
  - a skipless if;
  - nested ifs;
  - a VCC-sourced `s_and_saveexec`;
  - the LLVM idiom (`s_and_saveexec`, `s_xor` of EXEC for the else, `s_or` restore);
  - an early-out execz to an end-only block;
  - a guarded `v_add_u32 v1, v1, v2`;
  - a signed `lt_i32`;
  - a guarded load and store.

  Each of these must be refused with no module:
  - a mask in a cycle;
  - `vccz`;
  - `execnz`;
  - a `*_wrexec`;
  - `s_bcnt1` of EXEC;
  - `s_cselect` on a saveexec's SCC;
  - EXEC widened before an execz target;
  - unequal wave64 halves;
  - a shared store address.
- [ ] **Step 2:** Run `cargo nextest run -p emax-shader-tests --test lower_validate`. Expected: FAIL.
- [ ] **Step 3: Implement** the routing.
- [ ] **Step 4:** Run it plus `cargo nextest run -p emax-shader`. Expected: PASS, with `uniform_instruction_counts_are_pinned` and `exec_hand_instruction_counts_are_pinned` unchanged.
- [ ] **Step 5:** Commit: `feat: route per-lane programs to the C4 stage two proof`.

### Task 8: Differential tests against the HLSL oracle

**Files:**
- Modify: `crates/emax-shader-tests/tests/differential_c4.rs` (new tests only; existing `c4_*` bodies untouched)

- [ ] **Step 1: Write the tests.** Each runs at 1, 8 and 64 invocations, in wave32 and wave64, against hand-written HLSL that shares no code with the lowering (ADR 0005):
  - `c4_divergent_if_else_on_v0_matches_hlsl`;
  - `c4_nested_ifs_match_hlsl`;
  - `c4_skipless_if_matches_hlsl`;
  - `c4_vcc_sourced_mask_matches_hlsl`;
  - `c4_signed_compare_with_negative_inputs_matches_hlsl`;
  - `c4_uniform_diamond_mixed_with_a_per_lane_if_matches_hlsl`;
  - `c4_lane_private_stores_in_both_arms_match_hlsl`;
  - `c4_guarded_rmw_keeps_the_old_value_matches_hlsl`;
  - `c4_v0_without_masks_matches_hlsl`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-shader-tests --features shader-oracle --test differential_c4`. Expected: all pass, the new tests and the existing `c4_*`. If a new test fails, use superpowers:systematic-debugging. Never change an existing test.
- [ ] **Step 3:** Commit: `test: differential C4 stage two cases against the HLSL oracle`.

### Task 9: Retire the hand path (or keep it where it is smaller)

**Files:**
- Modify: `crates/emax-shader/src/lower/control_flow.rs`
- Modify (only if needed): `crates/emax-shader/src/dxil/opt.rs`
- Modify: the spec's "Instruction counts" table

**Interfaces:**
- Produces: `stage_two_instruction_counts_are_pinned`, which pins the hand count (from task 1) and the generic count for both widths. The measured generic path is larger (25 vs hand 22), so the test records the gap and the hand route stays for this shape.

- [ ] **Step 1:** Measure the generic path's count on the task 1 fixtures, routed through `lanes` (temporarily bypassing the hand path in the test). Record both columns.
- [ ] **Step 2:** If generic ≤ hand for both widths, skip to step 4.
- [ ] **Step 3:** If not, add the smallest of the pre-approved `opt.rs` passes that closes the gap:
  - fold an empty or pass-through block;
  - merge a block into its single predecessor;
  - drop a phi whose incoming values are all equal;
  - fold a `CondBr` on a constant.

  For each pass: first write a failing unit test in `opt.rs`. Then confirm that every `uniform_instruction_counts_are_pinned` count stays the same or smaller, and that `lower_validate` stays green. Then re-measure.

  If the generic path is still larger after these passes, keep `recognize_exec` and `build_exec` routed only for the fixture shape where they are smaller. Record the gap in the spec as a follow-up and continue.
- [ ] **Step 4:** Unless step 3 kept them, delete `recognize_exec`, `build_exec`, and the helpers only they use (`prove_bookkeeping`, `prove_mask`, `prove_values`, the old `prove_memory`, `map_transition_phis`, `transition_entry_values`, `arm_body`, `lower_arm_instructions`, …). Let the compiler's dead-code warnings decide what goes.

  Port their unit tests to the generic path, keeping the same assertions about behavior. Rename `exec_hand_instruction_counts_are_pinned` to `stage_two_instruction_counts_are_pinned`, with both columns.
- [ ] **Step 5:** Run the full done gate (below). Expected: all green.
- [ ] **Step 6:** Write both counts into the spec table. If generic ≤ hand at both widths, commit `refactor: retire the hand-written EXEC path for C4 stage two`; otherwise keep the hand route only for the shape where it is smaller and commit `refactor: keep the hand-written EXEC path for the smaller shape` (the measured 25-vs-22 outcome). If `opt.rs` changed, commit it separately first as `perf: …`, with the before and after counts in the message.

### Done gate (after task 9, from PowerShell, not Git Bash)

```
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo nextest run -p emax-shader-tests --features shader-oracle
cargo +1.88 check --workspace --all-targets
```

Every command must pass. Record pass and skip counts for the hand-back.
