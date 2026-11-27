# `emax-formats` F1 — zlib inflate — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `emax-formats` inflates zlib and raw-deflate streams to an exact, declared length, fast and without ever panicking or over-allocating on malformed input.

**Architecture:** A thin, typed layer over `zlib-rs` 0.6 in `crates/emax-formats/src/zlib.rs`: two one-shot exact-length functions and a streaming `Inflater`. Pure Rust, no `unsafe`, no I/O.

**Tech Stack:** Rust 1.85 (edition 2024), `zlib-rs` 0.6 (`default-features = false, features = ["std"]`), `cargo-nextest`.

**Spec:** `docs/superpowers/specs/2026-11-27-emax-formats-design.md` (approved 27/11/2026)

## Global Constraints

- New dependency, approved by the user 27/11/2026: `zlib-rs = { version = "0.6", default-features = false, features = ["std"] }` in root `[workspace.dependencies]`, referenced with `workspace = true`; the commit message justifies it (pure-Rust zlib-ng port, Zlib licence, fastest pure-Rust inflate). No other new dependency.
- Check the `zlib-rs` API with ctx7 first; ctx7 does not index the crate (27/11/2026), so read `https://docs.rs/zlib-rs/0.6.9` and say so in the task report. Known API: `zlib_rs::Inflate::new(zlib_header: bool, window_bits: u8)`, `Inflate::decompress(&[u8], &mut [u8], zlib_rs::InflateFlush) -> Result<zlib_rs::Status, zlib_rs::InflateError>`, `total_in()`, `total_out()`, `zlib_rs::compress_slice` (tests only).
- No `unsafe`; `#![deny(unsafe_op_in_unsafe_fn)]` stays. Typed errors; no `unwrap`/`expect`/`panic!` outside tests.
- Done gate per task: `cargo check --workspace --all-targets`, `cargo nextest run --workspace`, `cargo test --doc --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`, `cargo xtask policy`.

## Review Focus

1. **A header that claims a huge length** (e.g. 4 GiB for a 1 KiB stream) → `TooShort`, and the output buffer never grows past 2× the real output. (Task 1 `a_lying_length_does_not_preallocate`.)
2. **A stream that keeps going past the declared length** → `TooLong`, never silently truncated output. (Task 1 `extra_output_past_the_declared_length_is_too_long`.)
3. **Random byte damage** → an error, never a panic or hang. (Task 2 `random_damage_never_panics_or_hangs`.)
4. **Empty input / zero expected length** → defined results (`Truncated` for empty input with nonzero length; a valid empty stream with length 0 returns `Ok(vec![])`). (Task 1 `empty_cases_are_defined`.)
5. **Streaming fed one byte at a time** → same output as one-shot. (Task 2 `byte_at_a_time_streaming_matches_one_shot`.)

---

### Task 1: One-shot exact inflate

**Files:** Create `crates/emax-formats/src/zlib.rs`, `crates/emax-formats/src/error.rs`; Modify `crates/emax-formats/src/lib.rs`, `crates/emax-formats/Cargo.toml`, root `Cargo.toml`.

**Interfaces:**
- Produces:
  - `pub enum InflateError { Corrupt { at: u64 }, Truncated, TooLong { expected: usize }, TooShort { expected: usize, got: usize } }` (+ `Display`, `Error`); `at` = input offset (`total_in`) when `zlib-rs` reported the error.
  - `pub fn inflate_exact(stream: &[u8], expected_len: usize) -> Result<Vec<u8>, InflateError>` (zlib-wrapped, window bits 15).
  - `pub fn inflate_raw_exact(stream: &[u8], expected_len: usize) -> Result<Vec<u8>, InflateError>` (raw deflate).
  - Buffer growth: start at `min(expected_len, max(4096, 4 × stream.len()))`, double up to `expected_len`; after reaching `expected_len`, decompress into a 1-byte probe to detect `TooLong`.
- [ ] **Step 1:** Failing tests (streams made with `zlib_rs::compress_slice` at levels 0, 1, 6, 9 over fixed-seed data of 0 B, 1 B, 4 KiB, 1 MiB, plus a highly compressible 8 MiB run):
  - `round_trips_at_every_level_and_size` (both wrappers; raw streams built by stripping the 2-byte header and 4-byte Adler-32 from the zlib stream)
  - `a_truncated_stream_is_truncated` (drop the last 10 bytes)
  - `extra_output_past_the_declared_length_is_too_long` (declare `real - 1`)
  - `a_lying_length_does_not_preallocate` (1 KiB real, declare 4 GiB → `TooShort { got: 1024, .. }`; assert via a counting check of the growth function that no step requested more than 2 × 1024 rounded up to the 4096 floor)
  - `empty_cases_are_defined`
  - `a_corrupt_header_is_corrupt_at_offset_0`
- [ ] **Step 2:** `cargo nextest run -p emax-formats` → FAIL (missing items).
- [ ] **Step 3:** Implement; expose the growth step as a private `fn next_capacity(current: usize, expected: usize, input_len: usize) -> usize` so the allocation test can check it directly.
- [ ] **Step 4:** PASS; done gate green.
- [ ] **Step 5:** Commit `feat: add exact-length zlib and raw deflate inflate on zlib-rs` (body justifies the dependency).

### Task 2: Streaming `Inflater`, damage fuzz, docs

**Files:** Modify `crates/emax-formats/src/zlib.rs`, `.claude/CLAUDE.md` (architecture block line for `emax-formats`), `.claude/docs/architecture.md` (system diagram line and Major modules row), `crates/emax-formats/Cargo.toml` and `src/lib.rs` (crate description: "Console hardware data formats: zlib/BCPack decompression, texture tiling, XMA2.").

**Interfaces:**
- Consumes: Task 1's `InflateError`.
- Produces: `pub enum Wrapping { Zlib, Raw }`; `pub struct Inflater` with `pub fn new(wrapping: Wrapping) -> Self` and `pub fn feed(&mut self, input: &[u8], out: &mut [u8]) -> Result<Progress, InflateError>`; `pub struct Progress { pub consumed: usize, pub produced: usize, pub finished: bool }`. `inflate_exact`/`inflate_raw_exact` are reimplemented on top of `Inflater` (one code path).
- [ ] **Step 1:** Failing tests: `byte_at_a_time_streaming_matches_one_shot` (1 MiB stream, input fed 1 byte per call, output buffer 7 bytes per call); `streaming_reports_finished_exactly_once`; `random_damage_never_panics_or_hangs` (fixed seed, 2,000 iterations: flip 1–8 random bytes of a 64 KiB stream, call `inflate_exact` with the true length; every result is `Ok` with correct length or an `InflateError`; each call finishes — bound the loop by `input.len() + expected_len + 64` `feed` calls and fail the test if exceeded); `throughput_is_reported` (inflate the 8 MiB stream 10×, `println!` MB/s; no assertion).
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement; then edit the three docs so `emax-formats` no longer mentions archives (wording: "zlib/BCPack decompression (BCPack tables from a user file), texture detiling, XMA2"; architecture Major modules row: "console hardware data formats: zlib, BCPack, texture detiling, XMA2"; keep "DirectStorage-style queues" out of this crate's row — it belongs to `emax-hle`).
- [ ] **Step 4:** PASS; done gate green; record the MB/s figure in the commit message.
- [ ] **Step 5:** Commit `feat: stream zlib inflate and drop archives from emax-formats' scope`.

---

## After the last task

Per-task review, then the whole-branch review. The PR records the measured inflate throughput (MB/s, release build, same machine) and the dependency justification.
