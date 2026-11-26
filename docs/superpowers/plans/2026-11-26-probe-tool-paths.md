# Probe tool paths — plan

Design: `docs/superpowers/specs/2026-11-26-probe-tool-paths-design.md`. Branch `fix/probe-path-layout`, rebased on `main` after PR #4 merges.
Each step is TDD (failing test first) and keeps `cargo check --workspace --all-targets --features emax-gpu/probe-shaders` green.

## Task 1 — `ToolDirs` and explicit DLL directory (emax-gpu)

- `probe/context.rs`: `pub struct ToolDirs { pub dlls: Option<PathBuf>, pub sdks: Option<PathBuf> }` (Default = both `None`), `pub const STAGED_DLLS_DIR: &str = "probe-dlls"`, `ToolDirs::under_sdks(sdks: PathBuf)`. `ProbeContext.tool_dirs` (default `ToolDirs::default()`). Re-export from `probe`.
- `probe/dll.rs`: replace `sibling_of(exe, name)` with `in_dir(dir, name) -> Option<PathBuf>` (bare name, `dir` absolute). `Library::load(dir: Option<&Path>, name)`: `None` → exe dir via `current_exe_path()`. Same `LoadLibraryExW` flags; module docs updated. A relative `dir` → `GpuError::Library(name, E_INVALIDARG)`.
- `dxc::compile(.., dll_dir: Option<&Path>)`, `Ags::init(dll_dir: Option<&Path>)`; callers in `wave_size_64.rs`, `ags_load_dword.rs` pass `ctx.tool_dirs.dlls.as_deref()`.
- `ags_load_dword.rs`: `include_dir(tool_dirs, exe)`: `Some(sdks)` → exactly `sdks/ags-<AGS_VERSION>/hlsl` if the include file exists, else `None`; `None` → `find_hlsl_dir(exe)` as now. Unsupported message names the directory it checked by its relative shape only (no absolute path in outcomes).
- Unit tests in `dxc.rs`, `compute.rs`, `dll.rs`: a `#[cfg(test)]` helper `test_tool_dirs()` = `ToolDirs::under_sdks(env!("CARGO_MANIFEST_DIR")/../../target/sdks)`; `staged()` checks its `dlls` dir. Ignore reasons: `"needs cargo xtask probe --stage-tests"`.

## Task 2 — example flags and integration tests

- `examples/probe.rs`: `--dll-dir <dir>`, `--sdk-dir <dir>` → `tool_dirs`; usage string and module docs; parse tests.
- `tests/probe.rs`: `workspace_tool_dirs()` helper (same compile-time path); shader tests build their context with it; `tool_dlls_are_staged()` checks that dir; ignore reasons updated; `built_example` panic names `cargo build -p emax-gpu --examples` plus `--release` for release builds.

## Task 3 — xtask probe

- `build_examples(root) -> Result<PathBuf, String>`: adds `--message-format=json-render-diagnostics`, stdout piped, each line parsed with `json::parse`; keep `reason == "compiler-artifact"` whose `target.kind` contains `"example"` and `executable` is a string; return the common parent dir (pure fn `examples_dir_from_messages(&str) -> Result<PathBuf, String>` under test). Remove `EXAMPLES_DIR`.
- `child_args` adds `--dll-dir <examples> --sdk-dir <root>/target/sdks` (absolute). `Settings` carries `sdks`.
- `stage(.., stage_tests)`: test copies go to `<root>/target/sdks/probe-dlls`; delete the layout-assumption comment; `TARGET_DIR` const removed if unused. Mirror `STAGED_DLLS_DIR` and a test that reads `crates/emax-gpu/src/probe/context.rs` to keep it in step (pattern at `xtask/src/probe.rs` ~1527).
- Update `--stage-tests` text in docs/README that mention `deps`.

## Task 4 — verify (main session)

Full done-gate (check, nextest, doctests, clippy incl. `--features probe-shaders`, fmt, policy). Then the manual gate in the design note, default target dir and `CARGO_TARGET_DIR=<outside repo>`. Never `--stress`, file-mapping probes, or `--run-ignored` on file-mapping tests.
