# Probe tool paths without cargo-layout guessing — design

Date: 26/11/2026 · Follows PR #4 (`feat/hardware-probes`) · Tier: medium (6 files, design settled here)

## Problem

The `probe-shaders` paths find their tools relative to the running exe:

- `probe/dll.rs` loads `dxil.dll`, `dxcompiler.dll`, `amd_ags_x64.dll` from `current_exe().parent()`.
- `probe/ags_load_dword.rs` `find_hlsl_dir` walks up from the exe to `sdks/ags-<AGS_VERSION>/hlsl`, stopping at a directory named `target`.
- `xtask probe --stage-tests` copies the DLLs into `<repo>/target/{debug,release}/deps`, hoping test exes run there.
- `xtask probe` hard-codes `EXAMPLES_DIR = target/release/examples`.

Cargo 1.100 no longer guarantees `target/<profile>/deps` for test exes, and with `CARGO_TARGET_DIR` outside the repo none of these locations hold: the DLLs are not next to the test exe, the walk-up never reaches `<repo>/target/sdks`, and xtask runs examples from a directory cargo did not build into.

## Decision: pass explicit locations; keep the exe directory as the only implicit default

The one fixed location in the system is `<repo>/target/sdks`: `cargo xtask fetch-sdks` always writes there (`sdks::SDKS_DIR` is repo-relative, not `CARGO_TARGET_DIR`-relative). Everything else is passed explicitly by whoever knows it.

1. **`ProbeContext` gains `tool_dirs: ToolDirs`** (`pub dlls: Option<PathBuf>`, `pub sdks: Option<PathBuf>`). `None` keeps today's behaviour: DLLs from the exe directory, hlsl dir by the existing bounded walk-up. `ToolDirs::under_sdks(sdks)` sets `sdks` and `dlls = sdks/probe-dlls` (`STAGED_DLLS_DIR`).
2. **`Library::load(dir, name)`** builds the full path `dir.join(name)` (same bare-name check as `sibling_of`) and loads it with `LoadLibraryExW(.., LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)` exactly as now. `dir` must be absolute; a relative one is an error, never resolved against the CWD. No search-path fallback anywhere. `dxc::compile` and `Ags::init` take the directory; probes pass `ctx.tool_dirs`'s resolved DLL dir.
3. **AGS include**: with `tool_dirs.sdks = Some(root)`, the include dir is exactly `root/ags-<AGS_VERSION>/hlsl` (must contain the include file, else `Unsupported` naming `cargo xtask fetch-sdks`). No other version, no walk-up. With `None`, the existing walk-up stays.
4. **Example CLI**: `probe` accepts `--dll-dir <abs dir>` and `--sdk-dir <abs dir>`, filling `tool_dirs`.
5. **xtask probe**:
   - builds the examples with `--message-format=json-render-diagnostics` and takes each example's exe path from cargo's `compiler-artifact` `executable` field; the examples dir is their common parent (error if they differ or are missing). `EXAMPLES_DIR` goes away, so `CARGO_TARGET_DIR` anywhere works.
   - passes `--dll-dir <examples dir> --sdk-dir <repo>/target/sdks` to every probe child.
   - `--stage-tests` copies the shader DLLs into `<repo>/target/sdks/probe-dlls` instead of `target/<profile>/deps`.
6. **Tests** (unit tests in `dxc.rs`/`compute.rs`/`dll.rs` and `tests/probe.rs`) use `ToolDirs::under_sdks(CARGO_MANIFEST_DIR/../../target/sdks)` — a compile-time path, independent of where cargo puts the test exe. `tool_dlls_are_staged()` / `staged()` check that directory. Ignore reasons say "needs `cargo xtask probe --stage-tests`".
7. **Profile mismatch**: xtask probe builds release examples for its own run and now finds them from cargo's output; tests that read example exes (`built_example`) look for the examples of their own profile, which is deliberate (they inspect what that build produced). The panic message names the exact command, including `--release` when the test is a release build. Nothing else guesses across profiles.

No new `EMAX_*` switch: tests derive the location at compile time and children get CLI flags, so the switch registry is unchanged.

## Rejected

- More candidates in the walk-up / DLL lookup (CARGO_TARGET_DIR, workspace target, exe dir): still guessing, and a DLL lookup with fallbacks is a search path in disguise.
- Loading DLLs straight from `target/sdks/<pin>-<version>/...`: emax-gpu would need every pin's version; the staging dir keeps one directory per process.
- `EMAX_PROBE_TOOLS_DIR` env switch: not needed once tests know the path at compile time.

## Test strategy (TDD)

- `dll.rs`: path-in-dir accepts bare names only; rejects relative directories; loading a missing DLL from an explicit dir is `GpuError::Library`.
- `ags_load_dword.rs`: explicit sdks root returns the pinned dir; another version in that root is not picked; missing include → `None`; existing walk-up tests stay.
- example `parse_args`: `--dll-dir`/`--sdk-dir` set `tool_dirs`, missing value is an error.
- xtask: parsing cargo artifact JSON lines picks the example executables and their dir; mismatched dirs are an error; `child_args` carries both flags; `--stage-tests` targets `target/sdks/probe-dlls`; a test keeps `STAGED_DLLS_DIR` in step with emax-gpu's source.
- Manual gate (recorded in the PR): with default target dir and with `CARGO_TARGET_DIR` outside the repo — `cargo xtask probe --adapter warp --runtime both --stage-tests` and `cargo nextest run -p emax-gpu --features probe-shaders --run-ignored only -E 'test(/wave_size|dxc_|ags_load_dword_on_amd|compute/)'` (non-destructive shader tests only; never `--stress`, file-mapping probes, or `--run-ignored` on file-mapping tests — ADR 0003).
