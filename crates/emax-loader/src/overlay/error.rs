//! Typed failures of the copy-on-write overlay module.
//!
//! One enum covers the module. Later tasks add the variants their operations need; nothing here is a catch-all.

use std::error::Error;
use std::fmt;
use std::path::PathBuf;

/// Why a title-relative path is not accepted by the overlay namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathFault {
    /// The path names nothing; the overlay namespace has no empty name.
    Empty,
    /// The path is rooted, a UNC share, a drive path or a device-namespace path.
    Rooted,
    /// A separator appears twice in a row, or the path ends with one.
    EmptyComponent,
    /// A component is `.`.
    DotComponent,
    /// A component is `..`, which would leave the title namespace.
    ParentComponent,
    /// A component contains `:`: an alternate data stream or an unrooted drive path.
    Colon,
    /// A component ends in a dot or a space, which Win32 strips before it reaches the filesystem.
    TrailingDotOrSpace,
    /// A character is not allowed in a Win32 file name.
    InvalidCharacter,
    /// A component is a reserved DOS device name, with or without an extension.
    ReservedName,
    /// A component or the whole path is longer than Win32 can address.
    TooLong,
}

/// Why a root or backing directory cannot support the overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackingFault {
    /// The path exists but is not a directory.
    NotDirectory,
    /// The directory, or one of the directories its path traverses, is a reparse point.
    ReparsePoint,
    /// The directory has case-sensitive names enabled, so the one case-insensitive identity does not hold.
    CaseSensitive,
}

/// A failure while validating a path, verifying a root or opening a checked entry.
#[derive(Debug)]
pub enum OverlayError {
    /// The path is not a supported title-relative path; `fault` names the rejected form and `path` is the input.
    InvalidPath { path: PathBuf, fault: PathFault },
    /// The path is a valid Win32 relative path, but one of its names has no representation in the overlay's
    /// case-insensitive identity, so the module cannot key a lease or marker by it.
    UnsupportedName { path: PathBuf },
    /// The requested name resolves to a different long name — an 8.3 short alias or another spelling the overlay must
    /// not key separately. `resolved` is the long name the opened handle reports.
    ShortNameAlias { path: PathBuf, resolved: PathBuf },
    /// The base and overlay roots are the same directory, or one contains the other by filesystem identity.
    RootOverlap { base: PathBuf, overlay: PathBuf },
    /// A root or backing directory is missing, is not a directory, is a reparse point or is case-sensitive.
    UnsupportedBacking { path: PathBuf, fault: BackingFault },
    /// A checked entry, or a directory its validated relative path traverses, is a reparse point.
    ReparseEntry { path: PathBuf },
    /// A file that was opened for mutation has more than one hard link, so writing to it would write through a
    /// second name the overlay does not own.
    MultiLink { path: PathBuf, links: u32 },
    /// A Win32 call failed; `operation` names the step, `path` the resource and `code` the Win32 error.
    Io {
        operation: &'static str,
        path: PathBuf,
        code: i32,
    },
}

impl fmt::Display for PathFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "the path is empty",
            Self::Rooted => "rooted, UNC, drive and device paths are not title-relative",
            Self::EmptyComponent => "a path component is empty",
            Self::DotComponent => "a `.` component does not name an entry",
            Self::ParentComponent => "a `..` component would leave the title namespace",
            Self::Colon => "a colon introduces a drive path or an alternate data stream",
            Self::TrailingDotOrSpace => {
                "Win32 strips a trailing dot or space, so the stored name would differ"
            }
            Self::InvalidCharacter => {
                "the component contains a character Win32 forbids in a file name"
            }
            Self::ReservedName => "the component is a reserved DOS device name",
            Self::TooLong => "the component or path is longer than Win32 accepts",
        })
    }
}

impl fmt::Display for BackingFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotDirectory => "it is not a directory",
            Self::ReparsePoint => "a reparse point is not supported",
            Self::CaseSensitive => "a case-sensitive directory is not supported",
        })
    }
}

impl fmt::Display for OverlayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath { path, fault } => {
                write!(f, "invalid title path {}: {fault}", path.display())
            }
            Self::UnsupportedName { path } => write!(
                f,
                "title path {} has a name the overlay cannot represent",
                path.display()
            ),
            Self::ShortNameAlias { path, resolved } => write!(
                f,
                "{} resolves to the different long name {}",
                path.display(),
                resolved.display()
            ),
            Self::RootOverlap { base, overlay } => write!(
                f,
                "base {} and overlay {} are the same directory or one contains the other",
                base.display(),
                overlay.display()
            ),
            Self::UnsupportedBacking { path, fault } => {
                write!(f, "unsupported backing {}: {fault}", path.display())
            }
            Self::ReparseEntry { path } => {
                write!(f, "{} is a reparse point", path.display())
            }
            Self::MultiLink { path, links } => write!(
                f,
                "{} has {links} hard links and cannot be mutated",
                path.display()
            ),
            Self::Io {
                operation,
                path,
                code,
            } => write!(
                f,
                "cannot {operation} {} (Win32 error {code})",
                path.display()
            ),
        }
    }
}

impl Error for OverlayError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        None
    }
}
