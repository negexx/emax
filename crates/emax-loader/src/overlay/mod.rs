//! Copy-on-write overlay for a title's install.
//!
//! The namespace is a validated relative title path with one Windows-compatible case-insensitive name identity.
//! Roots are verified by filesystem identity before any state exists, and every entry is opened through a checked
//! path that refuses reparse points and mutable multi-link files. Session state, resolution, leases, copy-up,
//! whiteouts and enumeration build on these primitives in later tasks.

mod directory;
mod error;
mod lease;
mod path;
#[cfg(test)]
mod recovery_tests;
mod resolve;
mod store;
#[cfg(test)]
pub(crate) mod test_support;
#[allow(dead_code)] // Consumed by the session, resolver, writer and directory tasks.
mod winfs;
mod write;

pub use directory::DirectoryEntry;
pub use error::{BackingFault, BaseIdentity, OverlayError, PathFault};
pub use path::OverlayPath;
pub use resolve::OverlayFile;
pub use store::Overlay;
pub use write::{FileInfo, WriteAccess, WriteDisposition};

/// What a visible entry is: a regular file or a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
}
