//! Typed failures of the copy-on-write overlay module.
//!
//! One enum covers the module. Later tasks add the variants their operations need; nothing here is a catch-all.

use std::error::Error;
use std::fmt;
use std::path::PathBuf;

use crate::overlay::winfs::RootIdentity;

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

/// The identity of a base directory: the volume serial and 64-bit file ID its root handle reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BaseIdentity {
    /// The volume serial number of the base directory.
    pub volume_serial: u32,
    /// The 64-bit file ID of the base directory.
    pub file_id: u64,
}

impl From<RootIdentity> for BaseIdentity {
    fn from(identity: RootIdentity) -> Self {
        Self {
            volume_serial: identity.volume_serial,
            file_id: identity.file_id,
        }
    }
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
    /// Another live holder owns the resource: a second session over the same overlay root, named by its session
    /// lock, or a conflicting live path lease, named by its title-relative path.
    Busy { path: PathBuf },
    /// No layer of the merged view has the requested name.
    NotFound { path: PathBuf },
    /// The name is visible in the merged view where absence was required, or publishing a staged file found its
    /// destination already occupied.
    AlreadyExists { path: PathBuf },
    /// A component of the requested path is a regular file, so the name cannot be followed as a directory.
    NotADirectory { path: PathBuf },
    /// The visible entry is a directory; this operation opens regular files only.
    NotAFile { path: PathBuf },
    /// The requested capability is not part of this format version. `detail` names the refused operation.
    Unsupported { path: PathBuf, detail: &'static str },
    /// The root record names a different base directory. `expected` is the recorded identity; `actual` is the base
    /// supplied now.
    BaseMismatch {
        expected: BaseIdentity,
        actual: BaseIdentity,
    },
    /// The overlay root is not this format, or its fixed version-1 metadata is inconsistent. `detail` names the
    /// rejected state.
    UnsupportedFormat { path: PathBuf, detail: &'static str },
    /// A checked entry, or a directory its validated relative path traverses, is a reparse point.
    ReparseEntry { path: PathBuf },
    /// A file that was opened for mutation has more than one hard link, so writing to it would write through a
    /// second name the overlay does not own.
    MultiLink { path: PathBuf, links: u32 },
    /// The staging area holds an object that this format cannot identify as unpublished staging work, so a reopen
    /// discarded nothing. `detail` names the refused form.
    StagingEntry { path: PathBuf, detail: &'static str },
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
            Self::Busy { path } => {
                write!(
                    f,
                    "{} is busy: another session or path lease holds it",
                    path.display()
                )
            }
            Self::NotFound { path } => {
                write!(f, "{} is not visible in the overlay", path.display())
            }
            Self::AlreadyExists { path } => {
                write!(f, "{} already exists in the overlay", path.display())
            }
            Self::NotADirectory { path } => write!(
                f,
                "{} names a path through a component that is a regular file",
                path.display()
            ),
            Self::NotAFile { path } => write!(f, "{} is a directory, not a file", path.display()),
            Self::Unsupported { path, detail } => {
                write!(f, "{} is not supported: {detail}", path.display())
            }
            Self::BaseMismatch { expected, actual } => write!(
                f,
                "the overlay was created for base volume {:08X} file {:016X}, but the base is volume {:08X} file {:016X}",
                expected.volume_serial, expected.file_id, actual.volume_serial, actual.file_id
            ),
            Self::UnsupportedFormat { path, detail } => {
                write!(
                    f,
                    "unsupported overlay state at {}: {detail}",
                    path.display()
                )
            }
            Self::ReparseEntry { path } => {
                write!(f, "{} is a reparse point", path.display())
            }
            Self::MultiLink { path, links } => write!(
                f,
                "{} has {links} hard links and cannot be mutated",
                path.display()
            ),
            Self::StagingEntry { path, detail } => {
                write!(
                    f,
                    "cannot discard staging entry {}: {detail}",
                    path.display()
                )
            }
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
