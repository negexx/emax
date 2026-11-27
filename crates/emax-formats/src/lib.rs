//! Console hardware data formats: zlib/BCPack decompression, texture detiling, XMA2.
//!
//! The `texture` module lays out, addresses, detiles and retiles GFX10.3
//! (RDNA2) textures. Its layouts and run copy are ported from VIctory
//! (github.com/fxceless/victory-fork, GPL-3.0-or-later), with changes and tests
//! from Belobug's fork and DexNom's XOR vectors. The swizzle tables are
//! generated from AMD's addrlib (MIT, as shipped in Mesa). The GF(2) address
//! form follows XCL's documentation; no XCL code is used.
#![deny(unsafe_op_in_unsafe_fn)]
#![forbid(unsafe_code)]

mod error;
mod texture;
mod zlib;

pub use error::{InflateError, TextureError, Unsupported};
pub use texture::{
    Desc, Dimension, Format, Layout, LinearRows, Mip, PipeConfig, Plane, Swizzle, Tail, Texture,
    TextureDesc, format,
};
pub use zlib::{Inflater, Progress, Wrapping, inflate_exact, inflate_raw_exact};
