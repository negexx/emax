# Phase 1 C2b Shader Container Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal** Read one packed native compute shader and prove exact output through the current translator on WARP.

**Architecture** Walk the DXBC part table and XDAT entry table using validated byte spans. Inflate the selected XBCH entry through `emax-formats`, then read the FSSM compute metadata and owned dwords. Use the existing shader-oracle harness to compare the resulting program with a raw-dword control and independent HLSL.

**Tech stack** Rust 2024 with a Rust 1.85 floor, Cargo, `emax-formats`, nextest, WARP, pinned PC DXC and `dxil.dll` in tests.

**Spec** [C2b shader container design](../specs/2026-11-30-phase1-c2b-shader-container-design.md)

## Global constraints

- Use `codex/phase1-c2b-shader-container` in a dedicated Windows worktree from `origin/main`. The planning baseline is `1789f6f22f7e`. Record the actual base and check any newer shader, formats or oracle changes before implementation.
- Match the layout and limits in the design. The parser uses no `unsafe` or eager allocation based on an unbounded declaration. Keep record offsets relative to their respective layer, output owned, and error messages free of raw inputs and paths.
- The first slice accepts one packed compute blob and zero root-layout and used-resource counts. Preserve the raw `rsrc2` field. Keep the raw `translate_compute` contract and let the caller own resource and user-SGPR binding.
- Reuse the existing `emax-formats` dependency through the workspace and the existing shader-oracle feature. Use no new third-party dependency, runtime DXC, console SDK or environment switch. Keep game files, captures and snapshots out of this slice.
- Use the pinned public source and record its provenance in the parser. Keep the GPU, launcher, loader and CI workflow surfaces outside the patch. Preserve any unrelated `Cargo.lock` changes when integrating with a newer base.
- Use the OpenCode role and review gates in the [execution prompt](2026-11-30-phase1-c2b-shader-container-opencode-prompt.md).

## Review focus

1. Counts and offsets must fail at the owning layer even if the enclosing input still has bytes at the claimed position. Task 1 covers ranges crossing chunk and entry boundaries, truncated index tables, overlap, and maximum-width values.
2. Duplicate or opaque records must never change which compute program is selected. Task 1 covers duplicate DXIL and packed XDAT entries, reordered DXBC offsets, valid opaque entries, and unsupported graphics or resource metadata.
3. Packed length, output size, complete zlib stream and FSSM payload length are independent contracts. Task 1 covers compression corruption and the distinction between trailing bytes inside and outside the packed field.
4. Record or code spans that point back into metadata, and group dimensions whose product would overflow, must return a typed error. Task 1 covers both plus unaligned host addresses and exact little-endian conversion.
5. Parser and fixture mistakes must be visible through the translator and readback. Task 2 builds the raw interface independently, fixes the source metadata and expected dwords, compares the exact translated results, and checks both full output windows against HLSL and known values.

---

### Task 1 — Parse one packed native compute program

**Files**

- Modify `Cargo.toml`, `crates/emax-shader/Cargo.toml`, `Cargo.lock` and `crates/emax-shader/src/lib.rs` for workspace registration and the parser module.
- Create `crates/emax-shader/src/native.rs` for public types, layer validation, inflation and FSSM extraction.
- Create `crates/emax-shader-tests/tests/native_compute.rs` and `crates/emax-shader-tests/tests/support/native_fixture.rs` for default-feature parser cases and the shared synthetic builder.

**Interfaces**

- Consumes `emax-formats::inflate_exact(&[u8], usize) -> Result<Vec<u8>, InflateError>` and `emax-formats::InflateError`.
- Produces `emax_shader::native::parse_compute(bytes: &[u8]) -> Result<NativeCompute, NativeShaderError>`. `NativeCompute` has public `code: Vec<u32>`, `wave64: bool`, `vgprs: u16`, `threads: [u32; 3]` and `rsrc2: u32` fields.
- Produces `ContainerLayer::{Dxbc, Xdat, Xbch, Fssm}` and non-exhaustive `NativeShaderError::{Malformed { layer, what }, Unsupported { layer, what }, Missing { layer, what }, Limit { layer, what, limit }, Inflate(InflateError)}`. `layer` is a `ContainerLayer`, `what` is `&'static str`, and `limit` is `usize`. Derive `Debug`, `PartialEq` and `Eq` for the public types. Implement `Display` and `Error` on the error, with `InflateError` as the source of `Inflate`.
- Test helper interface for this task and Task 2 is `native_fixture::container(code: &[u32]) -> Vec<u8>`. Keep the test-only layer builders `dxbc(parts: &[([u8; 4], &[u8])])`, `dxil_part(entries: &[(u32, &[u8])])`, `xbch(unpacked: &[u8])`, and `fssm(code_bytes: &[u8])`, each returning `Vec<u8>`. Use `#[path = "support/native_fixture.rs"] mod native_fixture;` in the integration test. The fixture independently writes wire fields without importing the parser's constants, readers or offset helpers.

- [ ] Build the fixture. Use one valid DXIL part and one kind `0x0d` in `container`. Set FSSM compute record offset to `0x68`, code offset to `0xf0`, flags to `0x20`, packed register field to `32 | (31 << 20)`, group dimensions to `[1, 1, 1]`, and `rsrc2` to `0x80`. Zero both resource counts and set the other stage slots to the absent marker. Build the small zlib stream in memory using a final stored DEFLATE block (`LEN`/`NLEN`, with `LEN <= u16::MAX`) and an Adler-32 trailer over the input. The helper is fixture code, with no compression crate edge added for tests.
- [ ] Add the tests below. For nested failures, rebuild the enclosing layers with valid lengths so a DXBC rejection cannot satisfy an FSSM or XBCH oracle. Match the error variant and layer, plus the reported limit where applicable. Keep `what` as diagnostic context and assert its exact value only where needed to distinguish two cases in one test.

| Test | Exact assertions |
|---|---|
| `reads_compute_code_and_metadata` | For `[0x0123_4567, 0x89ab_cdef]`, return those dwords, `wave64 == false`, `vgprs == 32`, `threads == [1, 1, 1]`, `rsrc2 == 0x80`. Reparse with flags bit 5 cleared and expect `wave64 == true`. From a one-byte-prefixed allocation, parse the subslice beginning at byte 1 with identical results. Mutate the group fields to `[8, 4, 2]` and expect that order in the result. |
| `validates_dxbc_directory_and_declared_size` | Reorder the directory for a valid opaque `STAT` and the DXIL part and still return the original code. A non-DXBC magic, short directory, offset inside the directory, span crossing the declared end, overlapping parts, repeated offset, duplicate `DXIL`, or trailing bytes after declared total returns `Malformed/Dxbc`. Validate every proper prefix of a valid container without a panic and require an error for each. Version `2.0` returns `Unsupported/Dxbc`, an opaque-only directory returns `Missing/Dxbc`, count `257` reports limit `256`, and an input of `32 MiB + 1` reports limit `32 MiB`. |
| `validates_xdat_before_selecting_a_blob` | Accept a valid opaque entry plus exactly one valid packed entry. Missing `XDAT` or a valid table with only opaque entries returns `Missing/Xdat`. Count `65` reports limit `64`. A truncated table, offset into its table, `u32::MAX` offset, span past the DXIL part into a following opaque part, zero-sized packed entry, or overlapping entry ranges returns `Malformed/Xdat`. Two disjoint packed entries return `Unsupported/Xdat` even if one lacks valid XBCH magic. |
| `checks_xbch_sizes_and_inflate_failures` | Bad XBCH magic, short header, declared packed size at `u64::MAX`, or a packed length one smaller than the available field returns `Malformed/Xbch`. Version `4` returns `Unsupported/Xbch`. Declared `16 MiB + 1` returns `Limit/Xbch` with `16 MiB` using an otherwise small fixture. With matching outer lengths, remove a zlib trailer byte, corrupt its checksum, and change the declared output length by `−1` and `+1`; each returns `Inflate` with a nonempty error source. Append a byte after a valid completed zlib stream, adjust the packed length to include it, and expect the same successful parse and exact code. |
| `validates_fssm_record_and_code_spans` | Bad FSSM magic, short header, declared payload size mismatch, slot count `5`, a truncated slot table, record offset inside the table or at `u64::MAX`, missing last compute metadata byte, and code range inside the table, overlapping the compute extent, or outside the payload all return `Malformed/Fssm`. Also refuse code with length `0`, length `5`, offset with low bits set, and a length of `u64::MAX`. Version `0x102` returns `Unsupported/Fssm`. All-absent slots return `Missing/Fssm`. A non-absent graphics or mesh slot, or a nonzero count at either `0x38` or `0x3c` of the compute record, returns `Unsupported/Fssm`. |
| `validates_register_and_thread_limits` | Accept VGPR counts `0` and `256`; reject `257` as `Malformed/Fssm`. Accept `[1024, 1, 1]`, `[1, 1024, 1]`, `[1, 1, 64]`, and `[16, 16, 4]`. Reject `[0, 1, 1]`, `[1025, 1, 1]`, `[1, 1025, 1]`, `[1, 1, 65]`, `[33, 32, 1]` and `[u32::MAX, 2, 2]` as `Malformed/Fssm`. |

- [ ] Run `cargo nextest run -p emax-shader-tests --test native_compute --no-tests=fail`. Expect RED for the missing parser API. If using a temporary API stub to test runtime assertions first, expect the success case to fail at its parsed result. Record the actual failure before implementing the parser.
- [ ] Add `emax-formats = { path = "crates/emax-formats" }` to root `[workspace.dependencies]`, add `emax-formats = { workspace = true }` in `emax-shader`, and register `pub mod native`. Let Cargo add the existing package to the shader's lockfile dependency list. Implement checked layer readers and `parse_compute` per design. Check all spans against their immediate owning slice before using them. Detect ambiguity before decompressing. Check the FSSM table and fixed stage extent before reading offsets within either, and allocate output words only after validation.
- [ ] Repeat the targeted nextest command and run `cargo nextest run -p emax-shader -p emax-formats`. Expect green with the parser and inflater suites actually executed. Run the workspace done gate. Review the lockfile diff and commit `feat: parse packed native compute shader containers`. Describe why the existing formats crate edge is needed in the commit body.

### Task 2 — Prove the parsed compute program on WARP

**Files**

- Modify `crates/emax-shader-tests/tests/native_compute.rs` to add a `shader-oracle`-gated test. Reuse the fixture and harness.

**Interfaces**

- Consumes Task 1's `parse_compute` and `native_fixture::container`, `emax_shader::isa::{Instr, encode}`, `emax_shader::lower::{ComputeInterface, translate_compute}`, and `Harness::run_with_hlsl`.
- Produces `parsed_compute_matches_raw_code_and_hlsl_on_warp`, selected by the existing `shader-oracle` suite. Default-feature parser tests stay enabled without that feature.

- [ ] Add the test with `#[cfg(feature = "shader-oracle")]` on its module or function. Use one thread, eight or fewer registers referenced by the program and the fixture's declared VGPR count of `32`. Build the raw dwords using `Instr` and `encode`. Initialize address pair `v[0:1]` to zero, issue `GlobalLoadDword` to `v2` at byte 0 with `SADDR = 125`, wait with `s_waitcnt 0`, add inline constant seven to `v2` using `VAddNcU32`, select window 1 by writing `1` to `v1`, and `GlobalStoreDword` `v2` through `v[0:1]` at byte offset 4 with `SADDR = 125`. End with `s_endpgm`. Use the C3 GLOBAL field names and inline integer convention for the encoder.
- [ ] In the test, parse `container(&code)` and assert exact dword equality. Construct the raw interface independently with `wave64: false`, `vgprs: 32`, `threads: [1, 1, 1]` and `user_sgprs: 0`. Construct the parsed interface from returned `wave64`, `vgprs` and `threads` with the same separate `user_sgprs: 0`. Assert both interfaces agree and `parsed.rsrc2 == 0x80`. Compare the full `translate_compute` result for the raw words and parsed words.
- [ ] For GPU acceptance use HLSL with `[numthreads(1, 1, 1)]` and `void main()`. Bind `RWByteAddressBuffer` from heap indices `NonUniformResourceIndex(0)` and `NonUniformResourceIndex(1)`. Execute `output.Store(4, input.Load(0) + 7u)`. Call `Harness::run_with_hlsl` once for the raw words and once for the parsed words, each with `input: &[40]`, `roots: &[]`, and the independent HLSL source. Each of the four full `WINDOW_WORDS` outputs must equal a zero-initialized window with word 1 set to `47`. The harness validates generated DXIL, dispatches through D3D12 and checks debug output.
- [ ] On the Windows WARP host, run the focused feature-enabled command below. For a RED control before settling the final oracle, make the synthetic container encode `+8` while leaving the raw program and HLSL at `+7`. Verify the test fails on the word equality assertion. Restore the matching image and run again. As a GPU-side negative control, change just the independent HLSL constant to `8u` and observe a readback mismatch, then restore it. Record each negative result and the final green result.

```powershell
$env:EMAX_TEST_ADAPTER = 'warp'
cargo nextest run -p emax-shader-tests --features shader-oracle --test native_compute -E 'test(=parsed_compute_matches_raw_code_and_hlsl_on_warp)' --no-tests=fail
```

- [ ] Run feature lint and the entire shader-oracle suite. Expect the C2b test and existing C3/C4 tests to execute. Review the patch and commit `test: compare native compute parsing on WARP`.

## Final verification

Run on the exact candidate SHA. Use registered Windows and WARP support and the SDK pins already in `xtask/sdk-pins.txt`. Fetch with `cargo xtask fetch-sdks` when the pinned tools or source fixtures are absent from this worktree. Build probe examples before nextest, as CI does. A missing runtime prerequisite, a skipped targeted test or an unverified outcome remains pending.

```powershell
$env:EMAX_TEST_ADAPTER = 'warp'
cargo check --workspace --all-targets
cargo build -p emax-gpu --examples
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
cargo nextest run -p emax-shader-tests --test native_compute --no-tests=fail
cargo clippy -p emax-shader-tests --all-targets --features shader-oracle -- -D warnings
cargo nextest run -p emax-shader-tests --features shader-oracle --no-tests=fail
git diff --check origin/main...HEAD
```

Record exit codes, test counts, actual base and candidate SHAs, role routing, review rounds and any pending evidence. The final branch review checks the complete patch range, including the parser-to-translator contract and the full-window oracle. The [OpenCode prompt](2026-11-30-phase1-c2b-shader-container-opencode-prompt.md) gives the local handoff format.
