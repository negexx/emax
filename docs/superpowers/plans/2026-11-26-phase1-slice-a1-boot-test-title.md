# Slice A1 — boot the test title — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `emax-launcher run <title-dir>` boots the synthetic test title in an `emax-host.exe` child, which maps, relocates and binds it, gives it static TLS through a generated carrier DLL, and exits with `0x45`, writing `run-report.json`.

**Architecture:** The child maps the title itself (design approach A). `emax-pe` gains relocation entries and IAT slots; `emax-hle` holds the import rule table; `emax-loader` does mapping, binding (with a thunk page for stubs and traps), the TLS carrier and the run; `emax-launcher` gains the `emax-host` binary, the `run` command, and the event → report pipeline.

**Tech Stack:** Rust 1.85 (edition 2024), `windows` 0.62, `serde`/`serde_json`, `insta`, `cargo-nextest`.

**Spec:** `docs/superpowers/specs/2026-11-26-phase1-scope-and-slice-a1-design.md` (approved 26/11/2026)

## Global Constraints

- Windows 11 x64 only; `rust-version = "1.85"` (no naked functions: use `global_asm!` or runtime-written machine code).
- Every `unsafe` block has `// SAFETY:`; every crate root has `#![deny(unsafe_op_in_unsafe_fn)]`.
- Library crates (`emax-pe`, `emax-loader`, `emax-hle`) return typed error enums; catch-all errors only in `emax-launcher`.
- No new `EMAX_*` switch. No new dependency beyond `windows`, `serde`, `serde_json`, `insta` (already in `[workspace.dependencies]`); `windows` features enabled per crate, only the namespaces it calls.
- No `println!`/`eprintln!` outside `xtask`, test helpers and `emax-launcher` binaries; the host's event stream writes to stdout explicitly through `std::io::Write`.
- Tests needing the generated test title have `test_title` in their name and `#[ignore = "needs cargo xtask gen-test-title"]`; hosted CI runs them with `--run-ignored only -E 'test(/test_title/)'`.
- The title folder is never written. Report paths are relative to the title dir.
- Never accept `insta` snapshots in an agent session; leave `.snap.new` files pending for the user.
- Commits: conventional (`feat:`, `test:` …), ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Done gate per task: `cargo check --workspace --all-targets`, `cargo nextest run --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`, `cargo xtask policy`.

## Review Focus

1. **An import with no table entry is called** → the host emits a `trap` event naming `dll!import` and exits `0xE0A0_0002`; it never returns garbage to the title. (Task 4 test `calling_a_trap_thunk_reports_the_import_and_exits`.)
2. **The title's preferred range is occupied and the image has no relocations** → `LoaderError::PreferredBaseUnavailable`, exit `0xE0A0_0001`, never a jump into unrelocated code. (Task 2 test `an_unrelocatable_image_at_a_taken_base_is_an_error`.)
3. **An unsupported relocation type** (anything but `ABSOLUTE`/`DIR64`) → `LoaderError::UnsupportedRelocation { rva, kind }`, nothing executed. (Task 2 test `an_unsupported_relocation_type_is_rejected`.)
4. **A thread the title creates sees the TLS template**, not zeros; a broken carrier shows as exit `0x46`, not a crash. (Task 6 change + test `run_test_title_exits_0x45`.)
5. **`xaudio2_9.dll` absent or failing** on a runner → bound as a logging stub returning `E_FAIL`, marked `passthrough_unavailable`; the run still exits `0x45`. (Task 3 test `a_missing_passthrough_dll_becomes_a_reported_stub`.)

---

### Task 1: `emax-pe` — relocation entries and IAT slots

**Files:**
- Modify: `crates/emax-pe/src/relocs.rs`, `crates/emax-pe/src/imports.rs`, `crates/emax-pe/src/lib.rs` (re-exports)
- Test: existing unit-test modules in those files (hand-built byte fixtures, as the crate already does)

**Interfaces:**
- Produces:
  - `pub struct Relocation { pub rva: Rva, pub kind: u8 }` and `impl PeImage<'_> { pub fn relocation_entries(&self) -> Result<Vec<Relocation>, PeError> }` — every entry in block order, `kind` = the high 4 bits (0 `ABSOLUTE`, 10 `DIR64`, others passed through), capped like the existing summary walk.
  - `ImportModule` gains `pub iat_rva: Rva` (the descriptor's `FirstThunk`); entry `i` of `entries` lives at `iat_rva + 8 * i`. Delay imports: `iat_rva` = the delay descriptor's IAT.
- [ ] **Step 1:** Write failing tests `relocation_entries_list_every_entry_with_its_kind` (two blocks, DIR64 + ABSOLUTE padding; assert exact `(rva, kind)` list) and `import_modules_report_their_iat_rva` (fixture with `FirstThunk = 0x2000`; assert `iat_rva == Rva(0x2000)`).
- [ ] **Step 2:** `cargo nextest run -p emax-pe` → both FAIL (missing items).
- [ ] **Step 3:** Implement; reuse the bounds-checked block walk from `relocations()` (make `relocations()` a fold over the same iterator so the two never disagree).
- [ ] **Step 4:** `cargo nextest run -p emax-pe` → PASS; `inspect` snapshot unchanged (`cargo nextest run -p emax-launcher --run-ignored only -E 'test(/test_title/)'` after `cargo xtask gen-test-title`).
- [ ] **Step 5:** Commit `feat: expose relocation entries and IAT locations from emax-pe`.

### Task 2: `emax-loader` — map and relocate

**Files:**
- Create: `crates/emax-loader/src/error.rs`, `crates/emax-loader/src/map.rs`, `crates/emax-loader/src/exit.rs`
- Modify: `crates/emax-loader/src/lib.rs`, `crates/emax-loader/Cargo.toml` (deps `emax-pe`, `emax-hle`, `windows` with `Win32_Foundation`, `Win32_System_Memory`, `Win32_System_LibraryLoader`, `Win32_System_Threading`, `Win32_System_SystemServices`)

**Interfaces:**
- Produces:
  - `pub enum LoaderError { Read { path: std::path::PathBuf, source: std::io::Error }, Parse(PeError), Reserve { base: u64, size: u32, code: i32 }, PreferredBaseUnavailable { base: u64 }, UnsupportedRelocation { rva: u32, kind: u8 }, Protect { rva: u32, code: i32 }, Carrier(CarrierError), Bind(BindError) }` (+ `Display`, `Error`; `CarrierError`/`BindError` defined in Tasks 4–5, add variants then). `Read` added during the A1 review: the image file could not be read, `Display` names only its file name, and the value keeps the full path for callers.
  - `pub enum ExitCode` in `exit.rs`: `LoaderFailed = 0xE0A0_0001`, `UnresolvedImport = 0xE0A0_0002`, `BadArguments = 0xE0A0_0003`; `pub const TITLE_TLS_BROKEN: u32 = 0x46` (documentation constant, the title owns it).
  - `pub fn apply_relocations(image: &mut [u8], entries: &[Relocation], delta: i64) -> Result<(), LoaderError>` (pure, no OS).
  - `pub struct MappedImage { pub base: u64, pub preferred_base: u64, pub size: usize, pub relocated: bool }` with `pub fn map(pe: &PeImage<'_>, force_relocate: bool) -> Result<MappedImage, LoaderError>` (reserve → commit RW → copy headers/sections → relocate) and `pub fn protect_sections(&self, pe: &PeImage<'_>) -> Result<(), LoaderError>` (called after binding).
- [ ] **Step 1:** Failing unit tests on buffers: `dir64_entries_shift_by_a_positive_delta`, `dir64_entries_shift_by_a_negative_delta`, `absolute_entries_are_padding`, `an_unsupported_relocation_type_is_rejected` (kind 3 → `UnsupportedRelocation { rva, kind: 3 }`).
- [ ] **Step 2:** Failing OS tests: `an_unrelocatable_image_at_a_taken_base_is_an_error` — reserve a range yourself, then `map` a minimal hand-built PE (no reloc directory) whose `ImageBase` is that range → `PreferredBaseUnavailable`; and `mapping_the_test_title_at_its_preferred_base` / `mapping_the_test_title_relocated` (`test_title`, ignored): `relocated` false/true, section bytes equal file bytes outside relocated slots.
- [ ] **Step 3:** Run → FAIL. Implement. Reservation is the first OS call `map` makes; `force_relocate` skips the preferred attempt. Protections from section characteristics (`R`, `RW`, `RX`, `RWX` → `PAGE_*`).
- [ ] **Step 4:** `cargo nextest run -p emax-loader` (+ the ignored ones after `cargo xtask gen-test-title`) → PASS.
- [ ] **Step 5:** Commit `feat: map and relocate PE images in emax-loader`.

### Task 3: `emax-hle` — import rule table

**Files:**
- Create: `crates/emax-hle/src/imports.rs`, `crates/emax-hle/src/kernelx.rs`
- Modify: `crates/emax-hle/src/lib.rs`, `crates/emax-hle/Cargo.toml` (`windows`: `Win32_Foundation`, `Win32_System_Memory`, `Win32_System_Threading`)

**Interfaces:**
- Produces:
  - `pub enum ImportKey<'a> { Name(&'a str), Ordinal(u16) }`
  - `pub enum Rule { Hle(*const ()), SystemDll { dll: &'static str, symbol: &'static str }, Stub { ret: u64 } }` (`Hle` holds the address of an `extern "system"` fn in `kernelx.rs`)
  - `pub struct RuleSource { pub kind: RuleKind, pub rule: Rule }`, `pub enum RuleKind { Alias, Hle, PassThrough, TitleDll, SystemDll, Stub }` (order = `.claude/rules/loader-hle.md`; A1 only fills `Hle`, `SystemDll`, `Stub`)
  - `pub fn lookup(dll: &str, key: ImportKey<'_>) -> Option<RuleSource>` — DLL names case-insensitive, `.dll` suffix optional; `None` = trap.
  - `pub const E_NOTIMPL: u64 = 0x8000_4001; pub const E_FAIL: u64 = 0x8000_4005;`
  - kernelx forwards: `VirtualAlloc`, `CreateThread`, `WaitForSingleObject` (plain forwards to Win32, exact Win32 signatures).
- Table (exact, from the spec): `kernelx!{VirtualAlloc, CreateThread, WaitForSingleObject}` → Hle; `xaudio2_9!XAudio2Create` → SystemDll `xaudio2_9.dll`/`XAudio2Create`; `xgameruntime!{XGameRuntimeInitialize, XTaskQueueCreate}` → Stub `E_NOTIMPL`; `emax_synthetic_ordinals!#1`, `#7` → Stub `0`.
- [ ] **Step 1:** Failing tests: `lookup_matches_dll_names_case_insensitively_with_or_without_suffix` (`"KERNELX"`, `"kernelx.dll"`), `xgameruntime_calls_are_stubs_returning_e_notimpl`, `synthetic_ordinals_are_stubs_returning_zero`, `an_unknown_import_has_no_rule` (`kernelx!ExitProcess` → `None`).
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement as a `static` slice searched linearly. **Step 4:** PASS. **Step 5:** Commit `feat: add the A1 import rule table to emax-hle`.

### Task 4: `emax-loader` — binding, thunks, events

**Files:**
- Create: `crates/emax-loader/src/bind.rs`, `crates/emax-loader/src/thunks.rs`, `crates/emax-loader/src/events.rs`

**Interfaces:**
- Consumes: `emax_hle::imports::lookup`, `MappedImage`, `ImportModule::iat_rva`.
- Produces:
  - `pub enum Event { Mapped { preferred_base: u64, actual_base: u64, relocated: bool }, Bound { dll: String, import: String, rule: &'static str }, StubCalled { dll: String, import: String }, Trap { dll: String, import: String }, Exited { code: u32 } }`, serialised as one JSON object per line with `"event": "<snake_case variant>"`; `import` is the name or `"#<ordinal>"`; `rule` ∈ `hle | system_dll | stub | passthrough_unavailable | trap`.
  - `pub trait EventSink: Send + Sync { fn emit(&self, event: &Event); }` and `pub struct StdoutSink` (locks stdout per line, flushes).
  - `pub struct ThunkPage { base: *mut u8, len: usize }` — owns the RX thunk page; never freed in A1 (the process ends with the title).
  - `pub fn bind_imports(pe: &PeImage<'_>, image: &MappedImage, sink: &'static dyn EventSink) -> Result<ThunkPage, BindError>`; `BindError { SystemDll { dll: String, code: i32 }, ThunkPage(i32), IatOutOfRange { rva: u32 } }`.
  - SystemDll rule: load `C:\Windows\System32\<dll>` by full path (`GetSystemDirectoryW` + name) with `LOAD_LIBRARY_SEARCH_SYSTEM32`; on load or `GetProcAddress` failure, bind a stub returning `E_FAIL` and emit `rule: "passthrough_unavailable"` (not an error).
- Thunk algorithm (not determined by the signatures): one RW page per run, filled then flipped to RX. Per stub/trap import `i`: `mov r10d, i` (`41 BA imm32`), `mov rax, common` (`48 B8 imm64`), `jmp rax` (`FF E0`). `common` is a `global_asm!` routine: `sub rsp, 40; mov ecx, r10d; call emax_thunk_dispatch; add rsp, 40; ret` (keeps 16-byte alignment and shadow space). `extern "system" fn emax_thunk_dispatch(index: u32) -> u64` looks up entry `index` in a process-global table set once by `bind_imports`: stub → emit `StubCalled`, return `ret`; trap → emit `Trap`, `ExitProcess(UnresolvedImport)`.
- [ ] **Step 1:** Failing tests: `binding_writes_hle_addresses_into_the_iat` (bind the mapped test title, `test_title`, ignored; read IAT slot of `kernelx!VirtualAlloc` == the HLE fn address); `a_stub_thunk_returns_its_value_and_reports_the_call` (in-process: build a one-entry thunk page with a recording sink, call it as `extern "system" fn() -> u64`, assert `0x8000_4001` and one `StubCalled`); `calling_a_trap_thunk_reports_the_import_and_exits` (spawn the test binary itself with a marker argument via `std::env::current_exe()`, child calls a trap thunk; parent asserts exit code `0xE0A0_0002` and the `trap` line names `kernelx!ExitProcess`); `a_missing_passthrough_dll_becomes_a_reported_stub` (rule pointing at `emax-no-such.dll` → `passthrough_unavailable`, thunk returns `E_FAIL`).
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement. **Step 4:** PASS. **Step 5:** Commit `feat: bind imports through rules, stubs and traps`.

### Task 5: `emax-loader` — TLS carrier

**Files:**
- Create: `crates/emax-loader/src/tls.rs`, `crates/emax-loader/src/carrier_writer.rs`

**Interfaces:**
- Consumes: `TlsInfo` (template, zero-fill, alignment, `index_va`, `callbacks`), `MappedImage`.
- Produces:
  - `pub fn write_carrier(template: &[u8], zero_fill: u32, alignment: u32) -> Vec<u8>` — a data-only PE32+ DLL: `IMAGE_FILE_DLL`, no imports, no relocations needed (no absolute pointers except the TLS directory's own fields, which are VAs at the carrier's `ImageBase`, so the writer also emits DIR64 relocations for those four fields), one `.tls` section holding the template, one `.rdata` section holding the TLS directory and the index slot. `AddressOfCallBacks` points at a single null.
  - `pub enum CarrierError { Write(std::io::Error), Load(i32), NoIndex }`
  - `pub struct TlsCarrier { pub index: u32 }` with `pub fn install(pe: &PeImage<'_>, image: &MappedImage, scratch: &Path) -> Result<Option<TlsCarrier>, LoaderError>` — reads the template from the **mapped** image, writes `scratch/emax-tls-carrier.dll`, `LoadLibraryExW` with `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR`, reads the carrier's index slot, writes it to the title's `index_va` (rebased by the relocation delta); `None` when the title has no TLS directory.
  - `pub fn set_title_callbacks(base: u64, callbacks: Vec<u64>)` + the host's own TLS callback hook `pub unsafe extern "system" fn forward_tls_callback(module: *mut c_void, reason: u32, reserved: *mut c_void)` that, once callbacks are set, calls each title callback with the title base for `THREAD_ATTACH`/`THREAD_DETACH`; `PROCESS_ATTACH` is invoked explicitly by `run` (Task 6) before the entry.
- [ ] **Step 1:** Failing tests: `the_carrier_parses_back_with_the_same_tls_layout` (`write_carrier(b"emax-tls-templ!!", 32, 16)` → `PeImage::parse(..).tls()` has `template_raw_size 16`, `zero_fill 32`, `alignment 16`); `a_loaded_carrier_gives_every_new_thread_the_template` (write + load in-process from a temp dir, spawn a thread, read `TEB->ThreadLocalStoragePointer[index]` via `gs:[0x58]`, assert the 16 bytes then 32 zeros).
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement. **Step 4:** PASS. **Step 5:** Commit `feat: give mapped titles static TLS through a generated carrier DLL`.

### Task 6: `emax-host`, `emax-launcher run`, and the test-title TLS check

**Files:**
- Create: `crates/emax-loader/src/run.rs`, `crates/emax-launcher/src/bin/emax-host.rs`, `crates/emax-launcher/src/run.rs`, `crates/emax-launcher/tests/run_test_title.rs`
- Modify: `crates/emax-launcher/src/cli.rs` (`run` subcommand), `crates/emax-launcher/Cargo.toml` (`emax-loader` dep; host link args via `build.rs`: `cargo:rustc-link-arg-bin=emax-host=/BASE:0x700000000`), `test-titles/basic/src/main.rs`, `test-titles/basic/src/imports.rs`, `crates/emax-launcher/tests/snapshots/inspect_test_title__inspect_test_title_matches_snapshot.snap` (left pending as `.snap.new`)

**Interfaces:**
- Consumes: everything above.
- Produces:
  - `emax_loader::run::boot(image: &Path, scratch: &Path, force_relocate: bool, sink: &'static dyn EventSink) -> Result<std::convert::Infallible, LoaderError>` — parse → map → bind → TLS install → protect → validate callbacks and entry → `Mapped` event → set title callbacks → title `PROCESS_ATTACH` callbacks → call entry as `extern "system" fn() -> u32` → emit `Exited { code }` → `ExitProcess(code)`. (**Order corrected during the A1 Opus review:** validation comes before `Mapped`, and `Mapped` before the process-attach callbacks, so a malformed entry runs no title code and a trap inside a callback is reported as `mapped` + `trap`.)
  - Host CLI: `emax-host --image <abs path> --scratch <abs dir> [--relocate]`; bad args → exit `0xE0A0_0003`; `LoaderError` → one-line message on stderr (relative paths) + exit `0xE0A0_0001`. The host's own TLS callback is registered with the same `.CRT$XLB` technique the test title uses and calls `forward_tls_callback`.
  - `emax_launcher::run::run_title(title_dir: &Path, exe: Option<&str>, host: &Path, scratch: &Path, relocate: bool) -> Result<RunReport, RunError>` — spawns the host with `env_clear()` plus `SystemRoot`, `PATH=%SystemRoot%\System32`, `TEMP`/`TMP` = scratch, stdout and stderr piped, no other inherited handles; folds events into `RunReport { title_exe: String, preferred_base: u64, actual_base: u64, relocated: bool, exit_code: u32, imports: Vec<{dll, import, rule}>, stub_calls: BTreeMap<String /* "dll!import" */, u32>, traps: Vec<String> }`.
  - CLI: `emax-launcher run <title-dir> [--exe <file>] [--out <path>] [--relocate]`; scratch `<system temp>/emax-run/<launcher pid>/` (**corrected during the branch review** from `target/emax-run/<launcher pid>/`, which wrote into the title folder when the launcher ran from inside it; a scratch inside the title is now a typed error); host = `emax-host.exe` beside `current_exe()`; `--exe` required only with several `.exe` files; default out `run-report.json` in the CWD; the launcher's own process exit code is the produced report's `exit_code` (usage `2`, launcher-side failure `1`, loader failure its reserved host code) — *corrected during the A1 Opus review*, when it exited 0 for any run that produced a report.
- Test-title change (synthetic code only): `imports.rs` adds `kernelx!WaitForSingleObject(handle, ms) -> u32` (source comment: public Win32 docs); `worker` reads `gs:[0x58]`, indexes it with `TLS_INDEX`, compares 16 bytes to `TLS_TEMPLATE`, stores the result in a static `AtomicU32`; `start()` waits on the thread handle (`INFINITE`) and returns `0x45` on match, `0x46` otherwise.
- [ ] **Step 1:** Failing integration tests (all `test_title`, ignored; host path from `env!("CARGO_BIN_EXE_emax-host")`, scratch in a temp dir under `target/`):
  - `run_test_title_exits_0x45`: `exit_code == 0x45`; `imports.len() == 8` with rules `kernelx!*` → `hle`, `XAudio2Create` → `system_dll` or `passthrough_unavailable`, the two `xgameruntime` imports and `#1`/`#7` → `stub`; `stub_calls` has each of those four exactly once; `traps` empty; `relocated == false`, `actual_base == preferred_base`.
  - `run_test_title_relocated_exits_0x45`: with `relocate = true` → `0x45`, `relocated == true`, `actual_base != preferred_base`.
  - `run_test_title_leaves_the_title_folder_unchanged`: SHA-256 of every file in the title dir before/after (reuse `xtask`'s hashing approach via a small test helper; no new dep).
- [ ] **Step 2:** `cargo xtask gen-test-title` then `cargo nextest run -p emax-launcher --run-ignored only -E 'test(/run_test_title/)'` → FAIL.
- [ ] **Step 3:** Implement loader `run`, host bin, launcher `run`, CLI, test-title change.
- [ ] **Step 4:** Regenerate the title, rerun → PASS. Run the `inspect` snapshot test: it FAILS with the 8th import; leave the `.snap.new` pending and say so in the commit message.
- [ ] **Step 5:** Full done gate (Global Constraints) green; commit `feat: boot the test title through emax-host and emax-launcher run`.

---

## After the last task

`superpowers:requesting-code-review` per task (`reviewer`), then `branch-reviewer` before the PR. The PR records: both run tests' exit codes, the run-report for the preferred-base run, and the pending `inspect` snapshot for the user to accept.
