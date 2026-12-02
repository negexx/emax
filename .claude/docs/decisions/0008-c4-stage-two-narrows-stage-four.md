# ADR 0008 — C4 stage two narrows stage four

**Status:** Proposed
**Date:** 2026-12-02

## Context

ADR 0007 staged the C4 structurizer. Its stage two was acyclic per-lane structuring, and its
stage four, run with C6, owned wave64 `_b64` mask pairs, VCC branches, whole-wave observations,
width classification and `[WaveSize(64)]`, irreducible input, and multiple exits inside loops.

The stage two design (2026-12-02) changes what stage two needs. A DXIL invocation is one RDNA
lane, so it only needs its own bit of every lane mask. Bitwise mask operations act lane by lane,
and `v_cmp`/`v_cmpx` write the same per-lane predicate into both halves of a wave64 pair.
Per invocation, a bitwise mask operation is therefore width-independent: width only matters to
operations that observe the whole wave (`s_bcnt1`, `s_ff1`, `v_readfirstlane`, DPP,
`ds_swizzle`, a mask used as data), and those stay refused.

Leaving wave64 pairs to stage four would keep the hand-written EXEC `if/else` proof alive until
C6, and stage two would cover wave32 only. That contradicts the design's goal of one proof and
one lowering for both widths, and it keeps a bespoke proof whose drift from its tests is what
stage one exists to remove.

## Decision

Narrow ADR 0007's stage list as follows:

- **Stage two** takes bitwise wave64 `_b64` mask pairs and VCC/SGPR compare results as mask
  sources, and retires the EXEC hand path for both widths.
- **Stage four, with C6** keeps VCC branches, whole-wave observations, width classification and
  `[WaveSize(64)]`, irreducible input, and multiple exits inside loops.

ADR 0007 is not edited; this ADR narrows it.

## Alternatives considered

- **Keep wave64 `_b64` mask pairs in stage four:** rejected. It keeps the EXEC hand path for
  wave64 until C6 and gives stage two two width paths, where the per-invocation mask algebra
  needs no second path at all.
- **Keep the EXEC hand path for the shapes it covers and add stage two beside it:** rejected.
  Hand-written proofs drift from their tests (ADR 0007), and a second lowering doubles the
  instruction-count and differential surface for the same shape.
- **Take all of ADR 0007's stage four into stage two:** rejected. VCC branches, whole-wave
  observations, width classification and `[WaveSize(64)]` are C6's, and stage two's differential
  harness cannot prove wave-width classification.

## Consequences

- Positive: one lowering serves wave32 and wave64, and the EXEC hand path is deleted for both
  widths instead of surviving until C6.
- Negative: stage two absorbs wave64 pair handling earlier than ADR 0007 planned, which widens
  stage two's scope and its risk; unequal wave64 halves and every whole-wave observation are
  refused loudly until stage four.
- Neutral: stage four loses wave64 mask pairs from its list and keeps its other items; the
  stage order and the other stage boundaries are unchanged.

## How to revisit

ADRs are immutable once committed. If this decision turns out wrong, write a new ADR that
supersedes this one — don't edit this in place.

Reopen it if canonical equality of wave64 pair halves cannot be proved sound, if a real title
needs a whole-wave observation before stage four, or if C6 forces width classification into
stage two.
