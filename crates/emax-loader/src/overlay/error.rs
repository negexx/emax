//! Typed failures of the copy-on-write overlay module.
//!
//! One enum covers the module. Later tasks add the variants their operations need; nothing here is a catch-all.

use std::error::Error;
use std::fmt;
use std::path::PathBuf;

use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_DIR_NOT_EMPTY, ERROR_FILE_EXISTS,
    ERROR_FILE_NOT_FOUND, ERROR_FILENAME_EXCED_RANGE, ERROR_GEN_FAILURE, ERROR_INVALID_NAME,
    ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, ERROR_SHARING_VIOLATION,
};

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

/// A failure while validating a path, verifying a root or opening a checked entry. `path` fields keep the title path
/// for local diagnosis; `Display` and `Debug` never repeat it, because both can end up in a host diagnostic.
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
    /// A rename destination is visible in the merged view and the caller did not ask to replace it.
    TargetExists { path: PathBuf },
    /// A directory cannot be removed because its merged view still holds children.
    DirectoryNotEmpty { path: PathBuf },
    /// An operation argument is outside the values this version accepts. `detail` names the rejected argument.
    InvalidParameter { path: PathBuf, detail: &'static str },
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

impl OverlayError {
    /// The Win32 error a file hook reports for this failure.
    ///
    /// Every variant maps to the code the contract's callers expect: a missing name is `ERROR_FILE_NOT_FOUND`, a
    /// create-new collision stays `ERROR_FILE_EXISTS` (80), a rename destination that the caller did not allow
    /// replacing is `ERROR_ALREADY_EXISTS` (183), and an I/O failure keeps its own Win32 code.
    pub(crate) fn win32(&self) -> u32 {
        match self {
            Self::InvalidPath {
                fault: PathFault::TooLong,
                ..
            } => ERROR_FILENAME_EXCED_RANGE.0,
            Self::InvalidPath { .. } | Self::UnsupportedName { .. } => ERROR_INVALID_NAME.0,
            Self::NotFound { .. } => ERROR_FILE_NOT_FOUND.0,
            Self::AlreadyExists { .. } => ERROR_FILE_EXISTS.0,
            Self::TargetExists { .. } => ERROR_ALREADY_EXISTS.0,
            Self::DirectoryNotEmpty { .. } => ERROR_DIR_NOT_EMPTY.0,
            Self::InvalidParameter { .. } | Self::NotADirectory { .. } | Self::NotAFile { .. } => {
                ERROR_INVALID_PARAMETER.0
            }
            Self::Busy { .. } => ERROR_SHARING_VIOLATION.0,
            Self::Unsupported { .. } => ERROR_NOT_SUPPORTED.0,
            // Every I/O failure carries a Win32 code, with `ERROR_GEN_FAILURE` as the documented fallback.
            Self::Io { code, .. } => u32::try_from(*code).unwrap_or(ERROR_GEN_FAILURE.0),
            Self::ShortNameAlias { .. }
            | Self::RootOverlap { .. }
            | Self::UnsupportedBacking { .. }
            | Self::BaseMismatch { .. }
            | Self::UnsupportedFormat { .. }
            | Self::ReparseEntry { .. }
            | Self::MultiLink { .. }
            | Self::StagingEntry { .. } => ERROR_ACCESS_DENIED.0,
        }
    }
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
            Self::InvalidPath { fault, .. } => write!(f, "invalid title path: {fault}"),
            Self::UnsupportedName { .. } => {
                f.write_str("a title path has a name the overlay cannot represent")
            }
            Self::ShortNameAlias { .. } => {
                f.write_str("a title path resolves to a different long name")
            }
            Self::RootOverlap { .. } => f.write_str(
                "the base and overlay roots are the same directory or one contains the other",
            ),
            Self::UnsupportedBacking { fault, .. } => {
                write!(f, "unsupported backing: {fault}")
            }
            Self::Busy { .. } => {
                f.write_str("a title path is busy: another session or path lease holds it")
            }
            Self::NotFound { .. } => f.write_str("a title name is not visible in the overlay"),
            Self::AlreadyExists { .. } => f.write_str("a title name already exists in the overlay"),
            Self::TargetExists { .. } => {
                f.write_str("a rename destination already exists in the overlay")
            }
            Self::DirectoryNotEmpty { .. } => f.write_str("a directory still has visible children"),
            Self::InvalidParameter { detail, .. } => {
                write!(f, "an operation argument is not accepted: {detail}")
            }
            Self::NotADirectory { .. } => {
                f.write_str("a title path traverses a component that is a regular file")
            }
            Self::NotAFile { .. } => f.write_str("a title path names a directory, not a file"),
            Self::Unsupported { detail, .. } => {
                write!(
                    f,
                    "the requested overlay operation is not supported: {detail}"
                )
            }
            Self::BaseMismatch { expected, actual } => write!(
                f,
                "the overlay was created for base volume {:08X} file {:016X}, but the base is volume {:08X} file {:016X}",
                expected.volume_serial, expected.file_id, actual.volume_serial, actual.file_id
            ),
            Self::UnsupportedFormat { detail, .. } => {
                write!(f, "unsupported overlay state: {detail}")
            }
            Self::ReparseEntry { .. } => f.write_str("a title path traverses a reparse point"),
            Self::MultiLink { links, .. } => {
                write!(
                    f,
                    "a title path has {links} hard links and cannot be mutated"
                )
            }
            Self::StagingEntry { detail, .. } => {
                write!(f, "cannot discard a staging entry: {detail}")
            }
            Self::Io {
                operation, code, ..
            } => {
                write!(f, "cannot {operation} (Win32 error {code})")
            }
        }
    }
}

impl fmt::Debug for OverlayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath { fault, .. } => {
                f.debug_struct("InvalidPath").field("fault", fault).finish()
            }
            Self::UnsupportedName { .. } => f.debug_struct("UnsupportedName").finish(),
            Self::ShortNameAlias { .. } => f.debug_struct("ShortNameAlias").finish(),
            Self::RootOverlap { .. } => f.debug_struct("RootOverlap").finish(),
            Self::UnsupportedBacking { fault, .. } => f
                .debug_struct("UnsupportedBacking")
                .field("fault", fault)
                .finish(),
            Self::Busy { .. } => f.debug_struct("Busy").finish(),
            Self::NotFound { .. } => f.debug_struct("NotFound").finish(),
            Self::AlreadyExists { .. } => f.debug_struct("AlreadyExists").finish(),
            Self::TargetExists { .. } => f.debug_struct("TargetExists").finish(),
            Self::DirectoryNotEmpty { .. } => f.debug_struct("DirectoryNotEmpty").finish(),
            Self::InvalidParameter { detail, .. } => f
                .debug_struct("InvalidParameter")
                .field("detail", detail)
                .finish(),
            Self::NotADirectory { .. } => f.debug_struct("NotADirectory").finish(),
            Self::NotAFile { .. } => f.debug_struct("NotAFile").finish(),
            Self::Unsupported { detail, .. } => f
                .debug_struct("Unsupported")
                .field("detail", detail)
                .finish(),
            Self::BaseMismatch { expected, actual } => f
                .debug_struct("BaseMismatch")
                .field("expected", expected)
                .field("actual", actual)
                .finish(),
            Self::UnsupportedFormat { detail, .. } => f
                .debug_struct("UnsupportedFormat")
                .field("detail", detail)
                .finish(),
            Self::ReparseEntry { .. } => f.debug_struct("ReparseEntry").finish(),
            Self::MultiLink { links, .. } => {
                f.debug_struct("MultiLink").field("links", links).finish()
            }
            Self::StagingEntry { detail, .. } => f
                .debug_struct("StagingEntry")
                .field("detail", detail)
                .finish(),
            Self::Io {
                operation, code, ..
            } => f
                .debug_struct("Io")
                .field("operation", operation)
                .field("code", code)
                .finish(),
        }
    }
}

impl Error for OverlayError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        None
    }
}
