# Phase 1 console audio hardware, silent device (slice H) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bind the title's 19 console audio imports (`acphal` 9, `xapu` 5, `chad` 5) as a silent device. Every bring-up call succeeds the way the title's call sites require, xapu answers each open and close, and no sound is produced.

**Architecture:** A new `console_audio` family file, `imports/console_audio.rs`, owns the three DLLs. A new `audio` module holds the HLE:
- `audio/apu.rs`: the APU heap, the SHAPE context region and 32-bit address translation.
- `audio/acphal.rs`: the nine `acphal` exports and the coprocessor interface object.
- `audio/xapu.rs`: the shared buffer and the result queue.
- `audio/chad.rs`: the DSP connection.

State is process-wide behind `std::sync::Mutex`, and lives for the whole process.

**Tech Stack:** Rust 2024, `windows::core::link!` (`VirtualAlloc`, `VirtualFree` from `kernel32.dll`), `tracing`, `cargo-nextest`.

**Spec:** `docs/superpowers/specs/2026-12-04-phase1-console-audio-design.md`. Its "What the title does (derived)" section is the source of truth for every constant below.

## Global Constraints

- **Base:** `origin/main` at `501d62b` or later (slice S merged).
- **Files you may edit:**
  - `crates/emax-hle/src/imports/mod.rs`
  - new `crates/emax-hle/src/imports/console_audio.rs`
  - `crates/emax-hle/src/lib.rs`, one `pub mod audio;` line only
  - new `crates/emax-hle/src/audio.rs` (or `audio/mod.rs`) and new `crates/emax-hle/src/audio/**`
  - new files under `crates/emax-hle/tests/`
- **Never edit:**
  - `imports/platform.rs` (slice M) and every other family file: `api_core.rs`, `api_crt.rs`, `msvc_runtime.rs`, `ext_ms.rs`, `system.rs`
  - `crt.rs`, `title.rs`, `offline.rs`, `kernelx.rs`, `kernelx/**`
  - any loader file and any `Cargo.toml`

  Slices F and M edit some of these in parallel.
- **No upstream code.** Nothing is ported, quoted or paraphrased from VIctory, Leonida or any mirror of them. Do not search for them. Constants come only from the spec.
- **DLL keys** use the binder's convention (lowercase stem, `.dll` optional): `acphal`, `xapu`, `chad`. Add `CONSOLE_AUDIO_DLLS` and `fn is_console_audio_dll(dll: &str) -> bool` beside `is_system_dll`. `platform` excludes them.
- **Rows (exact), all `Rule::Hle`:**
  - `acphal`: `AcpHalAllocateShapeContexts`, `AcpHalCreate`, `AcpHalReleaseShapeContexts`, `ApuAlloc`, `ApuCreateHeap`, `ApuFree`, `ApuIsVirtualAddressValid`, `ApuMapApuAddress`, `ApuMapVirtualAddress`
  - `xapu`: `XApuConnect`, `XApuDequeueResult`, `XApuDisconnect`, `XApuEnqueueCommand`, `XApuGetResultCount`
  - `chad`: `XDspActivate`, `XDspConnectWithMaximumStreamLimit`, `XDspDeactivate`, `XDspDisconnect`, `XDspSubmitCommand`
- **HRESULTs:** `S_OK` 0, `E_FAIL` `0x80004005`, `E_POINTER` `0x80004003`, `E_INVALIDARG` `0x80070057`, `E_OUTOFMEMORY` `0x8007000E`, `E_NOTIMPL` `0x80004001`. A second `ApuCreateHeap` returns `E_FAIL`.
- **SHAPE contexts struct, 0x60 bytes:**
  - six `u32` counts at +0x00
  - six array pointers at +0x18
  - six `u32` APU addresses at +0x48
  - XMA is index 4: count at +0x10, array at +0x38, APU address at +0x58. The XMA element is 64 bytes and every other element is 256 bytes. Each array is rounded up to 256 bytes.
  - The next title global starts 0x60 after the struct, so nothing is written at or past +0x60. A slot whose count is 0 is left untouched.
- **APU address map:**
  - The SHAPE region is its own `VirtualAlloc`, at APU `0x1000_0000`. It exists before any heap, because the title allocates contexts first.
  - The cached heap part starts at APU `0x4000_0000`, and the non-cached part at the next 64 KiB boundary after it.
  - Address `0` is never valid.
- **`ApuAlloc`:** first fit in the cached part, then the non-cached part. `flags` is recorded and counted but does not choose a part, because the call sites do not establish its meaning. Blocks are zeroed. `align` must be a non-zero power of two. `apu` may be null.
- **xapu:**
  - The shared buffer is `0x14000 + 256 * 0x1E00` bytes, zeroed. `XApuConnect` writes `{base: u64, size: u64}` to `out` and never touches `config`.
  - A command is `{u32 type at +0, u32 slot at +4, …}`. Types 1 and 2 queue one result. A result is written into the first 8 bytes of the caller's buffer as `{u32 type, u32 slot}`, leaving its other bytes alone.
  - The queue holds at most 4,096 results. Past that, the enqueue is counted and dropped.
- **chad:** connect returns 0 and writes a handle. Activate writes three pointers to zeroed 256-byte blocks owned by that handle, and returns 0. Submit and Deactivate return 0. Disconnect frees the handle. Null out-pointers give `E_POINTER`.
- **No panics across the boundary.** Every entry point is `unsafe extern "system"`, checks its pointers and wraps its body so that a poisoned lock or an internal error becomes the documented failure. Use `catch_unwind` or a panic-free body, and say which.
- **`tracing`:** one counted event per first call of each API, and per first command kind or `ApuAlloc` flags value. Events carry the API name and numbers only.
- **Every `unsafe` block** has a `// SAFETY:` comment.
- **Commits:** conventional, ending with the project's DeepSeek co-author trailer. Do not push.

## Review Focus

1. **The title's exact bring-up and shutdown order**: SHAPE contexts before any heap, `ApuCreateHeap(…, 0x226E00)`, 700 `ApuAlloc` at 0x800 alignment, create, connect, submit, then disconnect, release, release contexts and 700 frees. Every HRESULT is `>= 0`, so the title never reaches `int3`. Task 3 pins it end to end.
2. **SHAPE contexts writes stay inside 0x60 bytes.** Task 2 pins this with a 0x70-byte buffer filled with a guard byte, checking that bytes 0x60–0x6F are unchanged and that zero-count slots are unchanged.
3. **xapu slot exhaustion.** 300 open/close pairs on rotating slots each yield exactly one type-1 and one type-2 result in order. The queue length returns to 0. Task 4 pins it.
4. **Address translation at the edges.** The first and last byte of the cached part, the non-cached part and the SHAPE region round-trip VA→APU→VA. One past the end gives 0/null, and APU 0 gives null. Task 2 pins it.
5. **Interface slots 3 and 4** return `E_NOTIMPL` without touching their arguments. Release frees the object exactly once. Task 3 pins it.

---

### Task 1: `console_audio` family and rows

**Files:** Create `crates/emax-hle/src/imports/console_audio.rs`, `crates/emax-hle/src/audio.rs` (module root with `pub mod apu; pub mod acphal; pub mod xapu; pub mod chad;`) and the four module files. Modify `crates/emax-hle/src/imports/mod.rs` and `crates/emax-hle/src/lib.rs`.

**Interfaces:**
- Produces: `pub(super) static ROWS: RuleTable` with all 19 rows. In `mod.rs`: `CONSOLE_AUDIO_DLLS`, `is_console_audio_dll`, and `FAMILIES` and `families()` at 7 entries, with `platform` excluding console audio. All 19 entry points exist with their final signatures. Those not implemented yet are counted stubs returning `E_NOTIMPL`, or 0/null for the address helpers, until Tasks 2–4 replace them.
- Signatures (`unsafe extern "system"`):
  - `AcpHalCreate(out: *mut *mut c_void) -> i32`
  - `AcpHalAllocateShapeContexts(contexts: *mut c_void) -> i32`
  - `AcpHalReleaseShapeContexts() -> i32`
  - `ApuCreateHeap(cached: u32, noncached: u32) -> i32`
  - `ApuAlloc(va: *mut *mut c_void, apu: *mut u32, size: u32, align: u32, flags: u32) -> i32`
  - `ApuFree(va: *mut c_void)`
  - `ApuIsVirtualAddressValid(va: *const c_void, align: u32) -> i32`
  - `ApuMapVirtualAddress(va: *const c_void) -> u32`
  - `ApuMapApuAddress(apu: u32) -> *mut c_void`
  - `XApuConnect(config: *const c_void, out: *mut [u64; 2], handle: *mut *mut c_void) -> i32`
  - `XApuEnqueueCommand(handle: *mut c_void, command: *const u32, flags: u32) -> i32`
  - `XApuGetResultCount(handle: *mut c_void, flags: u32) -> u32`
  - `XApuDequeueResult(handle: *mut c_void, out: *mut u32) -> i32`
  - `XApuDisconnect(handle: *mut c_void) -> i32`
  - `XDspConnectWithMaximumStreamLimit(buffer: *mut c_void, a: u32, b: u32, max_streams: u32, flags: u32, handle: *mut *mut c_void) -> i32`
  - `XDspActivate(handle: *mut c_void, a: *mut *mut c_void, b: *mut *mut c_void, c: *mut *mut c_void) -> i32`
  - `XDspSubmitCommand(a: *mut c_void, b: *mut c_void, c: *mut c_void, d: *mut c_void) -> i32`
  - `XDspDeactivate(handle: *mut c_void) -> i32`
  - `XDspDisconnect(handle: *mut c_void) -> i32`

- [ ] **Step 1: Failing tests.**
  - `console_audio_family_owns_its_dlls`: add `acphal`, `AcpHal.dll`, `xapu`, `CHAD.DLL` → `console_audio` to the ownership table, and check that `platform` no longer claims them.
  - `console_audio_rows_are_hle`: all 19.
  - `console_audio_unlisted_still_trap`: `acphal!ApuAllocEx`, `acphal` ordinal `#1`, `xapu!VirtualAlloc`, `chad!XDspFoo`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle console_audio_ family_ownership`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run, plus the table-wide tests in `imports/mod.rs`. Expect PASS.
- [ ] **Step 5:** Commit `feat: bind the console audio imports through a console_audio family`.

### Task 2: APU heap, SHAPE contexts and address translation

**Files:** Modify `audio/apu.rs` and `audio/acphal.rs`.

**Interfaces:**
- Produces in `apu.rs`: `struct Region { va: usize, apu: u32, len: usize }`, a first-fit block list per part, and `fn translate_va(va: usize) -> Option<u32>` and `fn translate_apu(apu: u32) -> Option<usize>` over the SHAPE region and both heap parts. In `acphal.rs`: `ApuCreateHeap`, `ApuAlloc`, `ApuFree`, `ApuIsVirtualAddressValid`, `ApuMapVirtualAddress`, `ApuMapApuAddress`, `AcpHalAllocateShapeContexts` and `AcpHalReleaseShapeContexts`, to the Global Constraints.

- [ ] **Step 1: Failing tests.**
  - `heap_create_twice_fails`: the second call gives `E_FAIL`, and the first heap still allocates.
  - `alloc_without_heap_fails`.
  - `alloc_honours_alignment`: 0x40, 0x80, 0x800 and 0x10000. Blocks are zeroed and writable.
  - `alloc_invalid_align_or_null_va`: `E_INVALIDARG`.
  - `alloc_out_of_memory`.
  - `alloc_spills_to_noncached`: fill the cached part, and the next allocation lands in the non-cached range.
  - `free_then_realloc_reuses_space`.
  - `free_unknown_pointer_is_ignored`.
  - `validity_checks_block_and_alignment`.
  - `translation_edges` (Review Focus 4).
  - `shape_contexts_layout_and_guard` (Review Focus 2): XMA count 350 gives a 350 × 64-byte zeroed array at +0x38 and its APU address at +0x58, which translates back to the same pointer.
  - `shape_contexts_twice_fails`.
  - `shape_contexts_release_then_allocate`.
  - `shape_contexts_null_is_pointer_error`.

  Heap tests touch process-wide state. Either expose a `#[cfg(test)]` reset under the state lock and serialise these tests, or put each in its own integration-test binary under `tests/`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle heap_ alloc_ free_ validity_ translation_ shape_contexts_`. Expect FAIL.
- [ ] **Step 3:** Implement with `VirtualAlloc(MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)`, one region per part and one for SHAPE.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit `feat: back the APU heap and SHAPE contexts with emax-owned regions`.

### Task 3: Coprocessor interface and the bring-up replay

**Files:** Modify `audio/acphal.rs`. Create `crates/emax-hle/tests/console_audio_bringup.rs`.

**Interfaces:**
- Produces: `#[repr(C)] struct Coprocessor { vtbl: *const Vtbl, connected: AtomicBool }` and `#[repr(C)] struct Vtbl { connect, disconnect, submit, slot3, slot4, release }`. Each slot is an `unsafe extern "system" fn`, with the signatures from the spec's Behaviour section. `AcpHalCreate` boxes one per call and writes it. Submit counts each command kind once and returns `S_OK`.

- [ ] **Step 1: Failing tests.**
  - `create_null_out_is_pointer_error`.
  - `interface_slots`: connect(0x1000, 0x1000) gives `S_OK`; submit(2, id, 0xFFFFFFFF, &0xC0, 0) gives `S_OK`; submit of commands 5, 7 and 0x12 gives `S_OK`; disconnect gives `S_OK`.
  - `unused_slots_are_not_implemented` (Review Focus 5).
  - `bringup_and_shutdown_replay` (Review Focus 1), in the integration test, calling through the `Rule::Hle` addresses looked up from the import table, not the Rust functions directly.
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle create_null interface_slots unused_slots bringup_and_shutdown`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run. Expect PASS.
- [ ] **Step 5:** Commit `feat: answer the audio coprocessor as a silent device`.

### Task 4: xapu and chad

**Files:** Modify `audio/xapu.rs` and `audio/chad.rs`.

**Interfaces:**
- Produces: `struct Connection { buffer: Region, results: Mutex<VecDeque<[u32; 2]>> }`, boxed and handed out as the handle, and the chad `struct Dsp { blocks: [Box<[u8; 256]>; 3] }`, boxed. Null and unknown handles give `E_INVALIDARG`, or 0 for the count.

- [ ] **Step 1: Failing tests.**
  - `xapu_connect_publishes_buffer`: `out[1] == 0x14000 + 256 * 0x1E00`; the last slot's 0x1E00 bytes are writable; `config` is unchanged (guard pattern).
  - `xapu_open_close_results` (Review Focus 3).
  - `xapu_other_types_queue_nothing`: types 3 and 5.
  - `xapu_dequeue_empty_fails`.
  - `xapu_dequeue_writes_eight_bytes`: a 0x50-byte buffer pre-filled with a guard byte keeps it from byte 8 on.
  - `xapu_result_cap`: 4,097 opens queue 4,096 results.
  - `xapu_disconnect_then_null_handle`.
  - `dsp_lifecycle`: connect, activate (three distinct zeroed blocks), submit, deactivate and disconnect each give 0.
  - `dsp_null_out_pointers`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-hle xapu_ dsp_`. Expect FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the full gate.
- [ ] **Step 5:** Commit `feat: answer xapu and chad as a silent device`.
