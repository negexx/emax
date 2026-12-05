# emax

> Project memory for Claude Code. Loaded automatically into every session.
> Keep this file under ~200 lines — it's always in context.

## What this project is

emax is a from-scratch Xbox Series → Windows PC compatibility layer, written in Rust, that runs a title's native x64 code on the PC: a custom PE loader binds its imports, the console libraries (kernelx, D3D12.X, XGameRuntime, audio) are reimplemented or passed through to Windows, RDNA2 shaders are recompiled to DXIL, and D3D12 draws. The design follows `.claude/docs/architecture.md`, which is distilled from the audit `Xbox Series → PC compatibility layers architecture audit.md` in the repo root. Target: GTA VI (Xbox Series 1.0.2.1) at a steady 30 fps on Windows with an AMD RDNA2+ GPU, stable over 4-hour sessions, plus at least one second title from the first month. NVIDIA comes later (roadmap phase 6).

## Stack

- **Language:** Rust (stable, edition 2024), Cargo workspace with crates split by layer
- **Platform / bindings:** Windows 11 x64 only; `windows` crate (Microsoft windows-rs) for D3D12, DXGI, Win32
- **Graphics:** D3D12 (Agility SDK), shaders emitted directly as DXIL — no DXC at run time
- **Diagnostics:** `tracing` + Tracy layer (frame analysis) + in-memory ring-buffer layer (crash reports)
- **Tests:** `cargo-nextest` (runner) + `insta` (snapshot assertions)
- **Lint/format:** `cargo clippy` (`-D warnings`) + `rustfmt`
- **CI:** GitHub Actions — hosted `windows-latest` with WARP; self-hosted AMD runner for GPU gates (`.claude/docs/ci-runner.md`)
- **Research scripts only:** Python, under `tools/research/` — nothing that runs at game time
- **Licence:** GPL-3.0-or-later (lets us reuse VIctory, Five Star Recomp and Leonida code with credit; never XCL code, which is GPL-2.0-only)

## How to run things

| Task | Command |
|------|---------|
| One-time tools | `cargo install cargo-nextest cargo-insta --locked` |
| Fetch deps | `cargo fetch` |
| Typecheck | `cargo check --workspace --all-targets` |
| Test | `cargo nextest run --workspace` |
| Doctests (nextest skips them) | `cargo test --doc --workspace` |
| Snapshot review | `cargo insta review` |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` |
| Format check | `cargo fmt --all -- --check` |
| No-game-data policy | `cargo xtask policy` |
| Install the policy pre-push hook | `cp tools/hooks/pre-push "$(git rev-parse --git-common-dir)/hooks/pre-push"` (once per clone; covers all worktrees, PowerShell form in `.claude/docs/conventions.md`) |
| Supply chain (advisories, licences, sources) | `cargo deny check` |
| Coverage, pure crates (nightly for branches) | `cargo +nightly llvm-cov nextest --branch -p emax-core -p emax-pe -p emax-formats --summary-only` |
| Mutation testing, pure crates (slow) | `cargo mutants -p emax-core -p emax-pe -p emax-formats -j 3` |
| Fuzz (nightly) | `cargo run --manifest-path fuzz/Cargo.toml --bin seeds -- fuzz/corpus`, then `cargo +nightly fuzz run pe_parse fuzz/corpus/pe_parse -- -max_total_time=60` |
| Build | `cargo build --workspace --release` |
| Run a title | `cargo run -p emax-launcher --release -- <title-dir>` (TBD — launcher CLI shape decided in phase 1) |
| Inspect a title | `cargo run -p emax-launcher -- inspect <title-dir>` → `report.json` |
| Limit edits to a crate | `/freeze crates/<name>` … `/unfreeze` (hook: `.claude/hooks/edit-scope.mjs`; tests: `node --test .claude/hooks/edit-scope.test.mjs`) |
| Second-model review | `/codex-review [base]` — GPT-6.2 Sol, high effort, your Codex login; sends the diff to OpenAI (needs `npm i -g @openai/codex`) |

GPU tests run on WARP by default; set `EMAX_TEST_ADAPTER=hw` to run them on the real card. Tests that need game files are skipped unless `EMAX_GAME_DIR` is set, and never run on hosted CI.

## Architecture at a glance

```
crates/
  emax-core      shared types, address math, config profiles
  emax-diag      tracing setup: Tracy layer, ring-buffer crash layer, frame log
  emax-pe        PE/COFF parsing (no OS calls)
  emax-loader    child-process loader, import binding table, TLS carrier, KERNELBASE file hooks + COW overlay
  emax-hle       kernelx, XGameRuntime passthrough, XAudio2/Opus passthrough, D3D12.X front end
  emax-gpu       D3D12 backend: memory ownership, heaps, descriptors, submission, pipelines, replay
  emax-shader    RDNA2 decoder (generated from AMD ISA XML) → SSA → structured per-lane IR → DXIL
  emax-formats   zlib/BCPack decompression (BCPack tables from a user file), texture detiling, XMA2
  emax-title-*   small per-title crates; the only place title-specific code may live
  emax-launcher  binary: launch, inspect, report.json
xtask/           policy check, codegen, replay tooling
tools/research/  Python one-off scripts
```

Memory model: CPU-written and streamed title memory stays in place (`OpenExistingHeapFromAddress`, 4 GiB windows); GPU-only/GPU-hot data lives in VRAM as 64 KiB pages; ownership tracked per resource, copies only at fence boundaries. Recording and submission run on their own threads from day one. Deeper notes: `.claude/docs/architecture.md`; decisions: `.claude/docs/decisions/`.

## Conventions

- Every `unsafe` block has a `// SAFETY:` comment stating the invariant; crates set `#![deny(unsafe_op_in_unsafe_fn)]`
- Title-specific behaviour goes in `emax-title-*`, never in platform crates — a fix only one title exercises is suspect until a second title confirms it
- No new `EMAX_*` env switch without an expiry: it becomes a default or is deleted within one release; supported combinations are named profiles in `emax-core`
- The game folder is read-only: all writes go through the copy-on-write overlay
- Every phase gate is a measured number (frame time, soak hours, VRAM) recorded in the PR — not a judgement
- Library crates return typed error enums; catch-all errors only in `emax-launcher` and `xtask`
- Conventional commits: `feat: fix: chore: refactor: docs: test: perf:`

See `.claude/docs/conventions.md` for the full list; path-scoped rules live in `.claude/rules/`.

## Model dispatch

Pick the tier that matches the task's complexity, not the biggest model available.

| Task | Model | Effort |
|------|-------|--------|
| Trivial — search, read, copy, simple lookups | Haiku 5.5 | — |
| Code implementation — ALWAYS by default (`implementer`) | Haiku 5.5 | xhigh |
| Complex code implementation only — real logic across modules, schemas, auth, payments | Sonnet 5.5 | high |
| Code review — every completed task (`reviewer`, mandatory) | Sonnet 5.5 | high |
| Planning, architecture, brainstorming (`planner`, `/plan`) | Opus 5.5 | medium |
| Final branch review — before PR/merge (`branch-reviewer`, mandatory) | Opus 5.5 | medium |

**Escalate** Haiku 5.5 → Sonnet 5.5 for an implementation step only when it carries real logic across several modules, or Haiku failed typecheck/tests twice on it — re-dispatch `implementer` with the Agent tool's `model: "sonnet"` override. Length or file count alone is not complexity. In this project, memory ownership, the shader compiler's structuring/DXIL passes, the loader's TLS/import binding and submission threading count as complex by default.

**Reviews are not optional.** Every task gets a Sonnet 5.5 `reviewer` pass before it's marked done; every branch gets an Opus 5.5 `branch-reviewer` pass before the PR is opened.

Never drive a main session on Haiku 5.5. Never skip either review step to save time.

## Code discovery

Three tools, each for what it answers best. The main session and every subagent follow this; full rules in `.claude/rules/code-navigation.md`.

| Need | Tool |
|------|------|
| Definition, references, implementations of a Rust symbol; type at a position; incoming/outgoing calls | `LSP` tool (rust-analyzer, plugin `rust-analyzer-lsp`): compiler-accurate |
| Where is X when you don't know the name; crate structure; cross-crate impact; dead code | codebase-memory graph: `search_graph`, `get_architecture`, `trace_path`, `query_graph`, `get_code_snippet` |
| Exact text: import names in rule tables, `EMAX_*`, error strings, config, markdown, lockfiles | ripgrep (`Grep` tool) |

Before changing or removing a `pub` item, take its references from `LSP`, never from the graph alone: the graph misses uses through function pointers, the import `ROWS` tables, vtables and macros. Always Read a file before editing it.

## Skills — when to invoke

Invoke the skill BEFORE acting. A ≥1% chance it applies means you MUST invoke it. Subagents have the `Skill` tool and use it the same way.

| Situation | Skill |
|---|---|
| Bug / test failure / device removed / crash | `superpowers:systematic-debugging` |
| New feature or subsystem — before any code | `superpowers:brainstorming` |
| Multi-file task (feature, refactor, crate split) | `superpowers:writing-plans` |
| Non-trivial logic (address math, decoder, IR passes, BCPack) | `superpowers:test-driven-development` |
| Plan with multiple independent tasks | `superpowers:subagent-driven-development` |
| 2+ tasks with no shared state | `superpowers:dispatching-parallel-agents` |
| Before claiming done / before commit or PR | `superpowers:verification-before-completion` |
| Task complete — request review | `superpowers:requesting-code-review` (→ `reviewer`, Sonnet 5.5) |
| Acting on review feedback | `superpowers:receiving-code-review` |
| Feature branch complete | `superpowers:finishing-a-development-branch` (→ `branch-reviewer`, Opus 5.5) |
| Any code exploration | `codebase-memory` (graph tools instead of Grep) |
| Writing against a crate API (`windows`, `tracing`, `insta`…) | `context7-mcp`, or the `ctx7` CLI |
| Hard architectural or tradeoff decision | `llm-council` |
| Ending a session with work pending | `handoff` |

## Available agents

- **`researcher`** (Haiku 5.5): "where does X happen?" / "how does crate Y work?" — fast lookups before planning
- **`planner`** (Opus 5.5, medium): implementation plans with strategy, trade-offs, risks
- **`implementer`** (Haiku 5.5, xhigh; override to Sonnet 5.5 high for complex steps): executes a written plan
- **`reviewer`** (Sonnet 5.5, high): per-task review for correctness, `unsafe` soundness, conventions
- **`branch-reviewer`** (Opus 5.5, medium): final whole-branch review before the PR; `/ship` runs `/codex-review` (GPT-6.2 Sol, high) beside it as an independent second-model pass, never instead of it
- **`edit-scope` hook** (PreToolUse on Edit/Write/NotebookEdit): always blocks the game folder; with `/freeze` set, blocks edits outside the scoped dirs. Never clear the scope yourself to get past a denial

## What "done" means

1. `cargo check --workspace --all-targets` passes
2. `cargo nextest run --workspace` and `cargo test --doc --workspace` pass
3. `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --all -- --check` pass
4. `cargo xtask policy` passes (no game data, keys or binaries in the tree)
5. New behaviour has a test; shader/IR changes have a differential test or an `insta` snapshot
6. Perf claims carry a before/after number from the frame log or Tracy, same scene and machine
7. Reviewed by `reviewer` (Sonnet 5.5); before the PR, whole branch reviewed by `branch-reviewer` (Opus 5.5) via `/ship`

## Don't

- Don't commit or upload game files, decrypted dumps, BCPack tables, SDK headers, keys or captured frames containing title memory — not to git, CI artifacts, issues or logs
- Don't ship or write any decryption or copy-protection circumvention; the layer only consumes files the user supplies
- Don't copy code from XCL (GPL-2.0-only) — reimplement from its documented ideas
- Don't name the project or crates after a specific publisher's game; per-title crates stay small and generic in shape
- Don't run DXC in the shipping path; an HLSL path exists only as a test oracle
- Don't tile-map into a heap opened with `OpenExistingHeapFromAddress` (removes the device)
- Don't remove the release-build bound on indirect arguments (unbounded records of 2^24 vertices lost the device in VIctory)
- Don't add an `EMAX_*` switch without an entry in the switch registry and an expiry
- Don't commit `.env*` or push to `main` directly — PRs only
- Don't add dependencies without justifying them in the commit message

## External references

- Audit and roadmap: `Xbox Series → PC compatibility layers architecture audit.md` (repo root)
- Reference projects: github.com/fxceless/victory-fork, github.com/xcl-dev/xcl, github.com/ThatRecompDev/five-star-recomp, github.com/ubiquitarianism/leonida
- D3D12: learn.microsoft.com `OpenExistingHeapFromAddress`; DirectX-Specs `HLSL_SM_6_6_WaveSize.md`; AMD AGS SDK
