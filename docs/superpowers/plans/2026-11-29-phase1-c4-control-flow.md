# Phase 1 C4 Compute Control Flow Implementation Plan

> **For agentic workers:** Use Superpowers `subagent-driven-development` to execute this plan task by task. Steps use checkboxes for tracking. Use the [OpenCode implementation prompt](2026-11-29-phase1-c4-control-flow-opencode-prompt.md) for model routing and reviews.

**Goal** Lower a uniform SCC diamond and a canonical EXEC `if/else` from synthetic RDNA2 compute code to validated DXIL.

**Architecture** Prove each supported CFG shape before emitting DXIL. Use existing dword lowering inside each arm, with explicit per-invocation branches and correct register values at the join. Verify output with a separate HLSL program on WARP.

**Tech stack** Rust stable, Windows x64, RDNA2 decoder and SSA, existing DXIL emitter, pinned DXC and `dxil.dll`, D3D12 WARP and nextest.

**Spec** [C4 compute control-flow design](../specs/2026-11-29-phase1-c4-control-flow-design.md).

## Global constraints

- Synthetic inputs only. Preserve `translate_compute` and `ComputeInterface`, C3 single-block behavior, and the existing buffer ABI. New forms use `[N, 1, 1]`, `1 <= N <= 1024`.
- Emit native DXIL with the existing emitter. Pinned DXC is test-only. No new dependency, GPU or loader changes, wave intrinsics, or `[WaveSize(64)]` for the supported forms.
- Refuse unsupported code with a typed error and useful dword PC. Match project policy, Windows toolchain, Rust and test rules. The owner reviews any snapshots.
- Implement and review tasks in order. Task 3 reuses the uniform lowering infrastructure from Task 2. The oracle fixture follows Task 3 and uses the public compiler entry point. Keep one owner per file during a task.

## Review focus

- `v_cmpx` versus plain `v_cmp`, with one- and two-dword EXEC and VOP3 destination bits that would expose the wrong write. Task 1.
- Values and CBV handles first requested in one arm that are also needed in another arm or at the join. Actual predecessor IDs must match typed phi edges. Task 2.
- An empty then mask, an empty else mask, an aliasing saved register, an external edge, and scalar work inside the region. Task 3.
- Interleaved DXIL arms with lane-shared addresses or cross-arm loads must be refused. Task 3.
- Per-lane stores and preserved VGPRs on paths that do not assign them. Use runtime inputs and hand-computed output slots to expose skipped work, stray writes, and missing reconvergence. Tasks 3–4.
- Comparisons and memory operations follow the intended region. A correct final register value alone cannot prove masked memory behavior. Tasks 3–4.

## File ownership

| Task | Files |
|---|---|
| 1 | `crates/emax-shader/src/ir/mod.rs`, `crates/emax-shader/src/isa/sp3.rs`, `crates/emax-shader/tests/ir_snapshots.rs` |
| 2 | `crates/emax-shader/src/lower/mod.rs`, new `crates/emax-shader/src/lower/control_flow.rs`, `crates/emax-shader-tests/tests/lower_validate.rs`, and `crates/emax-shader/src/dxil/bitcode.rs` for the phi layout edge check if it is missing. |
| 3 | `crates/emax-shader/src/lower/{mod.rs,control_flow.rs}` and `crates/emax-shader-tests/tests/lower_validate.rs` |
| 4 | `crates/emax-shader-tests/src/harness.rs`, new `crates/emax-shader-tests/tests/differential_c4.rs` |

### Task 1 — Correct VOP3 compare-to-EXEC effects

**Interface** Keep the `ir::build` and SP3 interfaces. Later tasks consume `Inst::reads`, `writes`, `exec_mask`, and `preserved` with the corrected register effects.

- [ ] In `ir_snapshots.rs`, add `cmpx_writes_exec_in_vopc_and_vop3`. Encode both forms explicitly and use a non-EXEC encoded `VDST` for the VOP3 form. For wave32 and wave64 assert exactly the expected EXEC dword writes, no ordinary SGPR write, dependence on the old EXEC, and consumption of the new EXEC by the following masked VGPR write. Add a plain VOP3 `v_cmp` targeting an encoded SGPR as a control.
- [ ] Add a SP3 unit test with the same explicitly selected VOP3 forms. Assert that CMPX displays EXEC according to the existing SP3 notation and plain CMP displays the encoded scalar destination. Run the specific tests and capture the VOP3 failures before changing code.
- [ ] Correct the VOP3 destination/effects and formatter. Use the existing mask and register-width conventions. Leave generated ISA code alone. Rerun the focused tests and `cargo nextest run -p emax-shader`. Resolve snapshot differences through the project snapshot workflow if any baseline changes.
- [ ] Review and commit as `fix: model VOP3 compare-to-EXEC destinations`.

### Task 2 — Lower the uniform SCC diamond

**Consumes** `ir::Function`, `Block::preds`, `Phi`, `Inst`, and existing `Term`, `Module::phi`, and `Module::set_phi`.

**Produces** An internal `lower::control_flow` path with `pub(super) fn try_build(function: &ir::Function, iface: &ComputeInterface) -> Result<Option<Built>, ShaderError>`. `Ok(None)` delegates to C3 only for its original single-block `End` candidate. `Err` carries all control-flow refusals. Task 3 extends this same entry point.

- [ ] Add `uniform_diamond_validates_with_entry_values_used_in_both_arms` in `lower_validate.rs`. Build a forward SCC diamond using `s_cmp_eq_u32` on runtime SGPRs and distinct dword values in the arms, then use the joined value in a store. Have the same root input first requested in one arm and reused on the sibling path and at the join. Include both SCC branch polarities in unit assertions. Prove that phi inputs match the actual DXIL predecessor edge and that mixed integer/float dword definitions are converted on their incoming edges if permitted by the C3 subset.
- [ ] Add focused refusals for a malformed target and an unsupported backedge/SCC producer. Run the focused shader and DXIL validation tests before implementation and capture the existing multi-block refusal.
- [ ] Add a phi layout regression in `dxil/bitcode.rs` or the existing optimizer/bitcode tests. Prove removed predecessors are dropped from the phi or folded with it. If a malformed edge reaches the writer, assert a typed error instead of the existing `u64::MAX` fallback. Keep writer changes limited to this edge check.
- [ ] Recognize and prove the forward shape, including uniform operands and branch polarity. Lower supported instructions in emitted blocks, with root handle, entry dwords and any local ID in a dominating position. Use one bit for SCC and normalized `i32` at joins. Collect edges from the emitted CFG and terminate each block once before final optimization. Keep unused incoming values lazy or unmaterialized if that preserves the dominance invariant. Keep the original C3 single-block path intact.
- [ ] Rerun focused tests and `cargo nextest run -p emax-shader -p emax-shader-tests`. Validate the multi-block DXIL and check that straight-line instruction-count expectations and the C3 baselines still pass.
- [ ] Review and commit as `feat: lower uniform compute diamonds to DXIL`.

### Task 3 — Lower the canonical EXEC diamond

**Consumes** Task 1's EXEC effects and Task 2's control-flow entry point, branch and join emission, and dominating inputs. **Produces** Support for the specified EXEC sequence behind the same `translate_compute` API.

- [ ] Add `exec_diamond_validates_with_a_preserved_lane_value` in `lower_validate.rs`. Use eight invocations, preinitialize the result VGPR, overwrite on the then path only, generate stores in both arms, and store the result after the join. Exercise both mask widths, with VOP3 used for at least one fixture. Assert valid DXIL and no wave-size requirement. Add a lowerer-level check that the native memory instructions are in their selected branch blocks before optimization. Verify a failing RED run.
- [ ] Add focused negative tests in `control_flow.rs` for mask-width mismatch, mismatched saved register, predicate modifiers, scalar work inside an arm, an extra edge into the region, an uninitialized value needed after the join, and a non-1D group. Also reject a mask modification outside the recognized region, an arm load, a lane-shared store address, intersecting store ranges, and a wrapping offset. Pin the typed error category and a relevant PC. Use test fixtures with a well-formed CFG where checking unsupported semantics.
- [ ] Match the exact CFG, opcodes, operand widths and saved-mask dataflow in the design before emission. Take true and false lane paths from the same entry state. Use only the permitted mask bookkeeping and ensure a wave with no then work still reaches the else path. Read original values on edges without a write and eliminate unnecessary merges for values dead at the join. Restore the entering invocation population for the final block. Prove each accepted memory address against its window, role, local-X stride, and group bounds. Keep real branch guards on arm stores. No wave-wide fallback.
- [ ] Rerun the focused tests, DXIL validator, and the C3 suites. Verify error tests reject in the intended control-flow layer, rather than accidentally failing decode or validation.
- [ ] Review and commit as `feat: lower a canonical EXEC compute diamond`.

### Task 4 — Prove per-invocation behavior on WARP

**Consumes** `translate_compute`, `hlsl::compile`, `Harness`, and the same test buffer and root bindings used by C3. **Produces** `Harness::run_with_hlsl(&self, code: &[u32], iface: &ComputeInterface, input: &[u32], roots: &[u32], source: &str) -> Result<(Vec<u32>, Vec<u32>), HarnessError>` in the test crate, plus differential fixtures. Existing harness calls retain their behavior.

- [ ] Add `c4_uniform_diamond_matches_hlsl_in_both_directions` and `c4_exec_diamond_matches_hlsl_and_preserves_inactive_values`. Use encoder-built programs with proper dword branch offsets. In the uniform case, change root data to choose both arms; both write different dwords observed at the join.
- [ ] For EXEC, use `[8, 1, 1]`, hand-written HLSL `SV_GroupThreadID.x`, and eight input dwords (`0` is true). Run alternating, all-zero and all-one input. Set each lane's pre-branch value to `100 + i`; the then arm changes it to `200 + i`, the else arm leaves it intact. Write `1` from the then arm to output word `i` and `2` from else to word `8 + i`. Write the joined value to word `16 + i`. Assert all 256 output dwords match each other and the independently computed expectation, including untouched zero entries. Run wave32 and wave64 source variants without requesting a physical wave width. The oracle uses ordinary HLSL branch semantics and shares no region recognition, instruction translation, or SSA with the implementation.
- [ ] Run the new fixtures to show the harness lacks the requested test-source entry point. Extend the harness to reuse input validation, native translation, DXIL validation, DXC compilation, resource setup, both dispatches, and debug-layer drain. Keep the current C3 generated HLSL route. Caller-supplied HLSL belongs in the test crate.
- [ ] Check that the expected-result assertions would catch an unconditional arm store, dropped restore, and a wrong preserved input. Verify the focused and full `shader-oracle` suite with the existing validator and GPU debug checks. Review and commit as `test: prove C4 lane control flow on WARP`.

## Final verification and handoff

Use the Windows checkout verified in the OpenCode prompt. Record exact base and HEAD, adapter, toolchain, focused test counts, and non-green or skipped checks. WARP is the required C4 differential adapter for this slice. Run the final gate on the reviewed HEAD after any fix.

```powershell
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
cargo nextest run -p emax-shader-tests --features shader-oracle --profile ci
cargo clippy -p emax-shader-tests --all-targets --features shader-oracle -- -D warnings
```

Use CI's pinned shader tool setup if the shader-oracle prerequisite is absent. Inspect pending snapshots before calling the gate green. A fresh DeepSeek V4.1 Flash `max` branch reviewer checks the complete feature diff, both independent oracles (existing C3 and hand-written C4 HLSL), IR/CFG legality, lane preservation, optimizer behavior, refusals, and the exact gate output. Capture fixes and re-review before handing over the feature branch.
