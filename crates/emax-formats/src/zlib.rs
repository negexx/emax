//! Exact-length and streaming zlib and raw-deflate inflate over `zlib-rs`.

use zlib_rs::{Inflate, InflateFlush, Status};

use crate::error::InflateError;

/// The smallest output buffer the growth loop starts with, so a tiny stream does not pay a
/// second allocation.
const MIN_CAPACITY: usize = 4096;

/// The largest zlib window (32 KiB), which every zlib and raw-deflate stream the console
/// produces fits. `Inflate::new` panics outside `8..=15`, so this is the only value passed.
const WINDOW_BITS: u8 = 15;

/// Which framing a deflate stream carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wrapping {
    /// A zlib header and Adler-32 trailer.
    Zlib,
    /// A bare deflate stream.
    Raw,
}

impl Wrapping {
    fn expect_header(self) -> bool {
        matches!(self, Self::Zlib)
    }
}

/// The work one [`Inflater::feed`] call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Input bytes this call consumed.
    pub consumed: usize,
    /// Output bytes this call produced.
    pub produced: usize,
    /// The stream has reported its end; later `feed` calls do nothing.
    pub finished: bool,
}

/// A streaming zlib or raw-deflate inflater, for callers that receive compressed input in
/// chunks instead of holding the whole stream.
pub struct Inflater {
    inflate: Inflate,
    finished: bool,
}

impl Inflater {
    /// Start a new stream with the given framing.
    pub fn new(wrapping: Wrapping) -> Self {
        Self {
            inflate: Inflate::new(wrapping.expect_header(), WINDOW_BITS),
            finished: false,
        }
    }

    /// Decompress as much of `input` into `out` as both allow.
    ///
    /// An empty `out` is allowed: `zlib-rs` can still consume the end-of-block bit and the Adler
    /// trailer with no room left, so a caller with an exactly sized buffer observes
    /// `finished: true` from a call that produces nothing. An empty `input` with room in `out`
    /// drains output `zlib-rs` has already buffered, which the over-length probe relies on. Once
    /// the stream has ended every call reports `{0, 0, true}`.
    ///
    /// Errors are sticky: after an `Err`, the stream is not resumable and later calls report
    /// `Err(Corrupt)` again rather than restarting. Bytes an erroring call already wrote into
    /// `out` are not reported to the caller.
    pub fn feed(&mut self, input: &[u8], out: &mut [u8]) -> Result<Progress, InflateError> {
        if self.finished {
            return Ok(Progress {
                consumed: 0,
                produced: 0,
                finished: true,
            });
        }

        let consumed_before = self.inflate.total_in();
        let produced_before = self.inflate.total_out();

        let status = self
            .inflate
            .decompress(input, out, InflateFlush::NoFlush)
            // `NeedDict` is reachable when a zlib header sets FDICT; emax has no
            // preset-dictionary API, so it is reported as `Corrupt`. `StreamError` and
            // `MemError` cannot occur: the pointers come from slices, and `Inflate::new`
            // allocates the window up front.
            .map_err(|_| InflateError::Corrupt {
                at: self.inflate.total_in(),
            })?;

        if status == Status::StreamEnd {
            self.finished = true;
        }

        Ok(Progress {
            consumed: (self.inflate.total_in() - consumed_before) as usize,
            produced: (self.inflate.total_out() - produced_before) as usize,
            finished: self.finished,
        })
    }
}

/// Inflate a zlib-wrapped stream that must decode to exactly `expected_len` bytes.
///
/// The output buffer grows as data arrives, so a header that declares a huge length cannot
/// force a matching allocation up front: the result is a [`InflateError::TooShort`] once the
/// real stream ends. Peak allocation is at most
/// `min(expected_len, max(4096, 4 × stream.len(), 2 × real_output))` bytes. Trailing input
/// after the stream's end is ignored.
pub fn inflate_exact(stream: &[u8], expected_len: usize) -> Result<Vec<u8>, InflateError> {
    inflate_to_exact(stream, expected_len, Wrapping::Zlib)
}

/// Inflate a raw-deflate stream (no zlib header) that must decode to exactly `expected_len`
/// bytes.
///
/// Allocation is bounded the same way as [`inflate_exact`]; trailing input after the stream's
/// end is ignored.
pub fn inflate_raw_exact(stream: &[u8], expected_len: usize) -> Result<Vec<u8>, InflateError> {
    inflate_to_exact(stream, expected_len, Wrapping::Raw)
}

fn inflate_to_exact(
    stream: &[u8],
    expected_len: usize,
    wrapping: Wrapping,
) -> Result<Vec<u8>, InflateError> {
    let mut inflater = Inflater::new(wrapping);
    let mut output = Vec::new();
    let mut capacity = 0;
    let mut fed = 0;

    loop {
        if capacity == expected_len {
            return probe_for_extra_output(&mut inflater, stream, fed, output);
        }

        capacity = next_capacity(capacity, expected_len, stream.len());
        let mut written = output.len();
        output.resize(capacity, 0);

        // `zlib-rs` clamps `avail_in`/`avail_out` to `u32::MAX` (`stable.rs:195-196`), so a
        // window above 4 GiB is filled over several calls: re-feed the same window until it is
        // full or the stream ends. Only a call that neither consumes input nor produces output,
        // with room left in the window, means nothing more can arrive: that is `Truncated`.
        // Every other iteration makes progress, so the loop terminates.
        while written < capacity {
            let progress = inflater.feed(&stream[fed..], &mut output[written..])?;
            fed += progress.consumed;
            written += progress.produced;

            if progress.finished {
                output.truncate(written);
                return finish(output, expected_len);
            }

            if progress.consumed == 0 && progress.produced == 0 {
                return Err(InflateError::Truncated);
            }
        }
    }
}

fn finish(output: Vec<u8>, expected_len: usize) -> Result<Vec<u8>, InflateError> {
    let produced = output.len();
    if produced == expected_len {
        Ok(output)
    } else {
        Err(InflateError::TooShort {
            expected: expected_len,
            got: produced,
        })
    }
}

/// The output buffer is exactly `expected_len` bytes and has not ended the stream: one more
/// byte of output means the stream is longer than declared.
fn probe_for_extra_output(
    inflater: &mut Inflater,
    stream: &[u8],
    fed: usize,
    output: Vec<u8>,
) -> Result<Vec<u8>, InflateError> {
    let expected = output.len();
    let mut probe = [0u8; 1];

    let progress = inflater.feed(&stream[fed..], &mut probe)?;

    if progress.produced > 0 {
        return Err(InflateError::TooLong { expected });
    }

    if progress.finished {
        Ok(output)
    } else {
        // The buffer is exactly `expected_len` and the stream has not reported `StreamEnd`; one
        // probe byte distinguishes `StreamEnd` (exact length), a produced byte (`TooLong`), and a
        // stall (`Truncated`).
        Err(InflateError::Truncated)
    }
}

/// The next output buffer size: `min(expected, max(MIN_CAPACITY, 4 × input_len))` for the
/// first step, then doubling, never past `expected`.
fn next_capacity(current: usize, expected: usize, input_len: usize) -> usize {
    if current == 0 {
        return expected.min(MIN_CAPACITY.max(input_len.saturating_mul(4)));
    }
    current.saturating_mul(2).min(expected)
}

#[cfg(test)]
mod tests {
    use zlib_rs::{DeflateConfig, ReturnCode, compress_bound, compress_slice};

    use super::*;

    const LEVELS: [i32; 4] = [0, 1, 6, 9];
    const SIZES: [usize; 4] = [0, 1, 4096, 1 << 20];

    /// Deterministic, poorly compressible bytes from a fixed xorshift seed.
    fn fixed_bytes(len: usize) -> Vec<u8> {
        let mut state = 0x1234_5678u32;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state >> 24) as u8
            })
            .collect()
    }

    /// Deterministic, highly compressible bytes: a 7-byte motif repeated.
    fn repeated_motif(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 7) as u8).collect()
    }

    /// Deterministic random bits from a caller-owned xorshift seed, so a fuzz failure reproduces.
    fn next_random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn zlib_stream(data: &[u8], level: i32) -> Vec<u8> {
        let mut out = vec![0u8; compress_bound(data.len())];
        let (compressed, code) = compress_slice(&mut out, data, DeflateConfig::new(level));
        assert_eq!(
            code,
            ReturnCode::Ok,
            "compressing {} bytes at level {level} failed",
            data.len()
        );
        compressed.to_vec()
    }

    /// Raw deflate is the zlib stream without its 2-byte header and 4-byte Adler-32.
    fn raw_stream(zlib: &[u8]) -> &[u8] {
        assert!(zlib.len() > 6, "a zlib stream is longer than its framing");
        &zlib[2..zlib.len() - 4]
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn round_trips_at_every_level_and_size() {
        for level in LEVELS {
            for size in SIZES {
                let data = fixed_bytes(size);
                let stream = zlib_stream(&data, level);
                assert_eq!(
                    inflate_exact(&stream, size),
                    Ok(data.clone()),
                    "zlib, level {level}, {size} bytes"
                );
                assert_eq!(
                    inflate_raw_exact(raw_stream(&stream), size),
                    Ok(data.clone()),
                    "raw, level {level}, {size} bytes"
                );
            }
        }

        let big = repeated_motif(8 << 20);
        let stream = zlib_stream(&big, 6);
        assert_eq!(inflate_exact(&stream, big.len()), Ok(big.clone()));
        assert_eq!(
            inflate_raw_exact(raw_stream(&stream), big.len()),
            Ok(big.clone())
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn a_truncated_stream_is_truncated() {
        let data = fixed_bytes(64 * 1024);
        let stream = zlib_stream(&data, 6);

        let short = &stream[..stream.len() - 10];
        assert_eq!(
            inflate_exact(short, data.len()),
            Err(InflateError::Truncated)
        );

        let raw = raw_stream(&stream);
        let short_raw = &raw[..raw.len() - 10];
        assert_eq!(
            inflate_raw_exact(short_raw, data.len()),
            Err(InflateError::Truncated)
        );
    }

    #[test]
    fn extra_output_past_the_declared_length_is_too_long() {
        let data = fixed_bytes(4096);
        let stream = zlib_stream(&data, 6);
        let expected = data.len() - 1;

        assert_eq!(
            inflate_exact(&stream, expected),
            Err(InflateError::TooLong { expected })
        );
        assert_eq!(
            inflate_raw_exact(raw_stream(&stream), expected),
            Err(InflateError::TooLong { expected })
        );
    }

    #[test]
    fn a_lying_length_does_not_preallocate() {
        // Compressible, so the compressed stream is a few dozen bytes: the 4 KiB floor,
        // not the 4 GiB the length claims, sets the first allocation.
        let data = repeated_motif(1024);
        let stream = zlib_stream(&data, 6);
        const EXPECTED: usize = 1 << 32;

        assert_eq!(
            inflate_exact(&stream, EXPECTED),
            Err(InflateError::TooShort {
                expected: EXPECTED,
                got: 1024
            })
        );

        // Walk the growth sequence the real output drives; it stops once 1 KiB fits.
        let mut capacity = 0;
        let mut peak = 0;
        while capacity < data.len() {
            capacity = next_capacity(capacity, EXPECTED, stream.len());
            peak = peak.max(capacity);
        }
        assert_eq!(peak, 4096);
        assert!(
            peak <= (2 * data.len()).max(4096),
            "peak {peak} is more than twice the real output"
        );
    }

    #[test]
    fn empty_cases_are_defined() {
        assert_eq!(inflate_exact(&[], 16), Err(InflateError::Truncated));
        assert_eq!(inflate_raw_exact(&[], 16), Err(InflateError::Truncated));

        let stream = zlib_stream(&[], 6);
        assert_eq!(inflate_exact(&stream, 0), Ok(Vec::new()));
        assert_eq!(inflate_raw_exact(raw_stream(&stream), 0), Ok(Vec::new()));
    }

    #[test]
    fn a_corrupt_header_is_corrupt() {
        let data = fixed_bytes(256);
        let mut stream = zlib_stream(&data, 6);
        stream[0] ^= 0xff;

        // `zlib-rs` reads both header bytes before it can tell the check word is wrong, so the
        // reported offset (`total_in`) is 2, not 0.
        assert_eq!(
            inflate_exact(&stream, data.len()),
            Err(InflateError::Corrupt { at: 2 })
        );
    }

    #[test]
    fn a_preset_dictionary_header_is_corrupt() {
        // 0x78 0x20 is a valid zlib header with FDICT set, followed by the 4-byte dictionary
        // id 0x00000001 and an empty final deflate block. `zlib-rs` answers `NeedDict`; emax
        // has no preset-dictionary API, so the stream is reported as corrupt.
        let stream = [0x78, 0x20, 0x00, 0x00, 0x00, 0x01, 0x03, 0x00];

        let mut raw = Inflate::new(true, WINDOW_BITS);
        let mut out = [0u8; 16];
        let status = raw.decompress(&stream, &mut out, InflateFlush::NoFlush);
        assert!(
            matches!(status, Err(zlib_rs::InflateError::NeedDict { .. })),
            "the fixture must reproduce NeedDict: {status:?}"
        );

        let result = inflate_exact(&stream, 16);
        assert!(
            matches!(result, Err(InflateError::Corrupt { .. })),
            "an FDICT header is corrupt: {result:?}"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn byte_at_a_time_streaming_matches_one_shot() {
        let data = fixed_bytes(1 << 20);
        let stream = zlib_stream(&data, 6);
        let one_shot = inflate_exact(&stream, data.len()).expect("the stream is valid");

        let mut inflater = Inflater::new(Wrapping::Zlib);
        let mut decompressed = Vec::with_capacity(data.len());
        let mut window = [0u8; 7];
        let mut fed = 0;
        let mut calls = 0;
        let mut finished = false;
        let bound = stream.len() + data.len() + 64;

        while !finished {
            let input = match stream.get(fed..=fed) {
                Some(byte) => byte,
                None => &[],
            };
            let progress = inflater
                .feed(input, &mut window)
                .expect("the stream is valid");
            fed += progress.consumed;
            decompressed.extend_from_slice(&window[..progress.produced]);
            finished = progress.finished;

            calls += 1;
            assert!(calls <= bound, "no finish after {calls} feed calls");
        }

        assert_eq!(fed, stream.len(), "all input must be consumed");
        assert_eq!(decompressed, one_shot);
        assert_eq!(decompressed, data);
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn finished_is_reported_with_the_last_bytes_and_stays_set() {
        let data = fixed_bytes(64 * 1024);
        let stream = zlib_stream(&data, 6);
        let mut inflater = Inflater::new(Wrapping::Zlib);
        let mut output = vec![0u8; data.len() + 64];
        let mut fed = 0;
        let mut produced = 0;
        let mut finished = None;
        let mut calls = 0;
        let bound = stream.len() + 64;

        while finished.is_none() {
            calls += 1;
            assert!(calls <= bound, "no finish after {calls} feed calls");

            let end = (fed + 4096).min(stream.len());
            let progress = inflater
                .feed(&stream[fed..end], &mut output[produced..])
                .expect("the stream is valid");
            fed += progress.consumed;
            produced += progress.produced;

            if progress.finished {
                finished = Some((fed, produced));
            } else if progress.consumed == 0 && progress.produced == 0 {
                break;
            }
        }

        // The call that first reports the end also drains the last of the input and output.
        assert_eq!(finished, Some((stream.len(), data.len())));
        assert_eq!(&output[..produced], &data[..]);

        // `finished` never flips back: later calls do no work and still report it.
        let done = Progress {
            consumed: 0,
            produced: 0,
            finished: true,
        };
        assert_eq!(
            inflater.feed(&stream[fed..], &mut output[produced..]),
            Ok(done)
        );
        assert_eq!(inflater.feed(&stream, &mut output), Ok(done));
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn an_empty_output_buffer_can_still_finish() {
        let data = fixed_bytes(64 * 1024);
        let stream = zlib_stream(&data, 6);
        let mut inflater = Inflater::new(Wrapping::Zlib);

        // Feed the deflate payload but not the 4-byte Adler trailer into an exactly sized
        // buffer. The last literal fills the buffer and decoding stops before the trailer can
        // be checked, so the stream is not finished yet - only a zero-length-output call can
        // consume the trailer and observe the end.
        let payload = &stream[..stream.len() - 4];
        let mut output = vec![0u8; data.len()];
        let filled = inflater
            .feed(payload, &mut output)
            .expect("the stream is valid");
        assert_eq!(filled.produced, data.len());
        assert_eq!(output, data);
        assert!(!filled.finished, "the Adler trailer is still unfed");

        let end = inflater
            .feed(&stream[filled.consumed..], &mut [])
            .expect("the stream is valid");
        assert_eq!(
            end,
            Progress {
                consumed: stream.len() - filled.consumed,
                produced: 0,
                finished: true,
            }
        );

        // The sticky finish wins: every later call does no work and still reports the end.
        assert_eq!(
            inflater.feed(&[], &mut []),
            Ok(Progress {
                consumed: 0,
                produced: 0,
                finished: true,
            })
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn an_empty_input_buffer_drains_buffered_output() {
        let data = repeated_motif(64 * 1024);
        let stream = zlib_stream(&data, 6);
        let one_shot = inflate_exact(&stream, data.len()).expect("the stream is valid");

        let mut inflater = Inflater::new(Wrapping::Zlib);
        let mut first = [0u8; 64];
        let first_progress = inflater
            .feed(&stream, &mut first)
            .expect("the stream is valid");
        assert!(first_progress.consumed > 0, "the first feed consumes input");
        assert!(!first_progress.finished);
        assert_eq!(first_progress.produced, first.len());

        let mut drained = vec![0u8; data.len()];
        let progress = inflater
            .feed(&[], &mut drained)
            .expect("the stream is valid");
        assert_eq!(progress.consumed, 0, "there is no input to consume");
        assert!(!progress.finished);
        assert!(
            progress.produced > 0,
            "a match interrupted by a full buffer resumes without new input"
        );
        assert_eq!(
            &drained[..progress.produced],
            &one_shot[first.len()..first.len() + progress.produced]
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn random_damage_never_panics_or_hangs() {
        const SIZE: usize = 64 * 1024;
        const ITERATIONS: usize = 2000;

        let data = fixed_bytes(SIZE);
        let pristine = zlib_stream(&data, 6);
        let mut state = 0x5eed_1234_9abc_def0u64;

        for iteration in 0..ITERATIONS {
            let mut damaged = pristine.clone();
            let flips = 1 + (next_random(&mut state) % 8) as usize;
            for _ in 0..flips {
                let index = (next_random(&mut state) as usize) % damaged.len();
                damaged[index] ^= next_random(&mut state) as u8;
            }

            if let Ok(output) = inflate_exact(&damaged, SIZE) {
                assert_eq!(
                    output.len(),
                    SIZE,
                    "iteration {iteration} produced a bad length"
                );
                assert_eq!(
                    output, data,
                    "iteration {iteration} passed the Adler check with wrong bytes"
                );
            }

            // The same damage through the streaming API must terminate: each drive may make at
            // most `input + expected + 64` calls, and failing to finish fails this test.
            let mut inflater = Inflater::new(Wrapping::Zlib);
            let mut window = [0u8; 4096];
            let mut fed = 0;
            let mut produced = 0;
            let mut calls = 0;
            let bound = damaged.len() + SIZE + 64;

            loop {
                calls += 1;
                assert!(
                    calls <= bound,
                    "iteration {iteration}: no progress after {calls} feed calls"
                );

                let progress = match inflater.feed(&damaged[fed..], &mut window) {
                    Ok(progress) => progress,
                    Err(_) => break,
                };
                fed += progress.consumed;
                produced += progress.produced;

                if progress.finished
                    || (progress.consumed == 0 && progress.produced == 0)
                    || produced > SIZE
                {
                    break;
                }
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn throughput_is_reported() {
        const SIZE: usize = 8 << 20;
        const ITERATIONS: usize = 10;

        let data = repeated_motif(SIZE);
        let stream = zlib_stream(&data, 6);

        let start = std::time::Instant::now();
        let mut total = 0;
        for _ in 0..ITERATIONS {
            total += inflate_exact(&stream, SIZE)
                .expect("the round-trip stream is valid")
                .len();
        }
        let seconds = start.elapsed().as_secs_f64();

        let mib_per_second = total as f64 / (1024.0 * 1024.0) / seconds;
        let mb_per_second = total as f64 / 1_000_000.0 / seconds;
        println!(
            "inflate throughput: {mib_per_second:.1} MiB/s = {mb_per_second:.1} MB/s \
             ({total} bytes in {seconds:.3} s, {ITERATIONS} iterations)"
        );
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        /// Runs of repeated bytes mixed with literal bytes: long back-references in the deflate
        /// stream, so the output window often fills while the decoder still owes match bytes.
        fn compressible() -> impl Strategy<Value = Vec<u8>> {
            prop::collection::vec((any::<u8>(), 1usize..2048), 0..64).prop_map(|runs| {
                runs.into_iter()
                    .flat_map(|(byte, len)| std::iter::repeat_n(byte, len))
                    .collect()
            })
        }

        fn config() -> ProptestConfig {
            ProptestConfig {
                cases: 64,
                failure_persistence: None,
                ..ProptestConfig::default()
            }
        }

        fn inflate(stream: &[u8], expected: usize, raw: bool) -> Result<Vec<u8>, InflateError> {
            if raw {
                inflate_raw_exact(raw_stream(stream), expected)
            } else {
                inflate_exact(stream, expected)
            }
        }

        proptest! {
            #![proptest_config(config())]

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn exact_length_round_trips(data in compressible(), level in 0i32..=9, raw: bool) {
                let stream = zlib_stream(&data, level);
                prop_assert_eq!(inflate(&stream, data.len(), raw), Ok(data));
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn a_longer_declared_length_is_too_short(
                data in compressible(),
                level in 0i32..=9,
                raw: bool,
                extra in 1usize..10_000,
            ) {
                let stream = zlib_stream(&data, level);
                let expected = data.len() + extra;
                prop_assert_eq!(
                    inflate(&stream, expected, raw),
                    Err(InflateError::TooShort { expected, got: data.len() })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn a_shorter_declared_length_is_too_long(
                data in compressible().prop_filter("needs output", |d| !d.is_empty()),
                level in 0i32..=9,
                raw: bool,
                cut in any::<prop::sample::Index>(),
            ) {
                let stream = zlib_stream(&data, level);
                let expected = cut.index(data.len());
                prop_assert_eq!(
                    inflate(&stream, expected, raw),
                    Err(InflateError::TooLong { expected })
                );
            }
        }
    }
}
