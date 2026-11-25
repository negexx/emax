# .claude/ — AI Workspace

This directory is the operating manual for AI coding agents working on **emax**, the Xbox Series → PC compatibility layer. Humans can read it too, but it's optimized for agent consumption.

## Layout

| Path | Purpose | Committed? |
|------|---------|------------|
| `CLAUDE.md` | Project memory loaded into every session | yes |
| `settings.json` | Permissions, model default, format hook, env | yes |
| `settings.local.json` | Personal per-developer overrides (e.g. your `EMAX_GAME_DIR`) | **no** (gitignored) |
| `commands/` | Project slash commands (`/plan`, `/verify`, `/ship`) | yes |
| `agents/` | Subagent definitions (researcher, planner, implementer, reviewer, branch-reviewer) | yes |
| `rules/` | Path-scoped rules: Rust, GPU, shader compiler, loader/HLE, tests, CI workflows | yes |
| `skills/` | Project-specific skills not worth promoting global | yes |
| `memory/` | Cross-session agent memory | **no** (gitignored, per-developer) |
| `docs/` | Architecture, conventions, CI runner hardening, ADRs | yes |

## How to use this workspace

### As a human
- Edit `CLAUDE.md` whenever a project rule changes — that's how Claude learns
- Put machine-specific values (game path, adapter choice) in `settings.local.json` `env`, never in committed files
- Write a new ADR in `docs/decisions/` for every non-obvious choice; the audit's recommendations are ADR 0002
- Set up the self-hosted AMD runner only by following `docs/ci-runner.md`

### As Claude
- Read `CLAUDE.md` first (it's auto-loaded anyway)
- Consult `docs/architecture.md` and `docs/conventions.md` before introducing new patterns
- Use `/plan` for any change touching 3+ files
- Use `/verify` before claiming a task is done — then get a Sonnet 5.5 `reviewer` pass; `/ship` adds the Opus 5.5 `branch-reviewer` pass
- Explore code through the codebase-memory graph tools, not Grep — see `CLAUDE.md` → Code discovery
- `settings.json`'s `hooks` key runs `cargo fmt --all` after every edit once `Cargo.toml` exists

## Conventions for editing this folder

- Keep `CLAUDE.md` under 200 lines — it's always in context
- ADRs are immutable once committed (write a new one to supersede)
- Slash command files use frontmatter: `name`, `description`, `argument-hint`
- Subagents are scoped — one job, clear deliverable, narrow tool allowlist
- Quote every glob in a rule's `paths:` list

## Updating

To re-scaffold or fold in newer template versions, run the `bootstrap-claude-workspace` skill again — it diffs against existing files and asks before overwriting.
