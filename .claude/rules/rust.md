---
paths:
  - "**/*.rs"
  - "**/Cargo.toml"
---

# Rust — all crates

- Every `unsafe` block carries a `// SAFETY:` comment naming the invariant that makes it sound; every crate root has `#![deny(unsafe_op_in_unsafe_fn)]`.
- Wrap each raw FFI or COM pattern once in a safe function inside the owning crate; callers outside that crate don't touch raw pointers to title memory.
- No `.unwrap()` / `.expect()` in non-test code of runtime crates, except on invariants documented in the message (`expect("heap window index < 16")`).
- Library crates return a typed error enum per crate; catch-all errors only in `emax-launcher` and `xtask`.
- Logging goes through `tracing` macros only — no `println!`/`eprintln!` outside `xtask` and test helpers. Hot-path spans (per draw, per submit) sit behind `tracing::trace_span!` so the default filter compiles them out.
- Title addresses are a newtype (`TitleVa`), GPU addresses another (`GpuVa`); never pass a bare `u64` across a crate boundary for either.
- New dependencies go in `[workspace.dependencies]` and are referenced with `workspace = true`; justify each one in the commit message.
- `windows` crate features are enabled per crate, only the namespaces that crate calls.
- Generated code (ISA decoder, bindings) lives under `src/generated/` with a header naming its generator; never edit it by hand — change the generator in `xtask` and regenerate.
