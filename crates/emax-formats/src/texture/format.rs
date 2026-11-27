// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-formats/src/texture.rs @ 4c60466140f4, with changes and tests from github.com/Belobug/VIctory-Belobug-AMD @ 4eb6cfdf9e61 (379f4e733d, f4a7ae21ad, 8f08131364). Changes: typed errors, and the pipe configuration and pipe-bank XOR passed through to every plane's layout.

//! The DXGI format table, and a texture as the console allocates it: its
//! data planes (depth, then stencil) placed one after the other.

// addrlib's layout code (reached through `Layout`) carries this notice:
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

use crate::error::TextureError;
use crate::texture::layout::{Desc, Dimension, Layout, PipeConfig, Swizzle};

/// What a DXGI format stores per element: bytes, texels per element side
/// (4 for block compression), and whether its stencil is a second plane
/// (the GPU keeps depth and stencil apart).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub bytes: u32,
    pub block: u32,
    pub stencil: bool,
}

/// By DXGI format number. `None` for 96-bit, 1-bit, packed 4:2:2 and video
/// formats.
///
/// shortcut: those formats have no layout here; add them when a title uses
/// one.
pub fn format(dxgi: u32) -> Option<Format> {
    let (bytes, block, stencil) = match dxgi {
        1..=4 => (16, 1, false),
        9..=18 => (8, 1, false),
        19..=22 | 44..=47 => (4, 1, true),
        23..=43 | 67 | 87..=93 | 116 | 117 => (4, 1, false),
        48..=59 | 85 | 86 | 115 => (2, 1, false),
        118..=120 => (2, 1, true),
        60..=65 => (1, 1, false),
        70..=72 | 79..=81 => (8, 4, false),
        73..=78 | 82..=84 | 94..=99 => (16, 4, false),
        _ => return None,
    };
    Some(Format {
        bytes,
        block,
        stencil,
    })
}

/// A texture as the console allocates it: a D3D12-style description with
/// a swizzle mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureDesc {
    pub dimension: Dimension,
    /// In texels.
    pub width: u32,
    pub height: u32,
    /// Depth of a 3D texture, else the array size.
    pub depth_or_array: u32,
    /// 0: the full chain.
    pub mips: u32,
    /// DXGI format number.
    pub format: u32,
    pub samples: u32,
    pub swizzle: Swizzle,
    /// The GPU's pipe and packer counts; read only by XOR modes.
    pub pipe: PipeConfig,
    /// XORed into the in-block offset; 0 outside XOR modes.
    pub pipe_bank_xor: u32,
}

/// One data plane of a texture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plane {
    /// From the start of the texture.
    pub offset: u64,
    pub stencil: bool,
    pub layout: Layout,
}

/// Every data plane of a texture (depth, then stencil), placed one after
/// the other.
///
/// shortcut: no compression metadata planes (HTILE, CMASK, FMASK, DCC);
/// the console adds them to render targets and depth buffers unless the
/// description denies them, so those are smaller here than on the console.
/// The host GPU renders them, so nothing reads that memory; add the planes
/// if a title sizes a pool from console sizes and runs out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Texture {
    pub planes: Vec<Plane>,
    pub size: u64,
    pub alignment: u64,
}

impl Texture {
    pub fn new(desc: &TextureDesc) -> Result<Texture, TextureError> {
        let f = format(desc.format).ok_or(TextureError::UnknownFormat { dxgi: desc.format })?;
        let depth3d = if desc.dimension == Dimension::Tex3d {
            desc.depth_or_array
        } else {
            1
        };
        let mips = match desc.mips {
            0 => {
                32 - desc
                    .width
                    .max(desc.height)
                    .max(depth3d)
                    .max(1)
                    .leading_zeros()
            }
            n => n,
        };
        let plane = |bytes| Desc {
            dimension: desc.dimension,
            width: desc.width,
            height: desc.height,
            depth: desc.depth_or_array,
            mips,
            element_bytes: bytes,
            block: f.block,
            samples: desc.samples.max(1),
            swizzle: desc.swizzle,
            pipe: desc.pipe,
            pipe_bank_xor: desc.pipe_bank_xor,
        };
        let mut planes = Vec::with_capacity(if f.stencil { 2 } else { 1 });
        let color = Layout::new(&plane(f.bytes))?;
        let mut size = color.size;
        planes.push(Plane {
            offset: 0,
            stencil: false,
            layout: color,
        });
        if f.stencil {
            let layout = Layout::new(&plane(1))?;
            // Sizes are bounded by the extent checks, so this aligns without
            // overflowing.
            let offset = size.next_multiple_of(layout.alignment);
            size = offset
                .checked_add(layout.size)
                .ok_or(TextureError::PitchOverflow)?;
            planes.push(Plane {
                offset,
                stencil: true,
                layout,
            });
        }
        let alignment = planes.iter().map(|p| p.layout.alignment).fold(1, u64::max);
        Ok(Texture {
            planes,
            size,
            alignment,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texture::layout::{Dimension, PipeConfig, Swizzle};

    #[test]
    fn depth_stencil_is_two_planes() {
        let t = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width: 1920,
            height: 1080,
            depth_or_array: 1,
            mips: 1,
            format: 20,
            samples: 1,
            swizzle: Swizzle::SW_64KB_Z_X,
            pipe: PipeConfig::SERIES_X,
            pipe_bank_xor: 0,
        })
        .unwrap();
        assert_eq!(t.planes.len(), 2);
        // 4-byte depth in 128x128 blocks, 1-byte stencil in 256x256 blocks.
        assert_eq!(t.planes[0].layout.size, 1920 * 1152 * 4);
        assert_eq!(t.planes[1].offset, t.planes[0].layout.size);
        assert_eq!(t.planes[1].layout.size, 2048 * 1280);
    }

    /// One DXGI code from each arm of the table gives its element, and every
    /// other code up to 255 is refused.
    #[test]
    fn formats_cover_their_arms() {
        for (dxgi, bytes, block, stencil) in [
            (1, 16, 1, false),
            (9, 8, 1, false),
            (19, 4, 1, true),
            (23, 4, 1, false),
            (48, 2, 1, false),
            (118, 2, 1, true),
            (60, 1, 1, false),
            (70, 8, 4, false),
            (73, 16, 4, false),
        ] {
            assert_eq!(
                format(dxgi),
                Some(Format {
                    bytes,
                    block,
                    stencil
                }),
                "DXGI format {dxgi}"
            );
        }
        for dxgi in 0..=255u32 {
            let listed = matches!(
                dxgi,
                1..=4
                    | 9..=18
                    | 19..=22
                    | 23..=43
                    | 44..=47
                    | 48..=59
                    | 60..=65
                    | 67
                    | 70..=72
                    | 73..=78
                    | 79..=81
                    | 82..=84
                    | 85
                    | 86
                    | 87..=93
                    | 94..=99
                    | 115
                    | 116
                    | 117
                    | 118..=120
            );
            assert_eq!(format(dxgi).is_some(), listed, "DXGI format {dxgi}");
        }
    }
}
