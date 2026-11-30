# OpenCode and Codex prompts for Phase 1 A3 overlay integration

Use the OpenCode prompt after owner review of the [design](../specs/2026-11-29-phase1-a3-overlay-integration-design.md) and [plan](2026-11-29-phase1-a3-overlay-integration.md). Select **OpenCode Go DeepSeek V4.1 Flash · max** (`opencode-go/deepseek-v4.1-flash#max`) in the coordinator session before starting. The checked-in agent profiles omit a model override, so they inherit the session's model. Verify the effective model and variant for each role at dispatch. [OpenCode Go catalog](https://docs.opencode.ai/docs/go/) · [OpenCode agent model selection](https://opencode.ai/docs/agents/#model) · [OpenCode variants](https://opencode.ai/docs/models/#variants)

## OpenCode implementation and DeepSeek review

```text
Coordinate the approved Phase 1 A3 overlay integration for emax. Use Superpowers subagent-driven development and the repository's OpenCode workflow. The product gate is a generated title that exercises its bound KERNELBASE file imports in two child processes, retains writes and a whiteout on reopen, and leaves an OS-enforced read-only install byte-identical.

Branch: codex/phase1-a3-overlay-integration
Planned code baseline: 7fb5390, the merged A2–G1 title-memory lifetime commit on main.
Planning checkout: C:\Users\dagda\Downloads\nex\emax
Planning files:
- docs/superpowers/specs/2026-11-29-phase1-a3-overlay-integration-design.md
- docs/superpowers/plans/2026-11-29-phase1-a3-overlay-integration.md
- docs/superpowers/plans/2026-11-29-phase1-a3-overlay-integration-opencode-prompt.md

Read .opencode/workflow.md, .claude/CLAUDE.md, and applicable path-scoped rules. Use a dedicated Windows Git worktree for this branch. Reuse it if already prepared. Verify the repository, absolute worktree path, branch, clean starting state and base. Compare the planned base to origin/main. If origin/main advanced, record and reconcile the updated base against the approved file ownership before coding, then pin the actual full base SHA. Keep C4 and the G1 evidence checkout independent. Copy only the three approved planning files from the original checkout if they are absent on the branch. Commit them together on the feature branch before implementation. Keep all work local.

Use opencode-go/deepseek-v4.1-flash#max for every implementer, every task reviewer, and the final branch reviewer. Check the actual effective model and variant for each dispatch. If the specified model or variant cannot run, report the exact problem before changing it. The final outside review named in the repository workflow is GPT-6.2 Sol at high effort in Codex for this branch.

For Tasks 1–4, dispatch a fresh implementer with the exact task, input interfaces, allowed files and pre-task SHA. One writer per checkout. The worker records the failing oracle, implements, runs the focused checks and the repository done gate, and commits only the task's paths using the plan's message and the DeepSeek co-author trailer required by the agent profile. Use ctx7 for the pinned bindings as the repository workflow specifies and verify the synchronous raw Win32 ABI. Run PowerShell with the Windows toolchain.

After each task, dispatch a fresh read-only reviewer on the exact start and end SHAs. Give them the spec, task, diff, and verification evidence. Require an independent acceptance and code-quality review and the workflow's gate. On REQUEST_CHANGES, assign a DeepSeek fix worker, rerun the affected tests and gate, and obtain a fresh review of the entire revised task range. Record which tasks needed another round and which added unsafe, assembly or runtime-written code.

Preserve the default launch and direct host. The new launch path is explicit and uses the original overlay root spelling for checked mount. Prove refusal before title execution and no native path fallback. Review the exclusive ownership of raw handles, per-handle close versus I/O, the actual last-error result, case-equivalent leases and read-only base behavior. Keep the baseline generated title independent of the overlay build. Use synthetic fixtures only. Leave snapshot decisions with the owner. Follow the repository exclusions for heap probes and ignored tests.

After all tasks are approved, run the plan's full Windows gate and generated-title suite. Dispatch a fresh read-only branch-reviewer at the same DeepSeek model and variant on the full diff from the pinned origin/main base to exact HEAD, including the planning files. Review the cross-task path from CLI through descriptor, child mount, binder, ABI, handle ownership, and the ACL fixture. The reviewer independently runs the prescribed gate and checks both success and refusal evidence. Fix all blocking findings, repeat the required gates, and get a fresh whole-branch review of the revised exact candidate. Distinguish a blocked check from a passing check.

Return the absolute worktree path, branch, pinned full base and HEAD SHAs, clean status, full commit list, task ranges and verdicts, review rounds, the final branch review, and command results with exit codes and test counts. Include the ACL denial probes, both child outcomes, the refusal and no-overlay controls, unresolved issues, and files or lines for the Sol reviewer to inspect first. Stop at handoff for the independent Codex review. Keep the branch local, with no push, PR or merge.
```

## Independent Sol review in Codex

Open Codex on the implementation worktree after OpenCode supplies its handoff. Select GPT-6.2 Sol at high effort. Paste the following with the recorded worktree path, base SHA, final HEAD SHA, and handoff.

```text
Independently review Phase 1 A3 overlay integration using GPT-6.2 Sol at high effort.

Worktree: <absolute implementation worktree>
Branch: codex/phase1-a3-overlay-integration
Pinned base SHA: <base from OpenCode handoff>
Candidate SHA: <exact DeepSeek-reviewed HEAD from OpenCode handoff>
Evidence: <OpenCode handoff>

Verify the checkout, ancestry and exact candidate. Read the A3 integration design and plan under docs/superpowers, then inspect the entire pinned-base-to-candidate diff and relevant surrounding code. Independently check the private bootstrap and aliases, refusal ordering, default behavior, raw ABI and last error, native handle lifetime and close races, core leases and side-effect boundaries. Inspect the generated-title IAT evidence, ACL denial probes on the launch identity, two-process persistence, whiteout, and before/after bytes. Run the targeted Windows acceptance checks and any additional focused checks needed for your findings. Record which commands actually ran and their results.

Review read-only. Lead with actionable findings by severity, with file and line, trigger, effect, and missing verification where relevant. Give an APPROVE or REQUEST_CHANGES verdict for the exact candidate SHA and identify any verification blockers. If fixes are needed, return findings to OpenCode for implementation and a renewed DeepSeek branch review, then review the new SHA in Codex. Leave integration to the owner.
```
