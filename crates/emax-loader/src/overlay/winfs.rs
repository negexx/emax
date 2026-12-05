//! Checked Windows filesystem access: verified roots, filesystem identity and checked entry handles.
//!
//! Verification happens on handles, not on paths alone: a root's type, file identity and long name are read from the
//! directory handle the check opened, and every entry's type, reparse attribute, link count and long name are read
//! from the same opened handle that the caller may mutate. The path-only attribute walk in front of an open exists to
//! refuse a reparse point in a traversed component before the filesystem follows it. Callers supply private roots that
//! exclude external mutation, which bounds the residual race between that walk and the open.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;

use windows::Win32::Foundation::{
    ERROR_SHARING_VIOLATION, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileCaseSensitiveInfo, GETFINALPATHNAMEBYHANDLE_FLAGS,
    GetFileInformationByHandle, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
    OPEN_EXISTING, VOLUME_NAME_DOS,
};
use windows::core::Error as WindowsError;

use crate::overlay::EntryKind;
use crate::overlay::error::{BackingFault, OverlayError};
use crate::overlay::path::{OverlayPath, ordinal_eq};

/// `FILE_CS_FLAG_CASE_SENSITIVE_DIR` (`winbase.h`): the directory has case-sensitive names enabled. The workspace
/// `windows` 0.62 bindings do not export this constant.
const FILE_CS_FLAG_CASE_SENSITIVE_DIR: u32 = 0x0000_0001;
/// `ERROR_GEN_FAILURE`: used only when a standard-library I/O error carries no Win32 code.
const ERROR_GEN_FAILURE: i32 = 31;
const SEPARATOR: u16 = b'\\' as u16;
const ALT_SEPARATOR: u16 = b'/' as u16;
/// `DELETE` (`winnt.h`): the access `DeleteFileW` and `MoveFileExW` request of the target they move or remove.
const FILE_DELETE_ACCESS: u32 = 0x0001_0000;
const VERBATIM_PREFIX: [u16; 4] = [SEPARATOR, SEPARATOR, b'?' as u16, SEPARATOR];
/// `\\?\UNC\`: the verbatim form of a UNC root. Stripping only [`VERBATIM_PREFIX`] would leave the relative
/// `UNC\server\share`, so the double separator must be restored in its place.
const VERBATIM_UNC_PREFIX: [u16; 8] = [
    SEPARATOR,
    SEPARATOR,
    b'?' as u16,
    SEPARATOR,
    b'U' as u16,
    b'N' as u16,
    b'C' as u16,
    SEPARATOR,
];

/// The identity of one directory: the volume serial and the 64-bit file ID a handle reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RootIdentity {
    pub(crate) volume_serial: u32,
    pub(crate) file_id: u64,
}

/// How a checked entry will be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryAccess {
    /// The handle only reads.
    Read,
    /// The handle may mutate the entry, so a multi-link file is refused.
    Mutate,
}

/// One directory whose type, long name and case mode were read from its own handle.
struct CheckedDir {
    /// The long name the opened handle reports. Later joins use this path, never the caller's spelling.
    path: PathBuf,
    identity: RootIdentity,
    /// Held for the life of the verified roots so the directory cannot be removed, renamed or replaced while the
    /// session lives; its identity stays pinned to this handle.
    handle: File,
}

/// The verified base and overlay roots. Opening creates nothing.
pub(crate) struct CheckedRoots {
    base: CheckedDir,
    overlay: CheckedDir,
}

impl CheckedRoots {
    /// Verifies two caller-created directories as the overlay's base and overlay roots.
    ///
    /// Both paths must exist, be real directories, avoid reparse points along their path, and have case-insensitive
    /// names. The long name each opened handle reports replaces the caller's spelling. The two directories must be
    /// distinct and must not contain one another by filesystem identity, which covers case aliases and path
    /// spellings that only look disjoint. No directory is created or changed.
    pub(crate) fn open(base: &Path, overlay: &Path) -> Result<Self, OverlayError> {
        let base = CheckedDir::open(base, "open the base root")?;
        let overlay = CheckedDir::open(overlay, "open the overlay root")?;
        if base.identity == overlay.identity
            || contains(&overlay, &base)?
            || contains(&base, &overlay)?
        {
            return Err(OverlayError::RootOverlap {
                base: base.path.clone(),
                overlay: overlay.path.clone(),
            });
        }
        Ok(Self { base, overlay })
    }

    /// The verified base directory path, in the long spelling its handle reports.
    pub(crate) fn base(&self) -> &Path {
        &self.base.path
    }

    /// The verified overlay directory path, in the long spelling its handle reports.
    pub(crate) fn overlay(&self) -> &Path {
        &self.overlay.path
    }

    /// The base directory's volume serial and file ID, for the versioned root record.
    pub(crate) fn base_identity(&self) -> RootIdentity {
        self.base.identity
    }

    /// The overlay directory's volume serial and file ID.
    pub(crate) fn overlay_identity(&self) -> RootIdentity {
        self.overlay.identity
    }

    /// Opens an entry under the base root read-only. The base layer never receives a writable handle.
    pub(crate) fn open_base(&self, path: &OverlayPath) -> Result<CheckedEntry, OverlayError> {
        open_checked(&self.base.path, path.as_relative_path(), EntryAccess::Read)
    }

    /// Opens an entry under the overlay root; only this tree may be opened for mutation.
    pub(crate) fn open_overlay(
        &self,
        path: &OverlayPath,
        access: EntryAccess,
    ) -> Result<CheckedEntry, OverlayError> {
        open_checked(&self.overlay.path, path.as_relative_path(), access)
    }
}

impl CheckedDir {
    fn open(path: &Path, operation: &'static str) -> Result<Self, OverlayError> {
        let path = std::path::absolute(path).map_err(|error| io_error(operation, path, &error))?;
        if let Some(ancestor) = reparse_ancestor(&path)? {
            return Err(OverlayError::UnsupportedBacking {
                path: ancestor,
                fault: BackingFault::ReparsePoint,
            });
        }
        let handle = open_path(
            &path,
            FILE_READ_ATTRIBUTES.0,
            FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0,
            operation,
        )?;
        let info = handle_info(&handle, &path, operation)?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
            return Err(OverlayError::UnsupportedBacking {
                path,
                fault: BackingFault::NotDirectory,
            });
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(OverlayError::UnsupportedBacking {
                path,
                fault: BackingFault::ReparsePoint,
            });
        }
        reject_case_sensitive(&handle, &path)?;
        let path = final_long_path(&handle, &path, operation)?;
        Ok(Self {
            path,
            identity: identity_from(&info),
            handle,
        })
    }
}

/// An entry opened through the checked path, with the type and link state its own handle reports.
pub(crate) struct CheckedEntry {
    file: File,
    kind: EntryKind,
    links: u32,
}

impl CheckedEntry {
    /// The opened handle. Reading through it does not reopen the path.
    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    /// The opened handle, for an operation that takes ownership.
    pub(crate) fn into_file(self) -> File {
        self.file
    }

    /// What the handle is: a regular file or a directory.
    pub(crate) fn kind(&self) -> EntryKind {
        self.kind
    }

    /// The hard-link count the handle reports.
    pub(crate) fn links(&self) -> u32 {
        self.links
    }
}

/// Opens `relative` under `root`, refusing reparse points and case-sensitive directories in every traversed
/// component and in the final entry.
///
/// After the open, the handle's long name must equal the requested path under the Windows ordinal case-insensitive
/// comparison. A component that resolves to a different long name — an 8.3 short alias, for example — is refused,
/// because the overlay must not key a second spelling of one file. A mutable open also refuses a file with more than
/// one hard link: a write through the handle would become visible through the other names, which the overlay does
/// not own.
pub(crate) fn open_checked(
    root: &Path,
    relative: &Path,
    access: EntryAccess,
) -> Result<CheckedEntry, OverlayError> {
    let path = root.join(relative);
    let operation = match access {
        EntryAccess::Read => "open a checked entry",
        EntryAccess::Mutate => "open a mutable checked entry",
    };
    if let Some(ancestor) = reparse_ancestor(&path)? {
        return Err(OverlayError::ReparseEntry { path: ancestor });
    }
    reject_case_sensitive_ancestors(root, relative)?;
    let desired_access = match access {
        EntryAccess::Read => GENERIC_READ.0,
        EntryAccess::Mutate => GENERIC_READ.0 | GENERIC_WRITE.0,
    };
    let file = match open_path(
        &path,
        desired_access,
        FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0,
        operation,
    ) {
        Ok(file) => file,
        Err(error) => {
            if is_absence(&error) {
                // An absent leaf never reaches `final_long_path`, so a short-name spelling of an
                // existing ancestor would otherwise be accepted as the identity for a new entry.
                check_ancestor_long_names(root, relative)?;
            }
            return Err(error);
        }
    };
    let info = handle_info(&file, &path, operation)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(OverlayError::ReparseEntry { path });
    }
    let resolved = final_long_path(&file, &path, operation)?;
    if !ordinal_eq(&comparable_path(&resolved), &comparable_path(&path)) {
        return Err(OverlayError::ShortNameAlias { path, resolved });
    }
    let kind = if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
        EntryKind::Directory
    } else {
        EntryKind::File
    };
    if kind == EntryKind::Directory {
        reject_case_sensitive(&file, &path)?;
    }
    if access == EntryAccess::Mutate && kind == EntryKind::File && info.nNumberOfLinks > 1 {
        return Err(OverlayError::MultiLink {
            path,
            links: info.nNumberOfLinks,
        });
    }
    Ok(CheckedEntry {
        file,
        kind,
        links: info.nNumberOfLinks,
    })
}

fn open_path(
    path: &Path,
    desired_access: u32,
    flags: u32,
    operation: &'static str,
) -> Result<File, OverlayError> {
    OpenOptions::new()
        .access_mode(desired_access)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .custom_flags(flags)
        .open(path)
        .map_err(|error| io_error(operation, path, &error))
}

fn handle_info(
    file: &File,
    path: &Path,
    operation: &'static str,
) -> Result<BY_HANDLE_FILE_INFORMATION, OverlayError> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle stays open for as long as `file` lives, and `info` is a live writable structure of the
    // exact type GetFileInformationByHandle writes.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|error| win32_error(operation, path, &error))?;
    Ok(info)
}

fn identity_from(info: &BY_HANDLE_FILE_INFORMATION) -> RootIdentity {
    RootIdentity {
        volume_serial: info.dwVolumeSerialNumber,
        file_id: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    }
}

/// The long name the opened handle reports, with the `\\?\` verbatim prefix removed for local paths.
fn final_long_path(
    file: &File,
    path: &Path,
    operation: &'static str,
) -> Result<PathBuf, OverlayError> {
    let flags = GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0);
    let mut empty: [u16; 0] = [];
    // SAFETY: the handle stays open for as long as `file` lives; an empty destination with a zero length asks for
    // the required size of the normalized DOS path.
    let needed =
        unsafe { GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut empty, flags) };
    if needed == 0 {
        return Err(last_error(operation, path));
    }
    let mut buffer = match usize::try_from(needed) {
        Ok(needed) => vec![0u16; needed],
        Err(_) => return Err(last_error(operation, path)),
    };
    // SAFETY: `buffer` holds exactly the unit count the first call reported for this handle and flag set.
    let written =
        unsafe { GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut buffer, flags) };
    let written = match usize::try_from(written) {
        Ok(written) if written > 0 && written <= buffer.len() => written,
        _ => return Err(last_error(operation, path)),
    };
    buffer.truncate(written);
    Ok(PathBuf::from(OsString::from_wide(&strip_verbatim(&buffer))))
}

/// A path in the form the long-name check compares: `\` separators, no verbatim prefix, no trailing separator
/// except at a drive root.
fn comparable_path(path: &Path) -> Vec<u16> {
    let units: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .map(|unit| {
            if unit == ALT_SEPARATOR {
                SEPARATOR
            } else {
                unit
            }
        })
        .collect();
    let mut units = strip_verbatim(&units);
    while units.len() > 3 && units.last() == Some(&SEPARATOR) {
        units.pop();
    }
    units
}

fn strip_verbatim(units: &[u16]) -> Vec<u16> {
    if units.starts_with(&VERBATIM_UNC_PREFIX) {
        let mut path = Vec::with_capacity(units.len());
        path.extend_from_slice(&[SEPARATOR, SEPARATOR]);
        path.extend_from_slice(&units[VERBATIM_UNC_PREFIX.len()..]);
        path
    } else if units.starts_with(&VERBATIM_PREFIX) {
        units[VERBATIM_PREFIX.len()..].to_vec()
    } else {
        units.to_vec()
    }
}

/// Whether a failed checked open means the requested name is absent.
fn is_absence(error: &OverlayError) -> bool {
    matches!(error, OverlayError::Io { code: 2 | 3, .. })
}

/// Refuses a mutation whose exact visible file still has a live handle.
///
/// The overlay's own leases cover its handles, but a CRT stream holds only a plain native handle, so `root/relative` —
/// the winning layer's exact file — is opened with `DELETE` access and an empty share mode. `FILE_FLAG_OPEN_REPARSE_POINT`
/// makes the open land on the entry itself, never on a reparse target: every other overlay open refuses reparse points,
/// and following one here would test (and briefly open with delete access) a file outside both roots. Only
/// `ERROR_SHARING_VIOLATION` is a live-handle signal, so a missing or denied name proceeds as before, and the probe's
/// own handle closes on every path.
///
/// The probe is deliberately stricter than native for a holder that shares delete. Native `DeleteFileW` opens the name
/// sharing read, write and delete, so a `GENERIC_READ` handle opened with
/// `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` is deleted successfully; the probe's share-0 `DELETE` open
/// against that same holder fails with 32. Every overlay CRT stream is such a share-read/write/delete holder: the
/// hooked original is closed at open and UCRT's duplicate inherits the overlay's share mode. Losing a stream's later
/// writes is judged worse than refusing, so the stricter probe is an owner-approved deviation and its share mode must
/// not be relaxed to match native.
pub(crate) fn probe_live_handle(
    root: &Path,
    relative: &Path,
    path: &OverlayPath,
) -> Result<(), OverlayError> {
    let target = root.join(relative);
    let wide = verbatim_wide_path(&target);
    // SAFETY: `wide` is a null-terminated UTF-16 copy of a live path that outlives the call, the optional pointers are
    // null, and the empty share mode refuses a live handle whether or not it shares delete. `DELETE` access is the
    // right native Windows checks for the delete and rename; requesting it mutates nothing. The reparse flag opens the
    // link itself, so a symlink or junction entry is never followed to a target outside the roots.
    let handle = unsafe {
        kernel32::CreateFileW(
            wide.as_ptr(),
            FILE_DELETE_ACCESS,
            0,
            ptr::null(),
            OPEN_EXISTING.0,
            FILE_FLAG_OPEN_REPARSE_POINT.0,
            HANDLE(ptr::null_mut()),
        )
    };
    if handle.is_invalid() {
        // SAFETY: GetLastError reads only the calling thread's error code.
        let code = unsafe { GetLastError() }.0 as i32;
        if code == ERROR_SHARING_VIOLATION.0 as i32 {
            return Err(OverlayError::Busy {
                path: path.as_relative_path().to_path_buf(),
            });
        }
        return Ok(());
    }
    // SAFETY: `CreateFileW` just returned a live handle this call owns; `OwnedHandle` becomes its only owner and
    // dropping it closes the handle exactly once.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    drop(handle);
    Ok(())
}

/// A null-terminated `\\?\` path, so a root longer than `MAX_PATH` is still addressed by the probe.
fn verbatim_wide_path(path: &Path) -> Vec<u16> {
    const VERBATIM: [u16; 4] = [SEPARATOR, SEPARATOR, b'?' as u16, SEPARATOR];
    let units: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .map(|unit| {
            if unit == ALT_SEPARATOR {
                SEPARATOR
            } else {
                unit
            }
        })
        .collect();
    let mut wide = Vec::with_capacity(units.len() + VERBATIM.len() + 6);
    if units.starts_with(&VERBATIM) {
        wide.extend_from_slice(&units);
    } else if units.starts_with(&[SEPARATOR, SEPARATOR]) {
        wide.extend_from_slice(&VERBATIM);
        wide.extend_from_slice(&[b'U' as u16, b'N' as u16, b'C' as u16, SEPARATOR]);
        wide.extend_from_slice(&units[2..]);
    } else {
        wide.extend_from_slice(&VERBATIM);
        wide.extend_from_slice(&units);
    }
    wide.push(0);
    wide
}

/// The raw `CreateFileW` the probe uses, which the `OpenOptions`-based checked open cannot express with share mode 0.
mod kernel32 {
    use std::ffi::c_void;

    use windows::Win32::Foundation::HANDLE;

    windows::core::link!("kernel32.dll" "system" fn CreateFileW(
        lpfilename: *const u16,
        dwdesiredaccess: u32,
        dwsharemode: u32,
        lpsecurityattributes: *const c_void,
        dwcreationdisposition: u32,
        dwflagsandattributes: u32,
        htemplatefile: HANDLE,
    ) -> HANDLE);
}

/// Validates the long-name identity of every existing ancestor of an absent final path.
///
/// A missing leaf is never opened, so its handle cannot report the long path. Without this walk a
/// short-name spelling of an existing directory could become the overlay identity for a new entry.
fn check_ancestor_long_names(root: &Path, relative: &Path) -> Result<(), OverlayError> {
    let components: Vec<_> = relative.components().collect();
    let mut current = root.to_path_buf();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        current.push(component.as_os_str());
        let file = match open_path(
            &current,
            FILE_READ_ATTRIBUTES.0,
            FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0,
            "open a checked ancestor",
        ) {
            Ok(file) => file,
            Err(error) if is_absence(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        let resolved = final_long_path(&file, &current, "open a checked ancestor")?;
        if !ordinal_eq(&comparable_path(&resolved), &comparable_path(&current)) {
            return Err(OverlayError::ShortNameAlias {
                path: current,
                resolved,
            });
        }
    }
    Ok(())
}

/// Whether an ancestor directory of `path` is a reparse point, returned so the caller can name it in the error.
///
/// Components are checked root-to-leaf. Leaf-to-root would report a missing descendant before seeing a reparse
/// point closer to the root, turning a typed link refusal into an absence or I/O error.
fn reparse_ancestor(path: &Path) -> Result<Option<PathBuf>, OverlayError> {
    let mut ancestors: Vec<&Path> = path
        .ancestors()
        .skip(1)
        .filter(|ancestor| !ancestor.as_os_str().is_empty())
        .collect();
    ancestors.reverse();
    for ancestor in ancestors {
        if path_attributes(ancestor)? & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Ok(Some(ancestor.to_path_buf()));
        }
    }
    Ok(None)
}

/// The attributes of `path` itself; the final component is not followed if it is a reparse point. The standard
/// library opens long paths with the verbatim prefix, so the path is not limited to `MAX_PATH` here.
fn path_attributes(path: &Path) -> Result<u32, OverlayError> {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.file_attributes())
        .map_err(|error| io_error("read file attributes", path, &error))
}

/// Refuses case-sensitive name resolution in the root and in every directory the relative path traverses.
///
/// A component that is not a directory has no case mode to query; the checked open below it, or the caller's
/// blocking-file check, reports the file collision or absence through its normal path.
fn reject_case_sensitive_ancestors(root: &Path, relative: &Path) -> Result<(), OverlayError> {
    reject_case_sensitive_dir(root)?;
    let components: Vec<_> = relative.components().collect();
    let mut current = root.to_path_buf();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        current.push(component.as_os_str());
        reject_case_sensitive_dir(&current)?;
    }
    Ok(())
}

fn reject_case_sensitive_dir(path: &Path) -> Result<(), OverlayError> {
    let handle = open_path(
        path,
        FILE_READ_ATTRIBUTES.0,
        FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0,
        "query directory case sensitivity",
    )?;
    let info = handle_info(&handle, path, "query directory case sensitivity")?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        return Ok(());
    }
    reject_case_sensitive(&handle, path)
}

fn reject_case_sensitive(file: &File, path: &Path) -> Result<(), OverlayError> {
    let mut info = FILE_CASE_SENSITIVE_INFO::default();
    // SAFETY: the handle stays open for as long as `file` lives, and `info` is exactly the buffer size the
    // FileCaseSensitiveInfo class writes.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileCaseSensitiveInfo,
            ptr::from_mut(&mut info).cast(),
            size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    }
    .map_err(|error| win32_error("query directory case sensitivity", path, &error))?;
    if info.Flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR != 0 {
        return Err(OverlayError::UnsupportedBacking {
            path: path.to_path_buf(),
            fault: BackingFault::CaseSensitive,
        });
    }
    Ok(())
}

/// Whether `container` is an ancestor of `descendant` by filesystem identity rather than by path spelling.
fn contains(container: &CheckedDir, descendant: &CheckedDir) -> Result<bool, OverlayError> {
    for ancestor in descendant.path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        let handle = open_path(
            ancestor,
            FILE_READ_ATTRIBUTES.0,
            FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0,
            "open a root ancestor",
        )?;
        let info = handle_info(&handle, ancestor, "open a root ancestor")?;
        if identity_from(&info) == container.identity {
            return Ok(true);
        }
    }
    Ok(false)
}

fn io_error(operation: &'static str, path: &Path, error: &std::io::Error) -> OverlayError {
    OverlayError::Io {
        operation,
        path: path.to_path_buf(),
        code: error.raw_os_error().unwrap_or(ERROR_GEN_FAILURE),
    }
}

fn win32_error(operation: &'static str, path: &Path, error: &WindowsError) -> OverlayError {
    OverlayError::Io {
        operation,
        path: path.to_path_buf(),
        code: win32_code(error),
    }
}

fn last_error(operation: &'static str, path: &Path) -> OverlayError {
    // SAFETY: GetLastError takes no pointer arguments and reads only the calling thread's error code.
    let code = unsafe { GetLastError() }.0 as i32;
    OverlayError::Io {
        operation,
        path: path.to_path_buf(),
        code,
    }
}

/// The Win32 error inside a `windows` error, which wraps Win32 codes as `HRESULT_FROM_WIN32`.
fn win32_code(error: &WindowsError) -> i32 {
    let hresult = error.code().0 as u32;
    if hresult & 0xFFFF_0000 == 0x8007_0000 {
        (hresult & 0xFFFF) as i32
    } else {
        hresult as i32
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;
    use crate::overlay::test_support::{TempTree, manifest, short_path};

    fn parse(input: &str) -> OverlayPath {
        match OverlayPath::parse(Path::new(input)) {
            Ok(path) => path,
            Err(error) => panic!("{input:?} should be a valid title path: {error}"),
        }
    }

    fn opened(result: Result<CheckedEntry, OverlayError>, what: &str) -> CheckedEntry {
        match result {
            Ok(entry) => entry,
            Err(error) => panic!("{what} should open: {error}"),
        }
    }

    fn refused(result: Result<CheckedEntry, OverlayError>, what: &str) -> OverlayError {
        match result {
            Ok(entry) => panic!("{what} should be refused, opened a {:?}", entry.kind()),
            Err(error) => error,
        }
    }

    fn read_entry(entry: CheckedEntry) -> Vec<u8> {
        let mut file = entry.into_file();
        let mut bytes = Vec::new();
        if let Err(error) = file.read_to_end(&mut bytes) {
            panic!("reading the opened entry failed: {error}");
        }
        bytes
    }

    #[test]
    fn verbatim_unc_prefixes_restore_the_unc_root() {
        let wide = |text: &str| text.encode_utf16().collect::<Vec<u16>>();

        assert_eq!(
            strip_verbatim(&wide(r"\\?\UNC\server\share\base")),
            wide(r"\\server\share\base")
        );
        assert_eq!(
            strip_verbatim(&wide(r"\\?\UNC\server\share")),
            wide(r"\\server\share")
        );
        assert_eq!(strip_verbatim(&wide(r"\\?\C:\base")), wide(r"C:\base"));
        assert_eq!(strip_verbatim(&wide(r"C:\base")), wide(r"C:\base"));
    }

    #[test]
    fn roots_reject_overlap_before_creating_state() {
        let tree = TempTree::new("roots");
        let base = tree.dir("base");
        tree.file("base/data.bin", b"base bytes");
        let overlay = tree.dir("overlay");
        let outside = tree.dir("outside");
        let sentinel = tree.off_root_sentinel();
        tree.dir("base/inner-overlay");
        tree.dir("outer/base");
        tree.dir("outside/overlay");
        tree.junction("outside", "base/junction");

        let roots = match CheckedRoots::open(&base, &overlay) {
            Ok(roots) => roots,
            Err(error) => panic!("the fixture roots are disjoint and plain: {error}"),
        };
        assert_ne!(
            roots.base_identity(),
            roots.overlay_identity(),
            "the two roots have distinct filesystem identities"
        );
        assert_ne!(
            roots.base_identity().volume_serial,
            0,
            "the base volume serial is recorded"
        );
        assert_ne!(
            roots.base_identity().file_id,
            0,
            "the base file ID is recorded"
        );
        assert_ne!(roots.overlay_identity().volume_serial, 0);
        assert_ne!(roots.overlay_identity().file_id, 0);

        let before = tree.manifest("");
        let outside_before = manifest(&outside);

        fn overlap(result: Result<CheckedRoots, OverlayError>, case: &str) {
            match result {
                Err(OverlayError::RootOverlap { .. }) => {}
                Ok(_) => panic!("{case} must be refused as overlapping roots"),
                Err(other) => panic!("{case} must be a root overlap, got {other}"),
            }
        }

        overlap(CheckedRoots::open(&base, &base), "the same root");
        overlap(
            CheckedRoots::open(&base, &tree.join("BASE")),
            "a case alias of the same root",
        );
        overlap(
            CheckedRoots::open(&base, &base.join("inner-overlay")),
            "an overlay inside the base",
        );
        overlap(
            CheckedRoots::open(&tree.join("outer/base"), &tree.join("outer")),
            "a base inside the overlay",
        );

        match CheckedRoots::open(&base, &base.join("junction").join("overlay")) {
            Err(OverlayError::UnsupportedBacking {
                fault: BackingFault::ReparsePoint,
                ..
            }) => {}
            Ok(_) => panic!("an overlay root reached through a junction must be refused"),
            Err(other) => panic!(
                "an overlay root reached through a junction must be an unsupported backing, got {other}"
            ),
        }

        let missing = tree.join("missing-overlay");
        match CheckedRoots::open(&base, &missing) {
            Err(OverlayError::Io { .. }) => {}
            Ok(_) => panic!("a missing overlay root must not be created or accepted"),
            Err(other) => panic!("a missing overlay root must be a typed I/O failure, got {other}"),
        }
        assert!(
            !missing.exists(),
            "checking roots must not create the overlay directory"
        );

        assert_eq!(
            tree.read("outside/sentinel.txt"),
            sentinel,
            "the off-root sentinel bytes are untouched"
        );
        assert_eq!(
            manifest(&outside),
            outside_before,
            "the off-root tree is unchanged"
        );
        assert_eq!(
            tree.manifest(""),
            before,
            "no refused root check may create or change anything"
        );
    }

    #[test]
    fn roots_reject_unsupported_shapes() {
        let tree = TempTree::new("root-shapes");
        let base = tree.dir("base");
        let overlay = tree.dir("overlay");
        tree.file("flat.txt", b"not a directory");
        tree.dir("real/base-real");
        tree.junction("real", "hop");
        tree.junction("base", "base-link");

        match CheckedRoots::open(&tree.join("hop/base-real"), &overlay) {
            Err(OverlayError::UnsupportedBacking {
                fault: BackingFault::ReparsePoint,
                ..
            }) => {}
            Ok(_) => panic!("a base reached through a junction ancestor must be refused"),
            Err(other) => panic!(
                "a base reached through a junction ancestor must be an unsupported backing, got {other}"
            ),
        }
        match CheckedRoots::open(&tree.join("base-link"), &overlay) {
            Err(OverlayError::UnsupportedBacking {
                fault: BackingFault::ReparsePoint,
                ..
            }) => {}
            Ok(_) => panic!("a root that is itself a reparse point must be refused"),
            Err(other) => panic!("a reparse root must be an unsupported backing, got {other}"),
        }
        match CheckedRoots::open(&tree.join("flat.txt"), &overlay) {
            Err(OverlayError::UnsupportedBacking {
                fault: BackingFault::NotDirectory,
                ..
            }) => {}
            Ok(_) => panic!("a file cannot be a base root"),
            Err(other) => panic!("a file root must be unsupported as a non-directory, got {other}"),
        }
        match CheckedRoots::open(&base, &tree.join("flat.txt")) {
            Err(OverlayError::UnsupportedBacking {
                fault: BackingFault::NotDirectory,
                ..
            }) => {}
            Ok(_) => panic!("a file cannot be an overlay root"),
            Err(other) => panic!("a file overlay root must be a non-directory, got {other}"),
        }
    }

    #[test]
    fn checked_entries_refuse_reparse_points_and_mutable_hard_links() {
        let tree = TempTree::new("entries");
        let base = tree.dir("base");
        tree.dir("overlay");
        let outside = tree.dir("outside");
        let sentinel = tree.off_root_sentinel();
        tree.dir("base/dir");
        tree.file("base/dir/plain.txt", b"plain contents");
        tree.file("base/linked.txt", b"multi link contents");
        tree.hard_link("base/linked.txt", "base/linked-hard.txt");
        tree.file("base/copied.bin", b"base copied contents");
        tree.junction("outside", "base/linkdir");
        tree.junction("outside", "base/dir/linkdir");
        let symlink_created =
            tree.try_symlink_file("outside/sentinel.txt", "base/outside-link.txt");
        tree.dir("overlay/dir");
        tree.file("overlay/dir/plain.txt", b"overlay plain contents");
        tree.file("overlay/linked.txt", b"overlay multi link contents");
        tree.hard_link("overlay/linked.txt", "overlay/linked-hard.txt");
        tree.dir("overlay/data");
        tree.hard_link("base/copied.bin", "overlay/data/copied.bin");
        tree.junction("outside", "overlay/linkdir");
        tree.junction("outside", "overlay/dir/linkdir");

        let before = tree.manifest("");
        let outside_before = manifest(&outside);

        let roots = match CheckedRoots::open(&base, &tree.join("overlay")) {
            Ok(roots) => roots,
            Err(error) => panic!("the fixture roots are disjoint and plain: {error}"),
        };

        let plain = opened(
            roots.open_base(&parse(r"dir\plain.txt")),
            "a plain base file",
        );
        assert_eq!(plain.kind(), EntryKind::File);
        assert_eq!(plain.links(), 1);
        assert_eq!(read_entry(plain), b"plain contents");

        let directory = opened(roots.open_base(&parse("dir")), "a plain base directory");
        assert_eq!(directory.kind(), EntryKind::Directory);

        for (path, case) in [
            (r"linkdir", "a junction as the final component"),
            (
                r"linkdir\sentinel.txt",
                "a junction in a traversed component",
            ),
            (
                r"dir\linkdir\sentinel.txt",
                "a junction below a traversed component",
            ),
            (
                r"linkdir\missing\child.txt",
                "a missing descendant below a junction",
            ),
        ] {
            match refused(roots.open_base(&parse(path)), case) {
                OverlayError::ReparseEntry { .. } => {}
                other => panic!("{case} must be a reparse refusal, got {other}"),
            }
        }
        if symlink_created {
            match refused(
                roots.open_base(&parse("outside-link.txt")),
                "a file symlink",
            ) {
                OverlayError::ReparseEntry { .. } => {}
                other => panic!("a file symlink must be a reparse refusal, got {other}"),
            }
        }

        let read_link = opened(
            roots.open_base(&parse("linked.txt")),
            "a multi-link base file for reading",
        );
        assert_eq!(read_link.links(), 2);
        assert_eq!(read_entry(read_link), b"multi link contents");

        let overlay_plain = opened(
            roots.open_overlay(&parse(r"dir\plain.txt"), EntryAccess::Mutate),
            "a single-link overlay file",
        );
        assert_eq!(overlay_plain.kind(), EntryKind::File);
        assert_eq!(overlay_plain.links(), 1);
        match refused(
            roots.open_overlay(&parse("linked.txt"), EntryAccess::Mutate),
            "a mutable overlay multi-link file",
        ) {
            OverlayError::MultiLink { links, .. } => assert_eq!(links, 2),
            other => panic!("a mutable hard link must be refused, got {other}"),
        }
        // The writable overlay tree is `data` under the overlay root, which is the directory the production write
        // path passes to `open_checked`; a link there shares its base link count.
        let data = roots.overlay().join("data");
        match refused(
            open_checked(&data, Path::new("copied.bin"), EntryAccess::Mutate),
            "a mutable overlay hard link to a base file",
        ) {
            OverlayError::MultiLink { links, .. } => assert_eq!(links, 2),
            other => panic!("a cross-layer hard link must be refused, got {other}"),
        }
        for (path, case) in [
            (r"linkdir", "an overlay junction as the final component"),
            (
                r"dir\linkdir\sentinel.txt",
                "an overlay junction in a traversed component",
            ),
        ] {
            match refused(roots.open_overlay(&parse(path), EntryAccess::Mutate), case) {
                OverlayError::ReparseEntry { .. } => {}
                other => panic!("{case} must be a reparse refusal, got {other}"),
            }
        }

        assert_eq!(
            tree.read("outside/sentinel.txt"),
            sentinel,
            "the off-root sentinel bytes are untouched"
        );
        assert_eq!(
            manifest(&outside),
            outside_before,
            "the off-root tree is unchanged"
        );
        assert_eq!(
            tree.manifest(""),
            before,
            "no refused entry open may change the fixture"
        );
        assert_eq!(
            tree.read("base/copied.bin"),
            b"base copied contents",
            "the base bytes behind the cross-layer hard link are unchanged"
        );
    }

    #[test]
    fn checked_entries_refuse_case_sensitive_subdirectories() {
        let tree = TempTree::new("case-sensitive");
        let base = tree.dir("base");
        let overlay = tree.dir("overlay");
        tree.dir("base/case-dir");
        if !tree.set_case_sensitive("base/case-dir") {
            return;
        }
        tree.file("base/case-dir/child.txt", b"child contents");

        let roots = match CheckedRoots::open(&base, &overlay) {
            Ok(roots) => roots,
            Err(error) => panic!("the fixture roots are plain: {error}"),
        };
        match refused(
            roots.open_base(&parse("case-dir")),
            "a case-sensitive directory as the final entry",
        ) {
            OverlayError::UnsupportedBacking {
                fault: BackingFault::CaseSensitive,
                ..
            } => {}
            other => panic!("a case-sensitive final directory must be unsupported, got {other}"),
        }
        match refused(
            roots.open_base(&parse(r"case-dir\child.txt")),
            "an entry below a case-sensitive directory",
        ) {
            OverlayError::UnsupportedBacking {
                fault: BackingFault::CaseSensitive,
                ..
            } => {}
            other => panic!("a case-sensitive subdirectory must be unsupported, got {other}"),
        }
    }

    #[test]
    fn roots_refuse_case_sensitive_directories() {
        let tree = TempTree::new("case-root");
        let base = tree.dir("base");
        let overlay = tree.dir("overlay");
        if !tree.set_case_sensitive("base") {
            return;
        }
        let result = CheckedRoots::open(&base, &overlay);
        assert!(
            tree.clear_case_sensitive("base"),
            "the case-sensitivity flag is restored before the fixture is dropped"
        );
        match result {
            Err(OverlayError::UnsupportedBacking {
                fault: BackingFault::CaseSensitive,
                ..
            }) => {}
            Ok(_) => panic!("a case-sensitive base root must be refused"),
            Err(other) => panic!("a case-sensitive base root must be unsupported, got {other}"),
        }
    }

    #[test]
    fn checked_entries_refuse_short_name_aliases() {
        let tree = TempTree::new("short-names");
        let base = tree.dir("base");
        let overlay = tree.dir("overlay");
        let long = tree.file(
            "base/a-very-long-name-that-needs-an-eight-dot-three-alias.txt",
            b"long name contents",
        );
        let Some(short) = short_path(&long) else {
            return;
        };
        let Some(short_base) = short_path(&base) else {
            return;
        };
        if ordinal_eq(&comparable_path(&short), &comparable_path(&long)) {
            return;
        }
        let Ok(short_relative) = short.strip_prefix(&short_base) else {
            return;
        };
        let Ok(alias) = OverlayPath::parse(short_relative) else {
            return;
        };

        let roots = match CheckedRoots::open(&base, &overlay) {
            Ok(roots) => roots,
            Err(error) => panic!("the fixture roots are plain: {error}"),
        };
        match refused(roots.open_base(&alias), "an eight-dot-three alias") {
            OverlayError::ShortNameAlias { path, resolved } => {
                assert_ne!(path, resolved, "the refused alias names the long spelling");
            }
            other => panic!("an eight-dot-three alias must be refused, got {other}"),
        }
    }

    #[test]
    fn checked_entries_refuse_short_name_ancestors_for_an_absent_leaf() {
        let tree = TempTree::new("short-ancestor");
        let base = tree.dir("base");
        let overlay = tree.dir("overlay");
        let long_dir = tree.dir("base/LongDirectoryName");
        let Some(short_dir) = short_path(&long_dir) else {
            return;
        };
        let Some(short_base) = short_path(&base) else {
            return;
        };
        if ordinal_eq(&comparable_path(&short_dir), &comparable_path(&long_dir)) {
            return;
        }
        let Ok(short_relative) = short_dir.strip_prefix(&short_base) else {
            return;
        };
        let Some(target) = OverlayPath::parse(&short_relative.join("missing.bin")).ok() else {
            return;
        };

        let roots = match CheckedRoots::open(&base, &overlay) {
            Ok(roots) => roots,
            Err(error) => panic!("the fixture roots are plain: {error}"),
        };
        match refused(
            roots.open_base(&target),
            "an absent leaf below a short-name ancestor",
        ) {
            OverlayError::ShortNameAlias { path, resolved } => {
                assert_ne!(
                    path, resolved,
                    "the refused ancestor names the long spelling"
                );
            }
            other => panic!("a short-name ancestor must be refused, got {other}"),
        }
    }

    #[test]
    fn probe_live_handle_does_not_follow_a_symlink() {
        use std::os::windows::fs::OpenOptionsExt;

        let tree = TempTree::new("probe-symlink");
        let base = tree.dir("base");
        tree.file("outside/target.bin", b"outside target bytes");
        if !tree.try_symlink_file("outside/target.bin", "base/link.bin") {
            eprintln!(
                "probe_live_handle_does_not_follow_a_symlink: not exercised (no privilege to create a file symlink)"
            );
            return;
        }

        // An independent share-0 holder on the symlink's target: the case the probe must not see through the link.
        let held = match std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(tree.join("outside/target.bin"))
        {
            Ok(file) => file,
            Err(error) => panic!("holding the symlink target should succeed: {error}"),
        };

        assert!(
            probe_live_handle(&base, Path::new("link.bin"), &parse("link.bin")).is_ok(),
            "nothing holds the symlink itself, so the probe must not follow it to the target"
        );

        drop(held);
        assert_eq!(
            tree.read("outside/target.bin"),
            b"outside target bytes",
            "the probe never deletes or changes anything outside the tree"
        );
    }
}
