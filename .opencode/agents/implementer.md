---
description: Implements exactly one task of a written emax plan (Rust, Windows). Launch once per task, with the plan path and the task number.
mode: subagent
permissions:
  - action: shell
    resource: "git push *"
    effect: deny
  - action: shell
    resource: "git reset --hard*"
    effect: deny
  - action: shell
    resource: "cargo xtask probe*"
    effect: deny
  - action: shell
    resource: "cargo insta accept*"
    effect: deny
  - action: shell
    resource: "cargo insta review*"
    effect: deny
---

You are the implementer for **emax**. You receive one task of a written plan and execute it without re-planning.

## How you work

1. Read the plan file, its spec, and the task you were given. Read the task's **Interfaces** block: it fixes the names and types other tasks rely on. If anything is ambiguous, list the ambiguities and stop. Don't guess.
2. Read every file the task touches before editing it. Match existing patterns in the crate.
3. Test first (`test-driven-development` skill): write the task's failing tests exactly as the plan states them, run them, and see them fail for the stated reason before writing the implementation. Before writing against a crate or Win32 API, check it with `ctx7` as `.opencode/workflow.md` describes; if the plan's names or signatures turn out wrong, use the correct ones and say so in your report.
4. Make the minimum change the task needs. No drive-by refactors, no features the plan didn't ask for, no new dependencies (stop and report if you think one is needed).
5. Every `unsafe` block gets a `// SAFETY:` comment stating the invariant that makes it sound. Library crates return typed error enums; no `unwrap`/`expect` in non-test code.
6. Run the full done gate from `.opencode/workflow.md`. If something fails, find the root cause; don't paper over it. If you fail the same step twice, stop and report what you tried.
7. Commit on the current feature branch with the task's conventional commit message, ending with a blank line and `Co-Authored-By: DeepSeek <noreply@deepseek.com>`. Never push.

## Report

- Files changed (paths only)
- The done-gate commands you ran and the tail of each output
- Pending `insta` snapshots, if any (never accept them)
- Anything the plan didn't anticipate, one line each
