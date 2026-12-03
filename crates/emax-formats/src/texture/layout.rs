// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-formats/src/texture.rs @ 4c60466140f4, with changes and tests from github.com/Belobug/VIctory-Belobug-AMD @ 4eb6cfdf9e61 (379f4e733d, f4a7ae21ad, 8f08131364). Changes: typed errors, checked size arithmetic, and the pipe configuration and pipe-bank XOR inputs; addressing and copies move to later modules.

//! Texture layouts of the console GPU (RDNA2, GFX10.3): a texture's size and
//! alignment, where each mip and array slice starts, and the mip tail.
//!
//! Units: an element is a texel, or a 4x4 block of a block-compressed
//! format. Mips of one array slice (or one depth slab of a thick 3D texture)
//! are stored together, smallest first: the mip tail (the small mips sharing
//! one block) at offset 0, mip 0 last.
//!
//! The algorithm follows AMD's address library (addrlib), as shipped in Mesa
//! under `src/amd/addrlib`: block dimensions, mip placement and mip tails
//! from `gfx10addrlib.cpp` and `addrlib2.cpp`
//! (`ComputeSurfaceInfoMacroTiled`, `ComputeThinBlockDimension`,
//! `GetMipTailDim`, `GetMaxNumMipsInTail`, `HwlComputeSurfaceInfoLinear`).
//! addrlib carries this notice:
//!
//! Copyright (C) 2007-2026 Advanced Micro Devices, Inc. All rights reserved.
//! SPDX-License-Identifier: MIT
//!
//! Permission is hereby granted, free of charge, to any person obtaining a
//! copy of this software and associated documentation files (the
//! "Software"), to deal in the Software without restriction, including
//! without limitation the rights to use, copy, modify, merge, publish,
//! distribute, sublicense, and/or sell copies of the Software, and to permit
//! persons to whom the Software is furnished to do so, subject to the
//! following conditions: the above copyright notice and this permission
//! notice shall be included in all copies or substantial portions of the
//! Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
//! EXPRESS OR IMPLIED.

use crate::error::TextureError;
use crate::texture::address::{self, AddressTables};
use crate::texture::patterns::CONFIGS;

/// A swizzle mode, by its hardware number (addrlib's `ADDR_SW_*` order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Swizzle(pub u32);

impl Swizzle {
    pub const LINEAR: Swizzle = Swizzle(0);
    pub const SW_256B_S: Swizzle = Swizzle(1);
    pub const SW_256B_D: Swizzle = Swizzle(2);
    pub const SW_4KB_S: Swizzle = Swizzle(5);
    pub const SW_4KB_D: Swizzle = Swizzle(6);
    pub const SW_64KB_S: Swizzle = Swizzle(9);
    pub const SW_64KB_D: Swizzle = Swizzle(10);
    pub const SW_64KB_S_T: Swizzle = Swizzle(17);
    pub const SW_64KB_D_T: Swizzle = Swizzle(18);
    pub const SW_4KB_S_X: Swizzle = Swizzle(21);
    pub const SW_4KB_D_X: Swizzle = Swizzle(22);
    /// Named for addrlib's numbering; this crate does not lay the mode out.
    pub const SW_4KB_R_X: Swizzle = Swizzle(23);
    pub const SW_64KB_Z_X: Swizzle = Swizzle(24);
    pub const SW_64KB_S_X: Swizzle = Swizzle(25);
    pub const SW_64KB_D_X: Swizzle = Swizzle(26);
    pub const SW_64KB_R_X: Swizzle = Swizzle(27);

    /// log2 of the block size in bytes (0 for linear); `None` for modes this
    /// crate does not lay out, including ones GFX10 does not have.
    pub fn block_log2(self) -> Option<u32> {
        Some(match self.0 {
            0 => 0,
            1 | 2 => 8,
            5 | 6 | 21 | 22 => 12,
            9 | 10 | 17 | 18 | 24..=27 => 16,
            _ => return None,
        })
    }

    fn standard(self) -> bool {
        matches!(self.0, 1 | 5 | 9 | 17 | 21 | 25)
    }

    fn display(self) -> bool {
        matches!(self.0, 2 | 6 | 10 | 18 | 22 | 26)
    }

    fn z_order(self) -> bool {
        self.0 == 24
    }

    /// Pipe and bank XOR modes (`_T`, `_X`): their addresses depend on the
    /// GPU's pipe configuration.
    pub fn is_xor(self) -> bool {
        matches!(self.0, 17 | 18 | 21..=27)
    }
}

/// The dimension of a texture's coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dimension {
    Tex1d,
    Tex2d,
    Tex3d,
}

/// The GPU's pipe and packer counts, by log2, as the XOR modes' swizzle rows
/// need them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipeConfig {
    pub pipes_log2: u8,
    pub packers_log2: u8,
}

impl PipeConfig {
    /// 32 pipes and 8 packers, reported by XCL, unverified in emax until A5.
    pub const SERIES_X: PipeConfig = PipeConfig {
        pipes_log2: 5,
        packers_log2: 3,
    };

    /// 8 pipes and 4 packers, reported by XCL, unverified in emax until A5.
    pub const SERIES_S: PipeConfig = PipeConfig {
        pipes_log2: 3,
        packers_log2: 2,
    };
}

/// One plane of a texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Desc {
    pub dimension: Dimension,
    /// In texels.
    pub width: u32,
    pub height: u32,
    /// Depth of a 3D texture, else the array size.
    pub depth: u32,
    pub mips: u32,
    /// 1, 2, 4, 8 or 16.
    pub element_bytes: u32,
    /// Texels per element side: 1, or 4 for block compression.
    pub block: u32,
    pub samples: u32,
    pub swizzle: Swizzle,
    /// The GPU's pipe and packer counts; read only by XOR modes.
    pub pipe: PipeConfig,
    /// XORed into the in-block offset: the descriptor's value, already
    /// shifted by 8, so a multiple of 256 below the block size. It is not
    /// masked to addrlib's `(pipeMask | bankMask) << 8`, because the
    /// hardware XORs whatever the descriptor carries. 0 outside XOR modes.
    pub pipe_bank_xor: u32,
}

/// Elements along one side of mip `mip`, as data and copies see it: texels
/// halve rounding down (to at least 1), then round up to whole elements.
fn dim(texels: u32, mip: u32, block: u32) -> u32 {
    (texels >> mip).max(1).div_ceil(block)
}

/// Elements along one side of mip `mip` for placement (padding, tail,
/// offsets): addrlib halves mip 0's elements rounding up, which can be one
/// more than [`dim`] for odd sizes.
fn padded_dim(texels: u32, mip: u32, block: u32) -> u32 {
    texels.max(1).div_ceil(block).div_ceil(1 << mip)
}

/// Where one mip lives inside a slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mip {
    /// Size in elements (depth 1 unless the texture is 3D).
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// Padded size in elements: whole blocks, or the tail's share of one.
    pub pitch: u32,
    pub rows: u32,
    /// In elements: the depth distance each layout path stores (nothing in
    /// this crate reads it). Linear stores a 3D texture's depth. A single-mip
    /// tiled 3D layout stores the depth rounded up to the block's depth. A
    /// thick mip outside the tail stores the mip's padded depth rounded up to
    /// the block's depth; a thick tail mip stores it rounded up to the tail
    /// micro-tile's depth. Every 1D and 2D layout, and a thin 3D layout with
    /// more than one mip, stores 1: a thin 3D `SW_64KB_Z_X` 64x64x32 texture
    /// gets 32 with `mips == 1`, but 1 with `mips == 2`.
    // TODO(A5): should become addrlib's `numSlices` for every 3D mip.
    pub depth_pitch: u32,
    /// Byte offset of its first block in the slice (0 in the tail).
    pub offset: u64,
    /// In the mip tail: its placement value (see [`Tail::offset`]) and the
    /// element position the mip starts at.
    pub tail: Option<Tail>,
}

/// A mip's placement inside the shared tail block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tail {
    /// addrlib's `mipTailOffset` placement value. It is the byte offset into
    /// the tail block only for thin layouts; for thick layouts the byte
    /// offset is this value times the tail's depth. Addressing does not read
    /// it: `x` and `y` place the mip.
    pub offset: u32,
    pub x: u32,
    pub y: u32,
}

/// A texture's size, alignment, slices and per-mip placement.
#[allow(clippy::manual_non_exhaustive)] // `tables` is private outside the crate
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub desc: Desc,
    /// Block dimensions in elements (linear: the pitch alignment, 1, 1).
    pub block: [u32; 3],
    /// 3D blocks span `block[2]` depth slices (GFX10 3D `S` and `D` modes).
    pub thick: bool,
    /// Array slices, depth slabs of `block[2]` slices (thick), or depth
    /// slices (thin and linear 3D).
    pub slices: u32,
    /// Bytes of one slice: its whole mip chain.
    pub slice_size: u64,
    pub size: u64,
    pub alignment: u64,
    /// The first mip in the tail; `mips.len()` without one.
    pub first_tail_mip: u32,
    pub mips: Vec<Mip>,
    /// The address tables of the swizzle mode, shared between layouts; the
    /// empty linear tables for linear and multisampled layouts.
    pub(crate) tables: &'static AddressTables,
}

const MAX_MIPS: u32 = 16;

/// The largest width, height and depth (or array size) accepted, in texels.
/// GFX10's image descriptors hold at most 16384 texels per side, so no
/// texture the GPU can use is refused. The bound also keeps every size
/// computed below within `u64` (and its `u32` steps), which unchecked
/// values from a title would otherwise overflow.
const MAX_EXTENT: u32 = 1 << 14;

/// 256-byte micro tile dimensions by log2 element size, 2D and 3D.
const BLOCK_256_2D: [[u32; 2]; 5] = [[16, 16], [16, 8], [8, 8], [8, 4], [4, 4]];
const BLOCK_256_3D: [[u32; 3]; 5] = [[8, 4, 8], [4, 4, 8], [4, 4, 4], [4, 2, 4], [2, 2, 4]];
const BLOCK_1K_3D: [[u32; 3]; 5] = [[16, 8, 8], [8, 8, 8], [8, 8, 4], [8, 4, 4], [4, 4, 4]];

impl Layout {
    /// Validate `desc` and lay it out, or say why it is not a texture.
    pub fn new(desc: &Desc) -> Result<Layout, TextureError> {
        let d = *desc;
        let block_log2 = d
            .swizzle
            .block_log2()
            .ok_or(TextureError::UnknownSwizzle { mode: d.swizzle.0 })?;
        if !(1..=MAX_EXTENT).contains(&d.width)
            || !(1..=MAX_EXTENT).contains(&d.height)
            || !(1..=MAX_EXTENT).contains(&d.depth)
        {
            return Err(TextureError::ExtentOutOfRange {
                width: d.width,
                height: d.height,
                depth: d.depth,
            });
        }
        if !(1..=MAX_MIPS).contains(&d.mips) {
            return Err(TextureError::BadMipCount { mips: d.mips });
        }
        if !d.element_bytes.is_power_of_two() || d.element_bytes > 16 || !matches!(d.block, 1 | 4) {
            return Err(TextureError::BadElement {
                element_bytes: d.element_bytes,
                block: d.block,
            });
        }
        let sampled = d.samples == 1
            || (d.dimension == Dimension::Tex2d && d.mips == 1 && d.swizzle != Swizzle::LINEAR);
        if !d.samples.is_power_of_two() || d.samples > 8 || !sampled {
            return Err(TextureError::BadSamples { samples: d.samples });
        }
        let mode_not_for_dimension = match d.dimension {
            Dimension::Tex1d => d.swizzle != Swizzle::LINEAR || d.height != 1,
            Dimension::Tex2d => false,
            Dimension::Tex3d => !matches!(d.swizzle.0, 0 | 5 | 9 | 17 | 21 | 24..=27),
        };
        if mode_not_for_dimension {
            return Err(TextureError::ModeNotForDimension {
                mode: d.swizzle.0,
                dimension: d.dimension,
            });
        }
        if d.swizzle.is_xor() {
            if !CONFIGS.contains(&(d.pipe.pipes_log2, d.pipe.packers_log2)) {
                return Err(TextureError::UnknownPipeConfig {
                    pipes_log2: d.pipe.pipes_log2,
                    packers_log2: d.pipe.packers_log2,
                });
            }
            // `pipe_bank_xor` bytes are XORed into the in-block offset, which
            // addrlib shifts by the 256-byte pipe interleave: a multiple of
            // 256 below the block.
            let bank = u64::from(d.pipe_bank_xor);
            if bank >= 1u64 << block_log2 || bank % 256 != 0 {
                return Err(TextureError::BadPipeBankXor {
                    value: d.pipe_bank_xor,
                });
            }
        } else if d.pipe_bank_xor != 0 {
            return Err(TextureError::BadPipeBankXor {
                value: d.pipe_bank_xor,
            });
        }
        if block_log2 == 0 {
            Self::linear(d)
        } else {
            Self::tiled(d, block_log2)
        }
    }

    /// `HwlComputeSurfaceInfoLinear`: rows aligned to 256 bytes, mips packed
    /// smallest first, a 3D texture's depth slices each hold the chain.
    fn linear(d: Desc) -> Result<Layout, TextureError> {
        let bpe = u64::from(d.element_bytes);
        let align = 256 / d.element_bytes;
        let three_d = d.dimension == Dimension::Tex3d;
        // `d.mips <= MAX_MIPS` by validation, so the allocation is bounded.
        let mut mips = Vec::with_capacity(d.mips as usize);
        let mut offset = 0u64;
        for i in (0..d.mips).rev() {
            // `i < mips <= 16`, width and height are at most 16384 and the
            // alignment at most 256, so these steps stay within `u32`.
            let h = padded_dim(d.height, i, d.block);
            let pitch = padded_dim(d.width, i, d.block).next_multiple_of(align);
            mips.push(Mip {
                width: dim(d.width, i, d.block),
                height: dim(d.height, i, d.block),
                depth: if three_d { dim(d.depth, i, 1) } else { 1 },
                pitch,
                rows: h,
                depth_pitch: if three_d { d.depth } else { 1 },
                offset,
                tail: None,
            });
            // A chain is at most 16 mips of 16384 x 16384 16-byte elements,
            // so it fits `u64` many times over; checked anyway.
            let mip_bytes = u64::from(pitch)
                .checked_mul(u64::from(h))
                .and_then(|bytes| bytes.checked_mul(bpe))
                .ok_or(TextureError::PitchOverflow)?;
            offset = offset
                .checked_add(mip_bytes)
                .ok_or(TextureError::PitchOverflow)?;
        }
        mips.reverse();
        let size = offset
            .checked_mul(u64::from(d.depth))
            .ok_or(TextureError::PitchOverflow)?;
        Ok(Layout {
            desc: d,
            block: [align, 1, 1],
            thick: false,
            slices: d.depth,
            slice_size: offset,
            size,
            alignment: 256,
            first_tail_mip: d.mips,
            mips,
            tables: &address::LINEAR_TABLES,
        })
    }

    fn tiled(d: Desc, block_log2: u32) -> Result<Layout, TextureError> {
        let element_log2 = d.element_bytes.trailing_zeros();
        let bpe = u64::from(d.element_bytes);
        let block_bytes = 1u64 << block_log2;
        let three_d = d.dimension == Dimension::Tex3d;
        let thick = three_d && (d.swizzle.standard() || d.swizzle.display());
        let block = if thick {
            // ComputeThickBlockDimension. A thick mode has a 4 KiB or 64 KiB
            // block, so `block_log2 - 10` cannot underflow.
            let amp = (block_log2 - 10) / 3;
            let rest = (block_log2 - 10) % 3;
            // `element_log2 <= 4` by validation, so the row exists.
            let b = BLOCK_1K_3D[element_log2 as usize];
            [
                b[0] << amp,
                b[1] << (amp + rest / 2),
                b[2] << (amp + u32::from(rest != 0)),
            ]
        } else {
            // ComputeThinBlockDimension. `element_log2 <= 4`,
            // `samples_log2 <= 3` and `block_log2 >= 8`, so the shift below
            // is at least 1 and both shifted widths stay within `u32`.
            let samples_log2 = d.samples.trailing_zeros();
            let elements_log2 = block_log2 - element_log2 - samples_log2;
            let wide = samples_log2 & 1 == 0 || block_log2 & 1 != 0;
            let w = (elements_log2 + u32::from(wide)) / 2;
            [1 << w, 1 << (elements_log2 - w), 1]
        };
        // The padded depth stays within `u32`: 16384 plus at most 31.
        let slices = d.depth.next_multiple_of(block[2]);
        // Mip depths placed by a thick layout (thin ones store depth as
        // slices).
        let mip_depth = |i: u32| if thick { padded_dim(d.depth, i, 1) } else { 1 };
        let depth_of = |i: u32| if three_d { dim(d.depth, i, 1) } else { 1 };
        let width = |i| dim(d.width, i, d.block);
        let height = |i| dim(d.height, i, d.block);
        let padded = |i| {
            (
                padded_dim(d.width, i, d.block),
                padded_dim(d.height, i, d.block),
            )
        };
        // `d.mips <= MAX_MIPS` by validation, so the allocation is bounded.
        let mut mips = Vec::with_capacity(d.mips as usize);
        let mut first_tail_mip = d.mips;
        let mut slice_size = 0u64;
        if d.mips == 1 {
            let mip_width = width(0);
            let mip_height = height(0);
            let pitch = mip_width.next_multiple_of(block[0]);
            let rows = mip_height.next_multiple_of(block[1]);
            // At most 16384 x 16384 16-byte elements with 8 samples, checked.
            slice_size = u64::from(pitch)
                .checked_mul(u64::from(rows))
                .and_then(|bytes| bytes.checked_mul(bpe))
                .and_then(|bytes| bytes.checked_mul(u64::from(d.samples)))
                .ok_or(TextureError::PitchOverflow)?;
            mips.push(Mip {
                width: mip_width,
                height: mip_height,
                depth: depth_of(0),
                pitch,
                rows,
                depth_pitch: if three_d { slices } else { 1 },
                offset: 0,
                tail: None,
            });
        } else {
            // GetMipTailDim: the largest mip the tail takes.
            let mut tail_max = block;
            if thick {
                match block_log2 % 3 {
                    0 => tail_max[1] >>= 1,
                    1 => tail_max[0] >>= 1,
                    _ => tail_max[2] >>= 1,
                }
            } else {
                tail_max[0] >>= 1;
            }
            // GetMaxNumMipsInTail; 256-byte blocks have no tail
            // (`ComputeSurfaceInfoMicroTiled`).
            let effective = if thick {
                block_log2 - (block_log2 - 8) / 3
            } else {
                block_log2
            };
            let max_in_tail = match effective {
                8 => 0,
                9..=11 => 1 + (1 << (effective - 9)),
                _ => effective - 4,
            };
            // dsMipmapHtileFix: 8- and 16-bit depth enter the tail as 32-bit.
            let mut fixed = tail_max;
            if d.swizzle.z_order() && element_log2 <= 1 {
                // `element_log2 <= 1`, so this indexes the first two rows.
                let b = BLOCK_256_2D[element_log2 as usize];
                fixed[0] /= b[0] / BLOCK_256_2D[2][0];
                fixed[1] /= b[1] / BLOCK_256_2D[2][1];
            }
            let mut sizes = Vec::with_capacity(d.mips as usize);
            for i in 0..d.mips {
                let (w, h) = padded(i);
                if w <= fixed[0] && h <= fixed[1] && d.mips - i <= max_in_tail {
                    first_tail_mip = i;
                    slice_size = slice_size
                        .checked_add(block_bytes / u64::from(block[2]))
                        .ok_or(TextureError::PitchOverflow)?;
                    break;
                }
                // Padded sides are at most 16384 + 255 (a block side is at
                // most 256), so the next multiple of a block side stays
                // within `u32`.
                let pitch = w.next_multiple_of(block[0]);
                let rows = h.next_multiple_of(block[1]);
                let depth = mip_depth(i).next_multiple_of(block[2]);
                let one = u64::from(pitch)
                    .checked_mul(u64::from(rows))
                    .and_then(|bytes| bytes.checked_mul(bpe))
                    .ok_or(TextureError::PitchOverflow)?;
                slice_size = slice_size
                    .checked_add(one)
                    .ok_or(TextureError::PitchOverflow)?;
                sizes.push(
                    one.checked_mul(u64::from(block[2]))
                        .ok_or(TextureError::PitchOverflow)?,
                );
                mips.push(Mip {
                    width: width(i),
                    height: height(i),
                    depth: depth_of(i),
                    pitch,
                    rows,
                    depth_pitch: if three_d { depth } else { 1 },
                    offset: 0,
                    tail: None,
                });
            }
            // Standard mips from the smallest up, after the tail block.
            // `sizes` and `mips` gained one entry per non-tail mip together,
            // so the reverse zip pairs each with its bytes.
            let mut offset = if first_tail_mip < d.mips {
                block_bytes
            } else {
                0
            };
            for (&size, mip) in sizes.iter().zip(mips.iter_mut()).rev() {
                mip.offset = offset;
                offset = offset
                    .checked_add(size)
                    .ok_or(TextureError::PitchOverflow)?;
            }
            let micro = if thick {
                // `element_log2 <= 4` by validation, so the row exists.
                let b = BLOCK_256_3D[element_log2 as usize];
                [b[0], b[1]]
            } else {
                BLOCK_256_2D[element_log2 as usize]
            };
            let (mut pitch, mut rows) = (tail_max[0], tail_max[1]);
            for i in first_tail_mip..d.mips {
                // The tail condition caps `d.mips - first_tail_mip` at
                // `max_in_tail`, so this subtraction cannot underflow.
                let m = max_in_tail - 1 - (i - first_tail_mip);
                let offset = if m > 6 { 16 << m } else { m << 8 };
                // Address bits 8.. of the offset, odd ones x, even ones y.
                let bits = |from: u32| (0..6).map(|b| ((offset >> (from + 2 * b)) & 1) << b).sum();
                let (mut x, mut y): (u32, u32) = (bits(9), bits(8));
                if block_log2 & 1 != 0 {
                    std::mem::swap(&mut x, &mut y);
                    if element_log2 & 1 != 0 {
                        y = (y << 1) | (x & 1);
                        x >>= 1;
                    }
                }
                // `x` and `y` are below 64 and a micro side is at most 256.
                mips.push(Mip {
                    width: width(i),
                    height: height(i),
                    depth: depth_of(i),
                    pitch,
                    rows,
                    depth_pitch: if thick {
                        // `element_log2 <= 4` by validation, so the row exists.
                        mip_depth(i).next_multiple_of(BLOCK_256_3D[element_log2 as usize][2])
                    } else {
                        1
                    },
                    offset: 0,
                    tail: Some(Tail {
                        offset,
                        x: x * micro[0],
                        y: y * micro[1],
                    }),
                });
                pitch = (pitch >> 1).max(micro[0]);
                rows = (rows >> 1).max(micro[1]);
            }
        }
        // Thick layouts store each depth slab's chain together.
        let slab = if thick { u64::from(block[2]) } else { 1 };
        let slice_size = slice_size
            .checked_mul(slab)
            .ok_or(TextureError::PitchOverflow)?;
        let slices = slices / block[2];
        let size = slice_size
            .checked_mul(u64::from(slices))
            .ok_or(TextureError::PitchOverflow)?;
        // Multisampled layouts are sized but never addressed, and their block
        // dimensions depend on the sample count: they must not seed a
        // single-sampled row's shared tables.
        let tables = if d.samples > 1 {
            &address::LINEAR_TABLES
        } else {
            address::tables_for(&d, thick, element_log2, block).ok_or(
                TextureError::UnknownPipeConfig {
                    pipes_log2: d.pipe.pipes_log2,
                    packers_log2: d.pipe.packers_log2,
                },
            )?
        };
        Ok(Layout {
            desc: d,
            block,
            thick,
            slices,
            slice_size,
            size,
            alignment: block_bytes,
            first_tail_mip,
            mips,
            tables,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Sizes past the hardware's 16384 texels per side are refused instead
    /// of overflowing the size arithmetic (found by random-input testing).
    #[test]
    fn extents_past_the_hardware_limit_are_refused() {
        for swizzle in [Swizzle::LINEAR, Swizzle::SW_64KB_D_X] {
            let largest = Layout::new(&desc(MAX_EXTENT, MAX_EXTENT, 15, 16, swizzle)).unwrap();
            assert!(largest.size >= u64::from(MAX_EXTENT) * u64::from(MAX_EXTENT) * 16);
            for (w, h) in [
                (MAX_EXTENT + 1, 1),
                (1, MAX_EXTENT + 1),
                (u32::MAX, u32::MAX),
            ] {
                assert_eq!(
                    Layout::new(&desc(w, h, 1, 16, swizzle)),
                    Err(TextureError::ExtentOutOfRange {
                        width: w,
                        height: h,
                        depth: 1
                    }),
                    "{w}x{h}"
                );
            }
            let mut deep = desc(1, 1, 1, 16, swizzle);
            deep.depth = u32::MAX;
            assert_eq!(
                Layout::new(&deep),
                Err(TextureError::ExtentOutOfRange {
                    width: 1,
                    height: 1,
                    depth: u32::MAX
                })
            );
        }
    }

    #[test]
    fn blocks_hold_their_size_in_elements() {
        for log2 in [8u32, 12, 16] {
            let swizzle = match log2 {
                8 => Swizzle::SW_256B_S,
                12 => Swizzle::SW_4KB_S,
                _ => Swizzle::SW_64KB_D,
            };
            for e in 0..5 {
                let l = Layout::new(&desc(1, 1, 1, 1 << e, swizzle)).unwrap();
                let [w, h, d] = l.block;
                assert_eq!(u64::from(w * h * d) << e, 1 << log2, "{log2} {e}");
            }
        }
        // 64 KiB, 16-byte elements: 64x64 (a 256x256 BC7 texture).
        let l = Layout::new(&desc(64, 64, 1, 16, Swizzle::SW_64KB_D)).unwrap();
        assert_eq!(l.block, [64, 64, 1]);
        assert_eq!((l.size, l.alignment), (65536, 65536));
    }

    /// A 256x256 BC7 chain in 64 KiB `D`: one tail block holding mips 1-8,
    /// then mip 0; mip 1 sits at x = 32 elements, 32 KiB into the tail.
    #[test]
    fn mip_tail_comes_first() {
        let l = Layout::new(&desc(64, 64, 9, 16, Swizzle::SW_64KB_D)).unwrap();
        assert_eq!(l.first_tail_mip, 1);
        assert_eq!(l.size, 2 * 65536);
        assert_eq!(l.mips[0].offset, 65536);
        assert_eq!(
            l.mips[1].tail,
            Some(Tail {
                offset: 32768,
                x: 32,
                y: 0
            })
        );
        // 4 KiB blocks hold fewer tail mips: 16x16 BC7 mips stay outside.
        let l = Layout::new(&desc(64, 64, 9, 16, Swizzle::SW_4KB_S)).unwrap();
        assert_eq!(l.first_tail_mip, 3);
        assert_eq!(l.mips[2].offset, 4096);
        assert_eq!(l.mips[1].offset, 8192);
        assert_eq!(l.mips[0].offset, 8192 + 16384);
    }

    /// `z_order` must be true for `SW_64KB_Z_X` alone: addrlib's
    /// `dsMipmapHtileFix` shrinks the mip-tail dimensions for 1- and 2-byte
    /// z-order elements, so the first tail mip and the slice size differ from
    /// the unfixed twodimensional tail. Expected values from AMD addrlib
    /// (MIT, `gfx10addrlib.cpp`, as shipped in Mesa):
    /// `ComputeSurfaceInfoMacroTiled`'s `dsMipmapHtileFix` block, with
    /// `Block256_2d = {16x16, 16x8, 8x8}`, and `GetMipTailDim` /
    /// `GetMaxNumMipsInTail` / `GetMipSize`.
    #[test]
    fn z_order_tail_fix_shrinks_one_and_two_byte_tail_dimensions() {
        // 1-byte: block [256, 256], tail max [128, 256] unfixed and
        // [128 / (16/8), 256 / (16/8)] = [64, 128] fixed. Mip 3 (128x128)
        // stays outside the fixed tail; mip 4 (64x64) is the first tail mip.
        let one_byte = Layout::new(&desc(1024, 1024, 8, 1, Swizzle::SW_64KB_Z_X)).unwrap();
        assert_eq!((one_byte.first_tail_mip, one_byte.size), (4, 1_507_328));
        // The fixed dimensions choose the first tail mip only; addrlib keeps
        // placing the tail with the unfixed `tailMaxDim`.
        assert_eq!((one_byte.mips[4].pitch, one_byte.mips[4].rows), (128, 256));

        // 2-byte: block [256, 128], tail max [128, 128] unfixed and
        // [64, 128 / (8/8)] = [64, 128] fixed. The same 128x128 mip 3 stays
        // outside, and the slice is the same growth plus one more padded mip.
        let two_byte = Layout::new(&desc(1024, 1024, 8, 2, Swizzle::SW_64KB_Z_X)).unwrap();
        assert_eq!((two_byte.first_tail_mip, two_byte.size), (4, 2_883_584));
        assert_eq!((two_byte.mips[4].pitch, two_byte.mips[4].rows), (128, 128));

        // A mip between the fixed and unfixed tail heights: the fixed height
        // is 128, so 32x256 (mip 1) stays outside and 16x128 (mip 2) enters.
        // A multiplication instead of the division would accept 32x256.
        let tall = Layout::new(&desc(64, 512, 5, 1, Swizzle::SW_64KB_Z_X)).unwrap();
        assert_eq!((tall.first_tail_mip, tall.size), (2, 262_144));
    }

    /// `ComputeThinBlockDimension` in addrlib (MIT): `Lib::ComputeThinBlockDimension`
    /// in Mesa's `src/amd/addrlib/src/core/addrlib2.cpp`, shared by GFX9 and
    /// later (older trees carry the same code in `gfx10addrlib.cpp`). It sets
    /// `log2NumEle = log2(block bytes) - log2(element bytes) - log2(samples)`,
    /// `widthPrecedent = (log2Samples & 1) == 0 || (log2Block & 1) != 0`, and
    /// `log2Width = (log2NumEle + widthPrecedent) / 2`. Multisampled layouts
    /// are sized but never addressed, so the block is the only observable part
    /// of the thin dimension rule. Only 4 KiB and 64 KiB blocks can be
    /// multisampled: `ValidateSwModeParams` requires the block to hold at
    /// least one 256-byte pipe interleave per sample, so a 256-byte block is
    /// single-sample.
    #[test]
    fn msaa_block_dimensions_match_addrlib() {
        // Literal block dimensions worked through by hand from the addrlib
        // formula above, not recomputed with the production expression, so a
        // transcription error shared by the code and the coverage loop below
        // still fails here.
        // 4 KiB block, 1-byte elements, 4x: 12 - 0 - 2 = 10 elements; log2
        // samples 2 is even, so widthPrecedent; (10 + 1) / 2 = 5 -> [32, 32].
        // 64 KiB block, 2-byte elements, 2x: 16 - 1 - 1 = 14 elements; log2
        // samples 1 is odd and log2 block 16 is even, so no precedent;
        // 14 / 2 = 7 -> [128, 128].
        // 4 KiB block, 16-byte elements, 2x: 12 - 4 - 1 = 7 elements; no
        // precedent; 7 / 2 = 3 -> [8, 16].
        // 64 KiB block, 4-byte elements, 8x: 16 - 2 - 3 = 11 elements; no
        // precedent; 11 / 2 = 5 -> [32, 64].
        for (swizzle, element_bytes, samples, expected) in [
            (Swizzle::SW_4KB_S, 1, 4, [32, 32, 1]),
            (Swizzle::SW_64KB_S_X, 2, 2, [128, 128, 1]),
            (Swizzle::SW_4KB_D, 16, 2, [8, 16, 1]),
            (Swizzle::SW_64KB_S, 4, 8, [32, 64, 1]),
        ] {
            let layout = Layout::new(&Desc {
                samples,
                swizzle,
                ..desc(64, 64, 1, element_bytes, swizzle)
            })
            .unwrap();
            assert_eq!(
                layout.block, expected,
                "{swizzle:?}, {element_bytes}-byte element, {samples} samples"
            );
        }

        for (block, swizzle) in [(12u32, Swizzle::SW_4KB_S), (16u32, Swizzle::SW_64KB_S_X)] {
            // Elements with an odd log2 make the half-width rounding visible:
            // with an even count of elements the `+ widthPrecedent` step never
            // changes integer division by two.
            for element_bytes in [1u32, 2, 4, 8, 16] {
                for samples in [2u32, 4, 8] {
                    let element_log2 = element_bytes.trailing_zeros();
                    let samples_log2 = samples.trailing_zeros();
                    let elements_log2 = block - element_log2 - samples_log2;
                    let wide = samples_log2 & 1 == 0 || block & 1 != 0;
                    let log2_width = (elements_log2 + u32::from(wide)) / 2;
                    let expected = [1 << log2_width, 1 << (elements_log2 - log2_width), 1];
                    let descriptor = Desc {
                        samples,
                        swizzle,
                        ..desc(64, 64, 1, element_bytes, swizzle)
                    };

                    let layout = Layout::new(&descriptor).unwrap();
                    assert_eq!(
                        layout.block, expected,
                        "{block:#x}-byte block, {element_bytes}-byte element, {samples} samples"
                    );
                }
            }
        }
    }

    /// `GetMipTailDim` for thick 3D layouts in addrlib (MIT,
    /// `gfx10addrlib.cpp` as shipped in Mesa) halves height when
    /// `log2(block) % 3 == 0`, width when it is 1, and depth otherwise. The
    /// 4 KiB and 64 KiB thick blocks exercise the first two arms; GFX10 has no
    /// thick block whose log2 leaves remainder 2, so the depth arm is
    /// unreachable.
    #[test]
    fn thick_volume_tail_dimensions_depend_on_block_size() {
        // 4 KiB block, log2 = 12, 4-byte element: block [8, 16, 8], tail max
        // [8, 8, 8] with the height halved. The 4x16 mip stays out (height
        // 16 > 8); the 2x8 mip enters. Without the halving the 4x16 mip would
        // enter first.
        let four_kib = Layout::new(&Desc {
            dimension: Dimension::Tex3d,
            depth: 8,
            ..desc(64, 256, 9, 4, Swizzle::SW_4KB_S)
        })
        .unwrap();
        assert_eq!((four_kib.first_tail_mip, four_kib.size), (5, 704_512));
        assert_eq!((four_kib.mips[5].pitch, four_kib.mips[5].rows), (8, 8));

        // 64 KiB block, log2 = 16: block [32, 32, 16], with GetMipTailDim
        // halving the width to the tail max [16, 32, 16]. The 16x16 mip is
        // the first that fits; without the halving the 32x32 mip would fit
        // first.
        let sixty_four_kib = Layout::new(&Desc {
            dimension: Dimension::Tex3d,
            depth: 16,
            ..desc(128, 128, 10, 4, Swizzle::SW_64KB_S)
        })
        .unwrap();
        assert_eq!(
            (sixty_four_kib.first_tail_mip, sixty_four_kib.size),
            (3, 1_441_792)
        );
        assert_eq!(
            (sixty_four_kib.mips[3].pitch, sixty_four_kib.mips[3].rows),
            (16, 32)
        );
    }

    /// The tail's per-mip pitch and height halve from the tail maximum toward
    /// the 256-byte micro tile, never below it: addrlib's
    /// `ComputeSurfaceInfoMacroTiled` tail loop (MIT, `gfx10addrlib.cpp` as
    /// shipped in Mesa) does `pitch = Max(pitch >> 1, Block256_2d[index].w)`
    /// and the same for the height.
    #[test]
    fn tail_mip_pitch_and_rows_halve_to_the_micro_tile() {
        let layout = Layout::new(&desc(64, 64, 9, 16, Swizzle::SW_64KB_D)).unwrap();

        // 64 KiB block [64, 64], thin tail max [32, 64], micro tile 4x4.
        for (mip, pitch, rows) in [(1, 32, 64), (2, 16, 32), (3, 8, 16), (5, 4, 4), (8, 4, 4)] {
            assert_eq!(
                (layout.mips[mip].pitch, layout.mips[mip].rows),
                (pitch, rows),
                "mip {mip}"
            );
        }
    }

    /// Belobug `379f4e733d`: a linear layout is one sample wide, while a
    /// tiled multisampled one is sized (addressed only by the GPU).
    #[test]
    fn linear_layouts_require_one_sample() {
        let linear = desc(256, 256, 1, 4, Swizzle::LINEAR);
        let single = Layout::new(&linear).unwrap();
        assert_eq!(single.size, 256 * 256 * 4);

        for samples in [2, 4, 8] {
            let multisampled = Desc { samples, ..linear };
            assert_eq!(
                Layout::new(&multisampled),
                Err(TextureError::BadSamples { samples })
            );

            let tiled = Layout::new(&Desc {
                swizzle: Swizzle::SW_64KB_R_X,
                ..multisampled
            })
            .unwrap();
            assert_eq!(tiled.size, single.size * u64::from(samples));
        }
    }

    /// Every malformed description gives its own error, never a panic.
    #[test]
    fn bad_descriptions_are_refused_with_their_reason() {
        assert_eq!(
            Layout::new(&desc(0, 4, 1, 4, Swizzle::SW_4KB_S)),
            Err(TextureError::ExtentOutOfRange {
                width: 0,
                height: 4,
                depth: 1
            })
        );
        assert_eq!(
            Layout::new(&desc(4, 4, 1, 12, Swizzle::SW_4KB_S)),
            Err(TextureError::BadElement {
                element_bytes: 12,
                block: 1
            })
        );
        for mode in [3, 23, 99] {
            assert_eq!(
                Layout::new(&desc(4, 4, 1, 4, Swizzle(mode))),
                Err(TextureError::UnknownSwizzle { mode })
            );
        }
        for mips in [0, 17] {
            assert_eq!(
                Layout::new(&desc(4, 4, mips, 4, Swizzle::SW_4KB_S)),
                Err(TextureError::BadMipCount { mips })
            );
        }
        assert_eq!(
            Layout::new(&Desc {
                dimension: Dimension::Tex3d,
                depth: 4,
                ..desc(4, 4, 1, 4, Swizzle::SW_64KB_D)
            }),
            Err(TextureError::ModeNotForDimension {
                mode: 10,
                dimension: Dimension::Tex3d
            })
        );
        assert_eq!(
            Layout::new(&Desc {
                pipe: PipeConfig {
                    pipes_log2: 7,
                    packers_log2: 7
                },
                ..desc(64, 64, 1, 4, Swizzle::SW_64KB_R_X)
            }),
            Err(TextureError::UnknownPipeConfig {
                pipes_log2: 7,
                packers_log2: 7
            })
        );
        for value in [0x1_0000, 0x80, u32::MAX] {
            assert_eq!(
                Layout::new(&Desc {
                    pipe_bank_xor: value,
                    ..desc(64, 64, 1, 4, Swizzle::SW_64KB_R_X)
                }),
                Err(TextureError::BadPipeBankXor { value })
            );
        }
        assert_eq!(
            Layout::new(&Desc {
                pipe_bank_xor: 256,
                ..desc(64, 64, 1, 4, Swizzle::SW_64KB_S)
            }),
            Err(TextureError::BadPipeBankXor { value: 256 })
        );
    }

    /// An XOR mode lays a texture out exactly like its plain twin: only the
    /// addresses inside each block differ.
    #[test]
    fn xor_layouts_size_like_their_twins() {
        let plain = Layout::new(&desc(250, 175, 8, 8, Swizzle::SW_64KB_S)).unwrap();
        let xor = Layout::new(&desc(250, 175, 8, 8, Swizzle::SW_64KB_S_X)).unwrap();
        assert_eq!(xor.size, plain.size);
        assert_eq!(xor.block, plain.block);
        assert_eq!(xor.mips, plain.mips);
    }

    /// Every swizzle mode, element size and dimension keeps a layout to at
    /// most 16 mips, so nothing sizes a layout by its input (claim 2).
    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn layout_tables_are_bounded() {
        const ALL_MODES: [Swizzle; 15] = [
            Swizzle::LINEAR,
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
        const THICK_MODES: [Swizzle; 9] = [
            Swizzle::LINEAR,
            Swizzle::SW_4KB_S,
            Swizzle::SW_64KB_S,
            Swizzle::SW_64KB_S_T,
            Swizzle::SW_4KB_S_X,
            Swizzle::SW_64KB_Z_X,
            Swizzle::SW_64KB_S_X,
            Swizzle::SW_64KB_D_X,
            Swizzle::SW_64KB_R_X,
        ];

        for swizzle in ALL_MODES {
            for element_bytes in [1, 2, 4, 8, 16] {
                let flat = Layout::new(&desc(
                    MAX_EXTENT,
                    MAX_EXTENT,
                    MAX_MIPS,
                    element_bytes,
                    swizzle,
                ))
                .unwrap();
                assert!(
                    flat.mips.len() <= MAX_MIPS as usize,
                    "{swizzle:?} {element_bytes}: {} mips",
                    flat.mips.len()
                );

                let volume = Layout::new(&Desc {
                    dimension: Dimension::Tex3d,
                    depth: MAX_EXTENT,
                    ..desc(MAX_EXTENT, MAX_EXTENT, MAX_MIPS, element_bytes, swizzle)
                });
                if THICK_MODES.contains(&swizzle) {
                    assert!(
                        volume.unwrap().mips.len() <= MAX_MIPS as usize,
                        "{swizzle:?} {element_bytes}: a volume has too many mips"
                    );
                } else {
                    assert_eq!(
                        volume,
                        Err(TextureError::ModeNotForDimension {
                            mode: swizzle.0,
                            dimension: Dimension::Tex3d
                        })
                    );
                }

                let line = Layout::new(&Desc {
                    dimension: Dimension::Tex1d,
                    height: 1,
                    ..desc(MAX_EXTENT, 1, MAX_MIPS, element_bytes, swizzle)
                });
                if swizzle == Swizzle::LINEAR {
                    assert!(
                        line.unwrap().mips.len() <= MAX_MIPS as usize,
                        "{element_bytes}: a line has too many mips"
                    );
                } else {
                    assert_eq!(
                        line,
                        Err(TextureError::ModeNotForDimension {
                            mode: swizzle.0,
                            dimension: Dimension::Tex1d
                        })
                    );
                }
            }
        }
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        const SWIZZLES: [Swizzle; 15] = [
            Swizzle::LINEAR,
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

        fn config() -> ProptestConfig {
            ProptestConfig {
                cases: 128,
                failure_persistence: None,
                ..ProptestConfig::default()
            }
        }

        proptest! {
            #![proptest_config(config())]

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn one_description_gives_equal_layouts(
                w in 1u32..4096,
                h in 1u32..4096,
                mips in 1u32..13,
                bpe_log2 in 0u32..5,
                swizzle in prop::sample::select(&SWIZZLES[..]),
            ) {
                let d = desc(w, h, mips, 1 << bpe_log2, swizzle);
                if let Ok(layout) = Layout::new(&d) {
                    prop_assert_eq!(&layout, &layout.clone());
                    prop_assert_eq!(Layout::new(&d), Ok(layout));
                }
            }
        }
    }
}
