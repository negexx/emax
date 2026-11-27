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
    /// An `Err` means the stream is corrupt, and bytes this call already wrote into `out` are not
    /// reported to the caller. With an empty `out` the call makes no progress and reports
    /// `{0, 0, false}`; once the stream has ended every call reports `{0, 0, true}`. An empty
    /// `input` with room in `out` still drains output `zlib-rs` has already buffered, which the
    /// over-length probe relies on.
    pub fn feed(&mut self, input: &[u8], out: &mut [u8]) -> Result<Progress, InflateError> {
        if self.finished {
            return Ok(Progress {
                consumed: 0,
                produced: 0,
                finished: true,
            });
        }

        if out.is_empty() {
            return Ok(Progress {
                consumed: 0,
                produced: 0,
                finished: false,
            });
        }

        let consumed_before = self.inflate.total_in();
        let produced_before = self.inflate.total_out();

        let status = self
            .inflate
            .decompress(input, out, InflateFlush::NoFlush)
            // Every `InflateError` variant is a data error here: the window is already allocated
            // by `Inflate::new`, and `NeedDict`/`StreamError` are unreachable at `decompress`.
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
/// real stream ends.
pub fn inflate_exact(stream: &[u8], expected_len: usize) -> Result<Vec<u8>, InflateError> {
    inflate_to_exact(stream, expected_len, Wrapping::Zlib)
}

/// Inflate a raw-deflate stream (no zlib header) that must decode to exactly `expected_len`
/// bytes.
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
        let produced = output.len();
        output.resize(capacity, 0);

        // `feed` consumes at most the input it was handed, so `fed` stays within `stream`.
        let progress = inflater.feed(&stream[fed..], &mut output[produced..])?;
        fed += progress.consumed;
        output.truncate(produced + progress.produced);

        if progress.finished {
            return finish(output, expected_len);
        }

        if output.len() < capacity {
            // The decompressor stopped with room left in the buffer, so it has no input left
            // to make progress: the stream was cut short.
            return Err(InflateError::Truncated);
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
    fn streaming_reports_finished_exactly_once() {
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
    fn an_empty_output_buffer_makes_no_progress() {
        let data = fixed_bytes(64 * 1024);
        let stream = zlib_stream(&data, 6);
        let one_shot = inflate_exact(&stream, data.len()).expect("the stream is valid");
        let mut inflater = Inflater::new(Wrapping::Zlib);

        let no_progress = Progress {
            consumed: 0,
            produced: 0,
            finished: false,
        };
        assert_eq!(inflater.feed(&stream, &mut []), Ok(no_progress));

        // `consumed: 0` tells the caller to re-pass the same input, which the loop below does; an
        // inflater that had silently eaten header bytes would then choke on the repeated input.
        let mut output = vec![0u8; data.len() + 64];
        let mut fed = 0;
        let mut produced = 0;
        let mut calls = 0;
        let bound = stream.len() + data.len() + 64;
        loop {
            calls += 1;
            assert!(calls <= bound, "no finish after {calls} feed calls");

            let progress = inflater
                .feed(&stream[fed..], &mut output[produced..])
                .expect("the stream is valid");
            fed += progress.consumed;
            produced += progress.produced;

            if progress.finished {
                break;
            }
        }
        assert_eq!(fed, stream.len(), "all input must be consumed");
        assert_eq!(&output[..produced], one_shot.as_slice());

        // The sticky finish wins over the empty-out rule.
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
            "zlib-rs keeps decoded output buffered between calls"
        );
        assert_eq!(
            &drained[..progress.produced],
            &one_shot[first.len()..first.len() + progress.produced]
        );
    }

    #[test]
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
    #[allow(clippy::print_stdout)]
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
}
