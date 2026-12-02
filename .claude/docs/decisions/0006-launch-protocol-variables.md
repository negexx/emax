# ADR 0006 — Launch-protocol variables are not switches

**Status:** Accepted
**Date:** 2026-12-03

## Context

`EMAX_BOOT` carries the path of the private `emax-boot.json` descriptor from `emax-launcher` to `emax-host`. The launcher sets it only on the child's environment; the host reads it once and scrubs it before any title code runs. It is transport: the title never sees it, and it never selects behaviour for an operator.

The switch rule in `CLAUDE.md` and `.claude/docs/conventions.md` says every `EMAX_*` switch is listed in `emax-core`'s switch registry with an owner and an expiry, and becomes a default or is deleted within one release. `EMAX_BOOT` cannot follow that rule. Its lifetime is the launcher↔host protocol, not a release cycle: deleting it at a review date would break the pair while the host still reads it. Giving it a placeholder expiry would put a review date in the registry that no operator decision can ever meet.

The registry test still has to account for every `EMAX_*` name, or an unregistered variable could sit beside a registered one unnoticed. So the name needs a registry entry; what it must not have is a switch's expiry.

## Decision

Define a **protocol variable** as an `EMAX_*` name that is:

1. set only by the launcher in production; a test may set it only to stand in for the launcher or exercise the host's scrub;
2. scrubbed from the environment before any title code runs;
3. never read as user configuration;
4. listed in `PROTOCOL_VARIABLES` with an owner and a purpose.

`PROTOCOL_VARIABLES` lives beside `SWITCHES` in `crates/emax-core/src/switches.rs`, and the registry tests take the union of both lists when they check the `EMAX_*` prefix and uniqueness. A protocol variable therefore has **no expiry**. Its lifetime is the launcher↔host protocol: it ends when that protocol changes, not at a release review.

`EMAX_BOOT` is the first protocol variable, owned by `emax-launcher`, with its purpose recorded as today.

Expiry belongs to operator configuration that changes observable behaviour, where "becomes a default or is deleted within one release" is a meaningful promise. A transport variable has no such promise to keep: the operator never chooses it, and removing it is a protocol change that the launcher and host must make together.

## Alternatives considered

- **Keep `EMAX_BOOT` in `SWITCHES` with an expiry:** rejected. The expiry would be a date no operator decision can act on, and the registry would imply the variable is configurable. The switch tests would also keep checking it as configuration it is not.
- **Give protocol variables an expiry field anyway, for symmetry:** rejected. Nothing can retire them at that date except a protocol change, so the field would be noise that invites deleting the transport while the host still reads it.
- **Leave protocol variables out of every registry:** rejected. Then no test accounts for the `EMAX_*` name, and a protocol variable that later starts being read as configuration would look like an ordinary unregistered switch.
- **Carry the descriptor through an inherited handle instead of the environment:** rejected here. A handle would be a separate transport change with its own inheritance and lifetime rules; this ADR only classifies the environment variable the transport already uses.

## Consequences

- Positive: every `EMAX_*` name is still accounted for, the switch registry keeps a meaningful expiry for operator configuration, and `EMAX_BOOT` can evolve with the launcher↔host protocol without a false expiry.
- Negative: there are two registries to consult, so a reader must know which one a name belongs to. A protocol variable that starts being read as configuration must be reclassified as a switch and given an expiry.
- Neutral: no new dependency and no runtime behaviour change; the launcher already sets `EMAX_BOOT` and the host already scrubs it.

## How to revisit

ADRs are immutable once committed. If this decision turns out wrong, write a superseding ADR that cites what changed.

Reopen it if a protocol variable is ever read as configuration, if an operator is ever expected to set one directly, or if the launcher↔host transport moves off environment variables.
