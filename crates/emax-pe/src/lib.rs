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
mod read;
mod relocs;
mod sections;
#[cfg(test)]
mod test_builder;
mod tls;

pub use error::PeError;
pub use exceptions::ExceptionSummary;
pub use exports::Exports;
pub use headers::{DataDirectory, DirectoryIndex, Headers, Rva};
pub use image::PeImage;
pub use imports::{ImportEntry, ImportModule};
pub use relocs::{RelocSummary, Relocation};
pub use sections::Section;
pub use tls::TlsInfo;
