# `emax-formats` F2 — RDNA2 texture detiling — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `emax-formats` lays out, addresses, detiles and retiles every single-sampled GFX10.3 (RDNA2) texture swizzle mode, XOR modes included. It never panics, over-reads, writes outside its buffers or allocates unboundedly on malformed input.

**Architecture:** This is a new module, `crates/emax-formats/src/texture/`, built from three parts:
- **Layout:** sizes, mip chain, mip tail, planes and the DXGI table, ported from VIctory.
- **Address core:** written fresh. Each address bit is an XOR of coordinate bits, driven by tables that a Python research script generates from AMD addrlib's swizzle-pattern header.
- **Run copy:** ported from VIctory, adapted to the XOR terms.

Everything is pure Rust with no `unsafe` in the library. A WARP integration test checks `SW_64KB_S` against D3D12's standard swizzle.

**Tech Stack:** Rust 1.85 (edition 2024), `cargo-nextest`; dev-dependencies `windows` 0.62 and `emax-core` (both already workspace dependencies); Python 3 for the generator only.

**Spec:** `docs/superpowers/specs/2026-11-27-emax-formats-design.md`, section "F2 — texture detiling (planned now)" (approved by the user 27/11/2026). Read it in full before Task 1.

## Global Constraints

- **Priorities are performance and stability.**
- **Languages:** Rust for all code, Python only for `tools/research/gen_gfx10_patterns.py`. No C or C++ anywhere, test harnesses included.
- **Scope:** only `crates/emax-formats/` and `tools/research/gen_gfx10_patterns.py` change.
- **Library rules:**
  - The library keeps `#![forbid(unsafe_code)]` and `#![deny(unsafe_op_in_unsafe_fn)]`.
  - `unsafe` is allowed only in `crates/emax-formats/tests/warp_standard_swizzle.rs`, with a `// SAFETY:` comment on each block.
  - No `unwrap`, `expect`, `panic!` or unchecked indexing that a descriptor or buffer can reach. Indexing on a value bounded by a constructor is allowed, with a one-line comment naming the bound.
- **MSRV 1.85.** Don't use `as_chunks` or `is_multiple_of`. Use `%` and `chunks_exact`, or fixed-size `copy_from_slice`.
- **Dependencies:** no new dependency. The only additions are `[dev-dependencies]` `windows = { workspace = true, features = [...] }` and `emax-core = { workspace = true }`.
- **Port header**, verbatim, at the top of every ported file: `// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-formats/src/texture.rs @ 4c60466140f4, with changes and tests from github.com/Belobug/VIctory-Belobug-AMD @ 4eb6cfdf9e61 (379f4e733d, f4a7ae21ad, 8f08131364). Changes: <one line>.` Keep addrlib's MIT notice (the block quoted in VIctory's module doc).
- **XCL:** a file that uses an XCL idea says `idea from XCL's documentation, no code` in its module doc. Never open, copy or paraphrase XCL code, and never use kelvaroq's `0049-xcl-fixes.patch`.
- **Sources, read through raw.githubusercontent.com at these exact commits:**
  - fxceless `4c60466140f4bccd2252427b6f2cfbc658c16906`
  - Belobug `4eb6cfdf9e61cb112f1f811344ec0dd309eddd6c`
  - DexNom `8114ff779b5e`
- **Mesa header:** tag `mesa-25.2.0`, file `src/amd/addrlib/src/gfx10/gfx10SwizzlePattern.h`, SHA-256 `5029e548dd641742d4ef8fe6485f4433f9e3e44342c547daacb9e902c8aaebc3`. Download it to `target/research/`; never commit it.
- **No game data** in tests, snapshots or logs.
- **Done gate per task:**
  - `cargo check --workspace --all-targets`
  - `cargo nextest run --workspace`
  - `cargo test --doc --workspace`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo fmt --all -- --check`
  - `cargo xtask policy`

## Review Focus

1. **Title memory that holds only some mips.** Detile a small mip of a 2048×2048 BC7 `SW_64KB_S` chain from a buffer exactly `subresource_range(mip, 0).end` long: it succeeds. One byte shorter is `TiledTooSmall`. (Task 4, `a_buffer_ending_at_the_subresource_is_enough`)
2. **An XOR texture with a nonzero pipe-bank XOR.** It round-trips, and every address stays inside its own block. (Task 3, `pipe_bank_xor_stays_inside_the_block`; Task 4, `xor_modes_round_trip_with_both_configs`)
3. **Garbage descriptors.** Extents `u32::MAX`, mips 0 or 17, element size 3, swizzle 99, pipe (7, 7), pipe-bank XOR `u32::MAX`: each gives its typed error, never a panic. (Task 2, `bad_descriptions_are_refused_with_their_reason`; Task 6, fuzz)
4. **Pitch arithmetic at the limit.** `row_pitch` or `depth_pitch` of `usize::MAX`, and `depth_pitch` smaller than one slice, give `PitchOverflow` / `DepthPitchTooSmall`, never a panic or a wrapped length. (Task 4, `pitches_that_overflow_or_overlap_are_refused`)
5. **Subresource indices out of range.** `slice != 0` on 3D, `slice >= slices` on 2D, or `mip >= mips` gives `NoSuchSubresource` from `offset`, `subresource_range`, `detile` and `retile`. (Task 4, `missing_subresources_are_refused_everywhere`)

---

### Task 1: Pattern-table generator and generated tables

**Files:**
- Create: `tools/research/gen_gfx10_patterns.py`
- Create: `crates/emax-formats/src/texture/patterns.rs` (generated, committed)
- Create: `crates/emax-formats/src/texture/mod.rs` (declares `mod patterns;` and is otherwise empty for now)
- Modify: `crates/emax-formats/src/lib.rs` (add `mod texture;`)

**Interfaces:**
- Produces (crate-private, in `patterns.rs`):
  - `pub(crate) struct PatternKey { pub mode: u32, pub thick: bool, pub element_log2: u8, pub pipes_log2: u8, pub packers_log2: u8 }`
  - `pub(crate) fn pattern(key: PatternKey) -> Option<&'static [u64]>`. Entry `i` is the bit mask of coordinate bits XORed into address bit `i`, from bit 0 up to the block's top bit. Coordinate bit encoding: bit `n` of x is mask bit `n`, bit `n` of y is mask bit `16 + n`, bit `n` of z is mask bit `32 + n`.
  - `pub(crate) const CONFIGS: &[(u8, u8)]`: every (pipes_log2, packers_log2) pair the header has a row for. A range such as "1-2 PKRs" yields one pair per value.

**Generator rules:**
- **Usage:** `python tools/research/gen_gfx10_patterns.py <header-path> > crates/emax-formats/src/texture/patterns.rs`.
- **Hash:** it checks the header's SHA-256 and exits non-zero with a message on mismatch.
- **Rows:** it reads the `GFX10_SW_*_RBPLUS_PATINFO` tables:
  - 2D: `256_S`, `256_D`, `4K_S`, `4K_D`, `4K_S_X`, `4K_D_X`, `64K_S`, `64K_D`, `64K_S_T`, `64K_D_T`, `64K_S_X`, `64K_D_X`, `64K_Z_X_1xaa`, `64K_R_X_1xaa`
  - 3D: `4K_S3`, `4K_S3_X`, `64K_S3`, `64K_S3_X`, `64K_S3_T`, `64K_D3_X`
  
  It keys each row by its trailing comment (`N pipes (K PKRs) B bpe @ ...`), resolves `nibble01Idx`, `nibble2Idx`, `nibble3Idx` and `nibble4Idx` into the `GFX10_SW_PATTERN_NIBBLE01/2/3/4` arrays, and maps the header's `X<n>`/`Y<n>`/`Z<n>` symbols, and their `^` combinations, to the mask encoding above.
- **Mode numbers:** `SW_256B_S`=1, `256B_D`=2, `4KB_S`=5, `4KB_D`=6, `64KB_S`=9, `64KB_D`=10, `64KB_S_T`=17, `64KB_D_T`=18, `4KB_S_X`=21, `4KB_D_X`=22, `64KB_Z_X`=24, `64KB_S_X`=25, `64KB_D_X`=26, `64KB_R_X`=27.
- **3D rows** carry `thick: true` and map `4K_S3`→5, `4K_S3_X`→21, `64K_S3`→9, `64K_S3_X`→25, `64K_S3_T`→17, `64K_D3_X`→26. 3D `Z_X` and `R_X` use the 2D rows (thin).
- **Output:** one static table, sorted for binary search or matched by `match`. The builder chooses the encoding.
- **Header of `patterns.rs`:** addrlib's MIT notice, then a line naming the generator, the tag and the SHA-256, then `// @generated — do not edit`.
- **Its own symbol table:** the generator reads the `X0`/`Y0`/… symbol definitions from the header (they are defined there or in `addrlib2.h`). If they live only in `addrlib2.h`, it downloads that file from the same tag and checks it the same way. In that case it adds that file's SHA-256 to the generated header and says so in the task report.

- [ ] **Step 1: Write the failing tests** in `patterns.rs`'s companion test module (`crates/emax-formats/src/texture/patterns_tests.rs`, included with `#[cfg(test)] mod patterns_tests;` from `mod.rs`):
  - `every_mode_has_a_row_per_element_size_and_config`: for every mode above, every `element_log2` in 0..=4 and every pair in `CONFIGS`, `pattern(..)` is `Some`, and its length is the mode's `block_log2` (8, 12 or 16).
  - `the_console_configs_have_rows`: `CONFIGS` contains `(5, 3)` and `(3, 2)`.
  - `non_xor_rows_do_not_depend_on_the_config`: for modes 1, 2, 5, 6, 9 and 10 (2D) and 5 and 9 (thick), every config gives the same slice as `(0, 0)`.
  - `element_bits_are_never_coordinates`: for every row, the lowest `element_log2` entries are 0.
  - `standard_64k_4_byte_matches_victorys_hand_pattern`: mode 9, 2D, element_log2 2, config (0, 0). Entries 2..8 equal VIctory's `"----x0x1y0y1y2x2"` (x0, x1, y0, y1, y2, x2 at bits 2–7).
- [ ] **Step 2:** Run `cargo nextest run -p emax-formats patterns`. Expected: FAIL (the module is missing).
- [ ] **Step 3:** Write the generator, download the header to `target/research/`, run the generator, and commit its output. State the command used in the task report.
- [ ] **Step 4:** Run `cargo nextest run -p emax-formats patterns`. Expected: PASS. Then run the done gate.
- [ ] **Step 5:** Commit: `feat: generate GFX10 swizzle pattern tables from addrlib`. The body names the Mesa tag and hash, and says the header is not committed.

### Task 2: Types, errors and the ported layout

**Files:**
- Create: `crates/emax-formats/src/texture/layout.rs` (ported)
- Create: `crates/emax-formats/src/texture/format.rs` (ported: DXGI table, `Texture`, planes)
- Modify: `crates/emax-formats/src/texture/mod.rs`, `crates/emax-formats/src/error.rs`, `crates/emax-formats/src/lib.rs` (re-exports)

**Interfaces:**
- Consumes: Task 1's `CONFIGS`.
- Produces (public, re-exported from `lib.rs`):
  - `Swizzle(pub u32)`, with the constants in Task 1's numbering plus `LINEAR`=0. Methods: `block_log2(self) -> Option<u32>` and `is_xor(self) -> bool` (true for 17, 18 and 21..=27).
  - `Dimension { Tex1d, Tex2d, Tex3d }`.
  - `PipeConfig { pub pipes_log2: u8, pub packers_log2: u8 }`, with `SERIES_X = (5, 3)` and `SERIES_S = (3, 2)`. Their doc says: "reported by XCL, unverified in emax until A5".
  - `Desc { dimension, width, height, depth, mips, element_bytes, block, samples, swizzle, pipe: PipeConfig, pipe_bank_xor: u32 }` (field types as VIctory's `u32`s).
  - `Layout`, with public fields `desc, block: [u32; 3], thick, slices, slice_size: u64, size: u64, alignment: u64, first_tail_mip, mips: Vec<Mip>` and a crate-private `tables` field filled in Task 3. `Mip` and `Tail` are as in VIctory.
  - `Layout::new(&Desc) -> Result<Layout, TextureError>`.
  - `format(dxgi: u32) -> Option<Format>`, `Format`, `TextureDesc` (VIctory's fields plus `pipe`, `pipe_bank_xor`), `Plane`, `Texture`, and `Texture::new(&TextureDesc) -> Result<Texture, TextureError>`.
  - `TextureError` and `Unsupported`, exactly the spec's variants, with `Display` and `std::error::Error`.
- **Validation order in `Layout::new`:** `UnknownSwizzle` → `ExtentOutOfRange` (each of width, height and depth in 1..=16384) → `BadMipCount` (1..=16) → `BadElement` (element_bytes a power of two ≤ 16; block 1 or 4) → `BadSamples` (a power of two ≤ 8; `samples > 1` only for 2D, one mip, non-linear) → `ModeNotForDimension` (1D: linear only, plus `height == 1`; 3D: modes 0, 5, 9, 17, 21, 24..=27) → `UnknownPipeConfig` (XOR modes only: the pair is not in `CONFIGS`) → `BadPipeBankXor` (XOR modes only: the value is `>=` the block bytes or not a multiple of 256; non-XOR modes need it to be 0).
- **Pipe-bank XOR in bytes:** `pipe_bank_xor` is a byte value XORed into the in-block offset. It must be a multiple of 256 because addrlib shifts `pipeBankXor` by the 256-byte pipe interleave. This tightens the spec's "multiple of the element size". Say so in the report.

- [ ] **Step 1: Write the failing tests** (ported from VIctory and Belobug and renamed; expected values unchanged unless stated):
  - `extents_past_the_hardware_limit_are_refused` (VIctory `extents_past_the_hardware_limit_are_invalid`): uses `ExtentOutOfRange`; the 16384 case still succeeds.
  - `blocks_hold_their_size_in_elements` (block dimensions only; the pattern-length asserts move to Task 3).
  - `mip_tail_comes_first` (layout fields only: `first_tail_mip`, `size`, mip offsets and `mips[1].tail`).
  - `depth_stencil_is_two_planes` (`addressable()` moves to Task 3).
  - `linear_layouts_require_one_sample` (Belobug): `samples` 2, 4 and 8 with `LINEAR` give `BadSamples`; with `SW_64KB_R_X` and `SERIES_X` the size is `single.size * samples`.
  - `bad_descriptions_are_refused_with_their_reason` (Review Focus 3). Each case asserts its exact variant:
    - width 0 → `ExtentOutOfRange`
    - element 12 → `BadElement`
    - swizzle 3 and 99 → `UnknownSwizzle`
    - mips 0 and 17 → `BadMipCount`
    - 3D `SW_64KB_D` → `ModeNotForDimension`
    - `SW_64KB_R_X` with pipe (7, 7) → `UnknownPipeConfig`
    - `SW_64KB_R_X` with `pipe_bank_xor` 0x10000, 0x80 and `u32::MAX` → `BadPipeBankXor`
    - `SW_64KB_S` with `pipe_bank_xor` 256 → `BadPipeBankXor`
  - `xor_layouts_size_like_their_twins`: `SW_64KB_S_X` with `SERIES_X` has the same `size`, `block` and `mips` as `SW_64KB_S` for `desc(250, 175, 8, 8, ..)`.
  - `formats_cover_their_arms`: one DXGI code from each arm of VIctory's `format` gives its `(bytes, block, stencil)`, and every other code in `0..=255` gives `None`.
  - `layout_tables_are_bounded` (claim 2): for every swizzle, every element size and `MAX_EXTENT`-sized descriptors, `mips.len() <= 16`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-formats texture`. Expected: FAIL (items missing).
- [ ] **Step 3:** Port `Desc` validation, `Layout::new`, `linear`, `tiled` (layout parts only, without `pattern`/`spread`), `format`, `TextureDesc`, `Plane` and `Texture`. Replace `unwrap_or(1)` and other fallible indexing with checked forms. Every arithmetic step after validation either stays within the bounds validation set (say which, in a comment) or uses `checked_*` and returns an error.
- [ ] **Step 4:** Run the tests. Expected: PASS. Then run the done gate.
- [ ] **Step 5:** Commit: `feat: port VIctory's RDNA2 texture layouts with typed errors`.

### Task 3: Address core (fresh, from the generated tables)

**Files:**
- Create: `crates/emax-formats/src/texture/address.rs`
- Create: `crates/emax-formats/src/texture/address_tests.rs` (holds VIctory's `MICRO` strings and `pattern()`/`spread()` as the test oracle, ported unchanged)
- Modify: `crates/emax-formats/src/texture/layout.rs` (fill `tables`)

**Interfaces:**
- Consumes: Task 1's `pattern`, `PatternKey`; Task 2's `Layout` and `Desc`.
- Produces:
  - `Layout::addressable(&self) -> bool`, false only when `samples > 1`.
  - `Layout::offset(&self, mip: u32, x: u32, y: u32, z: u32) -> Result<u64, TextureError>`. Errors: `NoSuchSubresource` (mip out of range, or `z` past the slices or depth), `OutsideMip`, and `Unsupported { reason: Msaa }`.
  - `Layout::subresource_range(&self, mip: u32, slice: u32) -> Result<std::ops::Range<u64>, TextureError>`.
  - Crate-private for Task 4: `fn row_part(&self, m: &Mip, y: u32, z: u32) -> (u64, u32)` returns (the additive block base for the row, the in-block XOR term for the row). `fn column_part(&self, m: &Mip, x: u32) -> (u64, u32)` does the same for the column. The address is `base + row.0 + column.0 + u64::from(row.1 ^ column.1 ^ pipe_bank_xor)`.
- **Tables:** shared through `std::sync::OnceLock` statics keyed by `PatternKey`. For each axis there is an in-block table of at most 256 entries, plus an above-block table, of at most 256 entries, for the coordinate bits above the block that a pattern names. Both are built from the generated masks. Credit Belobug `8961e15fc7` for sharing, and say `idea from XCL's documentation, no code` for the GF(2) form.
- **Tail mips:** coordinates are shifted by `Tail::{x, y}` before lookup, as in VIctory.

- [ ] **Step 1: Write the failing tests:**
  - `addresses_match_victorys_micro_patterns`: for modes 1, 2, 5, 6, 9 and 10 (2D), modes 5 and 9 (3D thick), every element size and every element of one block at mip 0, `offset` equals the oracle (VIctory's `pattern` + `spread`, summed per axis).
  - `hand_checked_addresses`: VIctory's test, unchanged values.
  - `layouts_match_addrlib`: Belobug's test at `4eb6cfdf9e61`, all 21 cases with their `(size, first tail mip, FNV-1a hash)` copied verbatim. Its `Desc` literals gain `pipe: PipeConfig::SERIES_X, pipe_bank_xor: 0`.
  - `deep_volumes_keep_their_chain_in_each_slabs_tail`: Belobug's test, unchanged values.
  - `every_block_mapping_is_a_permutation`. For every swizzle except linear, every element size, both console configs, and `pipe_bank_xor` of 0 (plus 256 and `block_bytes - 256` for XOR modes, since non-XOR modes require 0):
    - the elements of a 2×2 (×2 for 3D) grid of blocks at mip 0 map to distinct, element-aligned offsets;
    - the offsets cover exactly those blocks' bytes, one element per slot.
  - `pipe_bank_xor_stays_inside_the_block` (Review Focus 2): for `SW_64KB_R_X` with `SERIES_X`, every `pipe_bank_xor` multiple of 256 below 65536 keeps `offset(..) / 65536` equal to the value with 0.
  - `dexnom_render_xor_vectors_match`. Each basis vector is the address toggled by setting one coordinate bit, from coordinate 0, at mip 0 of a single-mip `SW_64KB_R_X` 2D texture large enough to reach every listed bit. The expected values, from DexNom `8114ff779b5e` `crates/victory-formats/src/texture.rs` `render_xor_pattern`, credited in a comment:
    - Series X (`SERIES_X`):
      - 2 bytes: x `[2,4,8,0x80,0x200,0x800,0x1400,0x8100,0x1000]`, y `[0x10,0x20,0x40,0x2000,0x300,0x400,0x4800,0x8100,0x1000]`
      - 4 bytes: x `[4,8,0x40,0x2000,0x200,0x800,0x1400,0x8100,0x1000]`, y `[0x10,0x20,0x80,0x4000,0x300,0x400,0x8800,0x100,0x1000]`
      - 8 bytes: x `[8,0x20,0x40,0x4000,0x200,0x800,0x1400,0x8100,0x1000]`, y `[0x10,0x80,0x2000,0x8000,0x300,0x400,0x800,0x100,0x1000]`
    - Series S (`SERIES_S`):
      - 2 bytes: x `[2,4,8,0x80,0x200,0x1400,0x2100,0x8000,0x4000]`, y `[0x10,0x20,0x40,0x800,0x300,0x400,0x4100,0x8000,0x2000]`
      - 4 bytes: x `[4,8,0x40,0x800,0x200,0x2400,0x4100,0x8000]`, y `[0x10,0x20,0x80,0x1000,0x300,0x400,0x8100,0x4000,0x2000]`
      - 8 bytes: x `[8,0x20,0x40,0x1000,0x200,0x4400,0x8100,0x2000]`, y `[0x10,0x80,0x800,0x2000,0x300,0x400,0x8100,0x4000]`
    
    Vector `i` of x is `offset(0, 1 << i, 0, 0) - block_base`, reduced to its in-block bits (XOR the block-base contribution out). The same holds for y. A mismatch is a finding: report it, and don't edit either side to match.
  - `subresource_range_bounds_every_element`: for the cases of `layouts_match_addrlib` plus `SW_64KB_R_X`/`SERIES_X`, every element address of each subresource lies in `subresource_range`, and the range's start and `end - element_bytes` are both element addresses.
  - `msaa_layouts_size_but_do_not_address`: a 4-sample `SW_64KB_Z_X` layout succeeds, and `offset` and `subresource_range` return `Unsupported { reason: Msaa }`.
  - `address_tables_are_bounded` (claim 2): every shared table for every key has at most 256 entries.
- [ ] **Step 2:** Run `cargo nextest run -p emax-formats address`. Expected: FAIL.
- [ ] **Step 3:** Implement as the spec's "Address core" says. `subresource_range` is computed from the minimum and maximum of the row and column parts, not by walking every element.
- [ ] **Step 4:** Run the tests. Expected: PASS. Then run the done gate.
- [ ] **Step 5:** Commit: `feat: address every RDNA2 swizzle mode from addrlib's pattern tables`.

### Task 4: Detile and retile

**Files:**
- Create: `crates/emax-formats/src/texture/copy.rs` (VIctory's run copy, ported and adapted)
- Modify: `crates/emax-formats/src/texture/mod.rs`, `crates/emax-formats/src/lib.rs`

**Interfaces:**
- Consumes: Task 3's `row_part`, `column_part`, `subresource_range`.
- Produces:
  - `pub struct LinearRows { pub row_pitch: usize, pub depth_pitch: usize }`.
  - `Layout::detile(&self, tiled: &[u8], mip: u32, slice: u32, linear: &mut [u8], rows: LinearRows) -> Result<(), TextureError>`.
  - `Layout::retile(&self, tiled: &mut [u8], mip: u32, slice: u32, linear: &[u8], rows: LinearRows) -> Result<(), TextureError>`.
- **Check order before any byte moves:** subresource → MSAA → `RowPitchTooSmall` (`row_pitch < width * element_bytes`) → for 3D with depth > 1, `DepthPitchTooSmall` (`depth_pitch < (height - 1) * row_pitch + width * element_bytes`) → `PitchOverflow` (any checked step fails) → `LinearTooSmall` → `TiledTooSmall` (`tiled.len() < subresource_range.end`).
- **Run copy:** compute the column runs once per mip as VIctory does, from `column_part`.
  - A run is a maximal span of columns whose tiled offsets are contiguous.
  - Let `row_low` be the OR of every row XOR term's bits below the run length. Per row, if `row_low` is 0 for the chosen chunk size, copy whole runs at `base + row.0 + column.0 + (run_start_term ^ row.1 ^ pipe_bank_xor)`. Otherwise split runs to the largest power of two the row term leaves contiguous; DexNom shows 16-byte runs hold for `R_X`.
  - The fixed 8/16/32-byte chunk path uses `copy_from_slice` on `[u8; N]` sub-slices, not `as_chunks`.
  - The only allocation is the run table, of at most `mip width` entries (claim 5).

- [ ] **Step 1: Write the failing tests** (ported ones renamed, extended to `LinearRows`):
  - `addresses_are_a_bijection_and_copies_round_trip`: VIctory's cases, plus `SW_64KB_R_X`, `SW_4KB_S_X`, `SW_64KB_D_T` and `SW_64KB_Z_X` with `SERIES_X` and `pipe_bank_xor` 0x300 (valid for 4 KiB and 64 KiB blocks).
  - `tiled_chunks_match_element_offsets_with_odd_row_pitches`: VIctory's test, with its swizzle list extended to every non-linear 2D mode, each XOR mode with both console configs.
  - `xor_modes_round_trip_with_both_configs` (Review Focus 2): every XOR mode, both configs, `pipe_bank_xor` 0 and a nonzero valid value, a 250×175 8-mip chain. Retile then detile gives the rows back.
  - `retile_writes_only_element_bytes` (claim 4): fill `tiled` with 0xA5, retile one mip, and check that every byte not at an element address of that subresource is still 0xA5.
  - `a_buffer_ending_at_the_subresource_is_enough` (claim 3, Review Focus 1): a 2048×2048 BC7 (`element_bytes` 16, `block` 4) 12-mip `SW_64KB_S` chain. For mips 1, 6 and 11, a `tiled` slice of exactly `subresource_range(mip, 0).end` bytes detiles to the same rows as the whole buffer. One byte shorter is `TiledTooSmall { need, got }` with `need` equal to the range end.
  - `pitches_that_overflow_or_overlap_are_refused` (Review Focus 4): VIctory's `texture_copies_reject_overflowing_pitches` and `volume_copy_rejects_overflowing_depth_pitch`, plus Belobug's three depth-pitch tests. Expected errors are `PitchOverflow`, `RowPitchTooSmall` and `DepthPitchTooSmall`, as each case requires. An exact `depth_pitch` and a padded one both succeed.
  - `missing_subresources_are_refused_everywhere` (Review Focus 5): 3D `slice` 1, 2D `slice == slices`, and `mip == mips` each give `NoSuchSubresource` from `offset`, `subresource_range`, `detile` and `retile`.
  - `run_tables_are_bounded` (claim 5): a crate-private `fn runs_for(&self, mip) -> Result<Vec<(usize, usize, usize)>, TextureError>` returns at most `mip.width` runs for every case above.
- [ ] **Step 2:** Run `cargo nextest run -p emax-formats copy`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the tests. Expected: PASS. Then run the done gate.
- [ ] **Step 5:** Commit: `feat: detile and retile RDNA2 textures in contiguous runs`.

### Task 5: WARP standard-swizzle oracle

**Files:**
- Create: `crates/emax-formats/tests/warp_standard_swizzle.rs`
- Modify: `crates/emax-formats/Cargo.toml`. Add `[dev-dependencies]`: `emax-core = { workspace = true }` and `windows = { workspace = true, features = ["Win32_Foundation", "Win32_Graphics_Direct3D", "Win32_Graphics_Direct3D12", "Win32_Graphics_Dxgi", "Win32_Graphics_Dxgi_Common", "Win32_System_Threading"] }`. Add or remove features only as the code needs, and confirm the names with ctx7.

**Interfaces:**
- Consumes: the public API from Tasks 2–4, and `emax_core::switches::TestAdapter::from_env()`.

**Procedure** (confirm every D3D12 call and struct with ctx7 first):
1. Pick the adapter from `TestAdapter`: `EnumWarpAdapter` for WARP, the first non-software DXGI adapter for hardware.
2. Create the device and check `D3D12_OPTIONS.StandardSwizzle64KBSupported`. If it is false, `println!` the adapter name and the reason, and return. The test passes without checking.
3. Create a custom heap: `D3D12_HEAP_TYPE_CUSTOM`, `CPU_PAGE_PROPERTY_WRITE_BACK`, `MEMORY_POOL_L0`.
4. Create a placed texture with `D3D12_TEXTURE_LAYOUT_64KB_STANDARD_SWIZZLE` in that heap.
5. Fill an upload buffer with linear texels whose bytes encode (mip, slice, x, y, z), and copy each subresource in with `CopyTextureRegion` from `GetCopyableFootprints`.
6. Signal a fence and wait on it.
7. Read `GetResourceTiling` to find `NumStandardMips`.
8. For each standard mip and slice, `Map(subresource)`. Every texel must be at `layout.offset(mip, x, y, z) - layout.offset(mip, 0, 0, z0)` from the mapped pointer, with `Layout` built for `SW_64KB_S`.
9. **Fallback** if `Map` on the texture is refused: place a buffer aliasing the same heap offset and copy it to a readback buffer. Say which path ran in the output.

- [ ] **Step 1: Write the test `standard_swizzle_matches_sw_64kb_s`.** Cases:
  - `R8_UINT`, `R16_UINT`, `R32_UINT`, `R32G32_UINT` and `R32G32B32A32_UINT` at 300×200, 9 mips, array size 3
  - `BC1_UNORM` and `BC7_UNORM` at 512×512, 10 mips
  - `R32_UINT` 3D at 64×64×32, 7 mips
  
  On a mismatch it fails with the format, mip, slice, coordinate, and expected and actual offsets.
- [ ] **Step 2:** Run `cargo nextest run -p emax-formats --test warp_standard_swizzle`. Expected: PASS on WARP, with the output naming the adapter and the number of texels checked. Under `EMAX_TEST_ADAPTER=hw` on the RX 6650 XT it prints the cap-false reason and passes.
- [ ] **Step 3:** If it fails, use `systematic-debugging`. A real mismatch between D3D12's standard swizzle and our `S` addressing is a finding: stop and report it. Don't adjust `address.rs` to fit WARP without a root cause in addrlib.
- [ ] **Step 4:** Run the done gate.
- [ ] **Step 5:** Commit: `test: check SW_64KB_S against D3D12 standard swizzle on WARP`. The body justifies the two dev-dependencies (existing workspace crates, tests only).

### Task 6: Fuzz, throughput, crate docs

**Files:**
- Create: `crates/emax-formats/tests/texture_fuzz.rs`, `crates/emax-formats/tests/texture_throughput.rs`
- Modify: `crates/emax-formats/src/lib.rs` (crate doc names the texture module and credits VIctory, Belobug, DexNom, addrlib and XCL's ideas)

**Interfaces:**
- Consumes: the public API only.

- [ ] **Step 1: Write the tests:**
  - `random_descriptors_never_panic`. It uses splitmix64 with seed `0x5EED_F2`, and runs 20,000 descriptors. Each field is drawn from its edge set or uniformly: {0, 1, 2, 3, 4, 16, 255, 256, 16383, 16384, 16385, `u32::MAX`}. Swizzle is drawn from 0..=31. Pipe is drawn from {`SERIES_X`, `SERIES_S`, (0, 0), (4, 2), (7, 7)}. `pipe_bank_xor` is drawn from {0, 256, 0x300, 0xFF00, 0x10000, `u32::MAX`}. Every `Layout::new` and `Texture::new` call returns. For every `Ok` layout, `size >= alignment` and `mips.len() <= 16`.
  - `random_copies_never_panic_and_match_reference`. For 2,000 of those `Ok` layouts with `size <= 8 MiB`, draw a random mip and slice, a `row_pitch` (exact, +1, +3, 0, `usize::MAX`), a `depth_pitch` the same way, and random `tiled`/`linear` lengths around the needed values. Each `detile`/`retile` call returns. Every `Ok` detile equals a per-element reference built from `offset`, and every `Ok` retile writes only element bytes.
  - `throughput_is_reported`. It runs these cases:
    - a 2048×2048 BC7 12-mip `SW_64KB_S` chain (all mips)
    - a 4096×4096 RGBA8 mip 0 in `SW_64KB_D`
    - the same in `SW_64KB_R_X` with `SERIES_X` and `pipe_bank_xor` 0x300
    
    It detiles and retiles each case 10 times and prints one line per case and direction: `detile <case>: <MB/s> MB/s`. No assertion. Add `#[allow(clippy::print_stdout)]`.
- [ ] **Step 2:** Run `cargo nextest run -p emax-formats --test texture_fuzz --test texture_throughput`. Expected: PASS.
- [ ] **Step 3:** Run the throughput test in release: `cargo nextest run -p emax-formats --release --test texture_throughput --no-capture`. Record the six MB/s figures in the commit message and the task report.
- [ ] **Step 4:** Run the done gate.
- [ ] **Step 5:** Commit: `test: fuzz texture layouts and copies and report detile throughput`.

---

## After the last task

The per-task reviews come first, then the whole-branch review (`.opencode/workflow.md`). The branch report carries:
- the six release MB/s figures;
- the WARP test output line (adapter and texels checked);
- any finding from `dexnom_render_xor_vectors_match`, `layouts_match_addrlib` or the WARP test;
- the `pipe_bank_xor` tightening (a multiple of 256);
- the generator command and the header hash.

No PR: the user runs the Opus branch review first.
