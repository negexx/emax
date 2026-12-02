# ADR 0007 — C4 structuring written fresh, in stages

**Status:** Proposed
**Date:** 2026-12-02

## Context

C4 turns RDNA2 control flow into DXIL. RDNA2 takes a branch under a whole-wave mask (`EXEC`, which in wave64 is the `S126:S127` pair, with `VCC` the separate `S106:S107` pair), while DXIL has no EXEC: every branch is per invocation. A structurizer therefore has to turn wave-wide mask state into a reducible CFG with per-lane conditions, preserving values at joins.

C4 has so far lowered three exact shapes, each with its own recognizer and hand-written proof: the uniform SCC diamond, the canonical EXEC `if/else`, and one counted uniform loop. Every new shape needs another proof. The review of the counted loop found that a bespoke proof drifts from its tests: a rule can stop being reachable, or be tested by a fixture that no longer exercises it.

Track C's component table defaulted component 6 (structuring) to *port* VIctory's `structure.rs` and `emit/threading.rs`. The C4 design and this slice instead start an independent, staged pass. The forces:

- AMD's RDNA2 ISA and DXIL's rules are the specified sources of truth; the decoder is generated from AMD's XML and the IR interface is emax's (`ir::Function`, `ComputeInterface`).
- The test substrate is synthetic: encoder-built programs, the test-only HLSL oracle and `dxil.dll` validation (ADR 0005), and WARP for behaviour (ADR 0004). No game shaders are needed to prove a stage.
- Wave width, VCC and whole-wave observations belong to C6 (ADR 0004); memory ordering belongs to C5. Structuring touches both.
- The earlier compiler components — C1's decoder, C2's IR and C3's straight-line lowering — are outside this decision. Some of them adapt or port VIctory code under the Track C decision table; their provenance is unchanged.

## Decision

Write the C4 structurizer independently, from the AMD RDNA2 ISA, DXIL's constraints, emax's existing interfaces and synthetic fixtures, and land it in four stages. "Independently" means no adapted code from VIctory's structuring component; C1–C3 keep their existing provenance.

1. **Stage one: generic uniform control flow.** One lowering for any reducible IR CFG whose conditional branches are `s_cbranch_scc0/1` on an `s_cmp_eq_u32` in the same block, with no EXEC/VCC/M0/trap-register access. A proof runs P1–P12 in a fixed order before anything is emitted; the normative list is in `2026-12-02-phase1-c4-structurizer-design.md`. The emission writes one DXIL block per IR block, one `i32` DXIL phi per live IR phi (liveness through instruction reads and phi arguments), and one shared return. It replaces the uniform-diamond recognizer and `counted.rs`.
2. **Stage two: acyclic per-lane structuring.** EXEC becomes a per-lane `i1` SSA value; mask writes (`v_cmpx`, `s_and_saveexec`, `s_andn2`, restores) are evaluated symbolically; `s_cbranch_execz/execnz` skips are projected onto per-lane branches at stage one's joins. The EXEC `if/else` proof retires onto it. `v0` becomes the group-local ID, which introduces per-lane values and the first real uniformity rule.
3. **Stage three: divergent loops.** Back edges taken while any lane is active, exit masks, break and continue, and the RDNA loop idioms such as `s_cbranch_execnz` back edges.
4. **Stage four, with C6.** VCC branches, wave64 `_b64` mask pairs, wave-wide observations, irreducible input after the IR's node splitting, and multiple exits inside loops.

**C5 follow-on.** C5's memory-ordering contract for loops is a separate follow-on, not part of stage four. It also covers the cross-invocation RAW/WAW hazard the C3 and C4 specs already record.

**Why uniform control flow comes first.** On the uniform path every value is invocation-uniform, so no mask algebra and no uniformity rule are needed; the proof is a short ordered rule list, each rule with a reachable negative control. Emission then produces the back end every later stage targets: a reducible CFG whose branches carry conditions. EXEC projection is a translation *into* that back end and needs per-lane SSA values on top of it, so it cannot precede it.

**Why uniform control flow comes before wave64 and VCC.** Wave64 mask pairs and VCC branches need stage two's per-lane mask representation, and they are owned by C6's whole-wave pass, which alone classifies width and sets `[WaveSize(64)]` (ADR 0004). Starting there would couple every rule to wave width and to a memory-ordering contract that C5 has not fixed, and WARP cannot run `[WaveSize(64)]`, so the differential harness could not check it (ADR 0004). The same order lets a title shader that needs wave64 be refused loudly until its stage lands rather than approximated.

**Owner acceptance.** Does the owner accept this staged approach, with stage one landing now and stages two to four as separate slices, before this branch merges?

## Alternatives considered

- **The full structurizer in one slice** (EXEC removal, divergent loops, irreducible input, wave64): rejected. The design is not settled, and wave-width coupling (C6) plus memory ordering (C5) are too much for one reliable implementation pass. It would also have no intermediate gate where a proven back end could be checked on WARP before the mask algebra is added.
- **Porting VIctory's structuring component** (`structure.rs`, `emit/threading.rs`), Track C's earlier default for component 6: rejected. The component is coupled to VIctory's IR, its threading emitter, its binding model and its wave assumptions; adopting it means adopting its inputs and its 15 tests, and its correctness would rest on upstream tests rather than on emax's ordered rules with mutation-style controls. It also cannot be split along the C5 and C6 boundaries. Porting stays the documented fallback if this path cannot meet stage one's instruction-count gate.
- **Another hand-proved shape** (a nested loop, say): rejected. It adds a fourth bespoke proof, which the counted-loop review already showed drifts from its tests, and it does not move toward the general pass: it would be another recognizer to delete when stage one lands.

## Consequences

- Positive:
  - One generic lowering replaces two bespoke proofs, and every rule has a negative control that fails when the rule is disabled.
  - Stages two to four have their emission back end from stage one, so each later slice adds mask reasoning rather than restructuring.
  - All proof inputs remain synthetic and the oracle stays independent (ADR 0005), so a stage can be proved without game data.
- Negative:
  - Until stage two, the generic path refuses EXEC programs and the canonical EXEC `if/else` keeps its hand proof.
  - Until stage three, divergent loops are refused loudly; until stage four with C6, VCC branches and wave64 programs are refused loudly. Title shaders of those shapes do not compile until their stage lands.
  - Stage one is measured against the hand paths' instruction counts; a regression blocks it and triggers the port fallback rather than shipping slower code.
- Neutral:
  - The uniform-diamond recognizer and `counted.rs` are retired by the generic path.
  - The EXEC `if/else` stays until stage two.
  - C1–C3 are untouched and their provenance is unchanged; no new dependency and no `EMAX_*` switch.
- The owner must accept this ADR before the branch merges.

## How to revisit

ADRs are immutable once committed. If this decision turns out wrong, write a superseding ADR that cites what changed.

Reopen it if stage one cannot match the hand paths' instruction counts (then port VIctory's component 6, under a new ADR), if a later stage cannot be expressed on stage one's emission contract, if C5 or C6 force a different stage order, or if the owner rejects the staged approach.
