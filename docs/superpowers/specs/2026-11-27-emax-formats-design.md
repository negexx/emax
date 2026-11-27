# `emax-formats` — design

**Status:** approved by the user 27/11/2026 · **Date:** 27/11/2026
**Roadmap:** mostly phase 3 ("A correct world"); slice F1 is pulled into phase 1 because track C's container parser (slice C2b) needs zlib inflate.

## Intent

`emax-formats` implements the data formats that the console's **hardware** handled on the title's behalf: the GPU's tiled texture layouts, the hardware decompression unit (zlib and BCPack), and the audio hardware's XMA2 codec. On the PC nothing does this for the title, so emax must. Each module is pure: bytes in, bytes out, no I/O, no OS calls, so it is fully testable on hosted CI.

## Goals, non-goals, anti-goals

- **Goals:** fast, exact zlib inflate (F1, now); RDNA2 texture detiling (F2); BCPack decode with tables from a user-supplied file (F3); XMA2 decode (F4).
- **Non-goals:** **reading the title's archives.** The title opens and decrypts its own archives through ordinary file reads, which emax serves through the A3 file hooks. An emax archive reader is not needed to run anything, and since those archives are encrypted it would break the no-decryption rule. The architecture doc and CLAUDE.md drop "archives" from this crate (F1 updates them). DirectStorage-style queue scheduling stays in `emax-hle`, which calls into this crate.
- **Anti-goals:** a decoder that panics, over-reads or allocates unboundedly on a malformed stream (input comes from user-supplied files); BCPack tables or any title data committed, embedded with `include_bytes!` or turned into Rust; output that differs from the reference by a single byte.

## Constraints

- Pure Rust, no `unsafe` (F1–F3); typed `FormatsError` per module; no `unwrap`/`expect` outside tests.
- New dependency (approved by the user 27/11/2026): **`zlib-rs`** (Zlib licence, pure Rust port of zlib-ng, runtime SIMD dispatch), `default-features = false, features = ["std"]` so no C allocator is involved. API used: `zlib_rs::Inflate::new(zlib_header: bool, window_bits: u8)`, `Inflate::decompress(&[u8], &mut [u8], InflateFlush) -> Result<Status, InflateError>`, `total_in()`/`total_out()`, and `zlib_rs::decompress_slice` where one-shot is enough (checked against the crate source and VIctory's pinned use, 27/11/2026; ctx7 does not index the crate).
- VIctory's `victory-formats` (`github.com/fxceless/victory-fork` @ `4c60466140f4`, GPL-3.0-or-later) may be ported with the credit header used by track C; its committed `bcpack-tables.bin` is never copied.

## Approaches

**zlib inflate** (decided by the user: **zlib-rs**).
- **zlib-rs (picked):** fastest pure-Rust option; the title streams compressed data constantly, so inflate speed shows up as load time and stutter.
- miniz_oxide: widely used, noticeably slower.
- hand-written: no dependency, slowest, riskiest; rejected.

**Later modules — port VIctory vs write fresh** (decided per module when each slice is planned, using track C's rule: memory-model-independent code with good tests is ported): texture detiling and XMA2 are expected to be ported (pure, title-independent); BCPack's decoder is ported and its table loading rewritten (VIctory embeds the tables).

## Design

### F1 — zlib inflate (planned now)

- `pub fn inflate_exact(stream: &[u8], expected_len: usize) -> Result<Vec<u8>, InflateError>` — zlib-wrapped stream, must inflate to exactly `expected_len` bytes and end the stream there; grows its buffer incrementally (never allocates `expected_len` up front, so a lying header can't force a huge allocation). This is what track C's container parser and the hardware-decompression HLE call.
- `pub fn inflate_raw_exact(stream: &[u8], expected_len: usize) -> Result<Vec<u8>, InflateError>` — the same for raw deflate (no zlib header), since the console's decompression unit accepts both. *My call: both now; it is one parameter.*
- `pub struct Inflater` — streaming wrapper (`new(Wrapping) -> Self`, `fn feed(&mut self, input: &[u8], out: &mut [u8]) -> Result<Progress, InflateError>`) for chunked streaming later; *my call*: included in F1 because the HLE queue (A-track) will stream, and the wrapper is small.
- `pub enum InflateError { Corrupt { at: u64 }, Truncated, TooLong { expected: usize }, TooShort { expected: usize, got: usize } }`.
- Tests: round-trips against streams produced by `zlib-rs`'s own `compress_slice` at several levels; truncated / corrupt / over-long / under-long streams; an expected length larger than the real output does not pre-allocate it (assert the error, and that peak buffer stays within `min(expected_len, max(4096, 4 × stream.len(), 2 × real_output))` bytes); a fixed-seed fuzz of random byte flips never panics; a throughput benchmark-style test records MB/s in its output (not asserted).
- F1 also updates `.claude/CLAUDE.md` and `.claude/docs/architecture.md` to drop "archives" from `emax-formats`.

### F2–F4 (outlined; each gets its own plan when scheduled)

- **F2 — texture detiling:** designed below ("F2 — texture detiling (planned now)").
- **F3 — BCPack:** port VIctory's decoder; tables loaded at run time from a file path in config, validated by its SHA-256 recorded in config; tests use small synthetic tables built in the test (never real ones).
- **F4 — XMA2:** port VIctory `xma.rs`; before porting, confirm the origin and licence of its `xma/tables.rs` data, and leave it out if it cannot be confirmed.

## Left to the builder

Internal module layout; buffer growth policy within the 2× bound; benchmark output format.

---

## F2 — texture detiling (planned now)

**Status:** approved by the user 27/11/2026 · scope **A+**, the WARP oracle, and "port the layout, write the address core fresh" were decided by the user on 27/11/2026.

### Intent

The title writes textures into its own memory in the console GPU's tiled layouts and samples them where they sit. The PC GPU can't read those layouts. So before `emax-gpu` (phase 3) uploads a texture, each subresource has to become linear rows ("detile"), and for the rare copy back, rows have to become tiles again ("retile"). F2 provides the layout math, the address math and the two copies as pure functions.

**Priorities (the user's, 27/11/2026): performance and stability.**

- **Stability:** no malformed descriptor or buffer can crash, hang, over-read or over-allocate. Every address is checked against something outside our own code wherever such a source exists.
- **Performance:** the copy sits on the texture-streaming path. It must do no per-element work where a whole run can be copied, and building a layout must cost almost nothing.
- **Languages:** Rust for all code, and Python only for the research script. No C or C++ anywhere, test harnesses included.

### Goals, non-goals, anti-goals

**Goals**

- Layouts (size, alignment, where each mip and slice starts) and element addresses for every GFX10.3 (RDNA2) swizzle mode a single-sampled texture can use:
  - linear
  - `SW_256B_S/D`
  - `SW_4KB_S/D` and `S_X/D_X`
  - `SW_64KB_S/D`, `S_T/D_T`, `S_X/D_X`, `Z_X` and `R_X`
- Those modes in 1D, 2D (with arrays; cubes are arrays) and 3D (thin and thick).
- Mip chains with AMD's mip tail, block-compressed elements, depth and stencil as two planes, and the table from DXGI format to element size.
- XOR modes take the GPU's pipe/packer configuration and the resource's pipe-bank XOR as inputs.
- Detile and retile of one subresource.
- Independent oracles (below) and a measured throughput number.

**Non-goals (F2)**

- MSAA. It returns `Unsupported { Msaa }`; its sizes are still computed.
- The `SW_VAR_*` modes, which RDNA2 textures don't use.
- Compression metadata planes (HTILE, CMASK, FMASK, DCC).
- 96-bit, 1-bit, 4:2:2 and video formats.
- Reading the pipe configuration or the pipe-bank XOR from a title. The HLE does that; F2 takes them as parameters.
- Threading. Subresources are independent, so the caller runs them in parallel.
- A GPU compute detiler. That is an `emax-gpu` phase-3 option; F2's table form is what such a shader would read.

**Anti-goals**

- A panic, over-read, out-of-bounds write or unbounded allocation on any descriptor or buffer, however malformed. Descriptors come from title memory.
- An address that differs from the hardware's.
- An XOR mode addressed as if it were its non-XOR twin, without saying so.
- Any title texture or captured memory in tests, snapshots or logs.
- Any XCL code.

### Constraints specific to F2

- The library keeps `#![forbid(unsafe_code)]`.
- The only `unsafe` is the D3D12 calls in the WARP integration test, each with a `// SAFETY:` comment. The spec's "no `unsafe` (F1–F3)" applies to the library.
- No new dependencies. `windows` and `emax-core`, both already workspace dependencies, become dev-dependencies of `emax-formats`.
- MSRV is Rust 1.85. Don't use `as_chunks` (stable in 1.88) or `is_multiple_of` (stable in 1.87).
- No C or C++ code and no C/C++ build step, per the project rule. The only script is the Python generator.

### Approaches

Sources compared on 27/11/2026:

- **VIctory:** `crates/victory-formats/src/texture.rs` @ `4c60466140f4` (fxceless fork). GPL-3.0-or-later, 1,179 lines, 9 tests, written from AMD addrlib.
- **VIctory, Belobug fork:** the same file @ `4eb6cfdf9e61` (GPL-3.0). It uses the same algorithm, and adds:
  - swizzle tables shared between layouts
  - refusal of multisampled linear layouts (`379f4e733d`)
  - refusal of overlapping depth slices (`f4a7ae21ad`)
  - detiling when only the small mips are present
  - 21 test cases whose size, first tail mip and per-element address hash come from running real addrlib (Mesa `ed09d38`, Navi 21 settings, no XOR; `8f08131364`). Its commit reports that a sweep of about 20,000 descriptions matched addrlib exactly.
- **avatarmanz/VIctory-7900XTX** @ `014d52dedf83`: its `texture.rs` is byte-identical to Belobug's.
- **DexNom/VIctory** @ `8114ff779b5e` (GPL-3.0). Its `texture.rs` adds `SW_64KB_R_X` addressing for single-mip 2D textures with 2-, 4- and 8-byte elements, as hand-written per-bit basis vectors for Series X (32 pipes / 8 packers) and Series S (8 / 4). The GPU model is a process-wide atomic, and the copy works in 16-byte runs. It is a second, separate derivation of XOR tables with the same configuration XCL reports.
- **stellarr-studio/kelvaroq** @ `92606ea7f5da` (GPL-3.0): a stack of patches on victory-fork `f85101b`. It uses victory-fork's detiler unchanged; its `texel_rows.rs` row plan is the same run-copy idea. Its patch `0049-xcl-fixes` is not read further, because of the XCL licence question.
- **XCL:** `crates/xcl/src/gpu/tiling.rs` @ `06f90c1`. Read only for its documented ideas (README, `HANDOFF.md` and module docs); no code was copied. emax's rules treat XCL as GPL-2.0-only, although GitHub shows GPL-3.0 at that commit.
- **AMD addrlib**, in Mesa (MIT).

| Part | VIctory | XCL | Decision |
|---|---|---|---|
| Mip chain, mip tail, slices, planes, DXGI table | Complete, from addrlib; it ran a real title with it, and Belobug's fork confirmed it against real addrlib | Complete (not copyable) | **Port VIctory @ `4c60466140f4`**, adapted (typed errors, checked bounds, Rust 1.85), plus Belobug's two refusals and its addrlib cases |
| Address core | Additive per-axis tables from hand-written micro patterns. Valid only without XOR; refuses `_X`/`_T` | Tables generated from addrlib's pattern headers. The offset is the XOR of per-axis terms (linear over GF(2)), including terms from coordinates above the block, plus the resource's pipe-bank XOR. All 14 2D modes | **Write fresh** from addrlib's pattern tables, in the GF(2) form. The idea is credited to XCL's docs and to addrlib's own equations |
| Copy | Row runs computed once per mip, copied in 8/16/32-byte chunks; one thread | Per-element lookup and XOR; batches on up to 8 threads | **Port VIctory's run copy**, adapted so runs stay valid under the XOR terms. Threading is left to the caller |
| Console pipe configuration | None | 32 pipes / 8 packers (Series X) and 8 / 4 (Series S), reported as matched against the console's own layout library | **Use XCL's reported values as defaults, marked unverified**, until A5 checks them against title textures |

Rejected:

- **Porting VIctory's address core.** F2b would have to replace it to add XOR.
- **Writing the mip layout fresh.** It would transcribe the same addrlib functions again, take days, and lose both VIctory's real-title evidence and Belobug's addrlib match.
- **A second, hand-written transcription of mip placement as a test oracle.** It is weaker than Belobug's real-addrlib cases.
- **A C++ addrlib harness for XOR cases.** It breaks the project's Rust/Python rule.
- **Scope A** (XOR refused until after A5) and **scope C** (64 KiB 2D only). A+ replaced both once XCL showed the configuration is known.

### Design

#### Files

- `crates/emax-formats/src/texture/`: `mod.rs` plus an internal split left to the builder. The generated table lives alone in `patterns.rs`. Everything is re-exported from `lib.rs`.
- Generator: `tools/research/gen_gfx10_patterns.py`. Python, for research only, never run at game time. It is the only file outside the crate, and was approved with A+.
- Ported files start with `// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-formats/src/texture.rs @ 4c60466140f4, with changes and tests from github.com/Belobug/VIctory-Belobug-AMD @ 4eb6cfdf9e61 (379f4e733d, f4a7ae21ad, 8f08131364). Changes: <one line>.` and keep addrlib's MIT notice.
- Files that use an XCL idea say so in their module doc: `idea from XCL's documentation, no code`.

#### Pattern tables

The generator works like this:

- **Input:** `src/amd/addrlib/src/gfx10/gfx10SwizzlePattern.h` from Mesa tag `mesa-25.2.0`, SHA-256 `5029e548dd641742d4ef8fe6485f4433f9e3e44342c547daacb9e902c8aaebc3`. It refuses a file with any other hash.
- **Tables used:** the `GFX10_SW_*_RBPLUS_PATINFO` tables of the modes above: the 2D tables, and the `S3`, `S3_X`, `S3_T` and `D3_X` 3D tables. It keys each row by its `N pipes (K PKRs)` and `bpe` comment, and resolves the `GFX10_SW_PATTERN_NIBBLE01..4` rows each one names.
- **Output:** `patterns.rs`. For each (mode, thickness, element size, configuration) it lists the address bits, each a bit mask of the coordinate bits (`x0..`, `y0..`, `z0..`) to XOR together.
- **What gets committed:** the header is downloaded to a scratch folder and never committed. The generated file is committed with addrlib's MIT notice, and its header names the generator, the tag and the hash.

#### Public API

The names here are fixed.

- `pub struct Swizzle(pub u32)`. The hardware mode number, in addrlib's `ADDR_SW_*` order, with VIctory's constants plus the missing ones. Methods: `block_log2(self) -> Option<u32>` and `is_xor(self) -> bool`.
- `pub enum Dimension { Tex1d, Tex2d, Tex3d }`.
- `pub struct PipeConfig { pub pipes_log2: u8, pub packers_log2: u8 }`.
  - `PipeConfig::SERIES_X` is (5, 3) and `PipeConfig::SERIES_S` is (3, 2), documented as "reported by XCL, unverified in emax until A5".
  - It must name a row the tables have, otherwise `UnknownPipeConfig`.
- `pub struct Desc { dimension, width, height, depth, mips, element_bytes, block, samples, swizzle, pipe: PipeConfig, pipe_bank_xor: u32 }`.
  - These are VIctory's fields plus the two XOR inputs, which non-XOR modes ignore.
  - `pipe_bank_xor` must be a multiple of 256 below the block size, otherwise `BadPipeBankXor`.
- `pub struct Layout` with VIctory's public fields: `desc`, `block`, `thick`, `slices`, `slice_size`, `size`, `alignment`, `first_tail_mip` and `mips: Vec<Mip>`. `pub struct Mip` and `pub struct Tail` are as in VIctory.
- `Layout::new(&Desc) -> Result<Layout, TextureError>`.
- `Layout::addressable(&self) -> bool`, which is false only for MSAA.
- `Layout::offset(&self, mip, x, y, z) -> Result<u64, TextureError>`.
- `Layout::subresource_range(&self, mip, slice) -> Result<Range<u64>, TextureError>`. It returns the smallest byte range that holds every element of that subresource. Callers can then pass title memory that holds only some mips; VIctory found that titles keep the small mips and reuse the space of the big ones.
- `Layout::detile(&self, tiled: &[u8], mip, slice, linear: &mut [u8], rows: LinearRows) -> Result<(), TextureError>`.
- `Layout::retile(&self, tiled: &mut [u8], mip, slice, linear: &[u8], rows: LinearRows) -> Result<(), TextureError>`.
  - For both copies, `tiled` starts at the texture's base and must be at least `subresource_range(..).end` bytes long.
  - `pub struct LinearRows { pub row_pitch: usize, pub depth_pitch: usize }`.
- From VIctory, unchanged except as noted:
  - `pub fn format(dxgi: u32) -> Option<Format>` and `pub struct Format`.
  - `pub struct TextureDesc`, with VIctory's fields plus `pipe` and `pipe_bank_xor`.
  - `pub struct Plane`, `pub struct Texture` and `Texture::new(&TextureDesc) -> Result<Texture, TextureError>`.
- `Layout` is `Send + Sync` and the copies take `&self`, so the caller can detile subresources on several threads.

#### Shared tables (performance)

- The per-axis address tables depend only on (mode, thickness, element size, pipe configuration). They are built once and shared through `std::sync::OnceLock` statics: Belobug's idea, extended to the XOR key.
- A `Layout` holds references to those tables. The pipe-bank XOR is applied when an address is computed, not baked into a table.
- So building a layout costs a few dozen integer operations and one `Vec` of at most 16 mips.

#### Address core

- Inside a block, each address bit is the XOR of the coordinate bits its pattern names.
- Coordinate bits above the block's own size (the pipe bits of XOR modes) are folded in through small per-axis tables indexed by the block coordinate.
- The pipe-bank XOR is XORed into the in-block offset.
- Blocks are laid out row-major per mip, as addrlib does.
- So `offset = row_base(y, z) + column_base(x) + (column_term(x) ^ row_term(y, z))`, and every table is bounded by the block size.
- Mips in the mip tail are addressed with their coordinates shifted by `Tail::{x, y}`, as in addrlib.

#### Subresources and unsupported cases

These are my calls, taken from the port's behaviour.

- **MSAA:** `Layout::new` succeeds for tiled modes (2D, one mip, as in the port) so that `emax-gpu` can size the texture. It refuses `samples > 1` with `LINEAR` as `BadSamples` (Belobug `379f4e733d`). `offset`, `subresource_range`, `detile` and `retile` then return `Unsupported { reason: Msaa }`.
- **3D subresources:** for 3D textures, `slice` must be 0, otherwise `NoSuchSubresource`. One copy covers every depth slice of the mip, and `LinearRows::depth_pitch` is used only there.
- **3D modes:** 3D accepts the modes VIctory accepts: linear, `4KB_S`, `64KB_S`, `S_T`, `4KB_S_X`, and `64KB_S/D/Z/R_X`. Any other mode is `ModeNotForDimension`.
- **`subresource_range`:** it is `[min, max + element_bytes)` over the subresource's element addresses. It is computed from the minimum and maximum of the row and column parts, without visiting every element. A tail mip's range lies inside the shared tail block.
- **Planes:** as in the port. Plane 0 is at offset 0, and a stencil plane of 1-byte elements is at `align_up(plane0.size, plane1.alignment)`. Callers detile each plane through `plane.layout`.
- **DXGI table:** ported as it is.

#### Typed errors

`pub enum TextureError` lives in `error.rs` and derives `Clone, Copy, PartialEq, Eq`, plus `Display` and `Error`. Its variants:

- `UnknownSwizzle { mode }`
- `ExtentOutOfRange { width, height, depth }`: each must be 1..=16384, GFX10's descriptor limit.
- `BadMipCount { mips }`: must be 1..=16. A count above what the extent needs is accepted, as addrlib does.
- `BadElement { element_bytes, block }`
- `BadSamples { samples }`
- `ModeNotForDimension { mode, dimension }`
- `UnknownPipeConfig { pipes_log2, packers_log2 }`
- `BadPipeBankXor { value }`
- `UnknownFormat { dxgi }`
- `Unsupported { reason: Unsupported }`, with `pub enum Unsupported { Msaa }`
- `NoSuchSubresource { mip, slice }`
- `OutsideMip { mip, x, y, z }`
- `TiledTooSmall { need: u64, got: usize }`
- `LinearTooSmall { need: usize, got: usize }`
- `RowPitchTooSmall { need: usize, got: usize }`
- `DepthPitchTooSmall { need: usize, got: usize }`: a 3D copy whose `depth_pitch` is smaller than one slice's bytes would make the slices overlap (Belobug `f4a7ae21ad`).
- `PitchOverflow`

#### What no malformed input can do

Each claim gets a test in the plan.

1. **No descriptor makes `Layout::new` or `Texture::new` panic or overflow.** Every field is range-checked first, which keeps every size within `u64`. Arithmetic after that is checked, or follows from the bound.
2. **No descriptor makes a layout allocate more than a fixed amount.** A layout holds at most 16 `Mip`s, and its per-axis tables have at most 256 entries each (a 64 KiB block of 1-byte elements is 256×256).
3. **No buffer or pitch makes a copy read or write outside its slices.** Lengths and pitches are checked with checked arithmetic before any byte moves. A `tiled` buffer of exactly `subresource_range(..).end` bytes works, and one byte shorter is `TiledTooSmall`.
4. **`retile` writes only the subresource's element bytes.** Every other byte of `tiled` stays unchanged.
5. **A copy allocates at most one run table**, of at most `mip width` entries, and never anything sized by the buffers or pitches.
6. **No pipe configuration or pipe-bank XOR value can pick a table row that doesn't exist, or move an address outside its block.**

#### Oracles and tests

- **Real addrlib cases (ported).** Belobug's `layouts_match_addrlib` and `deep_volumes_keep_their_chain_in_each_slabs_tail` are ported with their expected values unchanged.
  - The first has 21 cases: linear; 256 B, 4 KiB and 64 KiB `S` and `D`; 1–16-byte elements; BC formats; arrays; mip tails; 2D and 3D. Each case carries addrlib's size, first tail mip and an FNV-1a hash of every element address.
  - Together they check the ported layout and the fresh address core against AMD's own library, for every non-XOR mode.
- **Ported self-consistency.** VIctory's 9 tests cover bijection, round trip, odd pitches, hand-checked addresses, mip tail, depth/stencil planes, bad descriptions and pitch overflow. They are renamed to emax style, moved onto `TextureError`, and extended to the XOR modes with both pipe configurations and a nonzero pipe-bank XOR.
- **VIctory's micro patterns as the oracle for the fresh address core.** VIctory's `MICRO` strings and its bit-ordering rule move, unchanged, into a test module as an independent derivation. For every non-XOR mode and element size, every element of a block must get the same address from both. They are independent because one was hand-written from the patterns' pictures and the other is generated from the header.
- **DexNom's `R_X` vectors as an outside check of the generated XOR tables.** DexNom's per-bit basis vectors for `SW_64KB_R_X` cover 2-, 4- and 8-byte elements under `SERIES_X` and `SERIES_S`, including the bits above the block. They are copied into a test, with credit, as expected values, and every vector must equal what our generated tables give for that coordinate bit. This checks the generator and the GF(2) core on an XOR mode against a derivation made by someone else. It does not prove the console configuration itself.
- **Generated tables.**
  - Every in-block mapping is a permutation of the block, for every mode, element size, configuration and sampled pipe-bank XOR.
  - Non-XOR rows are identical across configurations, which checks the claim that only XOR modes depend on the configuration.
- **WARP oracle** (`SW_64KB_S`, layout inside each subresource).
  - Why it works: WARP reports `StandardSwizzle64KBSupported = TRUE` (probe, 27/11/2026; the RX 6650 XT reports `FALSE`), and D3D12's 64 KB standard swizzle is AMD's `S` layout.
  - An integration test creates a `D3D12_TEXTURE_LAYOUT_64KB_STANDARD_SWIZZLE` texture in a CPU-readable custom heap on WARP. It copies known texels in with `CopyTextureRegion`, waits on a fence and maps each standard (non-packed) subresource. Each texel must sit at `offset(mip, x, y, z) − offset(mip, 0, 0, z₀)`.
  - Cases: element sizes 1, 2, 4, 8 and 16 bytes with integer formats, plus BC1 and BC7; 2D with arrays. 3D is covered by Belobug's Navi 21 goldens and the thick XOR goldens.
  - Not checked: D3D12's packed mips, and where it places mips and slices relative to each other. D3D12 leaves both undefined.
  - Under `EMAX_TEST_ADAPTER=hw`, on a card that reports the cap false, the test prints why and passes without checking.
- **Fuzz.** A fixed-seed generator, like F1's, builds at least 20,000 random descriptors biased to edges: 0, 1, powers of two, 16384, 16385, `u32::MAX`, every pipe configuration, and out-of-range pipe-bank XORs. It also draws random mips, slices, pitches and buffer lengths. Nothing may panic, and every `Ok` copy must match a per-element reference built from `offset`.
- **Throughput.** Three cases:
  - a 2048×2048 BC7 chain in `SW_64KB_S`
  - a 4096×4096 RGBA8 mip 0 in `SW_64KB_D`
  - the same RGBA8 image in `SW_64KB_R_X` with `SERIES_X`
  
  The test detiles and retiles each case and prints MB/s per case, without asserting. The PR records the release-build figures.

#### Coverage left honest

- Before A5, the XOR modes' only checks are the permutation property, the round trip, DexNom's `R_X` vectors (one mode, no mips) and XCL's report.
- The `D`, `Z` and `R` modes have no GPU oracle.
- The real-addrlib cases use Navi 21 settings and no XOR. Mip-tail placement in XOR modes is checked only by self-consistency.

A5's local check against real title data has to confirm all three before F2's output is trusted in phase 3. That check picks the configuration under which title textures detile cleanly and compares it with `SERIES_X`.

### F2 decisions marked as mine

- The name `retile`.
- `subresource_range` and the contract that a copy needs only that part of the buffer.
- `LinearRows`.
- The `PipeConfig` and `pipe_bank_xor` fields on `Desc`.
- Keeping VIctory's `Texture`/`format` layer.
- Mesa tag `mesa-25.2.0` and the header's hash.
- `DepthPitchTooSmall` as its own error variant, and shared tables keyed by pipe configuration.
- `windows` and `emax-core` as dev-dependencies, not a dev-dependency on `emax-gpu`. That avoids a future cycle once `emax-gpu` depends on `emax-formats`.
- No throughput floor in F2. The figure is only recorded; a floor, if one is needed, comes with `emax-gpu`'s upload path.

### F2 left to the builder

- The internal file split under `texture/`.
- The exact table encoding in `patterns.rs`.
- How the run copy handles the XOR terms. The constraint is no per-element work for a row whose runs stay contiguous, and the element-reference tests must pass.
- The fuzz iteration count above 20,000, and the throughput repetition counts.
- The WARP readback fallback if `Map` on the standard-swizzle texture is refused: an aliased buffer in the same heap, copied to a readback buffer.
