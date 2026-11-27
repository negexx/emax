//! Console hardware data formats: zlib/BCPack decompression, texture detiling, XMA2.
#![deny(unsafe_op_in_unsafe_fn)]
#![forbid(unsafe_code)]

mod error;
mod texture;
mod zlib;

pub use error::InflateError;
pub use zlib::{Inflater, Progress, Wrapping, inflate_exact, inflate_raw_exact};
