//! Archive, compression and texture format readers.
#![deny(unsafe_op_in_unsafe_fn)]
#![forbid(unsafe_code)]

mod error;
mod zlib;

pub use error::InflateError;
pub use zlib::{inflate_exact, inflate_raw_exact};
