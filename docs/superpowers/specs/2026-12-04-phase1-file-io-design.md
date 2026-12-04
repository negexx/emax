# Phase 1 file I/O (slice F) — design

**Date** 2026-12-04 · **Plan** [2026-12-04-phase1-file-io.md](../plans/2026-12-04-phase1-file-io.md) · **Runs alongside** [slice M, xmem](2026-12-04-phase1-xmem-design.md) and [slice S, system DLLs](2026-12-04-phase1-system-dlls-design.md)

## Intent

After slices K and R, the real title's census on `main` (`8423711`, 2026-12-04) shows 587 imports: 22 HLE, 353 system DLL, 10 stub, 202 trap. Twenty-seven of the traps are the file calls that K and R left for this slice on purpose. Without them the title cannot open its own data, so it cannot boot toward its first D3D12.X call. This slice binds all 27 through the loader's file hooks, so every title file access goes through one path. Under `--overlay` that path is the copy-on-write overlay. Without it, the path is read-only. Either way the game folder is never written. The slice also closes K's open item: `CloseHandle` under an overlay boot.

## Inputs

- The census from 2026-12-04 on `main`. The owner pasted the trapping names in the conversation that produced this spec. Committed rows carry public API names only, never title data.
- K's spec (`2026-12-03-phase1-core-imports-design.md`), sections 7 and "Known deviations" (the `CloseHandle` overlay refusal and the `GetProcAddress("CloseHandle")` follow-up). R's spec (`2026-12-03-phase1-runtime-imports-design.md`), "File I/O, left for slice F".
- `crates/emax-loader/src/file_hooks.rs` (six hooked names today, title-relative paths only) and `crates/emax-loader/src/overlay/` (`open_read`, the write path, `delete_file`, `create_dir`, `list_dir`).

## The 27 imports

| Group | Imports | Count |
|---|---|---|
| Path calls, `file-l1-1-0` | `CreateFileW`, `DeleteFileW`, `CreateDirectoryW`, `RemoveDirectoryW`, `GetFileAttributesW`, `GetFileAttributesA`, `GetFileAttributesExW`, `SetFileAttributesW`, `FindFirstFileW`, `FindNextFileW`, `FindClose`, `GetDiskFreeSpaceExW` | 12 |
| Handle calls, `file-l1-1-0` | `ReadFile`, `WriteFile`, `FlushFileBuffers`, `GetFileSizeEx`, `GetFileTime`, `SetEndOfFile`, `SetFilePointerEx`, `SetFileTime` | 8 |
| `file-l2-1-0` | `MoveFileExW` | 1 |
| CRT, `api-ms-win-crt-stdio/filesystem` | `fopen`, `_wfopen`, `remove`, `_wstat64` | 4 |
| `msvcp140` | both `?_Fiopen@std@@…` overloads (narrow and wide) | 2 |

## Goals

1. **One title path translator.** A new `file_hooks` path step maps a title path to a title-relative `OverlayPath`:
   - a path under the title's own absolute directory, which titles build from K's `GetModuleFileNameW`, is made relative to it;
   - a path starting `G:\`, the console's mount for the title package, maps to the title root;
   - an already relative path stays relative to the title root;
   - anything else is refused with `ERROR_PATH_NOT_FOUND` and one counted `tracing` event. The event carries only the drive letter, or `unc`/`device`/`relative-up`, never the path.

   The drive table is a `const` slice in `file_hooks.rs`, so a later observation can add a drive as one row.
2. **Both boot modes bind the file rows.** The 12 path calls and `MoveFileExW` bind to hooks in both modes. With `--overlay`, the hooks go through the overlay. Without it, they map the path, perform reads natively on the mapped absolute path, and refuse every write, create, delete, rename or attribute change with `ERROR_ACCESS_DENIED`, plus a counted event. This replaces "file rows keep the trap without an overlay".
3. **Handle calls forward.** The hooks register the title's handle under its real native value, so the 6 handle calls other than `ReadFile` and `WriteFile` (`FlushFileBuffers`, `GetFileSizeEx`, `GetFileTime`, `SetEndOfFile`, `SetFilePointerEx`, `SetFileTime`) are `Rule::RequiredSystemDll` to `kernel32.dll`. A write-class call on a handle the overlay opened read-only from the base fails natively with `ERROR_ACCESS_DENIED`, which is the correct answer. `ReadFile` and `WriteFile` keep their existing hooks.
4. **New overlay core operations**, in `overlay/directory.rs` and `overlay/write.rs`, each with unit tests next to the existing ones:
   - `remove_dir`: refuses a non-empty directory (`ERROR_DIR_NOT_EMPTY`) and whiteouts a base directory;
   - `rename` (for `MoveFileExW`, files only): copy-up when the source is base-only, rename inside the overlay data area, whiteout the base source. It honours `MOVEFILE_REPLACE_EXISTING`, and refuses directories and `MOVEFILE_DELAY_UNTIL_REBOOT` with `ERROR_NOT_SUPPORTED`. `MOVEFILE_COPY_ALLOWED` and `MOVEFILE_WRITE_THROUGH` are accepted;
   - `set_attributes`: copy-up, then sets `READONLY`, `HIDDEN`, `ARCHIVE` or `NORMAL` on the overlay copy. Other bits fail with `ERROR_INVALID_PARAMETER`;
   - `attributes` / `attributes_ex`: answer through the merged view, so a whiteout means `ERROR_FILE_NOT_FOUND`.
5. **Find handles.** `FindFirstFileW` lists the directory through `list_dir` (natively in a read-only boot), filters with Win32 wildcard rules (`*`, `?`, and `*.*` matching everything), and returns a handle from a separate find-handle registry. That registry has its own key space, so a find handle is never accepted as a file handle or the other way round. `FindNextFileW` returns `ERROR_NO_MORE_FILES` at the end, and `FindClose` releases the handle. Entries carry name, attributes, size and times. `cAlternateFileName` is empty.
6. **`GetDiskFreeSpaceExW`** reports the volume that holds the overlay data area, or the title directory in a read-only boot, for any mapped path.
7. **`GetFileAttributesA`** converts through the ANSI code page the same way K's `GetModuleFileNameA` does, then shares the W path.
8. **CRT opens go through the hooks.** UCRT's own `fopen` calls Windows `CreateFileW` internally, so forwarding it would bypass the overlay. `fopen` and `_wfopen` become HLE in `crt.rs`:
   - parse the mode string (`r w a`, `+`, `b t`, `x`, and `ccs=` refused with `EINVAL`);
   - open through the published hooked `CreateFileW` (goal 10), which applies the overlay or the read-only refusal;
   - give UCRT a `DuplicateHandle` of the native handle through `_open_osfhandle` + `_fdopen`, and record the `FILE*` → original handle in a tracked set.

   `fclose` (an R row today) becomes HLE. For a tracked `FILE*` it calls UCRT `fclose`, which closes the duplicate, then closes the original through the hook registry. For any other `FILE*` it forwards. Both `_Fiopen` overloads call the same open path with the C++ `ios_base::openmode` to mode mapping, and their `FILE*` is closed by the same `fclose`. `remove` calls the `DeleteFileW` hook. `_wstat64` calls the attributes path and fills `struct _stat64` the way UCRT does (mode bits, size, times; `st_dev`/`st_rdev` hold the drive number of the mapped root). Failures set `errno` the way UCRT maps the Win32 error.
9. **`CloseHandle` under an overlay boot.** `handle-l1-1-0!CloseHandle` binds to the existing close hook during an overlay boot. That hook falls back to the native close for a handle it does not own, and still forwards outside an overlay boot. `bind_imports_with_overlay`'s refusal (`BindError::OverlayUnsupportedImport`) and its constants are removed, and its tests are turned into tests of the new binding. An ordinal import from `handle-l1-1-0` still traps.
10. **Hooks published to `emax-hle`.** `emax-hle` cannot depend on `emax-loader`, so `emax_hle::title` gains a set-once `FileApi` table of `extern "system"` function pointers: `create_file_w`, `close_handle`, `delete_file_w`, `get_file_attributes_ex_w`. The loader installs it before it binds the image, in both boot modes. `crt.rs` and `kernelx/module.rs` read it. Under an overlay boot, `GetProcAddress(kernel32 or kernelbase, "CloseHandle")` answers with `FileApi::close_handle`, which closes K's follow-up. Every other file name stays deny-only in `module.rs`.

## Non-goals

- Async or overlapped I/O, `FILE_FLAG_OVERLAPPED`, completion ports, `ReadFileEx`. A hooked open that asks for overlapped I/O is refused with `ERROR_NOT_SUPPORTED` and a counted event.
- Renaming directories, hard links, symlinks, alternate streams, file IDs, change notifications.
- Console paths other than `G:\`, until an observation shows one. Persistent local storage is mapped when its first call appears.
- `GetProcAddress` handing out file hooks other than `CloseHandle`.
- The 13 deliberate stops (`exit`, `abort`, `terminate`, `TerminateProcess`, `UnhandledExceptionFilter`, `_purecall`, …) keep the trap.

## Anti-goals

- Any write reaching the game folder in either boot mode.
- A title handle that two registries both think they own, or a native close behind the overlay registry's back.
- A path, file name or title string in an event, report or log line.

## Approaches

| Approach | Verdict |
|---|---|
| **Hooks in both modes, read-only without an overlay** (chosen) | One path translator and one set of tests. The game folder is safe without an overlay, and A5 runs keep working. |
| Hooks only under `--overlay`, file rows trap otherwise | Rejected: every non-overlay run stops at the first file call, and the runbook would need `--overlay` before F's own tests prove it. |
| Forward the CRT opens and the file contract to Windows | Rejected: writes would reach the game folder, and `G:\` paths would not resolve. |
| `fclose` left forwarded, original handle leaked until exit | Rejected: a write lease would block every later open of that file. |

## File ownership (parallel with M and S)

F owns:
- `crates/emax-loader/src/file_hooks.rs`, `crates/emax-loader/src/overlay/**`, `crates/emax-loader/src/bind.rs`, `crates/emax-loader/src/run.rs`, `crates/emax-loader/src/error.rs`;
- in `emax-hle`: `imports/api_core.rs` (the `file-l1-1-0`, `file-l2-1-0` and `handle-l1-1-0` rows only), `imports/api_crt.rs` (the stdio and filesystem file rows and `fclose`), `imports/msvc_runtime.rs` (the two `_Fiopen` rows), `crt.rs`, `title.rs`, `kernelx/module.rs`.

F does not touch `imports/mod.rs`, `imports/platform.rs`, `kernelx.rs`, `kernelx/title_memory.rs`, `lib.rs` or `Cargo.toml`. If a `windows` feature is missing, call through `windows::core::link!`, as `kernelx.rs` does.

## Acceptance

1. Roster tests pin all 27 rows plus the `CloseHandle` overlay row, with negative controls: a misspelled name, an ordinal, and a neighbouring contract still trap.
2. Overlay tests in a temp tree (`overlay/test_support.rs`): open, read and write; a write never changes the base; delete, then find, then attributes all agree on a whiteout; `remove_dir` on non-empty and empty directories; `rename` base→overlay with and without `REPLACE_EXISTING`; `set_attributes`; find wildcards.
3. Read-only mode tests: every write-class call returns `ERROR_ACCESS_DENIED` and leaves the tree byte-identical (`test_support::manifest`).
4. Path translator tests: title-dir absolute, `G:\`, relative, and refusals for other drives, UNC, `\\?\`, `..` escaping, and an over-long path.
5. CRT tests: `fopen`/`fwrite`/`fclose` through an overlay leaves the base unchanged and frees the registry entry; a second open after `fclose` succeeds (no lease leak); `_wstat64` fields match the attributes path; `_Fiopen` modes.
6. `CloseHandle`: an overlay boot of the test title binds the hook; a non-hook handle closes natively; `GetProcAddress(kernel32, "CloseHandle")` under an overlay returns the hook address.
7. Census on `main` after merge: the 27 file rows bind, and none of F's rows trap.
8. The project's "done" list (check, nextest, doctests, clippy, fmt, `cargo xtask policy`), plus a `reviewer` pass.

## Left to the builder

- Internal layout of the find-handle registry and the CRT tracked set, and the exact UCRT errno mapping table, which must match UCRT's documented `_doserrno`→`errno` table.
- Whether `rename` stages through the existing copy-up helper or a new one, provided the base is untouched.
