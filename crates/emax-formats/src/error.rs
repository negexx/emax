use std::fmt;

use crate::texture::Dimension;

/// Why an exact-length inflate failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InflateError {
    /// The stream is not valid; `at` is the input offset where `zlib-rs` gave up.
    Corrupt { at: u64 },
    /// The input ran out before the stream ended.
    Truncated,
    /// The stream produced more than the declared length.
    TooLong { expected: usize },
    /// The stream ended before producing the declared length.
    TooShort { expected: usize, got: usize },
}

impl fmt::Display for InflateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Corrupt { at } => write!(f, "corrupt deflate stream at input offset {at:#x}"),
            Self::Truncated => f.write_str("deflate stream ended before the declared length"),
            Self::TooLong { expected } => {
                write!(
                    f,
                    "deflate stream produced more than the declared {expected} bytes"
                )
            }
            Self::TooShort { expected, got } => {
                write!(
                    f,
                    "deflate stream produced {got} bytes, short of the declared {expected}"
                )
            }
        }
    }
}

impl std::error::Error for InflateError {}

/// Why a texture description, layout or copy was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureError {
    /// The swizzle mode is not one GFX10 has.
    UnknownSwizzle { mode: u32 },
    /// A side is outside 1..=16384, the image descriptor's range.
    ExtentOutOfRange { width: u32, height: u32, depth: u32 },
    /// The mip count is outside 1..=16.
    BadMipCount { mips: u32 },
    /// Element bytes are not a power of two up to 16, or the block is not 1
    /// or 4.
    BadElement { element_bytes: u32, block: u32 },
    /// The sample count is not a power of two up to 8, or a multisampled
    /// layout is linear, not 2D, or has more than one mip.
    BadSamples { samples: u32 },
    /// The swizzle mode cannot address this dimension.
    ModeNotForDimension { mode: u32, dimension: Dimension },
    /// The pipe configuration has no swizzle row.
    UnknownPipeConfig { pipes_log2: u8, packers_log2: u8 },
    /// The pipe-bank XOR is not a multiple of 256 below the block size, or a
    /// non-XOR mode was given a nonzero one.
    BadPipeBankXor { value: u32 },
    /// The DXGI format has no layout here.
    UnknownFormat { dxgi: u32 },
    /// A valid layout this crate does not address.
    Unsupported { reason: Unsupported },
    /// The mip or slice is outside the layout.
    NoSuchSubresource { mip: u32, slice: u32 },
    /// A coordinate is outside its mip.
    OutsideMip { mip: u32, x: u32, y: u32, z: u32 },
    /// The tiled buffer is shorter than the subresource.
    TiledTooSmall { need: u64, got: usize },
    /// The linear rows buffer is shorter than the rows need.
    LinearTooSmall { need: usize, got: usize },
    /// A row pitch is smaller than one row's bytes.
    RowPitchTooSmall { need: usize, got: usize },
    /// A depth pitch would make a 3D texture's slices overlap.
    DepthPitchTooSmall { need: usize, got: usize },
    /// Pitch or size arithmetic overflowed.
    PitchOverflow,
}

/// A layout this crate sizes but does not address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    /// Multisampled layouts are sized but not addressed.
    Msaa,
}

impl fmt::Display for TextureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSwizzle { mode } => {
                write!(f, "swizzle mode {mode} is not a GFX10 mode")
            }
            Self::ExtentOutOfRange {
                width,
                height,
                depth,
            } => write!(
                f,
                "{width}x{height}x{depth} is outside GFX10's 1..=16384 per side"
            ),
            Self::BadMipCount { mips } => write!(f, "{mips} mips is outside 1..=16"),
            Self::BadElement {
                element_bytes,
                block,
            } => write!(
                f,
                "a {element_bytes}-byte element in a {block}x{block} block is not a GFX10 element"
            ),
            Self::BadSamples { samples } => {
                write!(f, "{samples} samples is not a supported sample count")
            }
            Self::ModeNotForDimension { mode, dimension } => write!(
                f,
                "swizzle mode {mode} cannot address a {dimension:?} texture"
            ),
            Self::UnknownPipeConfig {
                pipes_log2,
                packers_log2,
            } => write!(
                f,
                "no swizzle row for pipe configuration ({pipes_log2}, {packers_log2})"
            ),
            Self::BadPipeBankXor { value } => write!(
                f,
                "pipe-bank XOR {value:#x} must be a multiple of 256 below the block size, and 0 outside XOR modes"
            ),
            Self::UnknownFormat { dxgi } => write!(f, "DXGI format {dxgi} has no layout here"),
            Self::Unsupported { reason } => write!(f, "unsupported layout: {reason}"),
            Self::NoSuchSubresource { mip, slice } => {
                write!(f, "no mip {mip} of slice {slice}")
            }
            Self::OutsideMip { mip, x, y, z } => {
                write!(f, "({x}, {y}, {z}) is outside mip {mip}")
            }
            Self::TiledTooSmall { need, got } => {
                write!(f, "the tiled buffer has {got} bytes, {need} needed")
            }
            Self::LinearTooSmall { need, got } => {
                write!(f, "the linear buffer has {got} bytes, {need} needed")
            }
            Self::RowPitchTooSmall { need, got } => {
                write!(f, "row pitch {got} is smaller than a row's {need} bytes")
            }
            Self::DepthPitchTooSmall { need, got } => {
                write!(
                    f,
                    "depth pitch {got} is smaller than a slice's {need} bytes"
                )
            }
            Self::PitchOverflow => f.write_str("pitch arithmetic overflowed"),
        }
    }
}

impl std::error::Error for TextureError {}

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Msaa => f.write_str("multisample layouts are sized but not addressed"),
        }
    }
}

impl std::error::Error for Unsupported {}
