# OpenCode and Codex prompts for Phase 1 Track B synthetic first frame

Use these prompts after reviewing the [design](../specs/2026-11-29-phase1-track-b-first-frame-design.md) and [implementation plan](2026-11-29-phase1-track-b-first-frame.md). In OpenCode, select **OpenCode Go DeepSeek V4.1 Flash at max effort** (`opencode-go/deepseek-v4.1-flash#max`) before starting. The checked-in role profiles on the planning baseline omit model overrides. Verify the effective model and effort from session metadata because local settings can override inherited defaults. [OpenCode agent model selection](https://opencode.ai/docs/agents/#model) · [OpenCode model variants](https://opencode.ai/docs/models/#variants)

## OpenCode implementation, task reviews and final branch review

```text
Coordinate the approved Phase 1 Track B synthetic first-frame slice for emax using Superpowers subagent-driven development and the repository's OpenCode workflow. The product gate is exact pixel readback of two generated clears on WARP through the G1 submission spine, plus a native DXGI smoke run that presents 120 generated frames through that same direct queue. Use no game build files, shader compiler, assets, or Xbox ABI assumptions.

Branch: codex/phase1-track-b-first-frame
Planned base: f546722 on main (C4 and A2–G1 merged)
Planning checkout: C:\Users\dagda\Downloads\nex\emax
Suggested implementation worktree: C:\Users\dagda\Downloads\nex\emax-track-b-first-frame
Planning files:
- docs/superpowers/specs/2026-11-29-phase1-track-b-first-frame-design.md
- docs/superpowers/plans/2026-11-29-phase1-track-b-first-frame.md
- docs/superpowers/plans/2026-11-29-phase1-track-b-first-frame-opencode-prompt.md

Read the spec and plan, .opencode/workflow.md, .claude/CLAUDE.md, and the applicable Rust, GPU and test rules. Use the dedicated Windows worktree and leave the original checkout, A3, other worktrees and the stash alone. Verify the worktree, branch and code base before editing. Pin the full origin/main commit used as the base. If origin/main advanced, reconcile the updated base against the plan's file ownership before coding and report the change. Copy only the three approved planning files into the worktree if needed and commit them together there. Keep all work local.

Use opencode-go/deepseek-v4.1-flash#max for the coordinator, every implementation/fix worker, every task reviewer and the final branch reviewer. Verify the effective model and variant in the session metadata for each dispatch. If a role cannot run at the requested model and variant, report the exact blocker and stop that role before substituting. The separate owner-side whole-branch review for this branch is in Codex, as described below. Do not use /ship.

For Tasks 1 and 2, dispatch one fresh implementer at a time on the exact pinned task start SHA. Include the task, Interfaces block, allowed files and required test evidence. Have the implementer record the red test, make the scoped fix, run targeted and applicable repository checks, and commit with the plan's message and the role's DeepSeek co-author trailer. Verify the pinned windows 0.62 bindings as required by the repo workflow. Keep the offscreen path runnable on hosted WARP and keep the new example opt-in.

After each task, dispatch a fresh read-only reviewer on the exact task start and end SHAs. Provide the spec, that task, and the verification evidence. Require APPROVE and green task checks before the next task. Resolve blockers through a fresh worker, then have a fresh reviewer review the entire revised task range. Keep a record of repeat reviews and of each task adding unsafe, assembly or runtime-written code.

After both tasks, run the full Windows gate from the plan, including its generated test-title selection, default WARP suite, feature-on tests, Clippy, example build and snapshot status. Run the same-HEAD interactive WARP smoke and early-close check on a Windows desktop. If available, repeat the smoke on hardware and report the results separately. Desktop verification requires observing the expected visible color changes and getting the actual 120 successful presents, both buffer indices, successful post-Present drain, and healthy validation/device state. A compiled example, headless run, occluded window or early close does not satisfy successful presentation. If interactive desktop access is missing, report the acceptance item as pending and preserve the branch for the operator to run it.

Dispatch a fresh, read-only branch-reviewer with opencode-go/deepseek-v4.1-flash#max. Provide the full base and candidate SHAs and have it independently read the entire diff and rerun the executable gates. Focus on command-queue identity, GPU resource ownership from recording through private-fence retirement, row pitch and byte ranges, failure and timeout outcomes, true Present success accounting, buffer selection and resource states, handling close while work is live, final queue drain ordering, and bounded DRED diagnostics. Verify that the default workspace test runs offscreen and that the extra feature lints and builds. Distinguish the reviewer's observed desktop evidence from evidence supplied by the operator. A missing acceptance check remains open even when static review is favorable.

Resolve blocking findings and obtain a fresh DeepSeek final branch verdict and gate on any new candidate. Handoff must include the absolute worktree, branch, pinned base, exact final HEAD, clean status, commits, per-task ranges/verdicts, effective models and efforts, repeated review rounds, unsafe areas, gate results with test counts, windowed WARP and early-close evidence, optional hardware evidence, and pending checks or snapshots. Include a concise list of areas for the Codex reviewer to inspect first. Stop at handoff for the independent Codex review. Leave push, PR creation, merge and snapshot acceptance to the owner.
```

## Independent final branch review in Codex

Use a fresh Codex review at **GPT-6.2 Sol, high effort**, the same routing used for the earlier C4 review. Fill in the exact OpenCode handoff values. The Codex review follows DeepSeek's whole-branch review on the same commit.

```text
Independently review the full Phase 1 Track B synthetic first-frame branch using GPT-6.2 Sol at high effort. Verify effective model and effort before reporting the result. If that routing is unavailable, say so explicitly.

Worktree: <absolute implementation worktree from OpenCode>
Branch: codex/phase1-track-b-first-frame
Pinned PR base SHA: <full base SHA from OpenCode>
Candidate SHA: <exact full DeepSeek-reviewed HEAD>
OpenCode evidence: <handoff with commands, results and DeepSeek verdict>

Verify the checkout, clean tracked state, ancestry, pinned base and candidate. Read the design and implementation plan under docs/superpowers. Review the full diff and relevant surrounding G1 code independently of DeepSeek's conclusions. Where possible, rerun the default offscreen WARP check and the feature-on tests, lint and build. Check the desktop evidence for the same SHA, including the actual 120 S_OK presents, advancement through both buffers, visible two-color output, successful post-Present drain, healthy debug/device status, and the separately recorded early-close run. Reproduce on an interactive Windows desktop if available and distinguish what you ran from inherited evidence.

Prioritize the raw Windows and DXGI lifetime boundaries. Check the private queue identity, submission ordering, terminal ticket and retirement semantics, timeout behavior, readback padding and bounds, back-buffer index and PRESENT transitions, use of S_OK instead of generic HRESULT success, COM and HWND teardown after an ordered drain, and the bounded DRED output. Check that the smoke process can report an incomplete run without using the title-side ABI or changing the default build.

Review read-only. Report actionable findings in severity order with file and line, trigger and effect. Record the actual verification commands and results, any remaining acceptance blockers, and an APPROVE or REQUEST_CHANGES verdict for the exact candidate SHA. Do not edit, commit, accept snapshots, push, open a PR or merge. If the candidate changes, return it to OpenCode for a fresh DeepSeek review before the next Codex review.
```
