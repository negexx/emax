//! PE/COFF parsing with no OS calls.
#![deny(unsafe_op_in_unsafe_fn)]
#![forbid(unsafe_code)]

#[cfg(test)]
mod directory_tests;
mod error;
mod exceptions;
mod exports;
mod headers;
mod image;
mod imports;
mod load_config;
mod read;
mod relocs;
mod sections;
#[cfg(test)]
mod test_builder;
mod tls;

pub use emax_core::TitleVa;
pub use error::PeError;
pub use exceptions::{
    ChainedFunction, ExceptionSummary, RuntimeFunction, RuntimeFunctionTable, UnwindInfo,
};
pub use exports::Exports;
pub use headers::{DataDirectory, DirectoryIndex, Headers, Rva};
pub use image::{ImageLayout, MAX_IMAGE_BYTES, MAX_PREFIX_BYTES, PageSpan, PeImage, PePrefix};
pub use imports::{ImportEntry, ImportModule};
pub use load_config::{LoadConfig, UnsupportedLoadConfig};
pub use relocs::{MAX_RELOCATION_ENTRIES, RelocSummary, Relocation};
pub use sections::Section;
pub use tls::{MAX_TLS_BLOCK_BYTES, TlsInfo};
