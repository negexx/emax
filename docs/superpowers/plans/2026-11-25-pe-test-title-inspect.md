# emax-pe, Test Title and `inspect` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A panic-free PE32+ parser in `emax-pe`, a console-shaped `no_std` Rust test title built by `cargo xtask gen-test-title`, and `emax-launcher inspect` writing a snapshot-tested `report.json`.

**Architecture:** `emax-pe` is a pure `&[u8]` parser (no OS calls, no `unsafe`). The test title is a separate Cargo project outside the workspace, linked with no CRT and `raw-dylib` imports. `inspect` walks a title folder, parses each image with `emax-pe`, and serialises a versioned report with serde.

**Tech Stack:** Rust stable 1.96 (edition 2024), MSVC linker, `serde` + `serde_json`, `insta` (json), cargo-nextest.

**Spec:** `docs/superpowers/specs/2026-11-25-pe-test-title-inspect-design.md`

## Global Constraints

- Edition 2024, stable toolchain only; no nightly anywhere, including the test title.
- `emax-pe`: no OS calls, no `unsafe`, no dependencies; every offset/RVA/size uses checked arithmetic; counts are capped; malformed input returns `Err(PeError)`, never panics or over-reads.
- New dependencies allowed: `serde` (derive), `serde_json`, `insta` (feature `json`, dev-only), in `[workspace.dependencies]`, used only by `emax-launcher`. Nothing else.
- No real console binary, SDK header or SDK-derived list in the tree. Import names cite their public source in a comment; ordinals only on the synthetic `emax_synthetic_ordinals.dll`.
- The built test-title `.exe` lives only under `target/`; `cargo xtask policy` must pass.
- `report.json` contains no file contents and no absolute paths (paths relative to the title dir, `/` separators).
- Never accept insta snapshots in an agent session; leave them pending for the user.
- Every `#[ignore]`d test that needs the generated test title has `test_title` in its name. CI selects those tests by that name, so game-data tests, which are also ignored, never run on hosted CI. Never use `--run-ignored all` in CI.
- Workspace clippy lints (no unwrap/expect/print in non-test code) apply; `emax-launcher` may print and may use a catch-all error.
- Git Bash: export `PATH="/c/Program Files (x86)/Microsoft Visual Studio/18/BuildTools/VC/Tools/MSVC/14.52.36615/bin/Hostx64/x64:$PATH"` before cargo.

## Review Focus

- A PE whose section table, import descriptors or relocation blocks point past the end of the file, overlap, or loop (an import thunk list with no terminator): `Err`, bounded time and memory.
- An RVA that falls in a section's virtual-but-not-raw tail (`VirtualSize > SizeOfRawData`): `rva_to_offset` returns `None`, not an offset into the next section.
- A title folder containing a non-PE `.dll`, a symlink, or a nested directory: `inspect` reports a per-image error and continues; it never follows symlinks or writes into the title folder.
- Running `inspect` on the test title on another machine or rustc version: the snapshot stays stable (toolchain-dependent fields redacted).
- Hosted CI: the test title build must work on `windows-latest` (MSVC present, no VsDevCmd), and nextest must find the generated `.exe`.

## Model per task

| Task | Implementer | Why |
|---|---|---|
| 1 Test title + `gen-test-title` (TLS spike) | Sonnet 5.5, high | no-CRT linking, raw-dylib, TLS directory on stable: toolchain-heavy and uncertain |
| 2 `emax-pe` headers, sections, RVA mapping | Haiku 5.5, xhigh | contained parsing with exact tests |
| 3 `emax-pe` directories (imports, delay, exports, TLS, relocs, exceptions) | Sonnet 5.5, high | untrusted-input parsing across many structures; correctness and bounds |
| 4 `inspect` + `report.json` + snapshot | Haiku 5.5, xhigh | glue over Task 3's API |
| 5 CI step + rule update | Haiku 5.5, xhigh | small config edits |

Every task gets a Sonnet 5.5 `reviewer` pass. Tasks 1 and 2 can run in parallel; 3 needs 2; 4 needs 1 and 3; 5 needs 1.

---

### Task 1: Test title and `cargo xtask gen-test-title`

**Files:**
- Create: `test-titles/basic/Cargo.toml`, `test-titles/basic/build.rs`, `test-titles/basic/src/main.rs`, `test-titles/basic/src/imports.rs`, `test-titles/basic/src/tls.rs`
- Create: `xtask/src/gen_test_title.rs`; Modify: `xtask/src/main.rs` (subcommand), root `Cargo.toml` (`[workspace] exclude = ["test-titles"]`)

**Interfaces:**
- Produces: `target/test-titles/basic/basic.exe`; `xtask::gen_test_title::run(root: &Path) -> Result<PathBuf, Box<dyn Error>>`; `cargo xtask gen-test-title` exits 0 and prints the output path.

- [ ] **Step 1: TLS spike (throwaway, in the scratchpad).** Prove on stable that a `#![no_std] #![no_main]` x64 exe with `/NODEFAULTLIB /ENTRY:start /SUBSYSTEM:WINDOWS` can carry a TLS directory with non-zero template data, a non-null `AddressOfIndex`, and one callback. Check with `dumpbin /tls /headers` (in the MSVC bin dir). Record the working recipe (section names, `_tls_used` layout) in the report. If it fails, stop and report: the spec's fallback (no TLS in this slice) needs the coordinator's go-ahead.
- [ ] **Step 2: Write the failing test** in `xtask/src/gen_test_title.rs`: `generated_test_title_is_a_pe32plus_exe_with_console_imports`. It runs `run(repo_root)`, then asserts the file starts with `MZ`, has `PE\0\0` at `e_lfanew`, and contains the ASCII strings `kernelx.dll` and `emax_synthetic_ordinals.dll` (a byte search only; real parsing is Task 4's snapshot). Mark it `#[ignore = "builds the test title; run with --run-ignored"]`, because it invokes cargo. Run it, expect FAIL.
- [ ] **Step 3: Test-title crate.**
  - `panic = "abort"` in both profiles, `opt-level = "s"`, `lto = false`.
  - `build.rs` emits `cargo:rustc-link-arg-bins=` for `/NODEFAULTLIB`, `/ENTRY:start`, `/SUBSYSTEM:WINDOWS`, `/DYNAMICBASE`, `/FIXED:NO`.
  - `start()` calls at least two named imports and one ordinal import, then returns exit code `0x45` (`69`).
  - Imports: at least 3 console-named DLLs, `kernelx.dll` plus two others, each function with a `// source:` comment. `emax_synthetic_ordinals.dll` has `#[link_ordinal(1)]` and `#[link_ordinal(7)]`. Provide `#[panic_handler]`. Provide any `memcpy`/`memset`/`__chkstk` that the linker demands as tiny local definitions, and name each in the report.
  - TLS per the spike recipe.
- [ ] **Step 4: `gen_test_title::run`.** Runs `cargo build --release --manifest-path test-titles/basic/Cargo.toml --target-dir target/test-titles-build`, then copies the exe to `target/test-titles/basic/basic.exe`. A cargo failure returns `Err` with its stderr. `main.rs` dispatches `gen-test-title`.
- [ ] **Step 5: Verify.** Run `cargo xtask gen-test-title`, then `cargo nextest run -p xtask --run-ignored only -E 'test(/test_title/)'`: PASS. Run `cargo clippy -p xtask --all-targets -- -D warnings` and `cargo fmt --all -- --check`: clean. Run `cargo xtask policy`: 0 findings. Paste `dumpbin /imports /tls` output for the exe.
- [ ] **Step 6:** Leave uncommitted. The coordinator commits after review.

### Task 2: `emax-pe` headers, sections and RVA mapping

**Files:** Create `crates/emax-pe/src/{error.rs,headers.rs,sections.rs,image.rs,read.rs}` and `crates/emax-pe/src/test_builder.rs` (`#[cfg(test)]`); modify `crates/emax-pe/src/lib.rs`.

**Interfaces:**
- Produces:
  - `pub struct Rva(pub u32)`, with `Copy`/`Eq`/`Ord`/`Debug`.
  - `pub struct PeImage<'a>` with:
    - `parse(&'a [u8]) -> Result<Self, PeError>`
    - `bytes(&self) -> &'a [u8]`
    - `headers(&self) -> &Headers`
    - `sections(&self) -> &[Section]`
    - `rva_to_offset(&self, rva: Rva, len: u32) -> Option<usize>`
    - `data_directory(&self, index: DirectoryIndex) -> Option<DataDirectory>`
  - `pub struct Headers { machine: u16, characteristics: u16, image_base: u64, entry_rva: Rva, subsystem: u16, dll_characteristics: u16, size_of_image: u32, size_of_headers: u32, section_alignment: u32, file_alignment: u32, timestamp: u32 }`. Fields are pub.
  - `pub struct Section { name: String, virtual_address: Rva, virtual_size: u32, raw_offset: u32, raw_size: u32, characteristics: u32 }`. The name is lossy UTF-8 with trailing NULs trimmed.
  - `pub struct DataDirectory { rva: Rva, size: u32 }`.
  - `pub enum DirectoryIndex { Export=0, Import=1, Resource=2, Exception=3, Security=4, BaseReloc=5, Debug=6, Tls=9, LoadConfig=10, Iat=12, DelayImport=13 }`.
  - Internal `read` helpers: `u16_at`, `u32_at`, `u64_at`, `slice_at(offset, len)`, each returning `Result<_, PeError>`.
  - `#[non_exhaustive] pub enum PeError { Truncated { what: &'static str, offset: usize }, BadDosMagic, BadNtSignature, UnsupportedMachine(u16), NotPe32Plus(u16), TooManySections(u16), RvaOutOfBounds { rva: u32 }, TooManyEntries { what: &'static str, limit: usize }, Malformed { what: &'static str, offset: usize } }`, with `Display` + `Error`.
  - Caps: sections ≤ 96, data directories as declared but ≤ 16.

- [ ] **Step 1: `test_builder.rs`.** A `#[cfg(test)]` `PeBuilder` that emits a minimal valid PE32+ image. It supports `.section(name, rva, raw bytes, virtual_size)` and `.directory(index, rva, size)` and builds a `Vec<u8>`. It doesn't need to be runnable.
- [ ] **Step 2: Failing tests.**
  - `parses_minimal_pe32plus` (machine `0x8664`, image base, entry RVA, two sections)
  - `rejects_bad_dos_magic`
  - `rejects_pe32_optional_header` (magic `0x10b` → `NotPe32Plus`)
  - `rejects_non_amd64` (`0x14c` → `UnsupportedMachine`)
  - `truncated_at_every_offset_never_panics`: for each prefix length 0..len of a valid image, `parse` returns `Err` or `Ok` and never panics.
  - `rejects_section_count_over_cap`
  - `rva_maps_inside_raw_data`
  - `rva_in_virtual_tail_maps_to_none` (`VirtualSize > SizeOfRawData`)
  - `rva_range_crossing_section_end_is_none`
  - `section_name_trims_nuls`

  Run `cargo nextest run -p emax-pe`: expect FAIL.
- [ ] **Step 3: Implement.** Parse DOS header → `e_lfanew` → NT signature → file header → PE32+ optional header → data directories → section table. `rva_to_offset` succeeds only when `[rva, rva+len)` lies fully within one section's raw data, or within the headers when `rva < size_of_headers`.
- [ ] **Step 4: Verify.** Run `cargo nextest run -p emax-pe`, `cargo clippy -p emax-pe --all-targets -- -D warnings` and `cargo fmt --all -- --check`. All must PASS or come back clean.
- [ ] **Step 5:** Leave uncommitted.

### Task 3: `emax-pe` directories

**Files:** Create `crates/emax-pe/src/{imports.rs,exports.rs,tls.rs,relocs.rs,exceptions.rs}`; modify `image.rs` and `lib.rs`.

**Interfaces:**
- Consumes: Task 2's `PeImage`, `Rva`, `DirectoryIndex`, `PeError` and `read` helpers.
- Produces, as methods on `PeImage`:
  - `imports(&self) -> Result<Vec<ImportModule>, PeError>`
  - `delay_imports(&self) -> Result<Vec<ImportModule>, PeError>`
  - `exports(&self) -> Result<Option<Exports>, PeError>`
  - `tls(&self) -> Result<Option<TlsInfo>, PeError>`
  - `relocations(&self) -> Result<RelocSummary, PeError>`
  - `exception_summary(&self) -> Result<ExceptionSummary, PeError>`
- Types:
  - `pub struct ImportModule { pub dll: String, pub entries: Vec<ImportEntry> }`
  - `pub enum ImportEntry { ByName { hint: u16, name: String }, ByOrdinal(u16) }`
  - `pub struct Exports { pub dll_name: String, pub ordinal_base: u32, pub functions: u32, pub names: Vec<String> }`
  - `pub struct TlsInfo { pub template_rva: Rva, pub template_raw_size: u32, pub zero_fill: u32, pub index_va: u64, pub callbacks: Vec<u64> }`. Callback VAs are absolute; the conversion to RVAs uses `image_base`.
  - `pub struct RelocSummary { pub blocks: u32, pub entries: u32, pub dir64: u32 }`
  - `pub struct ExceptionSummary { pub functions: u32 }`
- Caps: 4,096 modules, 65,536 entries per module, 65,536 reloc blocks, 1,024 TLS callbacks, and names ≤ 4,096 bytes. A name with no NUL terminator returns `Malformed`.

- [ ] **Step 1: Failing tests** (fixtures built with `PeBuilder`, extended with a raw-bytes section):
  - `imports_by_name_and_ordinal`
  - `import_thunk_without_terminator_is_err`
  - `import_descriptor_past_eof_is_err`
  - `delay_imports_listed`
  - `exports_names_and_counts`
  - `tls_with_template_index_and_two_callbacks`
  - `tls_callback_list_without_terminator_is_err`
  - `relocations_count_dir64`
  - `reloc_block_size_smaller_than_header_is_err`
  - `exception_directory_counts_runtime_functions`
  - `no_directories_means_empty_results`
  - `every_directory_parser_survives_bitflips`: flip each byte of a full fixture one at a time and call every accessor; nothing panics.

  Run them: expect FAIL.
- [ ] **Step 2: Implement** each parser in its own file with checked arithmetic and the caps above.
- [ ] **Step 3: Test against the test title.** Add test `parses_generated_test_title`, marked `#[ignore = "needs cargo xtask gen-test-title"]`. It reads `target/test-titles/basic/basic.exe` relative to `CARGO_MANIFEST_DIR/../..` and asserts:
  - the imports include `kernelx.dll`
  - `emax_synthetic_ordinals.dll` has `ByOrdinal(1)` and `ByOrdinal(7)`
  - `tls()` is `Some`, with at least one callback and a non-zero template size, unless Task 1 fell back to no TLS
  - `relocations().dir64 > 0`
- [ ] **Step 4: Verify.** Run `cargo nextest run -p emax-pe`. Run `cargo nextest run -p emax-pe --run-ignored only -E 'test(/test_title/)'` after `cargo xtask gen-test-title`. Run clippy and fmt. All must PASS or come back clean.
- [ ] **Step 5:** Leave uncommitted.

### Task 4: `emax-launcher inspect` and `report.json`

**Files:** Create `crates/emax-launcher/src/{cli.rs,inspect.rs,report.rs}` and `crates/emax-launcher/tests/inspect_test_title.rs`. Modify `crates/emax-launcher/src/main.rs`, `crates/emax-launcher/Cargo.toml`, and the root `Cargo.toml` (`[workspace.dependencies]` serde with `derive`, serde_json, insta with `json`).

**Interfaces:**
- Consumes: Task 3's `PeImage` API, and Task 1's `target/test-titles/basic/basic.exe`.
- Produces:
  - `inspect::inspect_dir(title_dir: &Path) -> Result<Report, InspectError>`
  - `report::Report { schema_version: u32 /* 1 */, images: Vec<ImageReport> }`, `Serialize`.
  - `ImageReport` carries:
    - `path` (relative, `/`-separated)
    - `result`: either `"ok"` with fields, or `"error"` with a `message`
    - `machine`, `image_base` (hex string), `entry_rva` (hex string), `subsystem`
    - `sections[] { name, rva, virtual_size, raw_size, characteristics }`
    - `imports[] { dll, entries[] }`, where each entry is `{ "name": "...", "hint": n }` or `{ "ordinal": n }`
    - `delay_imports[]`
    - `exports { count, names[] } | null`
    - `tls { callbacks, template_size, zero_fill } | null`
    - `relocations { blocks, entries }`
    - `exception_functions`
  - CLI: `emax-launcher inspect <title-dir> [--out <path>]` writes pretty JSON and prints one summary line per image. Exit codes:
    - 0: ok, even if some images failed to parse
    - 2: usage error
    - 1: I/O error
    - an `--out` inside the title dir is refused with exit 2

- [ ] **Step 1: Failing tests.**
  - Unit tests in `inspect.rs`, using a temp dir and `PeBuilder`-like bytes written to disk:
    - `non_pe_dll_is_reported_not_fatal`
    - `nested_directories_are_walked`
    - `symlinks_are_not_followed` (cfg windows; skip with a message if symlink creation is denied)
    - `paths_are_relative_with_forward_slashes`
    - `images_sorted_by_path`
  - `cli.rs`:
    - `out_inside_title_dir_is_refused`
    - `missing_title_dir_is_usage_error`
  - Integration test `inspect_test_title.rs`, marked `#[ignore = "needs cargo xtask gen-test-title"]`: run `inspect_dir` on `target/test-titles/basic/` in test `inspect_test_title_matches_snapshot` and `insta::assert_json_snapshot!` it. Redact `.images[].sections[].virtual_size`, `.images[].sections[].raw_size`, `.images[].entry_rva`, `.images[].relocations` and `.images[].exception_functions`, because they depend on the toolchain. Keep DLL names, entries, section names and TLS presence unredacted.

  Run: expect FAIL. The snapshot step leaves a pending `.snap.new`. Don't accept it.
- [ ] **Step 2: Implement.** Walk the directory with `symlink_metadata`. Only `.exe` and `.dll` files (case-insensitive) are parsed.
- [ ] **Step 3: Verify.** Run `cargo nextest run -p emax-launcher`, then `cargo nextest run -p emax-launcher --run-ignored only -E 'test(/test_title/)'` after gen-test-title, then clippy and fmt. List the pending snapshot via `cargo insta pending-snapshots` and paste its contents into the report for the user to review.
- [ ] **Step 4:** Leave uncommitted. Put the dependency justification lines in the report.

### Task 5: CI step and rule update

**Files:** Modify `.github/workflows/ci.yml` and `.claude/rules/loader-hle.md`.

- [ ] **Step 1: CI.** In `ci.yml`, add the step `cargo xtask gen-test-title` (pwsh) after the nextest install and before the nextest step. Keep the existing nextest step as it is. After it, add a separate step: `cargo nextest run --workspace --profile ci --run-ignored only -E 'test(/test_title/)'`. This runs only the ignored test-title tests. Game-data tests are also `#[ignore]` and must never run on hosted CI, so never use `--run-ignored all` there. `gpu-amd.yml` is unchanged.
- [ ] **Step 1b: Test-title lint.** Add two `ci.yml` steps after the policy step, because the excluded crate is invisible to the workspace fmt and clippy steps:
  - `cargo fmt --manifest-path test-titles/basic/Cargo.toml -- --check`
  - `cargo clippy --manifest-path test-titles/basic/Cargo.toml --target-dir target/test-titles-build -- -D warnings`
- [ ] **Step 2: Rule.** In `loader-hle.md`, replace the last bullet's "hand-built PE files … generated by `xtask`" with "generated by `cargo xtask gen-test-title` from Rust sources in `test-titles/` — never a real game binary".
- [ ] **Step 3: Verify.** Run actionlint from the scratchpad (`actionlint` v1.7.12, if it is still in the scratchpad; otherwise download it into the scratchpad) and `cargo xtask policy`. Both must be clean.
- [ ] **Step 4:** Leave uncommitted.

### Final

Run `/verify` with its output shown, plus `cargo xtask gen-test-title && cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)'`. The user reviews the pending snapshot. Then commit on a feature branch and open a PR, after the `branch-reviewer` pass.
