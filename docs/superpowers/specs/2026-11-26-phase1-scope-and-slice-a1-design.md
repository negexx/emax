# Phase 1 scope, and slice A1 (boot the test title) — design

**Status:** draft, awaiting approval · **Date:** 26/11/2026
**Roadmap:** phase 1 "Boot to menus" (audit § Phase 1; `.claude/docs/architecture.md` roadmap). Phase 0 closed with PRs #2–#5.

## Intent

Phase 1 ends when GTA VI 1.0.2.1 reaches its menus on the PC, measured. That needs four separable projects; this document fixes their order and boundaries, then designs the first slice of the first one. The first slice exists to make the loader real end to end on a binary we control: from "launcher starts a child" to "title code ran natively and returned", with every import decision visible in a report. Everything later in track A grows out of the pieces this slice puts in place.

## Phase 1 decomposition (agreed order)

| Track | Content | Needs | Done when |
|---|---|---|---|
| **A. Loader** (first) | host process, PE mapping, relocation, data-driven import binding + stub database, TLS carrier, kernelx memory/threads, KERNELBASE file hooks + copy-on-write overlay, XGameRuntime/XAudio2/Opus passthrough, AMD-only instruction fallback | test title; real dump from A5 | the real title runs until its first D3D12.X call |
| **B. D3D12.X front end** | logging null device → real device, `PresentX`, frame pacing | A | menus presented |
| **C. Shader compiler v1** | ISA-XML decoder generator, SSA, structuring, DXIL writer, differential tests (WARP + AMD) | nothing from A/B | independent; can run in parallel with A |
| **D. Pipelines** | first-use compile in a separate process, disk cache, stand-ins | C, B | menu shaders built without stalls |

Track A slices (each one vertical, ending in a test that runs on hosted CI unless marked):
- **A1 — boot the test title** (this document).
- **A2 — threads and memory for real:** kernelx `VirtualAlloc`/`VirtualFree`/`VirtualProtect` semantics and the title-memory range registry that the GPU heaps (ADR 0003) will read; thread creation/exit with TLS callbacks on every thread; test title grows a thread + TLS round trip.
- **A3 — files:** KERNELBASE hooks, copy-on-write overlay with whiteouts, title folder byte-identical after a run (test).
- **A4 — passthroughs:** XGameRuntime (only when Gaming Services is present; otherwise reported), XAudio2.9, `MSOpusDecoder.dll`, title's own DLLs; per-title import overrides as a data file.
- **A5 — the real title** (local + self-hosted only, `game_data_` tests): `inspect` on the dump, bind its imports, run until the first unresolved call; the report drives which kernelx/XGameRuntime functions come next. Repeats until the first D3D12.X call.
- **A6 — AMD-only instruction fallback** (fault-handler emulation of SSE4a/CLZERO/MONITORX/MWAITX/CLWB for non-Zen CPUs).

**Phase 1 gate, proposed (to confirm when track B is brainstormed):** "reaches its menus" = the title calls `PresentX` at least 300 times after boot with no unresolved-import trap and no device removal, and a locally kept screenshot of the last frame shows the main menu. The count and screenshot are recorded in the PR; the screenshot never leaves the machine.

## Slice A1 — goals, non-goals, anti-goals

**Goal:** `emax-launcher run <title-dir>` boots `target/test-titles/basic/basic.exe` in a child process, maps and relocates it, binds every import through one data-driven table, gives it working static TLS through a carrier DLL, runs its entry point natively, and exits with the title's code `0x45`. A `run-report.json` lists how every import was resolved and every stub that was called. This works with the title at its preferred base and when forced to relocate.

**Non-goals (later slices):** file hooks and the overlay (A3); real XGameRuntime passthrough (A4); faithful kernelx memory semantics (A2 — A1 forwards to Win32); per-title override files (A4); AMD instruction fallback (A6); any D3D12.X; running anything but the test title.

**Anti-goals:**
- An import that silently does nothing. Every binding is visible in the report; an import with no table entry traps loudly when called.
- Launcher state leaking into the child (environment, handles, CWD beyond what the host is given).
- Any write into the title folder.
- A design that only works because the test title is small: the TLS carrier must take the template size from the image, not from a constant.

## Constraints

- Rust stable, edition 2024, Windows 11 x64 only; `windows` crate features per crate; `#![deny(unsafe_op_in_unsafe_fn)]`; every `unsafe` has `// SAFETY:`.
- Library crates return typed error enums; catch-alls only in `emax-launcher`.
- No new `EMAX_*` switch. No new dependency without the user's OK (A1 needs none beyond `windows`, `serde`, `serde_json` already in the workspace).
- Tests that need the test title have `test_title` in their name/path (hosted CI selects them).
- The test title stays synthetic; nothing from a real console binary in the tree.

## Approaches

**How the title's code gets into the child** (decided by the user: **A**).
- **A — the child maps the title itself (picked).** The launcher starts `emax-host.exe`; the host maps, relocates, binds, sets up TLS and calls the entry in its own process. HLE functions are plain function pointers in the host. One process to debug, no cross-process writes, matches the architecture doc's boot flow. Risk: something in the host may already occupy the title's preferred base → the host reserves it first thing and otherwise relocates.
- **B — the parent builds the child from outside** (`CreateProcess` suspended, `VirtualAllocEx`/`WriteProcessMemory`, inject the HLE DLL, resume). Full control of layout before child code runs, but every patch is cross-process and HLE still needs injecting. Rejected: much harder to test and debug for no runtime gain.
- **C — patch the import table and let Windows load the title as a DLL.** Rejected: writes modified binaries, and EXEs loaded as DLLs skip their own entry and TLS setup.

Performance: A and B end in the same state (title code native, HLE calls in-process), so frame time is unaffected; relocation costs nothing after load.

## Design

### Processes and binaries

- `emax-launcher run <title-dir> [--exe <file>] [--out <run-report.json>]`. `--exe` is required only when the folder holds more than one `.exe`. The launcher resolves the image, creates a scratch dir under `<system temp>/emax-run/<pid>/` (*my call*; later the overlay root — **corrected during the A1 branch review**: a CWD-relative `target/emax-run/<pid>/` wrote into the title folder when the launcher was started from inside it, so the scratch moved to the system temp dir and a scratch inside the title is now a typed error), and spawns `emax-host.exe` next to itself with an explicit argument list and a minimal explicit environment (`SystemRoot`, `PATH` limited to System32, `TEMP` → scratch). Handles are not inherited except the child's stdout and stderr pipes.
- `emax-host.exe` is a second binary in the `emax-launcher` package (`src/bin/emax-host.rs`, *my call*), a thin `main` over `emax-loader`. Exit code = the title's exit code; loader failures use reserved codes `0xE0A0_0001..` documented in one enum.
- The launcher's own process exit code is the run's: after writing `run-report.json` and its summary line, `emax-launcher run` exits with `report.exit_code`, so the title's `0x45`, a broken-TLS `0x46` and a trap's `0xE0A0_0002` all pass through unchanged; usage errors stay `2` and launcher-side failures `1` (**corrected during the A1 Opus review**: it exited 0 whenever a report had been produced).
- Child → parent channel: the host writes JSON lines (one event per line: `bound`, `stub_called`, `trap`, `exited`) to stdout; the launcher turns them into `run-report.json` (paths relative to the title dir, same rules as `report.json`). Title stdout is not a thing at this stage (no CRT).

### Mapping (`emax-loader::map`)

1. Parse with `emax-pe` (headers, sections, relocations, imports, TLS).
2. First action in `main`, before any allocation that could land there: `VirtualAlloc(ImageBase, SizeOfImage, MEM_RESERVE)`. If that fails, or `--relocate` is passed (*test-only flag on the host, not an env switch*), reserve anywhere. An image without relocation data whose preferred range is taken is `LoaderError::PreferredBaseUnavailable`, never a silent failure. `emax-host.exe` is linked with a preferred base far from the usual EXE default `0x1_4000_0000` (e.g. `/BASE:0x7_0000_0000`) so the title's usual range is free deterministically, not by ASLR luck — *my call*. The report records preferred base, actual base and `relocated: bool`.
3. Commit, copy headers and sections (raw data, zero-fill the rest), apply base relocations by delta (`DIR64` and `ABSOLUTE` only; anything else → typed error), then set per-section protections from section characteristics, after binding.

### Import binding (`emax-loader::imports`, table in `emax-hle`)

One ordered table of rules, matched per `(dll, name-or-ordinal)`, case-insensitive DLL names, in the order fixed by `.claude/rules/loader-hle.md`:
1. config alias → 2. own HLE → 3. pass-through to a PC DLL → 4. title's own DLL → 5. allowlisted system DLL → 6. logging stub with a return value.

A1 fills only what the test title needs:

| Import | Rule | Behaviour |
|---|---|---|
| `kernelx!VirtualAlloc`, `kernelx!CreateThread`, `kernelx!WaitForSingleObject` (new, see Testing) | own HLE | plain forwards to the Win32 functions. The carrier already gives every thread its TLS slot and the host's TLS callback already forwards thread attach/detach, so `CreateThread` does nothing extra in A1 (running callbacks again would run them twice); it stays an HLE entry because A2 hooks thread creation there. `emax-hle` does not call into `emax-loader`; the dependency runs loader → hle (the table lives in hle) — *my call* |
| `xaudio2_9!XAudio2Create` | allowlisted system DLL | `LoadLibraryExW` from System32 by full path, `GetProcAddress`. If the DLL or symbol is missing, the import is bound to a logging stub returning `E_FAIL` and the report marks it `passthrough_unavailable`; the call's own result (success or an error on a runner with no audio device) is passed back to the title as is. The test title ignores that result, so tests do not depend on audio — *my call* |
| `xgameruntime!XGameRuntimeInitialize`, `xgameruntime!XTaskQueueCreate` | logging stub | return `E_NOTIMPL` (`0x80004001`), report the call |
| `emax_synthetic_ordinals!#1`, `#7` | logging stub | return `0`, report the call |
| anything else | none | bound to a **trap**: logs `dll!name`, emits a `trap` event, exits with the reserved "unresolved import called" code |

Stubs and traps need a distinct entry address per import so they can report which import was called: the host keeps a small executable page of per-import thunks (`mov r10, <index>; jmp common`) *my call*; the common handler records the call and returns the rule's value. The table is Rust data (`&'static [ImportRule]`), so a new title needs entries, not code; file-based per-title overrides arrive in A4.

The report's `imports` section lists every import with its rule; `stub_calls` counts calls per import.

### TLS carrier (`emax-loader::tls`)

Windows only gives static TLS slots to modules it loads itself, so:
1. After relocation, read the title's TLS template (start/end, zero-fill, alignment) from the *mapped* image, so relocated pointers inside the template are already fixed.
2. Generate a data-only DLL into the scratch dir: headers, one `.tls` section whose template is exactly the title's template bytes, a TLS directory with the same zero-fill and alignment, no code, no imports, no callbacks. Writer lives in `emax-loader` (a few hundred bytes; `emax-pe` stays read-only) — *my call*.
3. `LoadLibraryExW` it by full path with `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR`; Windows allocates the slot and initialises it with the template on every existing and future thread.
4. Write the carrier's TLS index into the title's `AddressOfIndex`.
5. Title TLS callbacks: the host has its own TLS callback (Windows calls it for every thread); it forwards `DLL_PROCESS_ATTACH`/`THREAD_ATTACH`/`THREAD_DETACH` to the title's callback array with the title's image base. Process attach is invoked explicitly before the entry point.

### Running

The host calls the title's `AddressOfEntryPoint` as `extern "system" fn() -> u32` on its main thread (*observed on the test title; real titles may use a CRT-style entry — revisited in A5*), then `ExitProcess(code)` after emitting `exited`.

### Errors

`emax-loader::LoaderError` (typed): parse, reserve/commit, unsupported relocation type, TLS carrier write/load, import table malformed. The launcher maps it to the reserved exit codes and a one-line message; paths in messages are relative.

## Testing

- Unit: relocation application on hand-built buffers (both delta signs, unsupported type); rule matching order and case-insensitivity; thunk table index → import mapping; carrier writer output parses back through `emax-pe` with the same template/zero-fill/alignment.
- **Test-title change (synthetic code only), *my call*:** the worker thread reads its TLS slot (via the title's own TLS index and the TEB's TLS pointer array) and stores whether it equals the template into a static; `start()` waits for the worker through a new import `kernelx!WaitForSingleObject` and returns `0x45` if the check passed, `0x46` if it failed. Every run test therefore expects `0x45`, and `0x46` means "TLS broken". The title then has 8 imports; the existing `inspect` snapshot changes accordingly and is left pending for the user's `cargo insta review` (agents never accept snapshots).
- `run_test_title_exits_0x45` (needs `cargo xtask gen-test-title`, hosted CI): exit code `0x45` (which also proves TLS on the worker thread), report lists all 8 imports with the expected rules, `XGameRuntimeInitialize`/`XTaskQueueCreate`/ordinals #1 and #7 each called once, no traps, actual base = preferred base.
- `run_test_title_relocated_exits_0x45`: same with `--relocate`; report records actual base ≠ preferred and `relocated: true`.
- `unresolved_import_traps_with_its_name`: a second synthetic import added to the test title on a code path selected by a host flag would complicate the title; instead a unit-level test binds a fake table entry to the trap and calls it in-process. *my call*
- The title folder is unchanged after the run (hash before/after) — cheap now, mandatory from A3.

## Left to the builder

Module layout inside `emax-loader`; JSON event field names (stable once snapshotted with `insta`); exact reserved exit-code values; how the thunk page is allocated and protected (RX after writing); host argument syntax beyond `--relocate`.
