//! Shared proptest strategies for the texture tests.

use proptest::prelude::*;

use super::layout::{Desc, Dimension, PipeConfig, Swizzle};

const TILED: [Swizzle; 14] = [
    Swizzle::SW_256B_S,
    Swizzle::SW_256B_D,
    Swizzle::SW_4KB_S,
    Swizzle::SW_4KB_D,
    Swizzle::SW_64KB_S,
    Swizzle::SW_64KB_D,
    Swizzle::SW_64KB_S_T,
    Swizzle::SW_64KB_D_T,
    Swizzle::SW_4KB_S_X,
    Swizzle::SW_4KB_D_X,
    Swizzle::SW_64KB_Z_X,
    Swizzle::SW_64KB_S_X,
    Swizzle::SW_64KB_D_X,
    Swizzle::SW_64KB_R_X,
];

/// A valid pipe-bank XOR for `swizzle`: a multiple of the 256-byte interleave below the
/// block (4 KiB for the 4 KiB XOR modes, 64 KiB otherwise), and 0 for non-XOR modes.
fn bank_xor(swizzle: Swizzle, units: u32) -> u32 {
    match swizzle.0 {
        21 | 22 => (units % 16) * 256,
        24..=27 => units * 256,
        _ => 0,
    }
}

/// Small textures of every tiled mode, both pipe configurations, valid pipe-bank XORs, 2D
/// arrays and volumes. `Layout::new` refuses some combinations (a 2D-only mode as a
/// volume); those cases are skipped.
pub(crate) fn small_desc() -> impl Strategy<Value = Desc> {
    (
        any::<bool>(),
        1u32..160,
        1u32..96,
        1u32..9,
        1u32..5,
        0u32..5,
        prop::sample::select(&TILED[..]),
        any::<bool>(),
        0u32..256,
    )
        .prop_map(
            |(volume, width, height, depth, mips, bpe_log2, swizzle, series_s, bank)| Desc {
                dimension: if volume {
                    Dimension::Tex3d
                } else {
                    Dimension::Tex2d
                },
                width,
                height,
                depth,
                mips,
                element_bytes: 1 << bpe_log2,
                block: 1,
                samples: 1,
                swizzle,
                pipe: if series_s {
                    PipeConfig::SERIES_S
                } else {
                    PipeConfig::SERIES_X
                },
                pipe_bank_xor: bank_xor(swizzle, bank),
            },
        )
}
