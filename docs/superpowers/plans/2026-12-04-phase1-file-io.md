# Phase 1 file I/O (slice F) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bind the title's 27 file imports through the loader's file hooks, so every title file access is copy-on-write under `--overlay` and read-only otherwise. Close K's `CloseHandle` overlay item.

**Architecture:** `file_hooks.rs` gains a path translator and a second mode: `Mode::Overlay(Overlay)` as today, and `Mode::ReadOnly { root }` for boots without an overlay. The hook lookup runs in every boot mode, including `classify_default_import`. New overlay core operations live in `overlay/directory.rs` and `overlay/write.rs`. The loader publishes a set-once `FileApi` table into `emax_hle::title`. `crt.rs` builds `fopen`/`_wfopen`/`_Fiopen`/`remove`/`_wstat64`/`fclose` on that table, and `kernelx/module.rs` uses it for `GetProcAddress("CloseHandle")`.

**Tech Stack:** Rust 2024, `windows` + `windows::core::link!`, `tracing`, `cargo-nextest`.

**Spec:** `docs/superpowers/specs/2026-12-04-phase1-file-io-design.md`

## Global Constraints

- **Base:** `origin/main` at `8423711` or later (K, R and the family split merged).
- **Files you may edit:** `crates/emax-loader/src/{file_hooks.rs, bind.rs, run.rs, error.rs}`, `crates/emax-loader/src/overlay/**`, `crates/emax-hle/src/{crt.rs, title.rs}`, `crates/emax-hle/src/kernelx/module.rs`. In `crates/emax-hle/src/imports/api_core.rs`, only the `file-l1-1-0`, `file-l2-1-0` and `handle-l1-1-0` rows and their tests. In `imports/api_crt.rs`, only `fopen`, `_wfopen`, `remove`, `_wstat64`, `fclose` and their tests. In `imports/msvc_runtime.rs`, only the two `_Fiopen` rows and their tests. New test files under `crates/emax-loader/tests/` are allowed.
- **Never edit:** `imports/mod.rs`, `imports/platform.rs`, `kernelx.rs`, `kernelx/title_memory.rs`, `lib.rs`, any `Cargo.toml`. Slices M and S edit these in parallel.
- **Path drive table (exact):** `const CONSOLE_DRIVES: &[(u16, Root)] = &[(b'G' as u16, Root::Title)];`. Matching is case-insensitive, and only `X:\` with a backslash or forward slash counts.
- **Read-only refusal:** `ERROR_ACCESS_DENIED` (5). **Unmapped path:** `ERROR_PATH_NOT_FOUND` (3). **Overlapped open:** `ERROR_NOT_SUPPORTED` (50).
- **`tracing` events:** fixed text, numbers and a drive letter or class token (`unc`, `device`, `relative-up`) only. Never a path or file name.
- **Every `unsafe` block** has a `// SAFETY:` comment.
- **No game data:** synthetic temp trees only (`overlay/test_support.rs`). Never set `EMAX_GAME_DIR`.
- **Commits:** conventional, ending with the project's DeepSeek co-author trailer. Do not push.

## Review Focus

1. **A title path that is the title directory itself, with a trailing separator, or in different case** (`C:\Games\T\` vs `c:\games\t\data.bin`). It must map to the root or `data.bin`. Task 1 pins it.
2. **`fopen("x", "w")` then `fclose` then `fopen("x", "r")`.** The second open must succeed, because the write lease was released. Task 6 pins it.
3. **`FindFirstFileW` on a directory where one base file is whited out and an overlay file shadows another.** Each name appears once, with the overlay's size. Task 5 pins it.
4. **`MoveFileExW` onto an existing target without `MOVEFILE_REPLACE_EXISTING`.** It returns `ERROR_ALREADY_EXISTS` (183) and both files are unchanged. Task 3 pins it.
5. **A native handle the hooks never issued, passed to the overlay-boot `CloseHandle`** (an event or thread handle). It closes natively and returns `TRUE`. Task 7 pins it.

---

### Task 1: Path translator

**Files:** Modify `crates/emax-loader/src/file_hooks.rs`.

**Interfaces:**
- Produces: `pub(crate) enum PathRefusal { Drive(u16), Unc, Device, RelativeUp, Invalid(u32) }`, `impl PathRefusal { fn win32(&self) -> u32 }` (all variants 3, except `Invalid` passes its code through), and `pub(crate) fn translate(raw: &[u16], title_dir: &Path) -> Result<OverlayPath, PathRefusal>`.

- [ ] **Step 1: Failing tests** in `file_hooks::tests`:
  - `translate_maps_title_dir_absolute_paths`: `C:\Games\T\data\a.bin` with `title_dir = C:\Games\T` gives `data\a.bin`. The title dir itself, with or without a trailing `\`, gives the root. Mixed case gives the same result.
  - `translate_maps_console_g_drive`: `G:\data\a.bin` and `g:/data/a.bin` give `data\a.bin`.
  - `translate_keeps_relative_paths`: `data\a.bin` gives `data\a.bin`.
  - `translate_refuses_other_roots`: `D:\x` gives `Drive('D')`, `\\srv\s\x` gives `Unc`, `\\?\C:\x` and `\\.\pipe\x` give `Device`, `..\x` and `G:\..\x` give `RelativeUp`. A path outside the title dir on the same drive gives `Drive('C')`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-loader translate_`. Expect FAIL (no `translate`).
- [ ] **Step 3:** Implement `translate`. Strip a matching title-dir prefix (case-insensitive, ordinal comparison of uppercased UTF-16 components) or a `CONSOLE_DRIVES` prefix, then hand the remainder to `OverlayPath::parse`, which already refuses the rest. Emit one counted `tracing` event per refusal with the class token.
- [ ] **Step 4:** Run the same command. Expect PASS.
- [ ] **Step 5:** Commit `feat: translate title paths for the file hooks`.

### Task 2: Hooks in both boot modes, read-only without an overlay

**Files:** Modify `crates/emax-loader/src/{file_hooks.rs, bind.rs, run.rs, error.rs}`.

**Interfaces:**
- Consumes: `translate` (Task 1).
- Produces: `pub(crate) enum Mode { Overlay(Overlay), ReadOnly { root: PathBuf } }`. `FileHooks::new(mode: Mode)`. `install(hooks)` is called by `run.rs` in every boot, before binding. `file_hooks::lookup` answers its names in every mode, and `classify_default_import` uses the same lookup, so the census sees the hooks. The existing six hooks (`CreateFileW`, `ReadFile`, `WriteFile`, `DeleteFileW`, kernelbase `CloseHandle` and `GetLastError`) call `translate` on every path.

- [ ] **Step 1: Failing tests:**
  - `read_only_mode_refuses_every_write`: in a temp tree, `CreateFileW` with `GENERIC_WRITE`, `CREATE_NEW`, `OPEN_ALWAYS` or `TRUNCATE_EXISTING`, and `DeleteFileW`, each return failure with last error 5. The manifest of the tree is byte-identical before and after.
  - `read_only_mode_reads_natively`: `CreateFileW(GENERIC_READ, OPEN_EXISTING)` on `G:\a.bin`, then `ReadFile`, returns the base bytes.
  - `overlapped_open_is_refused`: `FILE_FLAG_OVERLAPPED` gives failure with error 50 in both modes.
  - `census_classifies_file_rows_as_hooks`: `classify_default_import("api-ms-win-core-file-l1-1-0", CreateFileW)` is HLE.
- [ ] **Step 2:** Run `cargo nextest run -p emax-loader read_only_mode overlapped_open census_classifies`. Expect FAIL.
- [ ] **Step 3:** Implement `Mode` and route the six hooks through it. `run.rs` installs `Mode::ReadOnly { root }` (the title directory) when no `--overlay` is given. Keep `bind_imports_with_overlay` refusing `handle-l1-1-0!CloseHandle` for now; Task 7 removes it.
- [ ] **Step 4:** Run the focused tests, then all `cargo nextest run -p emax-loader`. Expect PASS. Existing overlay tests keep passing unchanged.
- [ ] **Step 5:** Commit `feat: bind the file hooks in every boot, read-only without an overlay`.

### Task 3: Overlay core operations

**Files:** Modify `crates/emax-loader/src/overlay/{directory.rs, write.rs, mod.rs, error.rs}`.

**Interfaces:**
- Produces on `Overlay`: `remove_dir(&self, &OverlayPath) -> Result<(), OverlayError>`; `rename(&self, from: &OverlayPath, to: &OverlayPath, replace: bool) -> Result<(), OverlayError>`; `set_attributes(&self, &OverlayPath, attrs: u32) -> Result<(), OverlayError>`; `attributes(&self, &OverlayPath) -> Result<FileInfo, OverlayError>`, where `pub struct FileInfo { pub attributes: u32, pub size: u64, pub creation: u64, pub access: u64, pub write: u64 }` (FILETIME values as `u64`). New `OverlayError` variants map to `ERROR_DIR_NOT_EMPTY` (145), `ERROR_ALREADY_EXISTS` (183), `ERROR_NOT_SUPPORTED` (50) and `ERROR_INVALID_PARAMETER` (87).

- [ ] **Step 1: Failing tests** next to the existing directory and write tests:
  - `remove_dir_refuses_non_empty` (145); `remove_dir_whiteouts_a_base_dir` (later `list_dir` of the parent omits it, and the base still has it).
  - `rename_copies_up_and_whiteouts_the_base_source`; `rename_without_replace_refuses_an_existing_target` (183, both unchanged); `rename_with_replace_overwrites`; `rename_refuses_directories` (50).
  - `set_attributes_copies_up` (base unchanged); `set_attributes_refuses_unknown_bits` (87 for `FILE_ATTRIBUTE_SYSTEM`).
  - `attributes_reports_not_found_for_a_whiteout`.

  Every test also asserts the base manifest is unchanged.
- [ ] **Step 2:** Run `cargo nextest run -p emax-loader remove_dir rename set_attributes attributes_reports`. Expect FAIL.
- [ ] **Step 3:** Implement on top of the existing copy-up, whiteout and lease helpers. `rename` takes write leases on both paths in identity order, to avoid lock-order deadlocks.
- [ ] **Step 4:** Run the focused tests and `cargo nextest run -p emax-loader overlay`. Expect PASS.
- [ ] **Step 5:** Commit `feat: add overlay remove-dir, rename and attribute operations`.

### Task 4: Path hooks and handle forwards

**Files:** Modify `crates/emax-loader/src/file_hooks.rs` and the `file-l1-1-0`, `file-l2-1-0` rows in `crates/emax-hle/src/imports/api_core.rs`.

**Interfaces:**
- Consumes: Tasks 1–3.
- Produces: hooks `create_directory_w`, `remove_directory_w`, `get_file_attributes_w`, `get_file_attributes_a`, `get_file_attributes_ex_w`, `set_file_attributes_w`, `move_file_ex_w` and `get_disk_free_space_ex_w`, answered by `file_hooks::lookup` under `api-ms-win-core-file-l1-1-0` (and `file-l2-1-0` for `MoveFileExW`). In `api_core.rs`, `Rule::RequiredSystemDll { dll: "kernel32.dll", symbol }` rows for `FlushFileBuffers`, `GetFileSizeEx`, `GetFileTime`, `SetEndOfFile`, `SetFilePointerEx` and `SetFileTime`.

- [ ] **Step 1: Failing tests:**
  - `path_hooks_roundtrip_under_overlay`: create a dir, set attributes, read them back, move a file, and query the size through `GetFileAttributesExW`. The base is unchanged.
  - `get_file_attributes_a_converts_through_the_ansi_code_page`: `é` in code page 1252.
  - `disk_free_space_reports_the_overlay_volume`: non-zero, and `total >= free`.
  - `handle_forwards_are_required_kernel32` (roster); `handle_calls_work_on_hook_handles`: `SetFilePointerEx` then `GetFileSizeEx` on a hooked write handle.
  - Negative controls: `file-l1-1-0!GetFileType` and `#1` still trap.
- [ ] **Step 2:** Run the focused tests. Expect FAIL.
- [ ] **Step 3:** Implement the hooks. In read-only mode, every write-class hook returns 5 and the attribute and free-space queries go native on the mapped path.
- [ ] **Step 4:** Run focused, then `cargo nextest run -p emax-loader -p emax-hle`. Expect PASS.
- [ ] **Step 5:** Commit `feat: hook the remaining file path calls and forward handle calls`.

### Task 5: Find handles

**Files:** Modify `crates/emax-loader/src/file_hooks.rs`, or create `crates/emax-loader/src/file_hooks/find.rs` if `file_hooks.rs` is split into a directory module.

**Interfaces:**
- Produces: hooks `find_first_file_w`, `find_next_file_w` and `find_close`, and `fn wildcard_match(pattern: &[u16], name: &[u16]) -> bool` (case-insensitive; `*`, `?`; `*.*` and `*` match every name, including names without a dot). Find handles come from a separate registry whose values never collide with file handles. Use addresses of boxed entries tagged with a distinct low-bit pattern, or another scheme the reviewer accepts.

- [ ] **Step 1: Failing tests:** `wildcard_match_rules` (table-driven: `*.bin`, `a?c`, `*.*`, case); `find_merges_base_and_overlay` (Review Focus 3); `find_next_ends_with_no_more_files` (18); `find_handle_is_not_a_file_handle` (`ReadFile` on a find handle fails with 6 and `FindClose` on a file handle fails with 6); `find_in_read_only_mode_lists_natively`.
- [ ] **Step 2:** Run. Expect FAIL.
- [ ] **Step 3:** Implement on `Overlay::list_dir`, or `std::fs::read_dir` in read-only mode. Fill `WIN32_FIND_DATAW` (name, attributes, size high/low, times); `cAlternateFileName` stays empty.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit `feat: hook find-file calls over the merged view`.

### Task 6: CRT opens through the hooks

**Files:** Modify `crates/emax-hle/src/{title.rs, crt.rs}`, the five rows in `imports/api_crt.rs`, the two `_Fiopen` rows in `imports/msvc_runtime.rs`, and `crates/emax-loader/src/run.rs` (publication).

**Interfaces:**
- Produces in `emax_hle::title`: `#[derive(Clone, Copy)] pub struct FileApi { pub create_file_w: unsafe extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, *mut c_void) -> *mut c_void, pub close_handle: unsafe extern "system" fn(*mut c_void) -> i32, pub delete_file_w: unsafe extern "system" fn(*const u16) -> i32, pub get_file_attributes_ex_w: unsafe extern "system" fn(*const u16, i32, *mut c_void) -> i32, pub overlay: bool }`, `pub fn publish_file_api(api: FileApi) -> bool` (set-once) and `pub fn file_api() -> Option<&'static FileApi>`.
- Produces in `crt.rs`: `fopen`, `_wfopen`, `fclose`, `remove` and `_wstat64` (`extern "C"`), and `fiopen_narrow`/`fiopen_wide` (`extern "C"`, `(name, mode: i32, prot: i32) -> *mut FILE`), plus `fn parse_mode(mode: &[u16]) -> Result<OpenMode, i32>`.
- `run.rs` calls `publish_file_api` before binding in every boot.

- [ ] **Step 1: Failing tests:**
  - `parse_mode_table`: `r`→read+existing, `w`→write+truncate/create, `a`→append+create, `r+`/`w+`/`a+`, `x`→create-new, `b`/`t` accepted, `ccs=UTF-8`→`EINVAL`, empty→`EINVAL`.
  - `fopen_write_close_reopen` (Review Focus 2, overlay temp tree, base unchanged); `fopen_write_is_refused_read_only` (errno `EACCES`); `fclose_forwards_untracked_streams` (a `tmpfile()` stream).
  - `wstat64_matches_attributes` (size, `_S_IFREG`/`_S_IFDIR`, mtime); `remove_goes_through_the_delete_hook`.
  - `fiopen_modes`: `ios_base::in|binary`, `out|trunc`, `app`.
  - Roster: the seven rows are `Hle` and the neighbouring `fwrite` stays a forward.
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle -p emax-loader parse_mode fopen_ fclose_ wstat64 remove_goes fiopen`. Expect FAIL.
- [ ] **Step 3:** Implement. Open through `FileApi::create_file_w`. `DuplicateHandle` the result, then `_open_osfhandle` + `_fdopen` (UCRT via `link!` from `ucrtbase.dll`). Record `FILE*` → original handle in a `Mutex<HashMap>`. `fclose` removes the entry, calls UCRT `fclose`, then `FileApi::close_handle(original)`. Win32 → errno follows UCRT's documented `_doserrno` table.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit `feat: open CRT file streams through the file hooks`.

### Task 7: `CloseHandle` under an overlay boot

**Files:** Modify `crates/emax-loader/src/{bind.rs, file_hooks.rs, error.rs}`, the `handle-l1-1-0` row tests in `imports/api_core.rs`, and `crates/emax-hle/src/kernelx/module.rs`.

**Interfaces:**
- Consumes: `FileApi` (Task 6).
- Produces: `file_hooks::lookup` answers `api-ms-win-core-handle-l1-1-0!CloseHandle` with the close hook when `Mode::Overlay`. Remove `refuse_overlay_unsupported_import`, `OVERLAY_UNSUPPORTED_*` and `BindError::OverlayUnsupportedImport`. `module.rs` answers `GetProcAddress(kernel32|kernelbase, "CloseHandle")` with `file_api().close_handle` when `file_api().overlay`, and forwards otherwise.

- [ ] **Step 1: Failing tests:** `overlay_boot_binds_handle_close_to_the_hook` (turn the existing refusal tests into this; keep the ordinal case trapping); `close_hook_closes_foreign_handles_natively` (Review Focus 5, an event handle); `get_proc_address_close_handle_under_overlay_is_the_hook`; `get_proc_address_close_handle_without_overlay_forwards`.
- [ ] **Step 2:** Run. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the full gate (see the prompt), including `cargo xtask gen-test-title` and the filtered test-title suite.
- [ ] **Step 5:** Commit `feat: route handle closes through the hooks in overlay boots`.
