# OpenCode prompt for Phase 1 Track B title-side graphics entry

Review the [design](../specs/2026-11-30-phase1-track-b-title-entry-design.md) and [implementation plan](2026-11-30-phase1-track-b-title-entry.md). In a fresh OpenCode session select **OpenCode Go · DeepSeek V4.1 Flash · max** and paste the prompt below. You can also attach this file from the planning checkout in PowerShell.

```powershell
opencode run --model 'opencode-go/deepseek-v4.1-flash#max' --file 'docs/superpowers/plans/2026-11-30-phase1-track-b-title-entry-opencode-prompt.md' 'Execute the Track B title-side graphics entry prompt in the attached file.'
```

```text
Implement Phase 1 Track B synthetic title-side graphics entry for emax. This handoff is the owner's instruction to execute the linked design and plan.

The only allowed model and effort is `opencode-go/deepseek-v4.1-flash#max`. Use it for the coordinator, every implementation or remediation worker, every task reviewer and re-reviewer, and every final whole-branch reviewer and re-reviewer. Before a role acts, verify its effective provider, model, and max variant through OpenCode session metadata. Record the effective routing and session ID in the handoff. If a role cannot be verified at that exact selector, stop that role and report the blocker. No substitutions or lower-effort fallback. Leave project and global agent configuration unchanged.

Planning checkout `C:\Users\dagda\Downloads\nex\emax`
Branch `codex/phase1-track-b-title-entry`
Suggested worktree `C:\Users\dagda\Downloads\nex\emax-track-b-title-entry`
Design baseline `84f13e15c18e` (full SHA in the execution ledger)

Read `.opencode/workflow.md`, `.claude/CLAUDE.md`, applicable loader/HLE, Rust and test rules, and these files from the planning checkout.

- `docs/superpowers/specs/2026-11-30-phase1-track-b-title-entry-design.md`
- `docs/superpowers/plans/2026-11-30-phase1-track-b-title-entry.md`
- `docs/superpowers/plans/2026-11-30-phase1-track-b-title-entry-opencode-prompt.md`

Resolve and record the full `origin/main` SHA at execution. If it advanced, inspect changes in the plan's owned paths before selecting the base. Verify any existing worktree's branch, HEAD, and tracked status before reuse. Bring only the three listed planning files into the isolated worktree and commit them there. Leave the planning checkout, C2b, the Phase 2 memory-budget branch, other worktrees, and the stash alone.

Use Superpowers subagent-driven development for the two tasks in order. Give each fresh worker its task, exact start SHA, file ownership, interfaces, and acceptance tests. Require the focused tests to demonstrate the expected failure before implementation and pass afterward. Run the applicable checks and commit only scoped files. Give each fresh read-only task reviewer the design, task, exact start and end SHAs, and verification evidence. Require APPROVE or REQUEST CHANGES. Resolve Critical and Important findings with a fresh max-effort worker and obtain a fresh review of the revised range before advancing.

1. Generate the isolated `graphics-fixture` at `target/test-titles/graphics/basic.exe`. The ordinary and overlay artifacts retain their import inventories. Verify the parsed import tables, the exact mode tokens, and the declared Windows x64 call shape for the synthetic fixture.
2. Reuse the existing `Rule::Stub` path for exactly `d3d12_xs.dll!D3D12XboxCreateDevice`. Return `E_NOTIMPL`, leave caller arguments and output untouched, and count the call in the existing report. Prove the checked return and one call at the normal loading policy and under forced relocation. Verify the persisted report through the shipped launcher. Prove that the unknown graphics import still produces a verified terminal trap with matching status and that lookalike mode arguments do not invoke either graphics import.

Keep the work on generated inputs and within the approved paths. Use the existing binder, thunk emitter, and report schema. The fixture checks a diagnostic refusal and does not establish a device, a COM layout, or any real-title behavior. A5 still requires its own verified terminal evidence. Follow the repository's Windows PowerShell toolchain and pinned API verification rules. Any snapshots produced remain pending for the owner.

Run the implementation plan's full Windows gate on the exact final candidate, including generation, the ignored generated-title selection, graphics-feature fixture Clippy, and the persisted CLI evidence. Record commands, exits, test counts, and any missing prerequisite.

Dispatch a fresh read-only final branch reviewer at `opencode-go/deepseek-v4.1-flash#max`. Give it the design, plan, pinned base SHA, exact candidate SHA, full range, task verdicts, and executable evidence. It independently reviews the entire diff and reruns the final gate. Prioritize exact module and symbol matching, fixture isolation, explicit argument token matching, return and counted invocation evidence, forced relocation, unknown-import terminal confirmation, and persisted report behavior. Require APPROVE or REQUEST CHANGES for the exact SHA. Resolve blocking findings with a fresh worker, rerun the gate, and obtain a fresh whole-branch review on the revised SHA. Both roles use the same selector.

Hand back absolute worktree path, branch, pinned base and exact final HEAD, tracked status, commits, task ranges and verdicts, model and variant metadata for every role, review rounds, actual gate results and counts, final DeepSeek verdict, and a short list of the files to inspect first. Stop at local owner handoff. Do not push, open a PR, merge, or accept snapshots.
```
