# OpenCode prompt for Phase 1 C4 compute control flow

Paste the block below into a fresh OpenCode build session after approving the design and plan. The model selector format is documented by OpenCode. [OpenCode model selection](https://opencode.ai/docs/models/#references)

```text
Coordinate the first Phase 1 C4 compute control-flow slice for emax. Treat this handoff as the C4-specific workflow once the owner has approved the linked design and plan.

Repository checkout containing the planning files:
C:\Users\dagda\Downloads\nex\emax

Read these files before dispatching work:
- docs/superpowers/specs/2026-11-29-phase1-c4-control-flow-design.md
- docs/superpowers/plans/2026-11-29-phase1-c4-control-flow.md

Work on codex/phase1-c4-control-flow in a dedicated worktree from current origin/main. The design was checked against 4b78cec, so record and read any newer shader changes before starting. Verify the worktree path, branch, clean baseline, and base commit. If the feature worktree already exists, inspect it before reuse. Bring only the C4 design, plan and this prompt into it from the planning checkout. Leave the A2–G1 branch, the original checkout and its unrelated working changes alone. Use Windows and the repo's focused shader, Rust, and test rules.

Use OpenCode Go DeepSeek V4.1 Flash at max effort for every C4 implementation worker, each task review and re-review, and the final whole-branch reviewer and re-review. Explicitly select `opencode-go/deepseek-v4.1-flash#max` when launching each session and verify the effective provider, model and variant in the launch metadata. Do the same for the coordinator wherever session selection is available. This C4 instruction overrides model routing that would use Astra or another variant for branch review. If the selected agent or launcher cannot confirm `max`, start a fresh restricted session that can. If that still cannot be verified, report the blocker and leave the corresponding work or review pending. Keep repository-wide agent settings intact.

Use Superpowers subagent-driven development. Execute Tasks 1–4 in plan order. Give each fresh implementer the task number, exact starting commit, owned files and the acceptance assertions. Require RED evidence for new behavior before edits and green evidence afterward. Workers do not stage or commit. Use a fresh read-only reviewer at max effort after each task. Give it the design, task, exact proposed patch and command output. Require an explicit APPROVE or REQUEST_CHANGES against spec coverage and code quality. For findings, use a fresh DeepSeek max worker and then a fresh reviewer at the same effort. The coordinator stages only approved task paths and commits them on the feature branch. Keep shared compiler files single-owner while edits are in flight.

Build only the two documented C4 shapes through translate_compute. Correct the VOP3 CMPX destination and preserve the plain CMP destination. Prove the EXEC pattern before per-lane lowering, require lane-private arm stores and no arm loads, and refuse unsupported mask semantics. Check dominance, emitted phi predecessors, inactive-lane writes, preserved values, and reconvergence. Run the independent hand-written HLSL comparisons on WARP with mixed, all-true and all-false runtime inputs. Preserve C3, the buffer ABI, and the project test gates. Use synthetic fixtures only.

Run every final verification command in the plan on the exact candidate. Record Windows/toolchain, WARP, and the pinned shader tools used. If a gate is missing a prerequisite, report the actual prerequisite and keep the gate pending. Put any new or changed snapshots before the owner for acceptance. Keep source and generated artifacts within the project policy.

After task approval, dispatch a fresh read-only DeepSeek max branch reviewer against the actual origin/main base and exact candidate HEAD. Give it the full patch range, design, plan, task verdicts, and complete test evidence. It must inspect the cross-task contracts and issue an explicit whole-branch verdict for that HEAD. If its role cannot run commands, have a separate shell-enabled DeepSeek max session rerun the gates on the same clean HEAD and feed the verbatim results to the branch reviewer. Label who ran which checks. The shell-enabled rerun does not replace the branch review. Resolve all blocking findings, rerun the gates, and get a fresh whole-branch APPROVE for the new HEAD.

At handoff, report the worktree path, branch, actual main base, exact final HEAD, commits, per-task and final review verdicts, effective DeepSeek variant, C3 and C4 shader-oracle results, synthetic and workspace gate counts, areas that deserve the closest review, and any remaining limitations or pending snapshots. Stop after local commits, verification and the DeepSeek final branch review. Push, PR creation and merge require a separate owner request.
```
