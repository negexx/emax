# ADR 0005 — Test-only HLSL oracle and `dxil.dll` validation

**Status:** Proposed — needs the user's acceptance before the rest of track C3 merges.
**Date:** 2026-11-27

## Context

ADR 0004 §5 fixed DXC as a probe tool only and said the HLSL test oracle that
`.claude/rules/shader-compiler.md` requires needs its own ADR and a policy change for where DXC
may live. Track C3 needs that oracle now.

The shipping compiler writes DXIL directly: no DXC, and no validator, run at game time. The
container is unsigned, with a hash computed over its own contents (spec part 2, "Signing is
settled"). Nothing on the shipping path may load `dxcompiler.dll` or `dxil.dll`.

C3 still cannot be proved correct without two things it must not ship:

- an **independent implementation** of the C3 instruction subset, so the lowering and its
  oracle can disagree visibly instead of sharing a mistake (spec decision 5);
- the **DXIL validator**, which is the only check that the bitcode and container we write are
  structurally valid before WARP ever sees them (spec decision 10).

The spec's builder-check decision 2 chose the shape: a test-only crate,
`crates/emax-shader-tests`, `publish = false`, never a dependency of a shipping crate, owning the
oracle and the validator behind a feature. This ADR records that decision and the policy and CI
that enforce it, so the user can accept or reject it before Tasks 7–10 merge.

## Decision

1. **One test-only crate, `crates/emax-shader-tests`.**
   - `publish = false`; nothing in the workspace may depend on it (enforced by policy below).
   - It depends on `emax-shader` (the compiler under test) and `emax-gpu` (device creation for
     the WARP harness). Neither crate depends on the other today, so depending on both is acyclic.
2. **One feature, `shader-oracle`, off by default.**
   - It enables the `windows` crate's `Win32_Graphics_Direct3D_Dxc` namespace. Without the
     feature the crate contains no DXC call and no validator call.
   - The feature is the only switch for the oracle: no manifest other than
     `crates/emax-shader-tests/Cargo.toml` may name it, and it is never in that manifest's
     default features.
3. **The oracle is independent by construction.**
   - Its instruction semantics are written from AMD's RDNA2 ISA text in
     `oracle/semantics.rs`, which imports no lowering code (only the ISA types); a test asserts
     that. It emits a `switch (pc)` dispatcher in HLSL, compiled at test time with the pinned
     DXC (`cs_6_6`).
   - A core set of programs also carries hand-computed expected values, and VIctory's VALU test
     cases with explicit expected values are reused as ground truth.
4. **Pinned binaries, loaded by full path.**
   - `dxcompiler.dll` and `dxil.dll` come from the pinned DXC 1.9.2609.5 record in
     `xtask/sdk-pins.txt`, unpacked into `target/sdks/dxc-1.9.2609.5/bin/x64/`.
   - Both are loaded by absolute path with the same pinned-load rules as `emax-gpu`'s
     `probe/dll.rs`: never by name through the system search path, so a different DXC on the
     machine cannot silently stand in.
5. **Hosted CI runs the oracle.** After the cached `cargo xtask fetch-sdks` (which restores and
   re-hashes the pinned archives), the hosted job runs
   `cargo nextest run -p emax-shader-tests --features shader-oracle --profile ci`. The oracle
   tests are not part of a plain `cargo nextest run --workspace`, which runs without the feature.
6. **Policy enforces the boundary.** `cargo xtask policy` adds four findings:
   - `ShaderOracleOutsideItsCrate`: `shader-oracle` named by any manifest other than
     `crates/emax-shader-tests/Cargo.toml`.
   - `ShaderOracleInDefaultFeatures`: `shader-oracle` in that manifest's `default = [...]` list.
   - `DependsOnShaderTests`: any other `Cargo.toml` naming `emax-shader-tests` (a dependency on
     a manifest that names the crate, not on the string in prose or `Cargo.lock`).
   - `ShaderTestsPublishEnabled`: `crates/emax-shader-tests/Cargo.toml` does not carry
     `publish = false`.

### Why this does not put DXC on the shipping path

- A cargo feature is compile-time and additive, and this one is off by default:
  `cargo build --workspace --release` builds the crate without DXC, and the release binaries
  never contain the crate at all because no shipping crate depends on it (policy-enforced).
- `dxil.dll` is the validator, not the compiler. It validates test programs; it never signs or
  rewrites shipped DXIL, which is unsigned with a self-computed hash.
- The oracle's HLSL is compiled inside the test binary at test time. It is a second opinion, not
  a fallback compiler.
- The binaries are fetched into `target/sdks/` from the pinned, hash-checked archives and are
  never committed or redistributed.

## Alternatives considered

- **Hand-computed expected values only, no oracle:** covers registers for a handful of programs
  but not memory/addressing, and a lowering bug like a swapped window and offset would be
  invisible wherever the test author made the same assumption. Rejected; kept as a supplement.
- **Compare against the console SDK's DXC (as VIctory does):** needs the console SDK, which emax
  must never use or ship, and assumes the console compiler agrees with the hardware. Forbidden.
- **A separate repository for the oracle:** keeps DXC out of this tree by construction, but
  splits the differential tests from the compiler they test, and lets the two drift between
  runs. Rejected.
- **Run the oracle manually only, never in CI:** C3's gate would depend on a developer having
  the DLLs and remembering to run it. Hosted WARP is exactly the environment the oracle is
  cheap enough for. Rejected.
- **Link DXC always and gate at run time behind a switcher:** a run-time switch is weaker than
  a compile-time absence, and the project forbids new env switches without an expiry. Rejected.

## Consequences

- Positive:
  - The compiler gets an independent second implementation and the DXIL validator from C3's
    first landing, not after a title misbehaves.
  - The shipping crates stay free of the oracle crate and of any dependency on it: the boundary
    is a feature plus a policy check, not a convention.
  - The oracle follows the same pinned-load rules as `emax-gpu`'s probe DLL loader, so the
    trusted-binary rules apply the same way in both places.
- Negative:
  - Hosted CI depends on the pinned DXC download for the oracle job; a missing or re-pinned
    archive fails the job loudly, by design.
  - Oracle tests are skipped by a plain `cargo nextest run --workspace` and must be run with
    `--features shader-oracle` (the CI step does).
  - A test-only crate adds a second place where compiler behaviour can lag the lowering; the
    differential tests are what keep the two honest.
- Neutral:
  - WARP runs at 4 lanes, so the oracle cannot cover width-dependent programs until the
    phase 6 split pass; those stay hardware-only, as ADR 0004 already records.

## What this requires

- The user accepts this ADR (Status becomes Accepted) before Tasks 7–10 merge.
- `crates/emax-shader-tests` stays `publish = false`, test-only, and the only manifest that
  names `shader-oracle`; `cargo xtask policy` enforces all three.
- Hosted CI keeps `cargo xtask fetch-sdks` followed by
  `cargo nextest run -p emax-shader-tests --features shader-oracle --profile ci`.
- Any future need for DXC outside a test (a shader cache, a tool) is a new ADR, not an edit to
  this one.

## Acceptance question

Does the user accept a `publish = false`, test-only `crates/emax-shader-tests` crate that alone
may load the pinned DXC (`dxcompiler.dll`) and DXIL validator (`dxil.dll`) behind a
`shader-oracle` feature — a crate no shipping crate depends on — as the independent oracle and
validator for the shader compiler tests, with hosted CI running those tests?

## How to revisit

ADRs are immutable once committed. If this decision turns out wrong, write a superseding ADR
that cites what changed. Reopen it if the pinned DXC cannot be fetched reproducibly, if WARP
cannot run the oracle (ADR 0004's WARP table is the re-check), or if a shipping crate ever needs
the validator at run time.
