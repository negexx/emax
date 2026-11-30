# OpenCode prompt for Phase 1 C2b shader containers

Use this handoff after reviewing the [design](../specs/2026-11-30-phase1-c2b-shader-container-design.md) and [plan](2026-11-30-phase1-c2b-shader-container.md). Select **OpenCode Go · DeepSeek V4.1 Flash · max** in a fresh build session, then paste the prompt below. The installed OpenCode v2.4.2 lists `opencode-go/deepseek-v4.1-flash` and accepts `provider/model#variant` on `opencode run --model`. [OpenCode model variants](https://opencode.ai/docs/models/#variants) · [OpenCode agent model selection](https://opencode.ai/docs/agents/#model)

To launch from the planning checkout in PowerShell, attach this file and select the same variant explicitly.

```powershell
opencode run --model 'opencode-go/deepseek-v4.1-flash#max' --file 'docs/superpowers/plans/2026-11-30-phase1-c2b-shader-container-opencode-prompt.md' 'Execute the C2b prompt in the attached file.'
```

```text
Coordinate Phase 1 C2b, the packed native compute shader container slice for emax. This handoff is the owner's instruction to execute the linked design and plan.

Planning checkout: C:\Users\dagda\Downloads\nex\emax
Read these files and .opencode/workflow.md before dispatching work:
- docs/superpowers/specs/2026-11-30-phase1-c2b-shader-container-design.md
- docs/superpowers/plans/2026-11-30-phase1-c2b-shader-container.md
- docs/superpowers/plans/2026-11-30-phase1-c2b-shader-container-opencode-prompt.md

Use codex/phase1-c2b-shader-container in its own Windows worktree from current origin/main. The design was checked at 1789f6f22f7e. Record the resolved origin/main SHA and inspect changes since that baseline in shader, formats and shader-tests. Check any existing worktree before using it. Bring only these three planning documents into the isolated worktree and commit them there. Leave the planning checkout, A3, Track B and Phase 2 worktrees alone. Keep unrelated Cargo.lock changes when moving to a newer base.

Use opencode-go/deepseek-v4.1-flash#max for the coordinator, each implementation worker, each task reviewer and re-reviewer, and the fresh final branch reviewer and re-reviewer. Every remediation worker uses the same selector. The project agents inherit the parent model when they have no override. Confirm the effective provider, model and variant from the actual OpenCode session or configured role and record it with the session ID for each dispatch. A role's own prose claim does not verify its routing. Use a fresh session with the selector explicitly pinned if the current session has the wrong model or a role loses max. If you cannot verify max after correcting the configuration or session, report which role is pending. Use the existing agent permissions and leave global/project agent definitions unchanged.

Use Superpowers subagent-driven development for Tasks 1 and 2 in order. Launch a fresh implementer with its task number, file ownership, exact starting SHA and acceptance cases. Require actual RED and green evidence. The implementer commits the task on the feature branch according to .opencode/workflow.md. Launch a fresh read-only reviewer with the exact task range, design, acceptance assertions and evidence. Require APPROVE or REQUEST_CHANGES. On findings, dispatch a fresh max worker and then a fresh max reviewer for the updated range. Advance only after approval and the plan's verification gates. The one approved dependency edge is from emax-shader to the existing emax-formats crate through workspace dependencies.

Implement the supported DXBC/DXIL/XDAT/XBCH/FSSM path in the design. Check spans and ambiguity in their immediate layer, cap decompression before calling inflate_exact, preserve its exact output and checksum behavior, and keep record offsets distinct from part offsets. Return owned little-endian words, wave width, declared VGPRs, group dimensions and raw RSRC2. The first slice accepts a single packed compute entry with empty resource tables. The test supplies its own binding layout. Keep the raw compute translator callable as it is today. Use synthetic fixtures and verify the source attribution against the pinned public reference. Follow the project's ctx7 rule before adding calls to external APIs.

Use the existing WARP oracle and pinned PC DXC/validator. Prove the raw and parsed paths each produce the exact translated output and the complete expected 256-word readback window. Record the mismatched-code and mismatched-HLSL controls from the plan, then restore the intended inputs. Run the C3/C4 regressions and the exact final gate commands, including feature-enabled lint and the generated test-title selection. Report which commands ran, their exit codes and counts, adapter and SDK prerequisites, and any unexecuted check. Keep game data, raw reports and shader captures out of OpenCode and the branch. Leave any pending snapshot for the owner.

After both task ranges are approved, dispatch a fresh read-only branch-reviewer under opencode-go/deepseek-v4.1-flash#max. Give it the design, plan, actual origin/main base SHA, exact candidate SHA, full diff, task verdicts, and command evidence. Review bounds and overlap across layers, missing versus unsupported cases, exact inflate reuse, metadata and binding separation, and test independence. Have it run the final gates and return an explicit APPROVE or REQUEST_CHANGES for the exact SHA, with critical and important findings, file and line references, command results and a closest-look list for independent review. If the role cannot run commands, a separate shell-enabled session at the same selector can execute them on the same clean SHA. Identify that runner and supply its results to the branch reviewer. Resolve blocking findings and repeat the verification and fresh whole-branch review on the new SHA.

At handoff, report the worktree path, branch, base and final HEAD, clean status, commit list, task ranges and verdicts, effective provider/model/variant per role, review rounds, actual verification results, final DeepSeek branch verdict, closest-look list, and any gaps. Stop at the local handoff. Push, PR creation and merge require a separate owner request.
```
