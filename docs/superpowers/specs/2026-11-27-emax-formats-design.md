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

- **F2 — texture detiling:** RDNA2 swizzle modes (the ones the title's resources use, found locally) to and from linear rows; port VIctory `texture.rs`; differential tests against GPU copies on WARP where the layout is standard.
- **F3 — BCPack:** port VIctory's decoder; tables loaded at run time from a file path in config, validated by its SHA-256 recorded in config; tests use small synthetic tables built in the test (never real ones).
- **F4 — XMA2:** port VIctory `xma.rs`; before porting, confirm the origin and licence of its `xma/tables.rs` data, and leave it out if it cannot be confirmed.

## Left to the builder

Internal module layout; buffer growth policy within the 2× bound; benchmark output format.
