// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-formats/src/texture.rs @ 4c60466140f4, with changes and tests from github.com/Belobug/VIctory-Belobug-AMD @ 4eb6cfdf9e61 (379f4e733d, f4a7ae21ad, 8f08131364). Changes: the run copy applies the XOR terms, every length and pitch is checked with typed errors, and the rows come in a `LinearRows`.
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

//! Detiling and retiling of one subresource: contiguous runs of the tiled
//! layout become linear rows, and back.
//!
//! The row and depth contribute one common base to every column, so the same
//! column runs repeat on every row, including mip tails. Under a non-XOR
//! mode the row and column patterns name disjoint address bits, so a run's
//! tiled offset is simply added to the row's. Under an XOR mode the in-block
//! terms are XORed together: a run is copied whole only where the row term's
//! low bits keep it contiguous, and is split into the largest power-of-two
//! pieces the row term leaves contiguous otherwise (DexNom's `R_X` vectors
//! show 16-byte runs holding).

use crate::error::{TextureError, Unsupported};
use crate::texture::layout::{Dimension, Layout, Mip, Swizzle};

/// The linear buffer's row and depth-slice distances in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinearRows {
    /// Bytes between the starts of two adjacent rows.
    pub row_pitch: usize,
    /// Bytes between the starts of two adjacent depth slices; read only by a
    /// 3D copy.
    pub depth_pitch: usize,
}

impl Layout {
    /// Copies one subresource out of tiled memory into linear rows: mip `mip`
    /// of array slice `slice` (3D: every depth slice of the mip, `slice` 0).
    ///
    /// `tiled` starts at the texture's base and must hold at least
    /// `subresource_range(mip, slice).end` bytes, so a buffer with only the
    /// small mips present works. Rows are `rows.row_pitch` bytes apart, depth
    /// slices `rows.depth_pitch`.
    pub fn detile(
        &self,
        tiled: &[u8],
        mip: u32,
        slice: u32,
        linear: &mut [u8],
        rows: LinearRows,
    ) -> Result<(), TextureError> {
        self.walk::<true>(tiled, linear, mip, slice, rows)
    }

    /// The reverse of [`Layout::detile`]: linear rows back into the
    /// subresource's element bytes. No other byte of `tiled` is written.
    pub fn retile(
        &self,
        tiled: &mut [u8],
        mip: u32,
        slice: u32,
        linear: &[u8],
        rows: LinearRows,
    ) -> Result<(), TextureError> {
        self.walk::<false>(linear, tiled, mip, slice, rows)
    }

    /// Copies contiguous runs in one direction between the two layouts.
    fn walk<const DETILE: bool>(
        &self,
        src: &[u8],
        dst: &mut [u8],
        mip: u32,
        slice: u32,
        rows: LinearRows,
    ) -> Result<(), TextureError> {
        let m = self
            .mips
            .get(mip as usize)
            .ok_or(TextureError::NoSuchSubresource { mip, slice })?;
        let three_d = self.desc.dimension == Dimension::Tex3d;
        if three_d {
            if slice != 0 {
                return Err(TextureError::NoSuchSubresource { mip, slice });
            }
        } else if slice >= self.slices {
            return Err(TextureError::NoSuchSubresource { mip, slice });
        }
        if !self.addressable() {
            return Err(TextureError::Unsupported {
                reason: Unsupported::Msaa,
            });
        }
        let element = self.desc.element_bytes as usize;
        // The layout validates width <= 16384 and element_bytes <= 16, so one
        // row fits well within `usize`.
        let row_bytes = (m.width as usize)
            .checked_mul(element)
            .ok_or(TextureError::PitchOverflow)?;
        if rows.row_pitch < row_bytes {
            return Err(TextureError::RowPitchTooSmall {
                need: row_bytes,
                got: rows.row_pitch,
            });
        }
        // Every length and pitch step is checked: a title pitch can be
        // `usize::MAX`. The overlap check only applies when there is more
        // than one depth slice to overlap.
        let slice_bytes = (m.height as usize - 1)
            .checked_mul(rows.row_pitch)
            .and_then(|offset| offset.checked_add(row_bytes));
        if let Some(slice_bytes) = slice_bytes
            && m.depth > 1
            && rows.depth_pitch < slice_bytes
        {
            return Err(TextureError::DepthPitchTooSmall {
                need: slice_bytes,
                got: rows.depth_pitch,
            });
        }
        let slice_bytes = slice_bytes.ok_or(TextureError::PitchOverflow)?;
        let linear_need = (m.depth as usize - 1)
            .checked_mul(rows.depth_pitch)
            .and_then(|offset| offset.checked_add(slice_bytes))
            .ok_or(TextureError::PitchOverflow)?;
        let (tiled_len, linear_len) = if DETILE {
            (src.len(), dst.len())
        } else {
            (dst.len(), src.len())
        };
        if linear_len < linear_need {
            return Err(TextureError::LinearTooSmall {
                need: linear_need,
                got: linear_len,
            });
        }
        let range = self.subresource_range(mip, slice)?;
        if (tiled_len as u64) < range.end {
            return Err(TextureError::TiledTooSmall {
                need: range.end,
                got: tiled_len,
            });
        }

        let first = if three_d { 0 } else { slice };
        let linear_layout = self.desc.swizzle == Swizzle::LINEAR;
        let xor = self.desc.swizzle.is_xor();
        let bank = self.desc.pipe_bank_xor;
        // `Layout::new` sets `alignment` to a power of two (256 for linear,
        // the block size otherwise) and the private `tables` field keeps
        // other constructors out, so this mask is exact.
        let alignment_mask = (self.alignment - 1) as usize;
        let runs = if linear_layout {
            Vec::new()
        } else {
            self.runs_for(mip)?
        };
        // A mip can end partway through the last run. Check the other runs
        // once so each row can copy them as fixed-size chunks.
        let (body, last) = runs.split_at(runs.len().saturating_sub(1));
        // The chunk path needs equal runs of 8, 16 or 32 bytes at offsets
        // that are multiples of the size. An XOR run additionally needs the
        // row terms to keep its pieces contiguous, and its runs stay inside
        // one block (see `runs`).
        let chunk = if linear_layout {
            None
        } else {
            body.first().map(|run| run.2).filter(|&size| {
                matches!(size, 8 | 16 | 32)
                    && body
                        .iter()
                        .all(|&(offset, _, len)| len == size && offset & (size - 1) == 0)
                    && (!xor || self.row_low() & (size as u32 - 1) == 0)
            })
        };
        for z in 0..m.depth {
            // Same split as `Layout::split`: a thick layout's depth slab is
            // `block[2]` slices wide, and `block[2]` is at least 1 for a
            // tiled layout (linear layouts are never thick).
            let slice_index = if self.thick {
                (first + z) / self.block[2]
            } else {
                first + z
            };
            let base = u64::from(slice_index) * self.slice_size + m.offset;
            for y in 0..m.height {
                let (row_base, row_term) = self.row_part(m, y, first + z);
                let linear_row = z as usize * rows.depth_pitch + y as usize * rows.row_pitch;
                if linear_layout {
                    // Rows are contiguous in tiled memory, too.
                    let tiled_row = base
                        + u64::from(y) * u64::from(m.pitch) * u64::from(self.desc.element_bytes);
                    copy_bytes::<DETILE>(src, dst, tiled_row as usize, linear_row, row_bytes);
                } else if xor {
                    let row = XorRow {
                        tiled: (base + row_base) as usize,
                        term: row_term ^ bank,
                        mask: alignment_mask,
                    };
                    match chunk {
                        Some(8) => copy_rows_chunked::<8, DETILE>(
                            src,
                            dst,
                            body,
                            row.tiled,
                            linear_row,
                            Some(row),
                        ),
                        Some(16) => copy_rows_chunked::<16, DETILE>(
                            src,
                            dst,
                            body,
                            row.tiled,
                            linear_row,
                            Some(row),
                        ),
                        Some(_) => copy_rows_chunked::<32, DETILE>(
                            src,
                            dst,
                            body,
                            row.tiled,
                            linear_row,
                            Some(row),
                        ),
                        None => {}
                    }
                    let copied = if chunk.is_some() { body.len() } else { 0 };
                    for &(raw, linear, len) in &runs[copied..] {
                        copy_xor_run::<DETILE>(src, dst, row, raw, linear_row + linear, len);
                    }
                } else {
                    // The row and column patterns name disjoint address bits,
                    // so the row term adds to every run's tiled offset.
                    let tiled_row = (base + row_base + u64::from(row_term)) as usize;
                    let aligned = match chunk {
                        Some(8) if tiled_row.is_multiple_of(8) => Some(8),
                        Some(16) if tiled_row.is_multiple_of(16) => Some(16),
                        Some(32) if tiled_row.is_multiple_of(32) => Some(32),
                        _ => None,
                    };
                    match aligned {
                        Some(8) => copy_rows_chunked::<8, DETILE>(
                            src, dst, body, tiled_row, linear_row, None,
                        ),
                        Some(16) => copy_rows_chunked::<16, DETILE>(
                            src, dst, body, tiled_row, linear_row, None,
                        ),
                        Some(_) => copy_rows_chunked::<32, DETILE>(
                            src, dst, body, tiled_row, linear_row, None,
                        ),
                        None => {
                            for &(raw, linear, len) in body {
                                copy_bytes::<DETILE>(
                                    src,
                                    dst,
                                    tiled_row + raw,
                                    linear_row + linear,
                                    len,
                                );
                            }
                        }
                    }
                    for &(raw, linear, len) in last {
                        copy_bytes::<DETILE>(src, dst, tiled_row + raw, linear_row + linear, len);
                    }
                }
            }
        }
        Ok(())
    }

    /// The column runs of `mip`; the walk copies them on every row.
    pub(crate) fn runs_for(&self, mip: u32) -> Result<Vec<(usize, usize, usize)>, TextureError> {
        let m = self
            .mips
            .get(mip as usize)
            .ok_or(TextureError::NoSuchSubresource { mip, slice: 0 })?;
        if !self.addressable() {
            return Err(TextureError::Unsupported {
                reason: Unsupported::Msaa,
            });
        }
        if self.desc.swizzle == Swizzle::LINEAR {
            return Ok(Vec::new());
        }
        Ok(self.runs(m))
    }

    /// A row's maximal runs of columns whose tiled offsets are contiguous:
    /// (mip-relative tiled offset, row-relative linear byte, length in
    /// bytes).
    fn runs(&self, m: &Mip) -> Vec<(usize, usize, usize)> {
        let element = self.desc.element_bytes as usize;
        // The layout validates width and element_bytes, so a row fits.
        let row_bytes = m.width as usize * element;
        let xor = self.desc.swizzle.is_xor();
        // Each run covers at least one column, so there are at most
        // `m.width` of them.
        let mut runs = Vec::with_capacity(m.width as usize);
        let (mut first_base, first_term) = self.column_part(m, 0);
        let mut first_tiled = (first_base + u64::from(first_term)) as usize;
        let mut first_linear = 0usize;
        for x in 1..m.width {
            let (base, term) = self.column_part(m, x);
            let tiled = (base + u64::from(term)) as usize;
            let at = x as usize * element;
            let contiguous = tiled == first_tiled + (at - first_linear);
            // An XOR mode's in-block terms only stay contiguous inside one
            // block; its runs must not cross a block boundary.
            if !contiguous || (xor && base != first_base) {
                runs.push((first_tiled, first_linear, at - first_linear));
                first_tiled = tiled;
                first_linear = at;
                first_base = base;
            }
        }
        runs.push((first_tiled, first_linear, row_bytes - first_linear));
        runs
    }

    /// The OR of every in-block row term the mode can give, and the
    /// pipe-bank XOR: where these bits are zero below a power-of-two run, the
    /// run stays contiguous under the XOR.
    fn row_low(&self) -> u32 {
        let tables = self.tables;
        let mut low = self.desc.pipe_bank_xor;
        for axis in [1usize, 2] {
            for &term in &tables.in_block[axis] {
                low |= term;
            }
            for &term in &tables.above[axis] {
                low |= term;
            }
        }
        low
    }
}

/// Copies `len` bytes between the two buffers, in the walk's direction.
fn copy_bytes<const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    tiled: usize,
    linear: usize,
    len: usize,
) {
    let (from, to) = if DETILE {
        (tiled, linear)
    } else {
        (linear, tiled)
    };
    // The caller checked both slices' lengths against the subresource, so
    // every run lies inside them.
    dst[to..][..len].copy_from_slice(&src[from..][..len]);
}

/// Copies whole runs of `N` bytes with `[u8; N]` sub-slices, so the fixed
/// 8/16/32-byte path lowers to fixed-size copies (Rust 1.85 has no
/// `as_chunks`).
fn copy_chunk<const N: usize, const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    tiled: usize,
    linear: usize,
) {
    let (from, to) = if DETILE {
        (tiled, linear)
    } else {
        (linear, tiled)
    };
    // The run lengths were checked against both buffers, so both chunks
    // exist: a debug build asserts it, and a release build copies what the
    // buffers hold instead of panicking on an internal bug.
    let available = N
        .min(src.len().saturating_sub(from))
        .min(dst.len().saturating_sub(to));
    debug_assert!(available == N, "copy_chunk: run length exceeded a buffer");
    if available < N {
        // An out-of-range offset has nothing to copy.
        if from <= src.len() && to <= dst.len() {
            copy_bytes::<DETILE>(src, dst, tiled, linear, available);
        }
        return;
    }
    let source: &[u8; N] = match <&[u8; N]>::try_from(&src[from..from + N]) {
        Ok(source) => source,
        Err(_) => {
            copy_bytes::<DETILE>(src, dst, tiled, linear, N);
            return;
        }
    };
    let target: &mut [u8; N] = match <&mut [u8; N]>::try_from(&mut dst[to..to + N]) {
        Ok(target) => target,
        Err(_) => {
            copy_bytes::<DETILE>(src, dst, tiled, linear, N);
            return;
        }
    };
    target.copy_from_slice(source);
}

/// Copies the body runs of a row, whose starts the caller aligned to `N`.
/// `xor` carries the row's XOR terms for an XOR mode, whose runs sit inside
/// one block, and is `None` for the additive non-XOR modes.
fn copy_rows_chunked<const N: usize, const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    runs: &[(usize, usize, usize)],
    tiled_row: usize,
    linear_row: usize,
    xor: Option<XorRow>,
) {
    for &(raw, linear, _) in runs {
        let tiled = match xor {
            // Runs were kept inside one block, so the block base and the
            // in-block term split cleanly. `mask` is one less than the block
            // size, a power of two.
            Some(row) => {
                let term = raw & row.mask;
                tiled_row + (raw - term) + (term ^ row.term as usize)
            }
            None => tiled_row + raw,
        };
        copy_chunk::<N, DETILE>(src, dst, tiled, linear_row + linear);
    }
}

/// The XOR terms of one row: the block base of the row (the slice and mip
/// origins plus the block row), the in-block row term XORed with the
/// pipe-bank XOR, and the in-block mask (the block size minus one).
#[derive(Clone, Copy)]
struct XorRow {
    tiled: usize,
    term: u32,
    mask: usize,
}

/// Copies one run of an XOR row in the largest power-of-two pieces whose
/// starts the in-block term aligns and whose bytes the row term leaves
/// contiguous; never crosses a block boundary.
fn copy_xor_run<const DETILE: bool>(
    src: &[u8],
    dst: &mut [u8],
    row: XorRow,
    raw: usize,
    linear: usize,
    len: usize,
) {
    let mut done = 0usize;
    while done < len {
        let at = raw + done;
        let term = at & row.mask;
        // Distance to the end of the block, which the split must respect.
        let room = row.mask - term + 1;
        let limit = (len - done).min(room);
        let raw_low = if at == 0 {
            usize::BITS
        } else {
            at.trailing_zeros()
        };
        let xor_low = if row.term == 0 {
            u32::BITS
        } else {
            row.term.trailing_zeros()
        };
        // A piece is contiguous when the term starts a multiple of the piece
        // size and the row term has no bits below it. Both bounds are at
        // least the element size, so no piece is shorter than an element.
        let log2 = limit.ilog2().min(raw_low).min(xor_low);
        let piece = 1usize << log2;
        // `mask` is at most 64 KiB minus one, so the term and the row term
        // fit 16 bits.
        let tiled = row.tiled + (at - term) + (term ^ row.term as usize);
        copy_bytes::<DETILE>(src, dst, tiled, linear + done, piece);
        done += piece;
    }
}
