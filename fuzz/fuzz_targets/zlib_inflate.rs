//! Six control bytes (declared length, framing and chunk size, output buffer size), then a deflate
//! stream through the exact-length and streaming inflaters: no panic, an `Ok` is
//! exactly the declared length, and the streaming inflater agrees with the exact one.
#![no_main]

use emax_formats::{Inflater, Wrapping, inflate_exact, inflate_raw_exact};
use libfuzzer_sys::fuzz_target;

/// Keeps a hostile declared length from turning one input into a slow run.
const MAX_EXPECTED: usize = 1 << 20;

fuzz_target!(|data: &[u8]| {
    let Some((control, stream)) = data.split_first_chunk::<6>() else {
        return;
    };
    let [l0, l1, l2, l3, flags, out_units] = *control;
    let expected = u32::from_le_bytes([l0, l1, l2, l3]) as usize % (MAX_EXPECTED + 1);
    let raw = flags & 1 == 1;
    let chunk = usize::from(flags >> 1) + 1;
    let out_len = usize::from(out_units) * 16 + 1;

    let (wrapping, exact) = if raw {
        (Wrapping::Raw, inflate_raw_exact(stream, expected))
    } else {
        (Wrapping::Zlib, inflate_exact(stream, expected))
    };
    if let Ok(output) = &exact {
        assert_eq!(output.len(), expected);
    }

    let mut inflater = Inflater::new(wrapping);
    let mut streamed = Vec::new();
    let mut out = vec![0u8; out_len];
    let mut rest = stream;
    let mut stalled = 0;
    loop {
        let input = &rest[..rest.len().min(chunk)];
        let Ok(progress) = inflater.feed(input, &mut out) else {
            break;
        };
        assert!(progress.consumed <= input.len());
        assert!(progress.produced <= out.len());
        streamed.extend_from_slice(&out[..progress.produced]);
        rest = &rest[progress.consumed..];
        if progress.finished || streamed.len() > MAX_EXPECTED {
            break;
        }
        stalled = if progress.consumed == 0 && progress.produced == 0 {
            stalled + 1
        } else {
            0
        };
        if stalled > 1 {
            break;
        }
    }
    if let Ok(output) = exact {
        assert_eq!(streamed, output, "streaming and exact inflate disagree");
    }
});
