---
name: freeze
description: Limit Edit/Write/NotebookEdit to one or more directories for this checkout (e.g. a single crate), until /unfreeze.
argument-hint: "<dir> [<dir>...]   (no argument: show the current scope)"
---

# /freeze — Limit edits to a directory

Arguments: `$ARGUMENTS`

- No arguments: run `node .claude/hooks/edit-scope.mjs show` and report the scope.
- Otherwise: run `node .claude/hooks/edit-scope.mjs set "<dir>" ["<dir>" ...]`, quoting each directory the user gave as its own argument (paths may contain spaces), and report what it printed.

While a scope is set, the `edit-scope` PreToolUse hook denies any Edit, Write or NotebookEdit outside it. The game folder (`EMAX_GAME_DIR`, `game/`, `dumps/`) is denied whether or not a scope is set.

## Rules

- The hook enforces the scope for the edit tools. Nothing enforces the rules below; they are instructions, and breaking them defeats the guard.
- The scope binds you and every subagent in this checkout. If a task needs a file outside the scope, stop and tell the user; never edit the state file or run `clear` yourself to get around a denial.
- The hook guards the edit tools only. Do not use Bash (`sed -i`, redirects, `cp`) to change files outside the scope either — that defeats the point.
- The scope lives in `.claude/state/edit-scope` (gitignored) and persists across sessions until `/unfreeze`.
