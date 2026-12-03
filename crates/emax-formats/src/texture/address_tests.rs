// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-formats/src/texture.rs @ 4c60466140f4, with changes and tests from github.com/Belobug/VIctory-Belobug-AMD @ 4eb6cfdf9e61 (379f4e733d, f4a7ae21ad, 8f08131364). Changes: the micro-pattern oracle is test-only and unchanged; the tests use emax's typed errors and the pipe configuration.
//
// Expected `SW_64KB_R_X` vectors come from DexNom (github.com/DexNom/VIctory @
// 8114ff779b5e), crates/victory-formats/src/texture.rs `render_xor_pattern`:
// the in-block offset each coordinate bit toggles, for 32 pipes / 8 packers
// (Series X) and 8 / 4 (Series S). The layout part of that file is VIctory's,
// so its addrlib hashes are not copied; only the vectors are.
//
// The micro tile patterns are AMD addrlib's, as shipped in Mesa under
// `src/amd/addrlib` (`gfx10SwizzlePattern.h`). addrlib carries this notice:
//
// Copyright (C) 2007-2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: MIT
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit
// persons to whom the Software is furnished to do so, subject to the
// following conditions: the above copyright notice and this permission
// notice shall be included in all copies or substantial portions of the
// Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED.

use super::layout::{Desc, Dimension, Layout, PipeConfig, Swizzle};
use super::patterns::{CONFIGS, PatternKey, pattern as generated_pattern};
use crate::error::{TextureError, Unsupported};

fn desc(w: u32, h: u32, mips: u32, bpe: u32, swizzle: Swizzle) -> Desc {
    Desc {
        dimension: Dimension::Tex2d,
        width: w,
        height: h,
        depth: 1,
        mips,
        element_bytes: bpe,
        block: 1,
        samples: 1,
        swizzle,
        pipe: PipeConfig::SERIES_X,
        pipe_bank_xor: 0,
    }
}

/// Micro tile (256 bytes) patterns by log2 of the element size: for each
/// address bit, the element coordinate bit it takes (`x0`, `y1`, `z0`...),
/// `--` for the bits inside an element. Thin `S`, thin `D`, thick `S`
/// (also the `D` 3D modes). VIctory's oracle, unchanged.
const MICRO: [[&[u8; 16]; 5]; 3] = [
    [
        b"x0x1x2x3y0y1y2y3",
        b"--x0x1x2y0y1y2x3",
        b"----x0x1y0y1y2x2",
        b"------x0y0y1x1x2",
        b"--------y0y1x0x1",
    ],
    [
        b"x0x1x2y1y0y2x3y3",
        b"--x0x1x2y0y1y2x3",
        b"----x0x1y0y1x2y2",
        b"------x0y0x1x2y1",
        b"--------x0y0x1y1",
    ],
    [
        b"x0x1z0y0z1y1x2z2",
        b"--x0z0y0z1y1x1z2",
        b"----x0y0z0y1x1z1",
        b"------x0z0y0x1z1",
        b"--------z0y0x0z1",
    ],
];

/// For each axis, the address bit each coordinate bit lands on. VIctory's
/// oracle, unchanged.
fn pattern(kind: usize, element_log2: u32, block_log2: u32) -> [Vec<u32>; 3] {
    let mut axes: [Vec<u32>; 3] = Default::default();
    let micro = MICRO[kind][element_log2 as usize];
    for bit in 0..8u32 {
        let (axis, index) = (micro[2 * bit as usize], micro[2 * bit as usize + 1]);
        let axis = match axis {
            b'x' => 0,
            b'y' => 1,
            b'z' => 2,
            _ => continue,
        };
        let index = usize::from(index - b'0');
        let to = &mut axes[axis];
        if to.len() <= index {
            to.resize(index + 1, 0);
        }
        to[index] = bit;
    }
    let order: &[usize] = if kind == 2 { &[1, 0, 2] } else { &[1, 0] };
    for (bit, axis) in (8..block_log2).zip(order.iter().cycle()) {
        axes[*axis].push(bit);
    }
    axes
}

/// Byte offsets inside a block for coordinates 0..2^bits of one axis.
/// VIctory's oracle, unchanged.
fn spread(bits: &[u32]) -> Vec<u32> {
    (0..1u32 << bits.len())
        .map(|c| {
            bits.iter()
                .enumerate()
                .map(|(i, &to)| ((c >> i) & 1) << to)
                .sum()
        })
        .collect()
}

/// For every non-XOR mode, every element size and every element of one block
/// at mip 0, the fresh address core must equal VIctory's hand-written
/// per-axis pattern, summed per axis.
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn addresses_match_victorys_micro_patterns() {
    for &(swizzle, dimension) in &[
        (Swizzle::SW_256B_S, Dimension::Tex2d),
        (Swizzle::SW_256B_D, Dimension::Tex2d),
        (Swizzle::SW_4KB_S, Dimension::Tex2d),
        (Swizzle::SW_4KB_D, Dimension::Tex2d),
        (Swizzle::SW_64KB_S, Dimension::Tex2d),
        (Swizzle::SW_64KB_D, Dimension::Tex2d),
        (Swizzle::SW_4KB_S, Dimension::Tex3d),
        (Swizzle::SW_64KB_S, Dimension::Tex3d),
    ] {
        let block_log2 = swizzle.block_log2().unwrap();
        let kind = if dimension == Dimension::Tex3d {
            2
        } else {
            usize::from(matches!(swizzle.0, 2 | 6 | 10 | 18 | 22 | 26))
        };
        for element_log2 in 0..5u32 {
            let bits = pattern(kind, element_log2, block_log2);
            let offsets: [Vec<u32>; 3] = [spread(&bits[0]), spread(&bits[1]), spread(&bits[2])];
            let block = [
                offsets[0].len() as u32,
                offsets[1].len() as u32,
                offsets[2].len() as u32,
            ];
            let depth = if dimension == Dimension::Tex3d {
                block[2]
            } else {
                1
            };
            let layout = Layout::new(&Desc {
                dimension,
                width: block[0],
                height: block[1],
                depth,
                mips: 1,
                element_bytes: 1 << element_log2,
                block: 1,
                samples: 1,
                swizzle,
                pipe: PipeConfig::SERIES_X,
                pipe_bank_xor: 0,
            })
            .unwrap();
            assert_eq!(
                layout.block, block,
                "{swizzle:?} {element_log2}: block dimensions"
            );
            for z in 0..depth {
                for y in 0..block[1] {
                    for x in 0..block[0] {
                        let mut expected =
                            u64::from(offsets[0][x as usize]) + u64::from(offsets[1][y as usize]);
                        if dimension == Dimension::Tex3d {
                            expected += u64::from(offsets[2][z as usize]);
                        }
                        assert_eq!(
                            layout.offset(0, x, y, z),
                            Ok(expected),
                            "{swizzle:?} {element_log2} at ({x}, {y}, {z})"
                        );
                    }
                }
            }
        }
    }
}

/// VIctory's hand-checked addresses, unchanged: in a 64 KiB `D` block of
/// 4-byte elements, x bits go to address bits 2, 3, 6, 9, 11, 13, 15 and y
/// bits to 4, 5, 7, 8, 10, 12, 14; a 4 KiB `S` block of 16-byte elements is
/// 16x16 with y first.
#[test]
fn hand_checked_addresses() {
    let l = Layout::new(&desc(128, 128, 1, 4, Swizzle::SW_64KB_D)).unwrap();
    assert_eq!(l.offset(0, 1, 0, 0), Ok(1 << 2));
    assert_eq!(l.offset(0, 4, 0, 0), Ok(1 << 6));
    assert_eq!(l.offset(0, 0, 4, 0), Ok(1 << 7));
    assert_eq!(l.offset(0, 0, 8, 0), Ok(1 << 8));
    assert_eq!(l.offset(0, 64, 64, 0), Ok((1 << 15) | (1 << 14)));
    let l = Layout::new(&desc(32, 32, 1, 16, Swizzle::SW_4KB_S)).unwrap();
    assert_eq!(l.block, [16, 16, 1]);
    assert_eq!(l.offset(0, 0, 1, 0), Ok(1 << 4));
    assert_eq!(l.offset(0, 1, 0, 0), Ok(1 << 6));
    // Blocks row by row: (16, 0) is the second block, (0, 16) the third.
    assert_eq!(l.offset(0, 16, 0, 0), Ok(4096));
    assert_eq!(l.offset(0, 0, 16, 0), Ok(8192));
}

/// One Belobug addrlib case: mode, dimension, element bytes, texels per
/// element side, [width, height, depth or array], mips, and (size, first
/// tail mip, FNV-1a address hash).
type AddrlibCase = (Swizzle, Dimension, u32, u32, [u32; 3], u32, (u64, u32, u64));

/// One DexNom `render_xor_pattern` case: pipe configuration, then
/// (element bytes, x basis, y basis). Vector `i` is the in-block offset that
/// coordinate bit `i` toggles.
type XorVectors = (PipeConfig, &'static [(u32, &'static [u32], &'static [u32])]);

/// Belobug's addrlib cases, verbatim: layout as AMD's addrlib computes it
/// (Mesa `src/amd/addrlib` at ed09d38, `Addr2ComputeSurfaceInfo` and
/// `Addr2ComputeSurfaceAddrFromCoord`, Navi 21 settings, no pipe-bank XOR):
/// surface size, first mip in the tail (`mipChainInTail` is 0; linear has no
/// tail) and an FNV-1a hash of the address of every element (mips in order,
/// then slices, rows and columns; 8 little-endian bytes each).
const ADDRLIB_CASES: [AddrlibCase; 21] = [
    // mode, dimension, element bytes, texels per element side,
    // [width, height, depth or array], mips,
    //     (size, first tail mip, hash)
    (
        Swizzle::SW_256B_S,
        Dimension::Tex2d,
        1,
        1,
        [83, 31, 1],
        6,
        (5120, 6, 0x435e_9cad_96ff_dd81),
    ),
    (
        Swizzle::SW_256B_D,
        Dimension::Tex2d,
        16,
        4,
        [109, 71, 1],
        6,
        (13824, 6, 0xbc2b_b84f_c528_7cb3),
    ),
    (
        Swizzle::SW_4KB_S,
        Dimension::Tex2d,
        8,
        1,
        [250, 175, 1],
        8,
        (495616, 4, 0x1e87_7240_4dcd_c56e),
    ),
    (
        Swizzle::SW_4KB_S,
        Dimension::Tex2d,
        16,
        1,
        [70, 70, 3],
        4,
        (479232, 4, 0xf948_6d1d_511c_d75c),
    ),
    (
        Swizzle::SW_4KB_D,
        Dimension::Tex2d,
        1,
        1,
        [33, 17, 1],
        6,
        (8192, 1, 0xaae1_0e3f_15a1_892e),
    ),
    (
        Swizzle::SW_64KB_S,
        Dimension::Tex2d,
        2,
        1,
        [40, 9, 1],
        3,
        (65536, 0, 0xf7a3_7fe6_41c2_d565),
    ),
    (
        Swizzle::SW_64KB_S,
        Dimension::Tex2d,
        4,
        1,
        [100, 60, 6],
        7,
        (786432, 1, 0xe6b7_50a0_b65e_09a3),
    ),
    (
        Swizzle::SW_64KB_S,
        Dimension::Tex2d,
        8,
        1,
        [65, 33, 1],
        7,
        (131072, 1, 0xdf0a_7ddb_9b93_41ee),
    ),
    (
        Swizzle::SW_64KB_D,
        Dimension::Tex2d,
        16,
        4,
        [256, 256, 1],
        9,
        (131072, 1, 0xe569_7630_03d8_3e28),
    ),
    (
        Swizzle::SW_64KB_D,
        Dimension::Tex2d,
        4,
        1,
        [100, 60, 1],
        7,
        (131072, 1, 0xb1db_1641_adaf_77a6),
    ),
    (
        Swizzle::SW_64KB_D,
        Dimension::Tex2d,
        1,
        1,
        [255, 129, 2],
        8,
        (262144, 1, 0xd706_42f5_9a01_5115),
    ),
    (
        Swizzle::LINEAR,
        Dimension::Tex2d,
        4,
        1,
        [30, 20, 1],
        5,
        (10240, 5, 0x819a_9c12_81e6_40f2),
    ),
    (
        Swizzle::LINEAR,
        Dimension::Tex2d,
        2,
        1,
        [17, 9, 3],
        5,
        (15360, 5, 0xbf1a_74f1_7803_df62),
    ),
    (
        Swizzle::LINEAR,
        Dimension::Tex1d,
        4,
        1,
        [1000, 1, 1],
        10,
        (9216, 10, 0xd37e_f9ac_a5de_cab4),
    ),
    (
        Swizzle::SW_4KB_S,
        Dimension::Tex3d,
        4,
        1,
        [64, 32, 16],
        7,
        (188416, 3, 0xf06b_d42a_7183_90e6),
    ),
    (
        Swizzle::SW_4KB_S,
        Dimension::Tex3d,
        4,
        1,
        [4, 4, 16],
        5,
        (8192, 0, 0xbf87_001b_ad72_d375),
    ),
    (
        Swizzle::SW_4KB_S,
        Dimension::Tex3d,
        1,
        1,
        [1, 1, 17],
        2,
        (8192, 0, 0xcdf4_4ee3_33e5_e03d),
    ),
    (
        Swizzle::SW_64KB_S,
        Dimension::Tex3d,
        4,
        1,
        [16, 16, 64],
        4,
        (262144, 0, 0x5d1a_a7af_c371_e8e5),
    ),
    (
        Swizzle::SW_64KB_S,
        Dimension::Tex3d,
        1,
        1,
        [8, 8, 128],
        4,
        (262144, 0, 0x8fec_f010_6542_6225),
    ),
    (
        Swizzle::SW_64KB_S,
        Dimension::Tex3d,
        16,
        1,
        [33, 17, 40],
        6,
        (1966080, 3, 0xec9c_fd44_b89c_2fd5),
    ),
    (
        Swizzle::LINEAR,
        Dimension::Tex3d,
        4,
        1,
        [9, 7, 5],
        3,
        (16640, 3, 0x6d5b_351d_4a3d_7b5a),
    ),
];

fn addrlib_layout(case: &AddrlibCase) -> Layout {
    let (swizzle, dimension, element_bytes, block, extent, mips, _) = *case;
    let [width, height, depth] = extent;
    Layout::new(&Desc {
        dimension,
        width,
        height,
        depth,
        mips,
        element_bytes,
        block,
        samples: 1,
        swizzle,
        pipe: PipeConfig::SERIES_X,
        pipe_bank_xor: 0,
    })
    .unwrap()
}

#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn layouts_match_addrlib() {
    for case in &ADDRLIB_CASES {
        let (swizzle, dimension, element_bytes, block, extent, mips, expected) = *case;
        let [width, height, depth] = extent;
        let l = addrlib_layout(case);
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for (mip, m) in (0..).zip(&l.mips) {
            let slices = if dimension == Dimension::Tex3d {
                m.depth
            } else {
                depth
            };
            for z in 0..slices {
                for y in 0..m.height {
                    for x in 0..m.width {
                        for byte in l.offset(mip, x, y, z).unwrap().to_le_bytes() {
                            h = (h ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
                        }
                    }
                }
            }
        }
        assert_eq!(
            (l.size, l.first_tail_mip, h),
            expected,
            "mode {swizzle:?}, {dimension:?}, {element_bytes} bytes, block {block}, {width}x{height}x{depth}, {mips} mips"
        );
    }
}

/// A volume deeper than its block keeps its whole chain in the tail when
/// every mip's width and height fit it (addrlib's `mipChainInTail`): each
/// depth slab has its own tail block, holding that slab's slices of every
/// mip. 16x16x64 in 64 KiB `S` blocks of 32x32x16 is four slabs of one
/// block; mip 1's 32 slices span the first two. Belobug's values, unchanged.
#[test]
fn deep_volumes_keep_their_chain_in_each_slabs_tail() {
    let l = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        depth: 64,
        ..desc(16, 16, 4, 4, Swizzle::SW_64KB_S)
    })
    .unwrap();
    assert_eq!(l.block, [32, 32, 16]);
    assert_eq!((l.first_tail_mip, l.size), (0, 4 * 65536));
    for (mip, x, y, z, address) in [
        (0, 0, 0, 0, 32768),
        (0, 0, 0, 15, 42128),
        (0, 0, 0, 16, 65536 + 32768),
        (0, 15, 15, 63, 3 * 65536 + 49148),
        (1, 0, 0, 0, 16384),
        (1, 0, 0, 16, 65536 + 16384),
        (1, 0, 0, 31, 65536 + 25744),
        (2, 0, 0, 0, 4096),
        (3, 1, 1, 7, 3740),
    ] {
        let at = l.offset(mip, x, y, z);
        assert_eq!(at, Ok(address), "mip {mip} ({x},{y},{z})");
    }
}

/// Every block maps onto itself: for every swizzle except linear, every
/// element size, both console configurations and a sampled pipe-bank XOR,
/// a 2x2 (x2 for 3D) grid of whole blocks fills exactly those blocks'
/// bytes, one element per slot.
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn every_block_mapping_is_a_permutation() {
    for mode in [1u32, 2, 5, 6, 9, 10, 17, 18, 21, 22, 24, 25, 26, 27] {
        let swizzle = Swizzle(mode);
        let block_bytes = 1u64 << swizzle.block_log2().unwrap();
        for element_bytes in [1u32, 2, 4, 8, 16] {
            for pipe in [PipeConfig::SERIES_X, PipeConfig::SERIES_S] {
                let probe = Layout::new(&Desc {
                    dimension: Dimension::Tex2d,
                    width: 1,
                    height: 1,
                    depth: 1,
                    mips: 1,
                    element_bytes,
                    block: 1,
                    samples: 1,
                    swizzle,
                    pipe,
                    pipe_bank_xor: 0,
                })
                .unwrap();
                let [bw, bh, _] = probe.block;
                let mut banks = vec![0];
                if swizzle.is_xor() {
                    banks.push(256);
                    banks.push((block_bytes - 256) as u32);
                }
                for bank in banks {
                    let flat = Layout::new(&Desc {
                        dimension: Dimension::Tex2d,
                        width: 2 * bw,
                        height: 2 * bh,
                        depth: 1,
                        mips: 1,
                        element_bytes,
                        block: 1,
                        samples: 1,
                        swizzle,
                        pipe,
                        pipe_bank_xor: bank,
                    })
                    .unwrap();
                    assert_block_grid(&flat, 1, mode, element_bytes, bank);
                    if matches!(mode, 5 | 9 | 17 | 21 | 24 | 25 | 26 | 27) {
                        let volume_probe = Layout::new(&Desc {
                            dimension: Dimension::Tex3d,
                            width: 1,
                            height: 1,
                            depth: 1,
                            mips: 1,
                            element_bytes,
                            block: 1,
                            samples: 1,
                            swizzle,
                            pipe,
                            pipe_bank_xor: bank,
                        })
                        .unwrap();
                        let [wbw, wbh, wbd] = volume_probe.block;
                        let volume = Layout::new(&Desc {
                            dimension: Dimension::Tex3d,
                            width: 2 * wbw,
                            height: 2 * wbh,
                            depth: 2 * wbd,
                            mips: 1,
                            element_bytes,
                            block: 1,
                            samples: 1,
                            swizzle,
                            pipe,
                            pipe_bank_xor: bank,
                        })
                        .unwrap();
                        assert_block_grid(&volume, 2 * wbd, mode, element_bytes, bank);
                    }
                }
            }
        }
    }
}

fn assert_block_grid(layout: &Layout, depth: u32, mode: u32, element_bytes: u32, bank: u32) {
    let m = layout.mips[0];
    let element = u64::from(element_bytes);
    let count = m.width as usize * m.height as usize * depth as usize;
    // The grid is whole blocks from the slice base, so every element slot is
    // below `count`.
    let mut seen = vec![0u64; count.div_ceil(64)];
    for z in 0..depth {
        for y in 0..m.height {
            for x in 0..m.width {
                let at = layout.offset(0, x, y, z).unwrap();
                assert_eq!(
                    at % element,
                    0,
                    "mode {mode} {element_bytes} bank {bank:#x}"
                );
                let slot = (at / element) as usize;
                assert!(
                    slot < count,
                    "mode {mode} {element_bytes} bank {bank:#x}: slot {slot} of {count}"
                );
                let word = &mut seen[slot / 64];
                let bit = 1u64 << (slot % 64);
                assert_eq!(
                    *word & bit,
                    0,
                    "mode {mode} {element_bytes} bank {bank:#x}: ({x}, {y}, {z}) twice"
                );
                *word |= bit;
            }
        }
    }
    // `count` distinct slots out of `count` cover every one of them.
    assert!(
        seen.iter()
            .map(|word| word.count_ones() as usize)
            .sum::<usize>()
            == count,
        "mode {mode} {element_bytes} bank {bank:#x}: not every element slot is used"
    );
}

/// The address bits whose pattern mask names the first z-coordinate bit
/// above a block `1 << block_log2` deep, straight from the generated table.
fn above_z_basis(key: PatternKey, block_log2: u32) -> u32 {
    let bits = generated_pattern(key).unwrap();
    let mut term = 0;
    for (address_bit, &mask) in bits.iter().enumerate() {
        if (mask >> (32 + block_log2)) & 1 != 0 {
            term |= 1 << address_bit;
        }
    }
    term
}

fn xor_key(mode: u32, thick: bool, element_log2: u8) -> PatternKey {
    PatternKey {
        mode,
        thick,
        element_log2,
        pipes_log2: PipeConfig::SERIES_X.pipes_log2,
        packers_log2: PipeConfig::SERIES_X.packers_log2,
    }
}

/// Below-block z is 0 for every thin row, so a 2D array slice or a thin 3D
/// depth slice reaches the above-block z table through the block
/// coordinate; a thick layout does it per depth slab. Dropping that term
/// gives the first slice's addresses to every later one.
#[test]
fn array_slices_and_volume_depth_reach_the_above_z_term() {
    // 2D array of SW_64KB_R_X, 1-byte elements.
    let array = Layout::new(&Desc {
        dimension: Dimension::Tex2d,
        width: 256,
        height: 256,
        depth: 2,
        mips: 1,
        element_bytes: 1,
        block: 1,
        samples: 1,
        swizzle: Swizzle::SW_64KB_R_X,
        pipe: PipeConfig::SERIES_X,
        pipe_bank_xor: 0,
    })
    .unwrap();
    let expected = above_z_basis(xor_key(27, false, 0), 0);
    assert_eq!(expected, 0x800, "SW_64KB_R_X above-block z bit 0");
    assert_eq!(
        array.offset(0, 0, 0, 1).unwrap() - array.slice_size,
        u64::from(expected),
        "2D array slice 1"
    );

    // Thin 3D SW_64KB_Z_X, 1-byte elements.
    let volume = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        width: 256,
        height: 256,
        depth: 2,
        mips: 1,
        element_bytes: 1,
        block: 1,
        samples: 1,
        swizzle: Swizzle::SW_64KB_Z_X,
        pipe: PipeConfig::SERIES_X,
        pipe_bank_xor: 0,
    })
    .unwrap();
    let expected = above_z_basis(xor_key(24, false, 0), 0);
    assert_eq!(expected, 0x400, "SW_64KB_Z_X above-block z bit 0");
    assert_eq!(
        volume.offset(0, 0, 0, 1).unwrap() - volume.slice_size,
        u64::from(expected),
        "thin 3D depth slice 1"
    );

    // Thick SW_4KB_S_X, 1-byte elements: a 16-slice block, so depth 16 is
    // the second slab's first slice.
    let thick = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        width: 16,
        height: 16,
        depth: 32,
        mips: 1,
        element_bytes: 1,
        block: 1,
        samples: 1,
        swizzle: Swizzle::SW_4KB_S_X,
        pipe: PipeConfig::SERIES_X,
        pipe_bank_xor: 0,
    })
    .unwrap();
    assert_eq!(thick.block, [16, 16, 16]);
    let expected = above_z_basis(xor_key(21, true, 0), 4);
    assert_eq!(expected, 0x800, "SW_4KB_S_X above-block z bit 0");
    assert_eq!(
        thick.offset(0, 0, 0, 16).unwrap() - thick.slice_size,
        u64::from(expected),
        "thick second slab's first slice"
    );
}

/// A subresource range must follow the same above-block z term as
/// `offset`, at both ends: a 2D XOR array, a thin 3D XOR volume and a thick
/// XOR volume with more than one depth slab.
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn xor_slice_ranges_are_tight() {
    let array = Layout::new(&Desc {
        dimension: Dimension::Tex2d,
        width: 300,
        height: 200,
        depth: 4,
        mips: 1,
        element_bytes: 1,
        block: 1,
        samples: 1,
        swizzle: Swizzle::SW_64KB_R_X,
        pipe: PipeConfig::SERIES_X,
        pipe_bank_xor: 0,
    })
    .unwrap();
    assert_ranges_are_tight(&array);

    let volume = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        width: 300,
        height: 200,
        depth: 4,
        mips: 1,
        element_bytes: 1,
        block: 1,
        samples: 1,
        swizzle: Swizzle::SW_64KB_Z_X,
        pipe: PipeConfig::SERIES_X,
        pipe_bank_xor: 0,
    })
    .unwrap();
    assert_ranges_are_tight(&volume);

    let thick = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        width: 64,
        height: 32,
        depth: 32,
        mips: 1,
        element_bytes: 1,
        block: 1,
        samples: 1,
        swizzle: Swizzle::SW_4KB_S_X,
        pipe: PipeConfig::SERIES_X,
        pipe_bank_xor: 0,
    })
    .unwrap();
    assert_ranges_are_tight(&thick);
}

/// The pipe-bank XOR stays inside its block: for `SW_64KB_R_X` under Series
/// X, no valid value moves an address across a 64 KiB block boundary.
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn pipe_bank_xor_stays_inside_the_block() {
    let mut plain = desc(300, 200, 4, 4, Swizzle::SW_64KB_R_X);
    plain.pipe = PipeConfig::SERIES_X;
    let base = Layout::new(&plain).unwrap();
    let mut coords = Vec::new();
    for (mip, m) in base.mips.iter().enumerate() {
        for (x, y) in [
            (0, 0),
            (m.width - 1, m.height - 1),
            (m.width / 2, m.height / 3),
            (1, 1),
        ] {
            coords.push((mip as u32, x, y));
        }
    }
    for bank in (0..65536u32).step_by(256) {
        let layout = Layout::new(&Desc {
            pipe_bank_xor: bank,
            ..plain
        })
        .unwrap();
        for &(mip, x, y) in &coords {
            assert_eq!(
                layout.offset(mip, x, y, 0).unwrap() / 65536,
                base.offset(mip, x, y, 0).unwrap() / 65536,
                "bank {bank:#x} at mip {mip} ({x}, {y})"
            );
        }
    }
}

/// DexNom's `render_xor_pattern` basis vectors, copied verbatim: for
/// `SW_64KB_R_X`, the in-block offset toggled by each coordinate bit, from
/// coordinate 0, at mip 0 of a single-mip 2D texture. Vector `i` is the
/// in-block part of `offset(0, 1 << i, 0, 0) - block_base`.
#[test]
fn dexnom_render_xor_vectors_match() {
    const SERIES_X: XorVectors = (
        PipeConfig::SERIES_X,
        &[
            (
                2,
                &[2, 4, 8, 0x80, 0x200, 0x800, 0x1400, 0x8100, 0x1000],
                &[
                    0x10, 0x20, 0x40, 0x2000, 0x300, 0x400, 0x4800, 0x8100, 0x1000,
                ],
            ),
            (
                4,
                &[4, 8, 0x40, 0x2000, 0x200, 0x800, 0x1400, 0x8100, 0x1000],
                &[
                    0x10, 0x20, 0x80, 0x4000, 0x300, 0x400, 0x8800, 0x100, 0x1000,
                ],
            ),
            (
                8,
                &[8, 0x20, 0x40, 0x4000, 0x200, 0x800, 0x1400, 0x8100, 0x1000],
                &[
                    0x10, 0x80, 0x2000, 0x8000, 0x300, 0x400, 0x800, 0x100, 0x1000,
                ],
            ),
        ],
    );
    const SERIES_S: XorVectors = (
        PipeConfig::SERIES_S,
        &[
            (
                2,
                &[2, 4, 8, 0x80, 0x200, 0x1400, 0x2100, 0x8000, 0x4000],
                &[
                    0x10, 0x20, 0x40, 0x800, 0x300, 0x400, 0x4100, 0x8000, 0x2000,
                ],
            ),
            (
                4,
                &[4, 8, 0x40, 0x800, 0x200, 0x2400, 0x4100, 0x8000],
                &[
                    0x10, 0x20, 0x80, 0x1000, 0x300, 0x400, 0x8100, 0x4000, 0x2000,
                ],
            ),
            (
                8,
                &[8, 0x20, 0x40, 0x1000, 0x200, 0x4400, 0x8100, 0x2000],
                &[0x10, 0x80, 0x800, 0x2000, 0x300, 0x400, 0x8100, 0x4000],
            ),
        ],
    );
    for (pipe, vectors) in [SERIES_X, SERIES_S] {
        for &(element_bytes, xs, ys) in vectors {
            let l = Layout::new(&Desc {
                pipe,
                ..desc(1024, 1024, 1, element_bytes, Swizzle::SW_64KB_R_X)
            })
            .unwrap();
            let [bw, bh, _] = l.block;
            let blocks_per_row = u64::from(l.mips[0].pitch / bw);
            for (i, &expected) in xs.iter().enumerate() {
                let x = 1u32 << i;
                let block_base = u64::from(x / bw) * l.alignment;
                assert_eq!(
                    l.offset(0, x, 0, 0).unwrap() - block_base,
                    u64::from(expected),
                    "x bit {i}, {element_bytes} bytes, {pipe:?}"
                );
            }
            for (i, &expected) in ys.iter().enumerate() {
                let y = 1u32 << i;
                let block_base = u64::from(y / bh) * blocks_per_row * l.alignment;
                assert_eq!(
                    l.offset(0, 0, y, 0).unwrap() - block_base,
                    u64::from(expected),
                    "y bit {i}, {element_bytes} bytes, {pipe:?}"
                );
            }
        }
    }
}

/// One thick XOR golden: the swizzle mode, the pipe configuration and the
/// `offset` of each of [`THICK_XOR_COORDS`], in that order.
type ThickXorCase = (Swizzle, PipeConfig, [u64; 6]);

/// `(mip, x, y, z)` of the golden addresses, in column order.
const THICK_XOR_COORDS: [(u32, u32, u32, u32); 6] = [
    (0, 33, 17, 37),
    (0, 99, 59, 39),
    (1, 5, 3, 19),
    (2, 20, 10, 9),
    (3, 2, 1, 4),
    (5, 0, 0, 0),
];

/// The golden addresses of [`THICK_XOR_COORDS`], in that order, for a
/// 100x60x40 six-mip volume of 4-byte elements with pipe-bank XOR `0x300`.
const THICK_XOR_CASES: [ThickXorCase; 6] = [
    (
        Swizzle::SW_64KB_S_X,
        PipeConfig::SERIES_X,
        [0x1d511c, 0x235cfc, 0xe09bc, 0x1b130, 0x8f48, 0x1300],
    ),
    (
        Swizzle::SW_64KB_D_X,
        PipeConfig::SERIES_X,
        [0x1d182c, 0x2310fc, 0xe23ec, 0x16960, 0x1118, 0x8300],
    ),
    (
        Swizzle::SW_64KB_S_T,
        PipeConfig::SERIES_X,
        [0x1d571c, 0x235ffc, 0xe01bc, 0x1b130, 0x8f48, 0x1300],
    ),
    (
        Swizzle::SW_64KB_S_X,
        PipeConfig::SERIES_S,
        [0x1d451c, 0x2349fc, 0xe00bc, 0x1ae30, 0x8648, 0x1700],
    ),
    (
        Swizzle::SW_64KB_D_X,
        PipeConfig::SERIES_S,
        [0x1d0c2c, 0x2319fc, 0xe23ec, 0x17160, 0x918, 0x8300],
    ),
    (
        Swizzle::SW_64KB_S_T,
        PipeConfig::SERIES_S,
        [0x1d451c, 0x2349fc, 0xe01bc, 0x1ae30, 0x8648, 0x1700],
    ),
];

/// Thick XOR volume addresses from a Python port of addrlib's
/// `ComputeSurfaceInfoMacroTiled` and `ComputeSurfaceAddrFromCoordMacroTiled`,
/// run on the pinned `mesa-25.2.0` headers during the Opus review of
/// 27/11/2026. The port is independent of emax's code but is not addrlib
/// itself, and the pipe configurations are unverified until A5.
#[test]
fn thick_xor_volumes_match_addrlib_algorithm() {
    for &(swizzle, pipe, expected) in &THICK_XOR_CASES {
        let layout = Layout::new(&Desc {
            dimension: Dimension::Tex3d,
            width: 100,
            height: 60,
            depth: 40,
            mips: 6,
            element_bytes: 4,
            block: 1,
            samples: 1,
            swizzle,
            pipe,
            pipe_bank_xor: 0x300,
        })
        .unwrap();
        assert!(layout.thick, "{swizzle:?} {pipe:?}");
        assert_eq!(layout.first_tail_mip, 3, "{swizzle:?} {pipe:?}");
        assert_eq!(layout.slice_size, 786432, "{swizzle:?} {pipe:?}");
        for (&(mip, x, y, z), &expected) in THICK_XOR_COORDS.iter().zip(&expected) {
            assert_eq!(
                layout.offset(mip, x, y, z),
                Ok(expected),
                "{swizzle:?} {pipe:?} at mip {mip} ({x}, {y}, {z})"
            );
        }
    }
}

/// `subresource_range` holds every element of the subresource, and starts
/// and ends at element addresses: for Belobug's addrlib cases and an XOR
/// mode across mips.
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn subresource_range_bounds_every_element() {
    for case in &ADDRLIB_CASES {
        assert_ranges_are_tight(&addrlib_layout(case));
    }
    assert_ranges_are_tight(
        &Layout::new(&Desc {
            width: 513,
            height: 357,
            mips: 5,
            element_bytes: 4,
            swizzle: Swizzle::SW_64KB_R_X,
            pipe: PipeConfig::SERIES_X,
            pipe_bank_xor: 0x300,
            ..desc(513, 357, 5, 4, Swizzle::SW_64KB_R_X)
        })
        .unwrap(),
    );
}

fn assert_ranges_are_tight(layout: &Layout) {
    let element = u64::from(layout.desc.element_bytes);
    let three_d = layout.desc.dimension == Dimension::Tex3d;
    for mip in 0..layout.mips.len() as u32 {
        let m = layout.mips[mip as usize];
        let slices = if three_d { 1 } else { layout.slices };
        for slice in 0..slices {
            let range = layout.subresource_range(mip, slice).unwrap();
            let mut lowest = u64::MAX;
            let mut highest = 0u64;
            let depth = if three_d { m.depth } else { 1 };
            for depth_slice in 0..depth {
                let z = if three_d { depth_slice } else { slice };
                for y in 0..m.height {
                    for x in 0..m.width {
                        let at = layout.offset(mip, x, y, z).unwrap();
                        assert!(
                            range.contains(&at),
                            "mip {mip} slice {slice} element ({x}, {y}, {z}) at {at:#x} outside {range:#x?}"
                        );
                        lowest = lowest.min(at);
                        highest = highest.max(at);
                    }
                }
            }
            assert_eq!(
                (range.start, range.end),
                (lowest, highest + element),
                "mip {mip} slice {slice}"
            );
        }
    }
}

/// `Layout` is shared across threads: the copies take `&self`.
#[test]
fn layouts_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Layout>();
}

/// A coordinate past a mip is `OutsideMip`; a mip or slice the layout does
/// not have is `NoSuchSubresource`. For a 2D array, `z` past the slice count
/// is a subresource, not a coordinate.
#[test]
fn coordinates_outside_a_mip_are_refused() {
    let l = Layout::new(&desc(64, 64, 1, 4, Swizzle::SW_64KB_S)).unwrap();
    assert_eq!(
        l.offset(0, 64, 0, 0),
        Err(TextureError::OutsideMip {
            mip: 0,
            x: 64,
            y: 0,
            z: 0
        })
    );
    assert_eq!(
        l.offset(0, 0, 0, 1),
        Err(TextureError::NoSuchSubresource { mip: 0, slice: 1 })
    );
    assert_eq!(
        l.offset(1, 0, 0, 0),
        Err(TextureError::NoSuchSubresource { mip: 1, slice: 0 })
    );
    assert_eq!(
        l.subresource_range(1, 0),
        Err(TextureError::NoSuchSubresource { mip: 1, slice: 0 })
    );
    let volume = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        depth: 4,
        ..desc(4, 4, 1, 4, Swizzle::SW_4KB_S)
    })
    .unwrap();
    assert_eq!(
        volume.offset(0, 0, 0, 4),
        Err(TextureError::NoSuchSubresource { mip: 0, slice: 4 })
    );
    assert_eq!(
        volume.subresource_range(0, 1),
        Err(TextureError::NoSuchSubresource { mip: 0, slice: 1 })
    );
}

/// A multisampled tiled layout is sized but not addressed.
#[test]
fn msaa_layouts_size_but_do_not_address() {
    let l = Layout::new(&Desc {
        samples: 4,
        swizzle: Swizzle::SW_64KB_Z_X,
        ..desc(256, 128, 1, 4, Swizzle::SW_64KB_Z_X)
    })
    .unwrap();
    assert!(!l.addressable());
    assert_eq!(
        l.offset(0, 0, 0, 0),
        Err(TextureError::Unsupported {
            reason: Unsupported::Msaa
        })
    );
    assert_eq!(
        l.subresource_range(0, 0),
        Err(TextureError::Unsupported {
            reason: Unsupported::Msaa
        })
    );
}

/// Every shared table is bounded by one block: at most 256 entries, as are
/// the blocks themselves (claim 2).
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn address_tables_are_bounded() {
    for mode in [1u32, 2, 5, 6, 9, 10, 17, 18, 21, 22, 24, 25, 26, 27] {
        for thick in [false, true] {
            for element_log2 in 0..=4u8 {
                for &(pipes_log2, packers_log2) in CONFIGS {
                    let dimension = if thick {
                        Dimension::Tex3d
                    } else {
                        Dimension::Tex2d
                    };
                    let layout = Layout::new(&Desc {
                        dimension,
                        width: 1,
                        height: 1,
                        depth: 1,
                        mips: 1,
                        element_bytes: 1 << element_log2,
                        block: 1,
                        samples: 1,
                        swizzle: Swizzle(mode),
                        pipe: PipeConfig {
                            pipes_log2,
                            packers_log2,
                        },
                        pipe_bank_xor: 0,
                    });
                    match layout {
                        Ok(l) => {
                            for axis in 0..3 {
                                assert!(
                                    l.tables.in_block[axis].len() <= 256,
                                    "mode {mode} {element_log2} ({pipes_log2}, {packers_log2}) axis {axis}"
                                );
                                assert!(
                                    l.tables.above[axis].len() <= 256,
                                    "mode {mode} {element_log2} ({pipes_log2}, {packers_log2}) axis {axis}"
                                );
                            }
                        }
                        Err(TextureError::ModeNotForDimension { .. }) => {}
                        Err(error) => panic!(
                            "mode {mode} thick {thick} element {element_log2} config ({pipes_log2}, {packers_log2}): {error}"
                        ),
                    }
                }
            }
        }
    }
}

mod properties {
    use proptest::prelude::*;

    use super::*;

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
    fn small_desc() -> impl Strategy<Value = Desc> {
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

    fn config() -> ProptestConfig {
        ProptestConfig {
            cases: 96,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
        fn subresource_ranges_are_exactly_the_element_span(desc in small_desc()) {
            let layout = Layout::new(&desc);
            prop_assume!(layout.is_ok());
            if let Ok(layout) = layout {
                assert_ranges_are_tight(&layout);
            }
        }
    }
}
