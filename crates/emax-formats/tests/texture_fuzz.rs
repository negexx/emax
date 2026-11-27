//! Random texture descriptions, layouts and copies.
//!
//! A fixed-seed splitmix64 generator draws descriptors biased to the edges of
//! every field: no input may panic, and every copy that succeeds must agree
//! with a per-element reference built from `Layout::offset`.

#![allow(clippy::expect_used)] // tests may expect; the library returns typed errors

use emax_formats::{
    Desc, Dimension, Layout, LinearRows, PipeConfig, Swizzle, Texture, TextureDesc,
};

/// The edge values every numeric descriptor field is drawn from.
const EDGES: [u32; 12] = [0, 1, 2, 3, 4, 16, 255, 256, 16383, 16384, 16385, u32::MAX];

const PIPES: [PipeConfig; 5] = [
    PipeConfig::SERIES_X,
    PipeConfig::SERIES_S,
    PipeConfig {
        pipes_log2: 0,
        packers_log2: 0,
    },
    PipeConfig {
        pipes_log2: 4,
        packers_log2: 2,
    },
    PipeConfig {
        pipes_log2: 7,
        packers_log2: 7,
    },
];

const BANKS: [u32; 6] = [0, 256, 0x300, 0xFF00, 0x10000, u32::MAX];

const DESCRIPTORS: usize = 20_000;
const COPY_LAYOUTS: usize = 2_000;
/// The layout-size bound the copy fuzz draws from: copies stay modest.
const COPY_SIZE_LIMIT: u64 = 8 << 20;
/// A generous cap on descriptor draws while looking for copy layouts.
const MAX_ATTEMPTS: usize = 16_000_000;
/// The largest linear buffer the copy fuzz allocates; a padded pitch that
/// needs more fails `LinearTooSmall` on the drawn length instead of
/// allocating it.
const MAX_LINEAR: usize = 8 << 20;

/// splitmix64: the plan's fixed-seed generator.
struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng { state: seed }
    }

    fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.state;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, n: u32) -> u32 {
        (self.next() % u64::from(n)) as u32
    }

    /// An edge value half the time, a value uniform in `0..=max` otherwise.
    /// The uniform range keeps valid descriptors common; the edges keep the
    /// hardware limits and invalid values in the mix.
    fn edge_or_uniform(&mut self, max: u32) -> u32 {
        if self.next() & 1 == 0 {
            EDGES[self.below(EDGES.len() as u32) as usize]
        } else {
            self.below(max + 1)
        }
    }
}

fn dimension(rng: &mut Rng) -> Dimension {
    match rng.below(3) {
        0 => Dimension::Tex1d,
        1 => Dimension::Tex2d,
        _ => Dimension::Tex3d,
    }
}

fn random_desc(rng: &mut Rng) -> Desc {
    Desc {
        dimension: dimension(rng),
        width: rng.edge_or_uniform(256),
        height: rng.edge_or_uniform(256),
        depth: rng.edge_or_uniform(16),
        mips: rng.edge_or_uniform(16),
        element_bytes: rng.edge_or_uniform(16),
        block: rng.edge_or_uniform(4),
        samples: rng.edge_or_uniform(8),
        swizzle: Swizzle(rng.below(32)),
        pipe: PIPES[rng.below(PIPES.len() as u32) as usize],
        pipe_bank_xor: BANKS[rng.below(BANKS.len() as u32) as usize],
    }
}

/// The DXGI code that matches the descriptor's element half the time, so
/// `Texture::new` also sees formats it accepts; otherwise a random code,
/// including ones the table does not know.
fn random_format(rng: &mut Rng, desc: &Desc) -> u32 {
    let matching = match (desc.block, desc.element_bytes) {
        (4, 8) => Some(70),
        (4, 16) => Some(73),
        (1, 1) => Some(60),
        (1, 2) => Some(48),
        (1, 4) => Some(23),
        (1, 8) => Some(9),
        (1, 16) => Some(1),
        _ => None,
    };
    match matching {
        Some(dxgi) if rng.next() & 1 == 0 => dxgi,
        _ => rng.below(256),
    }
}

fn random_texture_desc(rng: &mut Rng, desc: &Desc) -> TextureDesc {
    TextureDesc {
        dimension: desc.dimension,
        width: desc.width,
        height: desc.height,
        depth_or_array: desc.depth,
        mips: desc.mips,
        format: random_format(rng, desc),
        samples: desc.samples,
        swizzle: desc.swizzle,
        pipe: desc.pipe,
        pipe_bank_xor: desc.pipe_bank_xor,
    }
}

/// Every descriptor returns from both constructors, and every layout they
/// accept is bounded: at most 16 mips, and at least one block of bytes.
#[test]
fn random_descriptors_never_panic() {
    let mut rng = Rng::new(0x005E_EDF2);
    let mut layouts = 0usize;
    for _ in 0..DESCRIPTORS {
        let desc = random_desc(&mut rng);
        let texture_desc = random_texture_desc(&mut rng, &desc);
        let layout = Layout::new(&desc);
        let texture = Texture::new(&texture_desc);
        if let Ok(layout) = layout {
            layouts += 1;
            assert!(
                layout.size >= layout.alignment,
                "{desc:?}: size {} is below alignment {}",
                layout.size,
                layout.alignment
            );
            assert!(
                layout.mips.len() <= 16,
                "{desc:?}: {} mips",
                layout.mips.len()
            );
        }
        // `Texture::new` is called for its panic-freedom; an accepted texture
        // must also hold whole planes that fit its size.
        if let Ok(texture) = texture {
            assert!(!texture.planes.is_empty(), "{texture_desc:?}");
            for plane in &texture.planes {
                assert!(plane.offset + plane.layout.size <= texture.size);
            }
        }
    }
    assert!(layouts > 0, "the seed never reaches a valid layout");
}

/// One random copy: draw a mip, a slice, pitches and buffer lengths, run both
/// directions, and verify every copy that succeeds against `offset`.
/// Returns whether it succeeded.
fn random_copy(layout: &Layout, rng: &mut Rng) -> bool {
    let mip = rng.below(layout.mips.len() as u32);
    let slice = if layout.desc.dimension == Dimension::Tex3d {
        0
    } else {
        rng.below(layout.slices)
    };
    let m = layout.mips[mip as usize];
    let element = layout.desc.element_bytes as usize;
    let row_bytes = m.width as usize * element;
    if !layout.addressable() {
        let source = [0u8; 0];
        let mut destination = [0u8; 0];
        let rows = LinearRows {
            row_pitch: 0,
            depth_pitch: 0,
        };
        let _ = layout.detile(&source, mip, slice, &mut destination, rows);
        let _ = layout.retile(&mut destination, mip, slice, &source, rows);
        return false;
    }
    let row_pitch = match rng.below(5) {
        0 => row_bytes,
        1 => row_bytes + 1,
        2 => row_bytes + 3,
        3 => 0,
        _ => usize::MAX,
    };
    let slice_bytes = (m.height as usize - 1)
        .checked_mul(row_pitch)
        .and_then(|prefix| prefix.checked_add(row_bytes));
    let depth_pitch = match rng.below(5) {
        0 => slice_bytes.unwrap_or(0),
        1 => slice_bytes.map_or(0, |bytes| bytes.saturating_add(1)),
        2 => slice_bytes.map_or(0, |bytes| bytes.saturating_add(3)),
        3 => 0,
        _ => usize::MAX,
    };
    let rows = LinearRows {
        row_pitch,
        depth_pitch,
    };
    let range = layout
        .subresource_range(mip, slice)
        .expect("a valid subresource of an addressable layout");
    let tiled_len = around(range.end as usize, rng);
    let linear_need = (m.depth as usize - 1)
        .checked_mul(depth_pitch)
        .and_then(|prefix| slice_bytes.and_then(|bytes| prefix.checked_add(bytes)));
    let linear_len = match linear_need {
        Some(need) if need <= MAX_LINEAR => around(need, rng),
        // An unallocatable need fails `LinearTooSmall` on the drawn length.
        _ => 0,
    };
    let tiled = patterned(tiled_len);
    let mut linear = vec![0xCCu8; linear_len];
    let detiled = layout.detile(&tiled, mip, slice, &mut linear, rows);
    let mut retiled = vec![0xA5u8; tiled_len];
    let retile = layout.retile(&mut retiled, mip, slice, &linear, rows);
    assert_eq!(
        detiled.is_ok(),
        retile.is_ok(),
        "{:?} mip {mip} slice {slice} rows {rows:?}: detile {detiled:?}, retile {retile:?}",
        layout.desc
    );
    if detiled.is_err() {
        return false;
    }

    // The reference, built element by element from `offset`, not from the
    // copy's internals.
    let three_d = layout.desc.dimension == Dimension::Tex3d;
    let mut expected = vec![0xEEu8; linear_len];
    for z in 0..m.depth {
        let z_coordinate = if three_d { z } else { slice };
        for y in 0..m.height {
            for x in 0..m.width {
                let at = linear_position(y, x, z, row_pitch, depth_pitch, element);
                let offset = layout
                    .offset(mip, x, y, z_coordinate)
                    .expect("a coordinate inside a mip") as usize;
                expected[at..at + element].copy_from_slice(&tiled[offset..offset + element]);
            }
        }
    }
    for z in 0..m.depth {
        for y in 0..m.height {
            for x in 0..m.width {
                let at = linear_position(y, x, z, row_pitch, depth_pitch, element);
                assert_eq!(
                    linear[at..at + element],
                    expected[at..at + element],
                    "{:?} mip {mip} slice {slice} at ({x}, {y}, {z})",
                    layout.desc
                );
            }
        }
    }

    // Retile writes only the subresource's element bytes, and those hold the
    // rows detiled above.
    let mut written = vec![false; tiled_len];
    for z in 0..m.depth {
        let z_coordinate = if three_d { z } else { slice };
        for y in 0..m.height {
            for x in 0..m.width {
                let at = linear_position(y, x, z, row_pitch, depth_pitch, element);
                let offset = layout
                    .offset(mip, x, y, z_coordinate)
                    .expect("a coordinate inside a mip") as usize;
                assert_eq!(
                    retiled[offset..offset + element],
                    linear[at..at + element],
                    "{:?} mip {mip} slice {slice} at ({x}, {y}, {z})",
                    layout.desc
                );
                written[offset..offset + element].fill(true);
            }
        }
    }
    for (at, &byte) in retiled.iter().enumerate() {
        if !written[at] {
            assert_eq!(
                byte, 0xA5,
                "{:?} mip {mip} slice {slice}: retile wrote byte {at:#x} outside the elements",
                layout.desc
            );
        }
    }
    true
}

fn linear_position(
    y: u32,
    x: u32,
    z: u32,
    row_pitch: usize,
    depth_pitch: usize,
    element: usize,
) -> usize {
    z as usize * depth_pitch + y as usize * row_pitch + x as usize * element
}

/// A buffer length near the needed one: most draws are too short, so most
/// copies fail before moving bytes, and successes stay bounded.
fn around(need: usize, rng: &mut Rng) -> usize {
    match rng.below(7) {
        0 => 0,
        1 => 1,
        2 => need / 2,
        3 => need.saturating_sub(1),
        4 => need,
        5 => need.saturating_add(1),
        _ => need.saturating_add(3),
    }
}

/// Deterministic, position-dependent bytes, so a copy from the wrong offset
/// is visible.
fn patterned(len: usize) -> Vec<u8> {
    (0..len)
        .map(|at| ((at as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8)
        .collect()
}

/// Copies on 2,000 random layouts of at most 8 MiB never panic, and every
/// success matches the per-element reference.
#[test]
fn random_copies_never_panic_and_match_reference() {
    let mut rng = Rng::new(0x005E_EDF2);
    let mut layouts = 0usize;
    let mut copies = 0usize;
    let mut attempts = 0usize;
    while layouts < COPY_LAYOUTS {
        attempts += 1;
        assert!(
            attempts <= MAX_ATTEMPTS,
            "only {layouts} copy layouts after {attempts} descriptors"
        );
        let desc = random_desc(&mut rng);
        let layout = match Layout::new(&desc) {
            Ok(layout) => layout,
            Err(_) => continue,
        };
        if layout.size > COPY_SIZE_LIMIT {
            continue;
        }
        layouts += 1;
        if random_copy(&layout, &mut rng) {
            copies += 1;
        }
    }
    assert!(copies > 0, "the seed never reaches a copy that succeeds");
}
