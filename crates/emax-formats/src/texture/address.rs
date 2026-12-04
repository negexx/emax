//! Element addressing for GFX10 textures: the byte offset of every element
//! inside a tiled layout.
//!
//! Each address bit inside a block is the XOR of the coordinate bits the
//! addrlib swizzle pattern names (the GF(2) form; idea from XCL's
//! documentation, no code). Coordinate bits above the block (the pipe bits
//! of XOR modes) fold in through per-axis tables indexed by the block
//! coordinate, and the resource's pipe-bank XOR is XORed into the in-block
//! offset. Blocks are laid out row-major per mip, as addrlib does. The
//! per-axis tables are built once and shared through `OnceLock` statics
//! keyed by [`PatternKey`] (sharing after Belobug `8961e15fc7`).
//!
//! The tables come from `patterns.rs`, generated from AMD addrlib's
//! `gfx10SwizzlePattern.h` (MIT, as shipped in Mesa).

use std::fmt;
use std::ops::Range;
use std::sync::OnceLock;

use crate::error::{TextureError, Unsupported};
use crate::texture::layout::{Desc, Dimension, Layout, Mip, Swizzle};
use crate::texture::patterns::{CONFIGS, PatternKey, pattern};

/// One axis of an address is a GF(2) combination of at most 16 coordinate
/// bits, so each table entry is a mask of address bits.
const AXES: usize = 3;

/// The hardware modes that can be tiled, in the order they take table slots.
const MODES: [u32; 14] = [1, 2, 5, 6, 9, 10, 17, 18, 21, 22, 24, 25, 26, 27];

/// Element sizes 1 to 16 bytes, by log2.
const ELEMENT_SLOTS: usize = 5;

/// Thin and thick pattern rows.
const THICK_SLOTS: usize = 2;

/// Every pipe configuration the generated header has a row for.
const CONFIG_SLOTS: usize = CONFIGS.len();

/// The per-axis address tables of one swizzle mode.
///
/// A table entry is the XOR of the address bits that the generated pattern
/// gives to one coordinate: for each axis, [`Self::in_block`] covers the
/// coordinate bits below the block and [`Self::above`] the block coordinate
/// bits the pattern names.
pub(crate) struct AddressTables {
    /// In-block XOR terms, one per element coordinate within a block.
    pub(crate) in_block: [Vec<u32>; AXES],
    /// Above-block XOR terms, indexed by the low block-coordinate bits.
    pub(crate) above: [Vec<u32>; AXES],
    /// Index masks for [`Self::above`]; each table's length is a power of two.
    pub(crate) above_mask: [u32; AXES],
    /// The block dimensions in elements these tables were built for.
    pub(crate) block: [u32; 3],
    key: PatternKey,
}

impl fmt::Debug for AddressTables {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddressTables")
            .field("key", &self.key)
            .field("block", &self.block)
            .finish_non_exhaustive()
    }
}

impl PartialEq for AddressTables {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for AddressTables {}

/// The tables of a linear layout: never used for addressing, which takes the
/// linear branch instead. Multisampled layouts, which are sized but never
/// addressed, share it too.
pub(crate) static LINEAR_TABLES: AddressTables = AddressTables {
    in_block: [Vec::new(), Vec::new(), Vec::new()],
    above: [Vec::new(), Vec::new(), Vec::new()],
    above_mask: [0; AXES],
    block: [1, 1, 1],
    key: PatternKey {
        mode: 0,
        thick: false,
        element_log2: 0,
        pipes_log2: 0,
        packers_log2: 0,
    },
};

/// One shared table per (mode, thickness, element size, pipe configuration).
static TABLES: [OnceLock<&'static AddressTables>;
    MODES.len() * THICK_SLOTS * ELEMENT_SLOTS * CONFIG_SLOTS] =
    [const { OnceLock::new() }; MODES.len() * THICK_SLOTS * ELEMENT_SLOTS * CONFIG_SLOTS];

/// The slot of a hardware mode in [`MODES`], or `None` for a mode without
/// tiling.
fn mode_slot(mode: u32) -> Option<usize> {
    MODES.iter().position(|&slot| slot == mode)
}

fn slot_index(key: PatternKey) -> Option<usize> {
    let mode = mode_slot(key.mode)?;
    let element = usize::from(key.element_log2);
    if element >= ELEMENT_SLOTS {
        return None;
    }
    let config = CONFIGS
        .iter()
        .position(|&(pipes, packers)| pipes == key.pipes_log2 && packers == key.packers_log2)?;
    let thick = usize::from(key.thick);
    // Every factor is below its slot count, so the product is below `TABLES.len()`.
    Some(((mode * THICK_SLOTS + thick) * ELEMENT_SLOTS + element) * CONFIG_SLOTS + config)
}

/// The shared tables of `desc`'s swizzle mode and block, building them once.
///
/// Non-XOR modes ignore the pipe configuration; their generated rows are
/// identical for every configuration, so they use the one-pipe row.
pub(crate) fn tables_for(
    desc: &Desc,
    thick: bool,
    element_log2: u32,
    block: [u32; 3],
) -> Option<&'static AddressTables> {
    let (pipes_log2, packers_log2) = if desc.swizzle.is_xor() {
        (desc.pipe.pipes_log2, desc.pipe.packers_log2)
    } else {
        (0, 0)
    };
    let key = PatternKey {
        mode: desc.swizzle.0,
        thick,
        element_log2: element_log2 as u8,
        pipes_log2,
        packers_log2,
    };
    let slot = TABLES.get(slot_index(key)?)?;
    let bits = pattern(key)?;
    // The slab is shared for the process's lifetime; `Box` keeps the static
    // small until a key is used, and the key set is the generated rows'.
    Some(slot.get_or_init(|| Box::leak(Box::new(AddressTables::new(key, bits, block)))))
}

impl AddressTables {
    fn new(key: PatternKey, bits: &[u64], block: [u32; 3]) -> AddressTables {
        let mut in_block: [Vec<u32>; AXES] = [Vec::new(), Vec::new(), Vec::new()];
        let mut above: [Vec<u32>; AXES] = [Vec::new(), Vec::new(), Vec::new()];
        let mut above_mask = [0u32; AXES];
        for axis in 0..AXES {
            let block_log2 = block[axis].trailing_zeros();
            let mut in_term = [0u32; 16];
            let mut above_term = [0u32; 16];
            let mut span = 0usize;
            for (address_bit, &mask) in bits.iter().enumerate() {
                // A block is at most 64 KiB, so a pattern has at most 16
                // address bits.
                let bit = 1u32 << address_bit;
                for coordinate in 0..16u32 {
                    if (mask >> (16 * axis as u32 + coordinate)) & 1 == 0 {
                        continue;
                    }
                    if coordinate < block_log2 {
                        in_term[coordinate as usize] |= bit;
                    } else {
                        let block_bit = (coordinate - block_log2) as usize;
                        above_term[block_bit] |= bit;
                        span = span.max(block_bit + 1);
                    }
                }
            }
            // Block dimensions are powers of two (ComputeThinBlockDimension
            // and ComputeThickBlockDimension), so each table covers exactly
            // the coordinates of one block.
            let mut table = vec![0u32; 1usize << block_log2];
            for (coordinate, &term) in in_term.iter().enumerate().take(block_log2 as usize) {
                let step = 1usize << coordinate;
                // `step + i < 2 * step <= table.len()`.
                for i in 0..step {
                    table[step + i] = table[i] ^ term;
                }
            }
            let mut block_term = vec![0u32; 1usize << span];
            for (coordinate, &term) in above_term.iter().enumerate().take(span) {
                let step = 1usize << coordinate;
                // `step + i < 2 * step <= block_term.len()`.
                for i in 0..step {
                    block_term[step + i] = block_term[i] ^ term;
                }
            }
            above_mask[axis] = (block_term.len() - 1) as u32;
            in_block[axis] = table;
            above[axis] = block_term;
        }
        AddressTables {
            in_block,
            above,
            above_mask,
            block,
            key,
        }
    }
}

/// One extremal block of a subresource: the in-block coordinate ranges that
/// belong to the subresource, and the block coordinate whose above-block
/// terms apply.
struct ExtremeBlock {
    x: (u32, u32),
    y: (u32, u32),
    z: (u32, u32),
    bx: u32,
    by: u32,
    z_block: u32,
}

impl Layout {
    /// Whether [`Layout::offset`] and the copies can address this layout:
    /// false only for multisampled ones, which are sized but not addressed.
    pub fn addressable(&self) -> bool {
        self.desc.samples == 1
    }

    /// The slice (array slice, or depth slab of a thick layout) and the depth
    /// inside it for `z`.
    fn split(&self, z: u32) -> (u32, u32) {
        if self.thick {
            // `block[2]` is at least 1 for a tiled layout.
            (z / self.block[2], z % self.block[2])
        } else {
            (z, 0)
        }
    }

    /// Byte offset of element (`x`, `y`) of mip `mip` in array slice or
    /// depth slice `z`.
    ///
    /// The subresource is checked before MSAA, so a missing mip or slice is
    /// `NoSuchSubresource` even for a layout this crate does not address.
    pub fn offset(&self, mip: u32, x: u32, y: u32, z: u32) -> Result<u64, TextureError> {
        let m = self
            .mips
            .get(mip as usize)
            .ok_or(TextureError::NoSuchSubresource { mip, slice: z })?;
        let depth = if self.desc.dimension == Dimension::Tex3d {
            m.depth
        } else {
            self.slices
        };
        if z >= depth {
            return Err(TextureError::NoSuchSubresource { mip, slice: z });
        }
        if !self.addressable() {
            return Err(TextureError::Unsupported {
                reason: Unsupported::Msaa,
            });
        }
        if x >= m.width || y >= m.height {
            return Err(TextureError::OutsideMip { mip, x, y, z });
        }
        let (slice, _) = self.split(z);
        let base = u64::from(slice) * self.slice_size + m.offset;
        if self.desc.swizzle == Swizzle::LINEAR {
            let row = u64::from(y) * u64::from(m.pitch) + u64::from(x);
            return Ok(base + row * u64::from(self.desc.element_bytes));
        }
        let (row_base, row_term) = self.row_part(m, y, z);
        let (column_base, column_term) = self.column_part(m, x);
        Ok(base
            + row_base
            + column_base
            + u64::from(row_term ^ column_term ^ self.desc.pipe_bank_xor))
    }

    /// The additive block base and the in-block XOR term of a row. `z` is
    /// the full array-slice or depth coordinate: for a thick layout its
    /// depth slab selects the above-block z term, so it must not be reduced
    /// to the depth inside the block first.
    pub(crate) fn row_part(&self, m: &Mip, y: u32, z: u32) -> (u64, u32) {
        if self.desc.swizzle == Swizzle::LINEAR || !self.addressable() {
            return (0, 0);
        }
        let [bw, bh, bd] = self.block;
        let shifted = y + m.tail.map_or(0, |tail| tail.y);
        let rows = shifted / bh;
        let tables = self.tables;
        // `shifted % bh < bh` and `rows & mask < above[1].len()`: the tables
        // were built for this block and each above table is a power of two.
        let term = tables.in_block[1][(shifted % bh) as usize]
            ^ tables.above[1][(rows & tables.above_mask[1]) as usize]
            ^ tables.in_block[2][(z % bd) as usize]
            ^ tables.above[2][((z / bd) & tables.above_mask[2]) as usize];
        let base = u64::from(rows) * u64::from(m.pitch / bw) * self.alignment;
        (base, term)
    }

    /// The additive block base and the in-block XOR term of a column.
    pub(crate) fn column_part(&self, m: &Mip, x: u32) -> (u64, u32) {
        if self.desc.swizzle == Swizzle::LINEAR || !self.addressable() {
            return (0, 0);
        }
        let bw = self.block[0];
        let shifted = x + m.tail.map_or(0, |tail| tail.x);
        let blocks = shifted / bw;
        let tables = self.tables;
        // `shifted % bw < bw` and `blocks & mask < above[0].len()`: the
        // tables were built for this block and the above table is a power of
        // two.
        let term = tables.in_block[0][(shifted % bw) as usize]
            ^ tables.above[0][(blocks & tables.above_mask[0]) as usize];
        (u64::from(blocks) * self.alignment, term)
    }

    /// The byte range that holds every element of one subresource: mip `mip`
    /// of array slice `slice` (3D: the whole mip, `slice` 0).
    ///
    /// The subresource is checked before MSAA, so a missing mip or slice is
    /// `NoSuchSubresource` even for a layout this crate does not address.
    pub fn subresource_range(&self, mip: u32, slice: u32) -> Result<Range<u64>, TextureError> {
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
        let element = u64::from(self.desc.element_bytes);
        if self.desc.swizzle == Swizzle::LINEAR {
            // `mip.width * element_bytes` fits the row pitch by construction,
            // and the whole mip fits the slice (the layout size arithmetic is
            // checked), so these steps stay well inside `u64`.
            let inside =
                (u64::from(m.height - 1) * u64::from(m.pitch) + u64::from(m.width - 1)) * element;
            if three_d {
                let last = u64::from(m.depth - 1) * self.slice_size + m.offset;
                return Ok(m.offset..last + inside + element);
            }
            let base = u64::from(slice) * self.slice_size + m.offset;
            return Ok(base..base + inside + element);
        }
        Ok(self.tiled_range(m, slice, element))
    }

    /// The range of a tiled subresource. Every address is a block base (a
    /// multiple of the block size) plus an in-block term below it, so the
    /// lowest and highest addresses lie in the extremal blocks; each block is
    /// at most 64 KiB of elements.
    fn tiled_range(&self, m: &Mip, slice: u32, element: u64) -> Range<u64> {
        let [bw, bh, bd] = self.block;
        let (tail_x, tail_y) = m.tail.map_or((0, 0), |tail| (tail.x, tail.y));
        let x0 = tail_x;
        let x1 = tail_x + m.width - 1;
        let y0 = tail_y;
        let y1 = tail_y + m.height - 1;
        let (lowest_outer, highest_outer, low_z_block, high_z_block, low_z_end, high_z_end) =
            if self.thick {
                // Each slab holds the mip in `block[2]` depth slices; the
                // slab is the above-block z coordinate.
                let last = (m.depth - 1) / bd;
                (
                    m.offset,
                    m.offset + u64::from(last) * self.slice_size,
                    0,
                    last,
                    m.depth.min(bd) - 1,
                    (m.depth - 1) % bd,
                )
            } else if self.desc.dimension == Dimension::Tex3d {
                // Thin 3D: every depth slice holds its own chain, and the
                // depth slice itself is the above-block z coordinate.
                (
                    m.offset,
                    m.offset + u64::from(m.depth - 1) * self.slice_size,
                    0,
                    m.depth - 1,
                    0,
                    0,
                )
            } else {
                // 2D array: the array slice is both the outer base and the
                // above-block z coordinate.
                let outer = m.offset + u64::from(slice) * self.slice_size;
                (outer, outer, slice, slice, 0, 0)
            };
        let per_row = m.pitch / bw;
        let block_base = |bx: u32, by: u32| {
            (u64::from(bx) + u64::from(by) * u64::from(per_row)) * self.alignment
        };
        let bx0 = x0 / bw;
        let bx1 = x1 / bw;
        let by0 = y0 / bh;
        let by1 = y1 / bh;
        let low = ExtremeBlock {
            x: (x0 % bw, if bx0 == bx1 { x1 % bw } else { bw - 1 }),
            y: (y0 % bh, if by0 == by1 { y1 % bh } else { bh - 1 }),
            z: (0, low_z_end),
            bx: bx0,
            by: by0,
            z_block: low_z_block,
        };
        let high = ExtremeBlock {
            x: (if bx0 == bx1 { x0 % bw } else { 0 }, x1 % bw),
            y: (if by0 == by1 { y0 % bh } else { 0 }, y1 % bh),
            z: (0, high_z_end),
            bx: bx1,
            by: by1,
            z_block: high_z_block,
        };
        let start =
            lowest_outer + block_base(bx0, by0) + u64::from(self.block_extreme(&low, false));
        let end = highest_outer
            + block_base(bx1, by1)
            + u64::from(self.block_extreme(&high, true))
            + element;
        start..end
    }

    /// The lowest (or highest) in-block term of `block`. Each in-block table
    /// is one block long and every entry is below the block size, so the
    /// product of the ranges stays within one block.
    fn block_extreme(&self, block: &ExtremeBlock, highest: bool) -> u32 {
        let tables = self.tables;
        let fixed = tables.above[0][(block.bx & tables.above_mask[0]) as usize]
            ^ tables.above[1][(block.by & tables.above_mask[1]) as usize]
            ^ tables.above[2][(block.z_block & tables.above_mask[2]) as usize]
            ^ self.desc.pipe_bank_xor;
        let mut extreme = if highest { 0 } else { u32::MAX };
        for z in block.z.0..=block.z.1 {
            for y in block.y.0..=block.y.1 {
                for x in block.x.0..=block.x.1 {
                    let term = tables.in_block[0][x as usize]
                        ^ tables.in_block[1][y as usize]
                        ^ tables.in_block[2][z as usize]
                        ^ fixed;
                    extreme = if highest {
                        extreme.max(term)
                    } else {
                        extreme.min(term)
                    };
                }
            }
        }
        extreme
    }
}

#[cfg(test)]
mod slot_tests {
    use super::*;

    #[test]
    fn every_pattern_key_has_its_own_table_slot() {
        let mut taken = vec![false; TABLES.len()];
        for mode in MODES {
            for thick in [false, true] {
                for element_log2 in 0..ELEMENT_SLOTS as u8 {
                    for &(pipes_log2, packers_log2) in CONFIGS {
                        let key = PatternKey {
                            mode,
                            thick,
                            element_log2,
                            pipes_log2,
                            packers_log2,
                        };
                        let Some(slot) = slot_index(key) else {
                            panic!("{key:?} has no slot");
                        };
                        assert!(!taken[slot], "{key:?} shares slot {slot}");
                        taken[slot] = true;
                    }
                }
            }
        }
        assert!(taken.iter().all(|&used| used), "a slot belongs to no key");
    }

    #[test]
    fn keys_outside_the_tables_have_no_slot() {
        let key = PatternKey {
            mode: 1,
            thick: false,
            element_log2: 0,
            pipes_log2: 0,
            packers_log2: 0,
        };
        assert_eq!(slot_index(PatternKey { mode: 0, ..key }), None);
        assert_eq!(
            slot_index(PatternKey {
                element_log2: ELEMENT_SLOTS as u8,
                ..key
            }),
            None
        );
        assert_eq!(
            slot_index(PatternKey {
                pipes_log2: 0,
                packers_log2: 1,
                ..key
            }),
            None
        );
    }
}
