// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-formats/src/texture.rs @ 4c60466140f4, with changes and tests from github.com/Belobug/VIctory-Belobug-AMD @ 4eb6cfdf9e61 (379f4e733d, f4a7ae21ad, 8f08131364). Changes: the copies take `LinearRows` and typed errors, and the run tests extend to every mode and both console pipe configurations.
//
// addrlib carries this notice:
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

use super::copy::LinearRows;
use super::layout::{Desc, Dimension, Layout, PipeConfig, Swizzle};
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

/// An XOR mode's descriptor with a pipe-bank XOR valid for 4 KiB and 64 KiB
/// blocks.
fn xor_desc(w: u32, h: u32, mips: u32, bpe: u32, swizzle: Swizzle) -> Desc {
    Desc {
        pipe_bank_xor: 0x300,
        ..desc(w, h, mips, bpe, swizzle)
    }
}

/// Every element of every mip and slice lands on its own address, inside the
/// texture, and retiling then detiling gives the rows back. VIctory's cases,
/// plus one of each XOR family with a nonzero pipe-bank XOR.
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn addresses_are_a_bijection_and_copies_round_trip() {
    let cases = [
        desc(64, 64, 7, 16, Swizzle::SW_64KB_D),
        desc(100, 60, 7, 4, Swizzle::SW_64KB_D),
        desc(250, 175, 8, 8, Swizzle::SW_4KB_S),
        desc(33, 17, 6, 1, Swizzle::SW_4KB_D),
        desc(40, 9, 3, 2, Swizzle::SW_64KB_S),
        desc(30, 20, 5, 4, Swizzle::LINEAR),
        desc(83, 31, 6, 1, Swizzle::SW_256B_S),
        Desc {
            block: 4,
            ..desc(109, 71, 6, 16, Swizzle::SW_256B_D)
        },
        Desc {
            depth: 3,
            ..desc(70, 70, 4, 16, Swizzle::SW_4KB_S)
        },
        Desc {
            dimension: Dimension::Tex3d,
            depth: 16,
            ..desc(64, 32, 7, 4, Swizzle::SW_4KB_S)
        },
        xor_desc(250, 175, 8, 8, Swizzle::SW_64KB_R_X),
        xor_desc(100, 60, 7, 4, Swizzle::SW_4KB_S_X),
        xor_desc(64, 64, 7, 16, Swizzle::SW_64KB_D_T),
        xor_desc(33, 17, 6, 1, Swizzle::SW_64KB_Z_X),
        // Thin 3D XOR modes: every depth slice holds its own chain.
        Desc {
            dimension: Dimension::Tex3d,
            depth: 4,
            pipe_bank_xor: 0x300,
            ..desc(64, 64, 4, 4, Swizzle::SW_64KB_R_X)
        },
        Desc {
            dimension: Dimension::Tex3d,
            depth: 4,
            pipe_bank_xor: 0x300,
            ..desc(33, 17, 4, 1, Swizzle::SW_64KB_Z_X)
        },
    ];
    for d in cases {
        let l = Layout::new(&d).unwrap();
        let mut seen = vec![false; l.size as usize];
        let mut tiled = vec![0u8; l.size as usize];
        let n = d.element_bytes as usize;
        let slices = if d.dimension == Dimension::Tex3d {
            1
        } else {
            d.depth
        };
        for slice in 0..slices {
            for mip in 0..d.mips {
                let m = l.mips[mip as usize];
                let active = m.width as usize * n;
                let row = active + 13;
                let plane = row * m.height as usize + 11;
                let linear: Vec<u8> = (0..plane * m.depth as usize)
                    .map(|i| (i * 7 + mip as usize * 13 + slice as usize) as u8)
                    .collect();
                let rows = LinearRows {
                    row_pitch: row,
                    depth_pitch: plane,
                };
                l.retile(&mut tiled, mip, slice, &linear, rows).unwrap();
                let mut back = vec![0xcc; linear.len()];
                l.detile(&tiled, mip, slice, &mut back, rows).unwrap();
                for z in 0..m.depth {
                    let base = z as usize * plane;
                    for y in 0..m.height {
                        let start = base + y as usize * row;
                        assert_eq!(
                            back[start..start + active],
                            linear[start..start + active],
                            "{d:?} mip {mip} slice {slice} ({y},{z})"
                        );
                        assert!(
                            back[start + active..start + row].iter().all(|&b| b == 0xcc),
                            "{d:?} mip {mip} slice {slice} ({y},{z}) wrote padding"
                        );
                        for x in 0..m.width {
                            let at = l.offset(mip, x, y, slice + z).unwrap() as usize;
                            let source = start + x as usize * n;
                            assert_eq!(
                                tiled[at..at + n],
                                linear[source..source + n],
                                "{d:?} mip {mip} slice {slice} ({x},{y},{z})"
                            );
                            assert!(at + n <= seen.len(), "{d:?} mip {mip} outside");
                            assert_eq!(at % n, 0, "{d:?} mip {mip} unaligned");
                            assert!(!seen[at], "{d:?} mip {mip} ({x},{y},{z}) twice");
                            seen[at] = true;
                        }
                    }
                    assert!(
                        back[base + plane - 11..base + plane]
                            .iter()
                            .all(|&b| b == 0xcc),
                        "{d:?} mip {mip} slice {slice} wrote the last padding"
                    );
                }
            }
        }
    }
}

/// VIctory's odd-pitch copy test, extended to every non-linear 2D mode and
/// both console pipe configurations: every copied byte matches the address
/// the layout gives its element.
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn tiled_chunks_match_element_offsets_with_odd_row_pitches() {
    let mut cases = Vec::new();
    for mode in [1u32, 2, 5, 6, 9, 10] {
        cases.push((Swizzle(mode), PipeConfig::SERIES_X));
    }
    for mode in [17u32, 18, 21, 22, 24, 25, 26, 27] {
        cases.push((Swizzle(mode), PipeConfig::SERIES_X));
        cases.push((Swizzle(mode), PipeConfig::SERIES_S));
    }
    for (swizzle, pipe) in cases {
        for n in [1u32, 2, 4, 8, 16] {
            let l = Layout::new(&Desc {
                depth: 2,
                pipe,
                ..desc(73, 39, 7, n, swizzle)
            })
            .unwrap();
            let n = n as usize;
            let tiled: Vec<_> = (0..l.size)
                .map(|i| (i.wrapping_mul(0x9e37_79b9) >> 24) as u8)
                .collect();
            let mut retiled = vec![0xbb; tiled.len()];
            let mut expected_tiled = retiled.clone();
            for slice in 0..l.slices {
                for (mip, m) in l.mips.iter().enumerate() {
                    let mip = mip as u32;
                    let bytes = m.width as usize * n;
                    let pitch = bytes + 3;
                    let len = (m.height as usize - 1) * pitch + bytes;
                    let mut linear = vec![0xcc; len];
                    let mut expected = linear.clone();
                    for y in 0..m.height {
                        for x in 0..m.width {
                            let src = l.offset(mip, x, y, slice).unwrap() as usize;
                            let dst = y as usize * pitch + x as usize * n;
                            expected[dst..][..n].copy_from_slice(&tiled[src..][..n]);
                            expected_tiled[src..][..n].copy_from_slice(&tiled[src..][..n]);
                        }
                    }
                    let rows = LinearRows {
                        row_pitch: pitch,
                        depth_pitch: len,
                    };
                    l.detile(&tiled, mip, slice, &mut linear, rows).unwrap();
                    assert_eq!(
                        linear, expected,
                        "{swizzle:?} {pipe:?} {n} mip {mip} slice {slice}"
                    );
                    l.retile(&mut retiled, mip, slice, &expected, rows).unwrap();
                }
            }
            assert_eq!(retiled, expected_tiled, "{swizzle:?} {pipe:?} {n}");
        }
    }
}

/// Review Focus 2: every XOR mode round-trips under both console
/// configurations, with and without a pipe-bank XOR.
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn xor_modes_round_trip_with_both_configs() {
    for mode in [17u32, 18, 21, 22, 24, 25, 26, 27] {
        for pipe in [PipeConfig::SERIES_X, PipeConfig::SERIES_S] {
            for bank in [0u32, 0x300] {
                let l = Layout::new(&Desc {
                    pipe,
                    pipe_bank_xor: bank,
                    ..desc(250, 175, 8, 4, Swizzle(mode))
                })
                .unwrap();
                let mut tiled = vec![0u8; l.size as usize];
                for mip in 0..8u32 {
                    let m = l.mips[mip as usize];
                    let row = m.width as usize * 4;
                    let plane = row * m.height as usize;
                    let linear: Vec<u8> =
                        (0..plane).map(|i| (i * 31 + mip as usize) as u8).collect();
                    let rows = LinearRows {
                        row_pitch: row,
                        depth_pitch: plane,
                    };
                    l.retile(&mut tiled, mip, 0, &linear, rows).unwrap();
                    let mut back = vec![0xcc; linear.len()];
                    l.detile(&tiled, mip, 0, &mut back, rows).unwrap();
                    assert_eq!(
                        back, linear,
                        "mode {mode} {pipe:?} bank {bank:#x} mip {mip}"
                    );
                }
            }
        }
    }
}

/// Claim 4: retile writes only the subresource's element bytes. Every other
/// byte of the tiled buffer is still its fill.
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn retile_writes_only_element_bytes() {
    let cases = [
        desc(64, 64, 7, 16, Swizzle::SW_64KB_D),
        xor_desc(250, 175, 8, 4, Swizzle::SW_64KB_R_X),
        xor_desc(100, 60, 7, 8, Swizzle::SW_4KB_D_X),
        Desc {
            dimension: Dimension::Tex3d,
            depth: 16,
            pipe_bank_xor: 0x300,
            ..desc(64, 32, 4, 4, Swizzle::SW_4KB_S_X)
        },
        Desc {
            dimension: Dimension::Tex3d,
            depth: 8,
            ..desc(250, 175, 4, 1, Swizzle::SW_64KB_S_T)
        },
    ];
    for d in cases {
        let l = Layout::new(&d).unwrap();
        for mip in [0u32, d.mips - 1] {
            let slices = if d.dimension == Dimension::Tex3d {
                1
            } else {
                l.slices
            };
            for slice in 0..slices {
                let mut tiled = vec![0xa5u8; l.size as usize];
                let m = l.mips[mip as usize];
                let n = d.element_bytes as usize;
                let mut mask = vec![false; tiled.len()];
                for z in 0..m.depth {
                    for y in 0..m.height {
                        for x in 0..m.width {
                            let at = l.offset(mip, x, y, slice + z).unwrap() as usize;
                            for byte in 0..n {
                                mask[at + byte] = true;
                            }
                        }
                    }
                }
                let row = m.width as usize * n;
                let plane = row * m.height as usize;
                let linear: Vec<u8> = (0..plane * m.depth as usize)
                    .map(|i| (i * 5 + 1) as u8)
                    .collect();
                l.retile(
                    &mut tiled,
                    mip,
                    slice,
                    &linear,
                    LinearRows {
                        row_pitch: row,
                        depth_pitch: plane,
                    },
                )
                .unwrap();
                for (byte, &element) in mask.iter().enumerate() {
                    if !element {
                        assert_eq!(
                            tiled[byte], 0xa5,
                            "{d:?} mip {mip} slice {slice} byte {byte}"
                        );
                    }
                }
                for z in 0..m.depth {
                    for y in 0..m.height {
                        for x in 0..m.width {
                            let at = l.offset(mip, x, y, slice + z).unwrap() as usize;
                            let source = z as usize * plane + y as usize * row + x as usize * n;
                            assert_eq!(
                                tiled[at..at + n],
                                linear[source..source + n],
                                "{d:?} mip {mip} slice {slice} ({x},{y},{z})"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Claim 3 / Review Focus 1: a tiled buffer that ends at the subresource's own
/// range is enough, even for a small mip in a 64 KiB block-Compressed tail.
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn a_buffer_ending_at_the_subresource_is_enough() {
    let l = Layout::new(&Desc {
        block: 4,
        ..desc(2048, 2048, 12, 16, Swizzle::SW_64KB_S)
    })
    .unwrap();
    let whole = vec![0x5au8; l.size as usize];
    for mip in [1u32, 6, 11] {
        let m = l.mips[mip as usize];
        let row = m.width as usize * 16;
        let plane = row * m.height as usize;
        let rows = LinearRows {
            row_pitch: row,
            depth_pitch: plane,
        };
        let mut entire = vec![0u8; plane];
        l.detile(&whole, mip, 0, &mut entire, rows).unwrap();
        let range = l.subresource_range(mip, 0).unwrap();
        let mut from_exact = vec![0u8; plane];
        l.detile(&whole[..range.end as usize], mip, 0, &mut from_exact, rows)
            .unwrap();
        assert_eq!(from_exact, entire, "mip {mip}");
        assert_eq!(
            l.detile(
                &whole[..range.end as usize - 1],
                mip,
                0,
                &mut from_exact,
                rows
            ),
            Err(TextureError::TiledTooSmall {
                need: range.end,
                got: range.end as usize - 1
            }),
            "mip {mip}"
        );
    }
}

/// Belobug's volume-pitch layout: 4 by 2 elements of 4 bytes, two depth
/// slices, one mip.
fn volume_pitch_layout(swizzle: Swizzle) -> Layout {
    Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        depth: 2,
        ..desc(4, 2, 1, 4, swizzle)
    })
    .unwrap()
}

/// Review Focus 4: pitches that overflow the arithmetic or make rows or depth
/// slices overlap are refused before a byte moves, and exact or padded
/// pitches are accepted.
#[test]
fn pitches_that_overflow_or_overlap_are_refused() {
    // VIctory's overflowing row pitch.
    let wide = Layout::new(&desc(4, 2, 1, 4, Swizzle::LINEAR)).unwrap();
    let mut tiled = vec![0u8; wide.size as usize];
    let mut linear = [0u8; 32];
    let huge_row = LinearRows {
        row_pitch: usize::MAX,
        depth_pitch: 0,
    };
    assert_eq!(
        wide.detile(&tiled, 0, 0, &mut linear, huge_row),
        Err(TextureError::PitchOverflow)
    );
    assert_eq!(
        wide.retile(&mut tiled, 0, 0, &linear, huge_row),
        Err(TextureError::PitchOverflow)
    );

    // A row pitch smaller than one row is refused before a byte moves.
    let mut untouched = [0xccu8; 32];
    let narrow = LinearRows {
        row_pitch: 12,
        depth_pitch: 0,
    };
    assert_eq!(
        wide.detile(&tiled, 0, 0, &mut untouched, narrow),
        Err(TextureError::RowPitchTooSmall { need: 16, got: 12 })
    );
    assert!(untouched.iter().all(|&b| b == 0xcc));
    assert_eq!(
        wide.retile(&mut tiled, 0, 0, &untouched, narrow),
        Err(TextureError::RowPitchTooSmall { need: 16, got: 12 })
    );

    // A linear buffer one byte short of the rows is refused, not overrun.
    let mut short = [0u8; 31];
    assert_eq!(
        wide.detile(
            &tiled,
            0,
            0,
            &mut short,
            LinearRows {
                row_pitch: 16,
                depth_pitch: 0
            }
        ),
        Err(TextureError::LinearTooSmall { need: 32, got: 31 })
    );
    assert_eq!(
        wide.retile(
            &mut tiled,
            0,
            0,
            &short,
            LinearRows {
                row_pitch: 16,
                depth_pitch: 0
            }
        ),
        Err(TextureError::LinearTooSmall { need: 32, got: 31 })
    );

    // VIctory's overflowing depth pitch.
    let volume = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        depth: 3,
        ..desc(4, 2, 1, 4, Swizzle::LINEAR)
    })
    .unwrap();
    let volume_tiled = vec![0u8; volume.size as usize];
    let mut volume_linear = [0u8; 96];
    assert_eq!(
        volume.detile(
            &volume_tiled,
            0,
            0,
            &mut volume_linear,
            LinearRows {
                row_pitch: 16,
                depth_pitch: usize::MAX
            }
        ),
        Err(TextureError::PitchOverflow)
    );

    // A row pitch so large that a depth slice's bytes overflow, with more
    // than one depth slice: PitchOverflow, and neither buffer is touched.
    let mut big_row_tiled = vec![0x42u8; volume.size as usize];
    let mut big_row_linear = [0xccu8; 96];
    assert_eq!(
        volume.detile(
            &big_row_tiled,
            0,
            0,
            &mut big_row_linear,
            LinearRows {
                row_pitch: usize::MAX,
                depth_pitch: 0
            }
        ),
        Err(TextureError::PitchOverflow)
    );
    assert_eq!(big_row_linear, [0xccu8; 96]);
    assert_eq!(
        volume.retile(
            &mut big_row_tiled,
            0,
            0,
            &big_row_linear,
            LinearRows {
                row_pitch: usize::MAX,
                depth_pitch: 0
            }
        ),
        Err(TextureError::PitchOverflow)
    );
    assert!(big_row_tiled.iter().all(|&b| b == 0x42));

    // Belobug f4a7ae21ad: depth slices must not overlap.
    for swizzle in [Swizzle::LINEAR, Swizzle::SW_4KB_S] {
        let l = volume_pitch_layout(swizzle);
        for pitch in [0usize, 16, 35] {
            let tiled = vec![0x42u8; l.size as usize];
            let mut linear = [0xccu8; 72];
            assert_eq!(
                l.detile(
                    &tiled,
                    0,
                    0,
                    &mut linear,
                    LinearRows {
                        row_pitch: 20,
                        depth_pitch: pitch
                    }
                ),
                Err(TextureError::DepthPitchTooSmall {
                    need: 36,
                    got: pitch
                }),
                "{swizzle:?}, detile pitch {pitch}"
            );
            assert_eq!(linear, [0xccu8; 72], "{swizzle:?}, pitch {pitch}");

            let mut tiled = vec![0xccu8; l.size as usize];
            let linear = [0x42u8; 72];
            assert_eq!(
                l.retile(
                    &mut tiled,
                    0,
                    0,
                    &linear,
                    LinearRows {
                        row_pitch: 20,
                        depth_pitch: pitch
                    }
                ),
                Err(TextureError::DepthPitchTooSmall {
                    need: 36,
                    got: pitch
                }),
                "{swizzle:?}, retile pitch {pitch}"
            );
            assert!(
                tiled.iter().all(|&b| b == 0xcc),
                "{swizzle:?}, pitch {pitch} wrote a byte"
            );
        }

        // An exact depth pitch and padded ones both succeed.
        for pitch in [36usize, 40, 64] {
            let len = pitch + 36;
            let linear: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let mut tiled = vec![0u8; l.size as usize];
            let rows = LinearRows {
                row_pitch: 20,
                depth_pitch: pitch,
            };
            l.retile(&mut tiled, 0, 0, &linear, rows).unwrap();
            let mut back = vec![0xccu8; len];
            l.detile(&tiled, 0, 0, &mut back, rows).unwrap();
            for z in 0..2usize {
                for y in 0..2usize {
                    let start = z * pitch + y * 20;
                    assert_eq!(
                        back[start..start + 16],
                        linear[start..start + 16],
                        "{swizzle:?}, pitch {pitch} ({y},{z})"
                    );
                }
            }
        }
    }
}

/// Review Focus 5: a 3D texture has one subresource per mip; a 2D array's
/// slice count is `slices`; the mip must exist. All four methods refuse.
#[test]
fn missing_subresources_are_refused_everywhere() {
    let volume = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        depth: 4,
        ..desc(64, 64, 4, 4, Swizzle::SW_4KB_S)
    })
    .unwrap();
    let mut tiled = vec![0u8; volume.size as usize];
    let mut linear = vec![0u8; 256];
    let rows = LinearRows {
        row_pitch: 64,
        depth_pitch: 256,
    };
    let missing_slice = TextureError::NoSuchSubresource { mip: 0, slice: 1 };
    assert_eq!(volume.subresource_range(0, 1), Err(missing_slice));
    assert_eq!(
        volume.detile(&tiled, 0, 1, &mut linear, rows),
        Err(missing_slice)
    );
    assert_eq!(
        volume.retile(&mut tiled, 0, 1, &linear, rows),
        Err(missing_slice)
    );
    // A depth coordinate outside the mip is the same missing subresource.
    assert_eq!(
        volume.offset(0, 0, 0, 4),
        Err(TextureError::NoSuchSubresource { mip: 0, slice: 4 })
    );
    let flat = Layout::new(&Desc {
        dimension: Dimension::Tex3d,
        ..desc(4, 4, 1, 4, Swizzle::SW_4KB_S)
    })
    .unwrap();
    assert_eq!(
        flat.offset(0, 0, 0, 1),
        Err(TextureError::NoSuchSubresource { mip: 0, slice: 1 })
    );

    let array = Layout::new(&Desc {
        depth: 3,
        ..desc(64, 64, 4, 4, Swizzle::SW_4KB_S)
    })
    .unwrap();
    let mut array_tiled = vec![0u8; array.size as usize];
    let mut array_linear = vec![0u8; 256];
    let missing_array_slice = TextureError::NoSuchSubresource { mip: 0, slice: 3 };
    assert_eq!(
        array.offset(0, 0, 0, 3),
        Err(TextureError::NoSuchSubresource { mip: 0, slice: 3 })
    );
    assert_eq!(array.subresource_range(0, 3), Err(missing_array_slice));
    assert_eq!(
        array.detile(&array_tiled, 0, 3, &mut array_linear, rows),
        Err(missing_array_slice)
    );
    assert_eq!(
        array.retile(&mut array_tiled, 0, 3, &array_linear, rows),
        Err(missing_array_slice)
    );

    let missing_mip = TextureError::NoSuchSubresource { mip: 4, slice: 0 };
    for layout in [&volume, &array] {
        assert_eq!(layout.offset(4, 0, 0, 0), Err(missing_mip));
        assert_eq!(layout.subresource_range(4, 0), Err(missing_mip));
        assert_eq!(
            layout.detile(&array_tiled, 4, 0, &mut array_linear, rows),
            Err(missing_mip)
        );
        assert_eq!(
            layout.retile(&mut array_tiled, 4, 0, &array_linear, rows),
            Err(missing_mip)
        );
    }
}

/// Claim 5: a copy's only run table is at most one entry per column of the
/// mip, for every mode, element size, configuration and dimension.
#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn run_tables_are_bounded() {
    let mut checked = 0usize;
    for mode in [1u32, 2, 5, 6, 9, 10, 17, 18, 21, 22, 24, 25, 26, 27] {
        let swizzle = Swizzle(mode);
        for element_bytes in [1u32, 2, 4, 8, 16] {
            for pipe in [PipeConfig::SERIES_X, PipeConfig::SERIES_S] {
                for (dimension, depth) in [(Dimension::Tex2d, 2u32), (Dimension::Tex3d, 16u32)] {
                    let bank = if swizzle.is_xor() { 0x300 } else { 0 };
                    let layout = Layout::new(&Desc {
                        dimension,
                        pipe,
                        pipe_bank_xor: bank,
                        depth,
                        ..desc(250, 175, 8, element_bytes, swizzle)
                    });
                    let layout = match layout {
                        Ok(layout) => layout,
                        Err(TextureError::ModeNotForDimension { .. }) => continue,
                        Err(error) => {
                            panic!("mode {mode} {element_bytes} {pipe:?} {dimension:?}: {error}")
                        }
                    };
                    for mip in 0..layout.mips.len() as u32 {
                        let runs = layout.runs_for(mip).unwrap();
                        let m = layout.mips[mip as usize];
                        assert!(
                            runs.len() <= m.width as usize,
                            "mode {mode} {element_bytes} {pipe:?} {dimension:?} mip {mip}: \
                             {} runs for {} columns",
                            runs.len(),
                            m.width
                        );
                        let covered: usize = runs.iter().map(|run| run.2).sum();
                        assert_eq!(
                            covered,
                            m.width as usize * element_bytes as usize,
                            "mode {mode} {element_bytes} {pipe:?} {dimension:?} mip {mip}"
                        );
                    }
                    checked += 1;
                }
            }
        }
    }
    assert!(checked > 0);

    // Linear layouts never need a run table, and multisampled ones refuse.
    let linear_layout = Layout::new(&desc(4, 2, 1, 4, Swizzle::LINEAR)).unwrap();
    assert_eq!(linear_layout.runs_for(0), Ok(Vec::new()));
    let msaa = Layout::new(&Desc {
        samples: 4,
        swizzle: Swizzle::SW_64KB_Z_X,
        ..desc(256, 128, 1, 4, Swizzle::SW_64KB_Z_X)
    })
    .unwrap();
    assert_eq!(
        msaa.runs_for(0),
        Err(TextureError::Unsupported {
            reason: Unsupported::Msaa
        })
    );
}

mod properties {
    use proptest::prelude::*;

    use super::*;
    use crate::texture::strategies::small_desc;

    fn config() -> ProptestConfig {
        ProptestConfig {
            cases: 96,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    /// A byte that differs between nearby offsets, so a copy from the wrong place shows.
    fn marker(at: usize) -> u8 {
        (at.wrapping_mul(0x9E37_79B1) >> 7) as u8 ^ (at as u8)
    }

    /// Every subresource of `layout`, as `(mip, slice)`.
    fn subresources(layout: &Layout) -> Vec<(u32, u32)> {
        let slices = if layout.desc.dimension == Dimension::Tex3d {
            1
        } else {
            layout.slices
        };
        (0..layout.mips.len() as u32)
            .flat_map(|mip| (0..slices).map(move |slice| (mip, slice)))
            .collect()
    }

    /// Linear rows for one mip with `pad` spare bytes after each row.
    fn rows_for(layout: &Layout, mip: u32, pad: usize) -> (LinearRows, usize) {
        let m = layout.mips[mip as usize];
        let row_pitch = m.width as usize * layout.desc.element_bytes as usize + pad;
        let depth_pitch = row_pitch * m.height as usize;
        let rows = LinearRows {
            row_pitch,
            depth_pitch,
        };
        (rows, depth_pitch * m.depth as usize)
    }

    /// The z coordinates of `slice`'s elements as `Layout::offset` takes them.
    fn depths(layout: &Layout, mip: u32, slice: u32) -> Vec<(u32, usize)> {
        if layout.desc.dimension == Dimension::Tex3d {
            (0..layout.mips[mip as usize].depth)
                .map(|z| (z, z as usize))
                .collect()
        } else {
            vec![(slice, 0)]
        }
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
        fn detile_reads_every_element_from_its_offset(desc in small_desc(), pad in 0usize..40) {
            let layout = Layout::new(&desc);
            prop_assume!(layout.is_ok());
            let Ok(layout) = layout else { return Ok(()) };
            let element = layout.desc.element_bytes as usize;
            let tiled: Vec<u8> = (0..layout.size as usize).map(marker).collect();
            for (mip, slice) in subresources(&layout) {
                let (rows, linear_len) = rows_for(&layout, mip, pad);
                let mut linear = vec![0u8; linear_len];
                prop_assert_eq!(layout.detile(&tiled, mip, slice, &mut linear, rows), Ok(()));
                let m = layout.mips[mip as usize];
                for (z, depth) in depths(&layout, mip, slice) {
                    for y in 0..m.height {
                        for x in 0..m.width {
                            let at = layout.offset(mip, x, y, z).unwrap_or(u64::MAX) as usize;
                            let to = depth * rows.depth_pitch
                                + y as usize * rows.row_pitch
                                + x as usize * element;
                            prop_assert_eq!(
                                &linear[to..to + element],
                                &tiled[at..at + element],
                                "mip {} slice {} element ({}, {}, {})", mip, slice, x, y, z
                            );
                        }
                    }
                }
            }
        }

        #[test]
        #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
        fn retile_writes_every_element_to_its_offset(desc in small_desc(), pad in 0usize..40) {
            let layout = Layout::new(&desc);
            prop_assume!(layout.is_ok());
            let Ok(layout) = layout else { return Ok(()) };
            let element = layout.desc.element_bytes as usize;
            for (mip, slice) in subresources(&layout) {
                let (rows, linear_len) = rows_for(&layout, mip, pad);
                let linear: Vec<u8> = (0..linear_len).map(marker).collect();
                let mut tiled = vec![0u8; layout.size as usize];
                prop_assert_eq!(layout.retile(&mut tiled, mip, slice, &linear, rows), Ok(()));
                let m = layout.mips[mip as usize];
                for (z, depth) in depths(&layout, mip, slice) {
                    for y in 0..m.height {
                        for x in 0..m.width {
                            let at = layout.offset(mip, x, y, z).unwrap_or(u64::MAX) as usize;
                            let from = depth * rows.depth_pitch
                                + y as usize * rows.row_pitch
                                + x as usize * element;
                            prop_assert_eq!(
                                &tiled[at..at + element],
                                &linear[from..from + element],
                                "mip {} slice {} element ({}, {}, {})", mip, slice, x, y, z
                            );
                        }
                    }
                }
            }
        }
    }
}
