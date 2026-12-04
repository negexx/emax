# Code navigation: LSP, graph, ripgrep

Applies to the main session and every subagent, in every crate. Each tool answers a different question; use the one that
answers yours, and cross-check when a decision depends on the answer.

## Which tool

| Question | Tool | Why |
|----------|------|-----|
| Where is this symbol defined? Who references it? Which types implement this trait? What is the type here? Who calls this / what does it call? | `LSP` tool (rust-analyzer) | Resolves names the way the compiler does: traits, generics, re-exports, macro output, `cfg(test)` |
| Where does X happen when you don't know the name? How is this crate laid out? What is affected across crates? What looks dead? | codebase-memory graph (`search_graph` with `query`/`semantic_query`, `get_architecture`, `trace_path`, `query_graph`, `get_code_snippet`) | Ranked search and whole-repo structure without reading files |
| Exact text: an import name in a rule table, an `EMAX_*` name, an error string, a test name, config, markdown, lockfiles, research output | ripgrep (`Grep` tool, or `rg`) | Exact, always current, sees non-Rust files |

## Rules

1. **References before a change.** Before changing the signature or behaviour of a `pub` item, or deleting or narrowing it,
   take its references from `LSP`. Never rely on the graph alone: it misses uses where a function is passed as a value. In
   this repo that means the import `ROWS` tables (every HLE entry point), the `acphal` vtables, `windows::core::link!`
   declarations and classifiers passed to helpers (for example `classify_default_import` handed to `census_modules`).
2. **"No callers" is a lead, not proof.** Confirm a graph result of no or few callers with `LSP` references, or with `rg` for
   the name, before acting on it.
3. **The graph index is per checkout path and goes stale.** In a worktree, run `index_status` for that path. If it is missing,
   or its `head_sha` is not the checkout's `HEAD`, run `index_repository` before trusting `trace_path` or `search_graph`.
4. **rust-analyzer needs a warm-up.** The first `LSP` call in a session indexes the whole workspace (a minute or two, several
   GB of RAM). If the `LSP` tool is unavailable (cloud session, plugin not loaded, `rust-analyzer` not on `PATH`), fall back to
   the graph plus `rg` and say so in your report.
5. **Diagnostics are not the gate.** Read the rust-analyzer diagnostics that arrive after an edit and fix what they show, but
   the gate is still `cargo check`, `cargo clippy -- -D warnings` and the tests.
6. **Text belongs to ripgrep.** Import names, DLL names and HRESULT names live in data tables and docs, not in call edges;
   search them with `rg`, not the graph.
7. Always Read a file before editing it.

## Setup (once per machine)

```powershell
rustup component add rust-analyzer
```

Enable the `rust-analyzer-lsp@claude-plugins-official` plugin in Claude Code, then restart the session.
