//! Exact-length zlib and raw-deflate inflate over `zlib-rs`.

use zlib_rs::{Inflate, InflateFlush, Status};

use crate::error::InflateError;

/// The smallest output buffer the growth loop starts with, so a tiny stream does not pay a
/// second allocation.
const MIN_CAPACITY: usize = 4096;

/// The largest zlib window (32 KiB), which every zlib and raw-deflate stream the console
/// produces fits. `Inflate::new` panics outside `8..=15`, so this is the only value passed.
const WINDOW_BITS: u8 = 15;

/// Inflate a zlib-wrapped stream that must decode to exactly `expected_len` bytes.
///
/// The output buffer grows as data arrives, so a header that declares a huge length cannot
/// force a matching allocation up front: the result is a [`InflateError::TooShort`] once the
/// real stream ends.
pub fn inflate_exact(stream: &[u8], expected_len: usize) -> Result<Vec<u8>, InflateError> {
    inflate_to_exact(stream, expected_len, true)
}

/// Inflate a raw-deflate stream (no zlib header) that must decode to exactly `expected_len`
/// bytes.
pub fn inflate_raw_exact(stream: &[u8], expected_len: usize) -> Result<Vec<u8>, InflateError> {
    inflate_to_exact(stream, expected_len, false)
}

fn inflate_to_exact(
    stream: &[u8],
    expected_len: usize,
    expect_header: bool,
) -> Result<Vec<u8>, InflateError> {
    let mut inflate = Inflate::new(expect_header, WINDOW_BITS);
    let mut output = Vec::new();
    let mut capacity = 0;

    loop {
        if capacity == expected_len {
            return probe_for_extra_output(&mut inflate, stream, output);
        }

        capacity = next_capacity(capacity, expected_len, stream.len());
        output.resize(capacity, 0);

        // `total_in` never passes the input length: `zlib-rs` bounds its read pointer by the
        // slice it was handed, so this index is always in range.
        let produced = inflate.total_out() as usize;
        let consumed = inflate.total_in() as usize;
        let status = step(&mut inflate, &stream[consumed..], &mut output[produced..])?;

        match status {
            Status::StreamEnd => return finish(&mut inflate, output, expected_len),
            Status::Ok | Status::BufError => {
                if (inflate.total_out() as usize) < capacity {
                    // The decompressor stopped with room left in the buffer, so it has no
                    // input left to make progress: the stream was cut short.
                    return Err(InflateError::Truncated);
                }
            }
        }
    }
}

/// Decompress more of `input` into `output`, mapping `zlib-rs`'s error into the failing input
/// offset.
fn step(inflate: &mut Inflate, input: &[u8], output: &mut [u8]) -> Result<Status, InflateError> {
    inflate
        .decompress(input, output, InflateFlush::NoFlush)
        .map_err(|_| InflateError::Corrupt {
            at: inflate.total_in(),
        })
}

fn finish(
    inflate: &mut Inflate,
    mut output: Vec<u8>,
    expected_len: usize,
) -> Result<Vec<u8>, InflateError> {
    let produced = inflate.total_out() as usize;
    if produced == expected_len {
        output.truncate(produced);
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
    inflate: &mut Inflate,
    stream: &[u8],
    output: Vec<u8>,
) -> Result<Vec<u8>, InflateError> {
    let expected = output.len();
    let consumed = inflate.total_in() as usize;
    let mut probe = [0u8; 1];

    let status = step(inflate, &stream[consumed..], &mut probe)?;

    if inflate.total_out() as usize > expected {
        return Err(InflateError::TooLong { expected });
    }

    match status {
        Status::StreamEnd => Ok(output),
        // Input remains but the inflater still needs more to make progress: `zlib-rs` only
        // reports this for a stream that has not ended, so the input was exhausted.
        Status::Ok | Status::BufError => Err(InflateError::Truncated),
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
}
