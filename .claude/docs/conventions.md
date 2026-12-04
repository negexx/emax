# Conventions — emax

> The rules an agent should match before introducing new patterns. If something here is wrong or outdated, fix the doc — don't quietly diverge in code.

## Code style

- `rustfmt` and `clippy -D warnings` are the source of truth for style. The format hook runs `cargo fmt --all` after every edit.
- Files end with a newline. No trailing whitespace.
- One concept per module. If a module does two unrelated things, split it.

## Naming

- Crates: `emax-<layer>` (kebab-case); per-title crates `emax-title-<short-name>`
- Modules and files: `snake_case.rs`
- Types and traits: `PascalCase`; functions, variables, fields: `snake_case`
- Constants and statics: `SCREAMING_SNAKE_CASE`
- Env switches: `EMAX_<AREA>_<NAME>`, registered in `emax-core`'s switch registry
- Launch-protocol variables are the exception (ADR 0006): launcher↔host plumbing, listed in `PROTOCOL_VARIABLES`, scrubbed before title code, no expiry
- Console API names keep their original spelling where they mirror an ABI (`PresentX`, `XMemAlloc`) inside `#[allow(non_snake_case)]` modules only

## Rust

- Edition 2024, stable toolchain; no nightly features
- Newtypes for every address space (`TitleVa`, `GpuVa`, `HostPtr`) and for descriptor/handle ids
- `unsafe` is allowed where the job needs it (FFI, title memory, COM), always with a `// SAFETY:` comment; `#![deny(unsafe_op_in_unsafe_fn)]` at each crate root
- Prefer `enum` state machines over boolean flags for lifecycle (heap open/pinned/released, pipeline pending/ready/stand-in)
- No global mutable state except what the loader must install for hooks; document each such static's owner and lifetime

## Imports

- Group `std` → external crates → workspace crates → `crate::`/`super::`, separated by blank lines
- No glob imports except `use super::*;` in test modules and the `windows` crate's per-namespace preludes

## Errors

- Library crates: one typed error enum per crate, with variants that say what failed and on which resource
- `emax-launcher` and `xtask` may use a catch-all error type for top-level reporting
- Never swallow an error silently — return it or log it with `tracing::warn!`/`error!` and the relevant ids
- Device removal is an error path with its own report (reason, DRED, ring buffer), not a panic

## Tests

- Runner: `cargo nextest run`; doctests: `cargo test --doc`
- Snapshots: `insta`, reviewed like code, accepted only by a human
- One behaviour per test; names describe behaviour (`overlay_never_writes_title_folder`)
- Use real D3D12 on WARP rather than mocks for GPU behaviour; mock only at the process/OS boundary
- Property tests use `proptest` with `failure_persistence: None` (a regression file would be committed hex) and case counts that keep each test under a second or two
- Coverage: `cargo +nightly llvm-cov nextest --branch -p <crate> --summary-only`; print the summary, never upload a report
- Mutation testing: `cargo mutants -p <crate>` with `.cargo/mutants.toml`; triage each survivor as a test gap, an equivalent mutant (say why) or out of scope
- A test too slow for Miri gets `#[cfg_attr(miri, ignore = "<reason>")]`

## Git hooks

- `tools/hooks/pre-push` runs `cargo xtask policy` before every push. Install it once per clone; the install covers every worktree of the clone, because Git reads hooks from the clone's common directory, not from a linked worktree's `.git` file:
  - Git Bash: `cp tools/hooks/pre-push "$(git rev-parse --git-common-dir)/hooks/pre-push"`
  - PowerShell: `Copy-Item tools/hooks/pre-push "$(git rev-parse --git-common-dir)/hooks/pre-push"`
- The hook is versioned so the check travels with the repository; `.git/hooks` is never committed.

## Commits

Conventional Commits:
- `feat:` new user-visible behavior
- `fix:` bug fix
- `perf:` measured speed change (include the before/after number)
- `chore:` housekeeping (deps, config)
- `refactor:` no behavior change
- `docs:` documentation only
- `test:` test-only changes

Subject ≤72 chars, imperative ("add" not "added"), no trailing period.

## Comments

Default: no comments. Names and types should carry the meaning.

Write a comment when:
- There's a non-obvious *why* (constraint, workaround, surprising invariant) — e.g. "opened heaps pin pages; title can't reprotect after this"
- The code does something that would look like a bug to a careful reader
- An ABI detail was reconstructed from observed behaviour — say what was observed

Don't write a comment for:
- What the code does (the code does it)
- Who added it or why (`git blame` does that)
- Future plans ("TODO: refactor this later")
