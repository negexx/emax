//! Whiteouts, file deletion, directory creation and merged listing over the overlay namespace.
//!
//! A deletion publishes an exact empty marker under `whiteouts` before it removes a shadowing overlay file, so an
//! interrupted or failed removal keeps the previous overlay entry visible and the base hidden afterwards. Creation
//! materializes only the overlay directories the new name needs, never the base children. Listing merges the
//! immediate children of the overlay data area and the base by one name identity, with the overlay entry and its
//! spelling winning, exact markers filtering base names, and a deterministic order for a quiescent directory.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, MOVE_FILE_FLAGS, MoveFileExW,
};
use windows::core::PCWSTR;

use crate::overlay::EntryKind;
use crate::overlay::error::OverlayError;
use crate::overlay::path::OverlayPath;
use crate::overlay::resolve::{
    ResolvedEntry, is_absence, lookup, resolve, resolve_base, whiteout_marker,
};
use crate::overlay::store::scan_probe::{self, ScanArea};
use crate::overlay::store::{Overlay, Session};
use crate::overlay::winfs::{EntryAccess, open_checked, probe_live_handle};

const ERROR_GEN_FAILURE: i32 = 31;
const ERROR_ALREADY_EXISTS: i32 = 183;
/// `ERROR_DIR_NOT_EMPTY`: the directory still holds a child when the filesystem removal runs.
const ERROR_DIR_NOT_EMPTY: i32 = 145;
/// `ERROR_DIRECTORY`: the path names a regular file where a directory enumeration was requested.
const ERROR_DIRECTORY: i32 = 267;
/// How many staging names one marker publication tries before it reports the collision.
const STAGING_ATTEMPTS: u32 = 8;
/// The internal sentinel recording a directory's own whiteout inside the marker container its children need.
///
/// A trailing dot is not a valid title component, so [`OverlayPath::parse`] refuses every name that could equal it
/// and no child marker can collide with it. Win32 strips a trailing dot from an ordinary path, so the sentinel is
/// created and inspected through its `\\?\` extended path, which preserves the name.
const DIRECTORY_MARKER_NAME: &str = ".emax-dir-marker.";

static NEXT_STAGED: AtomicU64 = AtomicU64::new(0);

/// One immediate child of a listed directory: its visible long name and kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    /// The long spelling of the visible winner.
    pub name: String,
    /// Whether the visible winner is a regular file or a directory.
    pub kind: EntryKind,
}

impl Overlay {
    /// Deletes a visible regular file through the merged view.
    ///
    /// The call takes the exclusive lease on the logical path, so a live handle or another writer makes it
    /// [`OverlayError::Busy`]. A name the base still holds gets its exact whiteout first; only after that marker is
    /// published is a shadowing overlay file removed. If the removal fails, the overlay file still wins over the
    /// marker and stays visible. A name that exists only in the overlay is removed directly and leaves no marker.
    /// Directory deletion, including the namespace root, is [`OverlayError::Unsupported`] in this version.
    pub fn delete_file(&self, path: &OverlayPath) -> Result<(), OverlayError> {
        let session = self.session();
        let _lease = session.try_write_lease(path)?;
        match resolve(session, path)? {
            ResolvedEntry::Overlay { kind } => {
                if kind != EntryKind::File {
                    return Err(unsupported(path, "directory deletion is not supported"));
                }
                validate_overlay_file(session, path)?;
                probe_live_handle(session.data(), path.as_relative_path(), path)?;
                if resolve_base(session, path)? == Some(EntryKind::File) {
                    publish_whiteout(session, path)?;
                    crash_point("after_shadow_whiteout");
                    let data_file = session.data().join(path.as_relative_path());
                    if let Some(error) = injected_removal_failure(&data_file) {
                        return Err(error);
                    }
                }
                remove_overlay_file(session, path)
            }
            ResolvedEntry::Base { kind } => {
                if kind != EntryKind::File {
                    return Err(unsupported(path, "directory deletion is not supported"));
                }
                probe_live_handle(session.roots().base(), path.as_relative_path(), path)?;
                publish_whiteout(session, path)
            }
            ResolvedEntry::Whiteout | ResolvedEntry::Missing => Err(not_found(path)),
        }
    }

    /// Creates a directory under a visible parent.
    ///
    /// The call takes the exclusive lease on the target. The immediate parent is validated first: missing or
    /// whiteouted is [`OverlayError::NotFound`] and a file parent is [`OverlayError::NotADirectory`], even when the
    /// target path would also fail deeper in a layer. A visible entry at the target is
    /// [`OverlayError::AlreadyExists`]; an exact whiteout makes the name absent but file-to-directory replacement is
    /// not supported in this version, so it is [`OverlayError::Unsupported`]. Missing overlay parent directories are
    /// materialized under `data` only; no base child is ever copied. The namespace root already exists.
    pub fn create_dir(&self, path: &OverlayPath) -> Result<(), OverlayError> {
        if path.is_root() {
            return Err(OverlayError::AlreadyExists {
                path: logical(path),
            });
        }
        let session = self.session();
        let _lease = session.try_write_lease(path)?;
        let parent = parent_path(path)?;
        match resolve(session, &parent)? {
            ResolvedEntry::Overlay { kind } | ResolvedEntry::Base { kind } => {
                if kind != EntryKind::Directory {
                    return Err(OverlayError::NotADirectory {
                        path: logical(path),
                    });
                }
            }
            ResolvedEntry::Whiteout | ResolvedEntry::Missing => {
                return Err(OverlayError::NotFound {
                    path: logical(path),
                });
            }
        }
        match resolve(session, path)? {
            ResolvedEntry::Overlay { .. } | ResolvedEntry::Base { .. } => {
                return Err(OverlayError::AlreadyExists {
                    path: logical(path),
                });
            }
            ResolvedEntry::Whiteout => {
                return Err(unsupported(
                    path,
                    "replacing a whiteouted name with a directory is not supported",
                ));
            }
            ResolvedEntry::Missing => {}
        }
        materialize_parents(session.data(), path, "create a data directory")?;
        let directory = session.data().join(path.as_relative_path());
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error("create an overlay directory", &directory, &error)),
        }
        let entry = open_checked(session.data(), path.as_relative_path(), EntryAccess::Read)?;
        if entry.kind() != EntryKind::Directory {
            return Err(OverlayError::AlreadyExists {
                path: logical(path),
            });
        }
        Ok(())
    }

    /// Lists the immediate merged children of a visible directory.
    ///
    /// The call holds a shared lease on the directory, so a concurrent exclusive mutation of that path is
    /// [`OverlayError::Busy`] while other readers and unrelated paths proceed. The listing merges the immediate
    /// children of `data` and the base by one name identity: an overlay child wins, including its spelling and kind,
    /// over a base child with the same identity; an exact whiteout marker filters a base child with no visible
    /// overlay counterpart. The order is deterministic for a quiescent directory. `staging`, the marker tree and
    /// every internal root name stay invisible, and a listing never walks into a grandchild directory.
    pub fn list_dir(&self, path: &OverlayPath) -> Result<Vec<DirectoryEntry>, OverlayError> {
        let session = self.session();
        let _lease = session.try_read_lease(path)?;
        merged_children(session, path)
    }

    /// Removes a visible empty directory through the merged view.
    ///
    /// The call takes the exclusive lease on the directory, then checks the merged children under that same lease,
    /// so it never re-enters the lease table through [`Overlay::list_dir`]. A directory whose merged view still holds
    /// children is [`OverlayError::DirectoryNotEmpty`]; a regular file is [`OverlayError::NotADirectory`], an absent
    /// name is [`OverlayError::NotFound`] and the title root is [`OverlayError::Unsupported`]. A base directory gets
    /// its exact marker before the overlay directory is removed; when nested child markers already made that marker
    /// path a container, the marker is the internal sentinel inside it. An interrupted removal leaves the base hidden
    /// and the child markers intact, so retrying is safe.
    pub fn remove_dir(&self, path: &OverlayPath) -> Result<(), OverlayError> {
        if path.is_root() {
            return Err(unsupported(path, "the title root cannot be removed"));
        }
        let session = self.session();
        let _lease = session.try_write_lease(path)?;
        let layer = resolve(session, path)?;
        match layer {
            ResolvedEntry::Overlay { kind } | ResolvedEntry::Base { kind } => {
                if kind != EntryKind::Directory {
                    return Err(OverlayError::NotADirectory {
                        path: logical(path),
                    });
                }
            }
            ResolvedEntry::Whiteout | ResolvedEntry::Missing => return Err(not_found(path)),
        }
        if !merged_children(session, path)?.is_empty() {
            return Err(OverlayError::DirectoryNotEmpty {
                path: logical(path),
            });
        }
        if resolve_base(session, path)? == Some(EntryKind::Directory) {
            publish_whiteout(session, path)?;
        }
        if matches!(layer, ResolvedEntry::Overlay { .. }) {
            let directory = session.data().join(path.as_relative_path());
            match fs::remove_dir(&directory) {
                Ok(()) => {}
                Err(error) if error.raw_os_error() == Some(ERROR_DIR_NOT_EMPTY) => {
                    return Err(OverlayError::DirectoryNotEmpty {
                        path: logical(path),
                    });
                }
                Err(error) => {
                    return Err(io_error("remove an overlay directory", &directory, &error));
                }
            }
        }
        Ok(())
    }
}

/// The immediate merged children of a visible directory, resolved under the caller's lease.
fn merged_children(
    session: &Session,
    path: &OverlayPath,
) -> Result<Vec<DirectoryEntry>, OverlayError> {
    let kind = match resolve(session, path)? {
        ResolvedEntry::Overlay { kind } | ResolvedEntry::Base { kind } => kind,
        ResolvedEntry::Whiteout | ResolvedEntry::Missing => {
            return Err(OverlayError::NotFound {
                path: logical(path),
            });
        }
    };
    if kind != EntryKind::Directory {
        return Err(OverlayError::NotADirectory {
            path: logical(path),
        });
    }

    let relative = path.as_relative_path();
    let mut merged: BTreeMap<String, DirectoryEntry> = BTreeMap::new();
    for name in immediate_names(session.data(), relative, ScanArea::Data)? {
        let child = child_path(path, &name)?;
        if let Some(kind) = lookup(session.data(), child.as_relative_path(), &child)? {
            merged
                .entry(child.identity().to_owned())
                .or_insert(DirectoryEntry {
                    name: name.to_string_lossy().into_owned(),
                    kind,
                });
        }
    }
    for name in immediate_names(session.roots().base(), relative, ScanArea::Base)? {
        let child = child_path(path, &name)?;
        let identity = child.identity().to_owned();
        if merged.contains_key(&identity) {
            continue;
        }
        if whiteout_marker(session, &child)? {
            continue;
        }
        if let Some(kind) = lookup(session.roots().base(), child.as_relative_path(), &child)? {
            merged.entry(identity).or_insert(DirectoryEntry {
                name: name.to_string_lossy().into_owned(),
                kind,
            });
        }
    }
    Ok(merged.into_values().collect())
}

/// The overlay data file is the entry a deletion removes; validate it on the handle the removal is based on.
fn validate_overlay_file(session: &Session, path: &OverlayPath) -> Result<(), OverlayError> {
    let entry = open_checked(session.data(), path.as_relative_path(), EntryAccess::Mutate)?;
    if entry.kind() != EntryKind::File {
        return Err(unsupported(path, "directory deletion is not supported"));
    }
    Ok(())
}

fn remove_overlay_file(session: &Session, path: &OverlayPath) -> Result<(), OverlayError> {
    let data_file = session.data().join(path.as_relative_path());
    fs::remove_file(&data_file)
        .map_err(|error| io_error("remove an overlay file", &data_file, &error))
}

/// Publishes the exact empty marker for `path`, reusing an already valid one.
///
/// The marker is created empty in `staging` and renamed onto `whiteouts/<rel>` without replacing an existing entry,
/// after the marker's parent directories exist. A directory at the exact marker path is the parent container of
/// nested child markers, so the directory's own marker is published as a sentinel inside that container; the child
/// markers are never moved or removed.
pub(super) fn publish_whiteout(session: &Session, path: &OverlayPath) -> Result<(), OverlayError> {
    if whiteout_marker(session, path)? {
        return Ok(());
    }
    let marker = session.whiteouts().join(path.as_relative_path());
    match fs::symlink_metadata(&marker) {
        Ok(metadata) => {
            let is_reparse = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
            if metadata.is_dir() && !is_reparse {
                return publish_directory_whiteout(session, path);
            }
            return Err(OverlayError::UnsupportedFormat {
                path: marker,
                detail: "a whiteout marker path holds a directory or an unsupported entry",
            });
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(io_error("inspect a whiteout marker", &marker, &error)),
    }
    materialize_parents(session.whiteouts(), path, "create a whiteout directory")?;
    let staged = create_staged(session)?;
    let guard = StagedFile::new(staged);
    crash_point("before_whiteout");
    publish_staged(guard.path(), &marker)?;
    guard.disarm();
    crash_point("after_whiteout");
    Ok(())
}

/// Publishes the directory sentinel beside the nested markers the container already holds.
///
/// The sentinel is created with `create_new` and never rewrites the container, so a crash leaves either the
/// previous state (no sentinel, the directory visible) or the finished one (sentinel, the directory hidden).
/// Repeating the removal therefore never unlinks a child marker first and loses it to a crash.
fn publish_directory_whiteout(session: &Session, path: &OverlayPath) -> Result<(), OverlayError> {
    let sentinel = directory_marker_path(session, path);
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&sentinel)
    {
        Ok(file) => {
            drop(file);
            Ok(())
        }
        Err(error) => match directory_marker_present(session, path) {
            Ok(true) => Ok(()),
            Ok(false) => Err(io_error("publish a directory whiteout", &sentinel, &error)),
            Err(format_error) => Err(format_error),
        },
    }
}

/// Whether the directory-shaped container at `whiteouts/<path>` holds the sentinel for the directory's own name.
///
/// A container exists whenever a nested child marker does, so this separates "this directory has whiteouted
/// children" from "this directory itself is whiteouted".
pub(super) fn directory_marker_present(
    session: &Session,
    path: &OverlayPath,
) -> Result<bool, OverlayError> {
    let sentinel = directory_marker_path(session, path);
    match fs::symlink_metadata(&sentinel) {
        Ok(metadata) => {
            let is_reparse = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
            if is_reparse || !metadata.is_file() || metadata.len() != 0 {
                return Err(OverlayError::UnsupportedFormat {
                    path: sentinel,
                    detail: "a directory whiteout marker is not an empty regular file",
                });
            }
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(
            "inspect a directory whiteout marker",
            &sentinel,
            &error,
        )),
    }
}

/// The extended path of the sentinel that records `path`'s own whiteout inside its marker container.
fn directory_marker_path(session: &Session, path: &OverlayPath) -> PathBuf {
    let marker = session
        .whiteouts()
        .join(path.as_relative_path())
        .join(DIRECTORY_MARKER_NAME);
    extended_path(&marker)
}

/// A `\\?\` path holding a trailing dot or space that an ordinary Win32 path would strip.
fn extended_path(path: &Path) -> PathBuf {
    let mut wide = verbatim_wide_path(path);
    wide.pop();
    PathBuf::from(OsString::from_wide(&wide))
}

/// Creates the missing directories above `path` under `root`, verifying each one.
fn materialize_parents(
    root: &Path,
    path: &OverlayPath,
    operation: &'static str,
) -> Result<(), OverlayError> {
    let components: Vec<_> = path.as_relative_path().components().collect();
    let mut prefix = PathBuf::new();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        prefix.push(component.as_os_str());
        let directory = root.join(&prefix);
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error(operation, &directory, &error)),
        }
        let entry = open_checked(root, &prefix, EntryAccess::Read)?;
        if entry.kind() != EntryKind::Directory {
            return Err(OverlayError::NotADirectory {
                path: logical(path),
            });
        }
    }
    Ok(())
}

/// Creates an empty independent file in the staging area for the marker publication.
fn create_staged(session: &Session) -> Result<PathBuf, OverlayError> {
    let mut attempted = session.staging().to_path_buf();
    for _ in 0..STAGING_ATTEMPTS {
        let serial = NEXT_STAGED.fetch_add(1, Ordering::Relaxed);
        attempted = session.staging().join(format!(
            "whiteout-{:08x}-{serial:016x}.tmp",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&attempted)
        {
            Ok(file) => {
                if let Err(error) = file.sync_all() {
                    drop(file);
                    let _ = fs::remove_file(&attempted);
                    return Err(io_error("flush a staged whiteout", &attempted, &error));
                }
                return Ok(attempted);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error("create a staged whiteout", &attempted, &error)),
        }
    }
    Err(OverlayError::Io {
        operation: "create a staged whiteout",
        path: attempted,
        code: ERROR_ALREADY_EXISTS,
    })
}

/// Publishes a staged marker with a same-volume rename that never replaces an existing entry.
fn publish_staged(staged: &Path, marker: &Path) -> Result<(), OverlayError> {
    let source = verbatim_wide_path(staged);
    let target = verbatim_wide_path(marker);
    // SAFETY: both buffers are null-terminated UTF-16 copies of live paths that outlive the call, and the flags omit
    // `MOVEFILE_REPLACE_EXISTING`, so an entry that appeared after the marker check cannot be replaced.
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(target.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    }
    .map_err(|error| OverlayError::Io {
        operation: "publish a whiteout marker",
        path: marker.to_path_buf(),
        code: win32_code(&error),
    })
}

/// A staged marker removed when its publication fails.
struct StagedFile {
    path: PathBuf,
}

impl StagedFile {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(mut self) {
        self.path = PathBuf::new();
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The immediate entry names of one layer directory; an absent directory or a file at the path has no children.
///
/// The layer directory is opened through the checked namespace first, so a reparse point at the path is a typed error
/// instead of a junction `read_dir` would follow. This matters for the base layer when a visible overlay directory
/// shadows it: resolution checks only the winning layer.
fn immediate_names(
    root: &Path,
    relative: &Path,
    area: ScanArea,
) -> Result<Vec<OsString>, OverlayError> {
    let entry = match open_checked(root, relative, EntryAccess::Read) {
        Ok(entry) => entry,
        Err(error) if is_absence(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if entry.kind() != EntryKind::Directory {
        return Ok(Vec::new());
    }
    drop(entry);

    let directory = root.join(relative);
    match scan_probe::read_dir(&directory, area) {
        Ok(entries) => {
            let mut names = Vec::new();
            for entry in entries {
                let entry = entry
                    .map_err(|error| io_error("read a directory entry", &directory, &error))?;
                names.push(entry.file_name());
            }
            names.sort();
            Ok(names)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) if error.raw_os_error() == Some(ERROR_DIRECTORY) => Ok(Vec::new()),
        Err(error) => Err(io_error("read a merged directory", &directory, &error)),
    }
}

/// The validated title path of one immediate child.
fn child_path(parent: &OverlayPath, name: &OsStr) -> Result<OverlayPath, OverlayError> {
    if parent.is_root() {
        OverlayPath::parse(Path::new(name))
    } else {
        OverlayPath::parse(&parent.as_relative_path().join(name))
    }
}

/// The validated parent of a non-root title path, which may be the namespace root itself.
fn parent_path(path: &OverlayPath) -> Result<OverlayPath, OverlayError> {
    let parent = path.as_relative_path().parent().unwrap_or(Path::new(""));
    if parent.as_os_str().is_empty() {
        Ok(OverlayPath::root())
    } else {
        OverlayPath::parse(parent)
    }
}

/// A null-terminated `\\?\` path for the raw rename, so a root longer than `MAX_PATH` is still addressed.
///
/// The verified roots hold the long spelling without its verbatim prefix; a UNC root needs `\\?\UNC\` rather than a
/// plain prefix.
fn verbatim_wide_path(path: &Path) -> Vec<u16> {
    const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let separator = b'\\' as u16;
    let units: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .map(|unit| if unit == b'/' as u16 { separator } else { unit })
        .collect();
    let mut wide = Vec::with_capacity(units.len() + VERBATIM.len() + 6);
    if units.starts_with(&VERBATIM) {
        wide.extend_from_slice(&units);
    } else if units.starts_with(&[separator, separator]) {
        wide.extend_from_slice(&VERBATIM);
        wide.extend_from_slice(&[b'U' as u16, b'N' as u16, b'C' as u16, separator]);
        wide.extend_from_slice(&units[2..]);
    } else {
        wide.extend_from_slice(&VERBATIM);
        wide.extend_from_slice(&units);
    }
    wide.push(0);
    wide
}

fn logical(path: &OverlayPath) -> PathBuf {
    path.as_relative_path().to_path_buf()
}

fn not_found(path: &OverlayPath) -> OverlayError {
    OverlayError::NotFound {
        path: logical(path),
    }
}

fn unsupported(path: &OverlayPath, detail: &'static str) -> OverlayError {
    OverlayError::Unsupported {
        path: logical(path),
        detail,
    }
}

fn io_error(operation: &'static str, path: &Path, error: &std::io::Error) -> OverlayError {
    OverlayError::Io {
        operation,
        path: path.to_path_buf(),
        code: error.raw_os_error().unwrap_or(ERROR_GEN_FAILURE),
    }
}

/// The Win32 error inside a `windows` error, which wraps Win32 codes as `HRESULT_FROM_WIN32`.
fn win32_code(error: &windows::core::Error) -> i32 {
    let hresult = error.code().0 as u32;
    if hresult & 0xFFFF_0000 == 0x8007_0000 {
        (hresult & 0xFFFF) as i32
    } else {
        hresult as i32
    }
}

#[cfg(test)]
mod seams {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::overlay::error::OverlayError;

    /// `ERROR_ACCESS_DENIED`: the typed code the injected removal failure reports.
    const ERROR_ACCESS_DENIED: i32 = 5;

    static FAIL_AFTER_WHITEOUT: AtomicBool = AtomicBool::new(false);

    pub(crate) fn fail_after_whiteout(enabled: bool) {
        FAIL_AFTER_WHITEOUT.store(enabled, Ordering::Relaxed);
    }

    pub(super) fn injected_removal_failure(data_file: &Path) -> Option<OverlayError> {
        if FAIL_AFTER_WHITEOUT.swap(false, Ordering::Relaxed) {
            Some(OverlayError::Io {
                operation: "remove a shadowing overlay file",
                path: data_file.to_path_buf(),
                code: ERROR_ACCESS_DENIED,
            })
        } else {
            None
        }
    }
}

#[cfg(test)]
use seams::injected_removal_failure;

#[cfg(test)]
use crate::overlay::test_support::crash_point;

#[cfg(not(test))]
#[inline]
fn crash_point(_phase: &str) {}

#[cfg(not(test))]
fn injected_removal_failure(_data_file: &std::path::Path) -> Option<OverlayError> {
    None
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::{Read, Write};
    use std::path::Path;

    use crate::overlay::EntryKind;
    use crate::overlay::error::OverlayError;
    use crate::overlay::path::OverlayPath;
    use crate::overlay::store::Overlay;
    use crate::overlay::store::scan_probe;
    use crate::overlay::test_support::TempTree;
    use crate::overlay::write::{WriteAccess, WriteDisposition};

    use super::DirectoryEntry;
    use super::seams::fail_after_whiteout;

    fn parse(input: &str) -> OverlayPath {
        if input.is_empty() {
            return OverlayPath::root();
        }
        match OverlayPath::parse(Path::new(input)) {
            Ok(path) => path,
            Err(error) => panic!("{input:?} should be a valid title path: {error}"),
        }
    }

    fn open(base: &Path, overlay: &Path) -> Overlay {
        match Overlay::open(base, overlay) {
            Ok(overlay) => overlay,
            Err(error) => panic!(
                "opening overlay {} over base {} failed: {error}",
                overlay.display(),
                base.display()
            ),
        }
    }

    fn entry(name: &str, kind: EntryKind) -> DirectoryEntry {
        DirectoryEntry {
            name: name.to_owned(),
            kind,
        }
    }

    fn names(entries: &[DirectoryEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    fn listing(overlay: &Overlay, input: &str) -> Vec<DirectoryEntry> {
        match overlay.list_dir(&parse(input)) {
            Ok(entries) => entries,
            Err(error) => panic!("listing {input:?} failed: {error}"),
        }
    }

    fn refused_listing(overlay: &Overlay, input: &str) -> OverlayError {
        match overlay.list_dir(&parse(input)) {
            Ok(entries) => panic!("listing {input:?} should be refused, got {entries:?}"),
            Err(error) => error,
        }
    }

    fn delete(overlay: &Overlay, input: &str) -> Result<(), OverlayError> {
        overlay.delete_file(&parse(input))
    }

    fn deleted(overlay: &Overlay, input: &str) {
        if let Err(error) = delete(overlay, input) {
            panic!("deleting {input:?} failed: {error}");
        }
    }

    fn create_dir(overlay: &Overlay, input: &str) -> Result<(), OverlayError> {
        overlay.create_dir(&parse(input))
    }

    fn created(overlay: &Overlay, input: &str) {
        if let Err(error) = create_dir(overlay, input) {
            panic!("creating {input:?} failed: {error}");
        }
    }

    fn write_new(overlay: &Overlay, input: &str, bytes: &[u8]) {
        let mut file = match overlay.open_write(
            &parse(input),
            WriteDisposition::CreateNew,
            WriteAccess::ReadWrite,
        ) {
            Ok(file) => file,
            Err(error) => panic!("create-new of {input:?} failed: {error}"),
        };
        if let Err(error) = file.write_all(bytes) {
            panic!("writing {input:?} failed: {error}");
        }
        if let Err(error) = file.flush() {
            panic!("flushing {input:?} failed: {error}");
        }
    }

    fn truncate_and_write(overlay: &Overlay, input: &str, bytes: &[u8]) {
        let mut file = match overlay.open_write(
            &parse(input),
            WriteDisposition::Truncate,
            WriteAccess::ReadWrite,
        ) {
            Ok(file) => file,
            Err(error) => panic!("truncating {input:?} failed: {error}"),
        };
        if let Err(error) = file.write_all(bytes) {
            panic!("writing {input:?} failed: {error}");
        }
        if let Err(error) = file.flush() {
            panic!("flushing {input:?} failed: {error}");
        }
    }

    fn read_file(overlay: &Overlay, input: &str) -> Vec<u8> {
        let mut file = match overlay.open_read(&parse(input)) {
            Ok(file) => file,
            Err(error) => panic!("{input:?} should be readable: {error}"),
        };
        let mut bytes = Vec::new();
        if let Err(error) = file.read_to_end(&mut bytes) {
            panic!("reading {input:?} failed: {error}");
        }
        bytes
    }

    fn absent(overlay: &Overlay, input: &str) {
        match overlay.open_read(&parse(input)) {
            Err(OverlayError::NotFound { .. }) => {}
            Ok(_) => panic!("{input:?} must be absent from the merged view"),
            Err(error) => panic!("{input:?} must be absent, got {error}"),
        }
    }

    #[test]
    fn base_delete_stays_hidden_after_reopen_and_recreate_is_visible() {
        let tree = TempTree::new("directory-delete-persist");
        let base = tree.dir("base");
        tree.file("base/title.bin", b"base title");
        tree.file("base/dir/child.bin", b"base child");
        tree.file("base/dir/other.bin", b"base other");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        deleted(&overlay, "title.bin");
        assert_eq!(
            tree.read("overlay/whiteouts/title.bin"),
            Vec::<u8>::new(),
            "the exact marker is an empty regular file"
        );
        absent(&overlay, "title.bin");
        assert_eq!(
            names(&listing(&overlay, "")),
            vec!["dir"],
            "a deleted base file disappears from the merged listing"
        );

        deleted(&overlay, r"dir\child.bin");
        assert!(
            tree.join("overlay/whiteouts/dir").is_dir(),
            "a nested marker's parents are directories, not markers"
        );
        assert_eq!(
            tree.read("overlay/whiteouts/dir/child.bin"),
            Vec::<u8>::new()
        );
        absent(&overlay, r"dir\child.bin");
        assert_eq!(
            read_file(&overlay, r"dir\other.bin"),
            b"base other",
            "the directory at the nested marker's parent path is not a marker for that name (R16)"
        );
        assert_eq!(
            listing(&overlay, "dir"),
            vec![entry("other.bin", EntryKind::File)],
            "the marker filters only the exact deleted name"
        );
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        absent(&overlay, "title.bin");
        absent(&overlay, r"dir\child.bin");

        write_new(&overlay, "title.bin", b"recreated");
        assert_eq!(
            read_file(&overlay, "title.bin"),
            b"recreated",
            "create-new over a whiteout becomes visible"
        );
        assert!(
            tree.join("overlay/whiteouts/title.bin").is_file(),
            "create-new over a whiteout retains the marker"
        );
        assert_eq!(
            listing(&overlay, ""),
            vec![
                entry("dir", EntryKind::Directory),
                entry("title.bin", EntryKind::File),
            ]
        );
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        assert_eq!(
            read_file(&overlay, "title.bin"),
            b"recreated",
            "the recreation survives a reopen"
        );
        deleted(&overlay, "title.bin");
        assert!(
            tree.join("overlay/whiteouts/title.bin").is_file(),
            "the marker stays after the recreation is removed"
        );
        assert!(!tree.join("overlay/data/title.bin").exists());
        absent(&overlay, "title.bin");
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        absent(&overlay, "title.bin");
        assert_eq!(names(&listing(&overlay, "")), vec!["dir"]);
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the base paths and bytes are identical after the workload"
        );
    }

    #[test]
    fn overlay_only_delete_creates_no_whiteout() {
        let tree = TempTree::new("directory-delete-overlay-only");
        let base = tree.dir("base");
        tree.file("base/keep.bin", b"base keep");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        write_new(&overlay, "only.bin", b"overlay only");
        write_new(&overlay, r"made\only.bin", b"nested overlay only");
        deleted(&overlay, "only.bin");
        deleted(&overlay, r"made\only.bin");
        assert!(!tree.join("overlay/data/only.bin").exists());
        assert!(!tree.join("overlay/data/made/only.bin").exists());
        assert!(
            tree.manifest("overlay/whiteouts").is_empty(),
            "an overlay-only deletion publishes no marker"
        );
        absent(&overlay, "only.bin");
        absent(&overlay, r"made\only.bin");
        assert_eq!(
            listing(&overlay, ""),
            vec![
                entry("keep.bin", EntryKind::File),
                entry("made", EntryKind::Directory),
            ],
            "the base name stays visible and no whiteout appears"
        );
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        absent(&overlay, "only.bin");
        assert_eq!(read_file(&overlay, "keep.bin"), b"base keep");
        drop(overlay);

        assert_eq!(tree.manifest("base"), base_before);
    }

    #[test]
    fn failed_delete_preserves_the_previous_visible_entry() {
        let tree = TempTree::new("directory-delete-failure");
        let base = tree.dir("base");
        tree.file("base/shadowed.bin", b"base shadowed");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        truncate_and_write(&overlay, "shadowed.bin", b"overlay shadowed");
        fail_after_whiteout(false);
        fail_after_whiteout(true);
        match delete(&overlay, "shadowed.bin") {
            Err(OverlayError::Io { .. }) => {}
            Ok(()) => panic!("the injected removal failure must fail the deletion"),
            Err(error) => panic!("a failed removal is a typed I/O failure, got {error}"),
        }
        assert_eq!(
            tree.read("overlay/whiteouts/shadowed.bin"),
            Vec::<u8>::new(),
            "the marker is published before the overlay file is removed"
        );
        assert_eq!(
            tree.read("overlay/data/shadowed.bin"),
            b"overlay shadowed",
            "the previous overlay entry remains published"
        );
        assert!(
            tree.manifest("overlay/staging").is_empty(),
            "a published marker releases its staging file"
        );
        assert_eq!(
            read_file(&overlay, "shadowed.bin"),
            b"overlay shadowed",
            "the visible entry is unchanged after the failure"
        );
        assert_eq!(
            listing(&overlay, ""),
            vec![entry("shadowed.bin", EntryKind::File)]
        );
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        assert_eq!(
            read_file(&overlay, "shadowed.bin"),
            b"overlay shadowed",
            "a reopen still shows the prior overlay entry over the marker"
        );
        deleted(&overlay, "shadowed.bin");
        assert!(
            tree.join("overlay/whiteouts/shadowed.bin").is_file(),
            "the retained marker hides the base after the retry"
        );
        assert!(!tree.join("overlay/data/shadowed.bin").exists());
        absent(&overlay, "shadowed.bin");
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        absent(&overlay, "shadowed.bin");
        drop(overlay);

        assert_eq!(tree.manifest("base"), base_before);
    }

    #[test]
    fn list_dir_merges_names_once_with_case_aliases_and_whiteouts() {
        let tree = TempTree::new("directory-list-merge");
        let base = tree.dir("base");
        tree.file("base/Data/File.bin", b"base file");
        tree.file("base/Data/second.bin", b"base second");
        tree.file("base/Data/Hidden.bin", b"base hidden");
        tree.file("base/Data/deleted.bin", b"base deleted");
        tree.file("base/Data/sub/inner.bin", b"base inner");
        tree.file("base/Data/Nested/leaf.bin", b"base leaf");
        tree.file("base/Data/swap-dir/inside.bin", b"base inside");
        tree.dir("base/Data/Kind");
        tree.file("base/Data/Kind/inside.bin", b"base kind child");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        tree.file("overlay/data/Data/file.BIN", b"overlay file");
        tree.file("overlay/data/Data/extra.bin", b"overlay extra");
        tree.file("overlay/data/Data/Kind", b"overlay kind");
        deleted(&overlay, r"Data\deleted.bin");
        tree.file("overlay/whiteouts/Data/Hidden.bin", b"");

        let expected = vec![
            entry("extra.bin", EntryKind::File),
            entry("file.BIN", EntryKind::File),
            entry("Kind", EntryKind::File),
            entry("Nested", EntryKind::Directory),
            entry("second.bin", EntryKind::File),
            entry("sub", EntryKind::Directory),
            entry("swap-dir", EntryKind::Directory),
        ];
        assert_eq!(
            listing(&overlay, "Data"),
            expected,
            "one entry per name identity, with the overlay spelling and kind winning"
        );
        assert_eq!(
            listing(&overlay, "data"),
            expected,
            "a case alias of the directory lists the same merged entries"
        );
        assert_eq!(
            names(&listing(&overlay, "Data"))
                .iter()
                .filter(|name| name.eq_ignore_ascii_case("file.bin"))
                .count(),
            1,
            "case aliases merge into one entry"
        );
        assert!(!names(&listing(&overlay, "Data")).contains(&"deleted.bin"));
        assert!(!names(&listing(&overlay, "Data")).contains(&"Hidden.bin"));

        match refused_listing(&overlay, r"Data\File.bin") {
            OverlayError::NotADirectory { path } => {
                assert_eq!(path, Path::new(r"Data\File.bin"))
            }
            other => panic!("listing a regular file must be NotADirectory, got {other}"),
        }
        for input in [r"Data\deleted.bin", "missing"] {
            match refused_listing(&overlay, input) {
                OverlayError::NotFound { .. } => {}
                other => panic!("listing the absent {input:?} must be NotFound, got {other}"),
            }
        }
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        assert_eq!(
            listing(&overlay, "Data"),
            expected,
            "the merged listing is stable after a reopen"
        );
        drop(overlay);

        assert_eq!(tree.manifest("base"), base_before);
    }

    #[test]
    fn merged_listing_enumerates_data_and_base_once_each() {
        let tree = TempTree::new("directory-scan-probe");
        let base = tree.dir("base");
        tree.file("base/child.bin", b"base child");
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);

        scan_probe::reset();
        assert_eq!(
            listing(&overlay, ""),
            vec![entry("child.bin", EntryKind::File)],
            "the merged root lists the base child"
        );
        let scans = scan_probe::counts();
        assert_eq!(
            scans.data, 1,
            "a merged listing enumerates the data tree once"
        );
        assert_eq!(
            scans.base, 1,
            "a merged listing enumerates the base tree once"
        );
        assert_eq!(
            scans.whiteouts, 0,
            "listing checks exact markers instead of enumerating the whiteout tree"
        );
        assert_eq!(scans.staging, 0, "a listing never enumerates staging");
        assert_eq!(
            scans.root, 0,
            "a listing never re-enumerates the overlay root"
        );
        scan_probe::reset();
    }

    #[test]
    fn list_dir_never_shows_staging_or_walks_descendants() {
        let tree = TempTree::new("directory-list-scope");
        let base = tree.dir("base");
        tree.file("base/top.bin", b"base top");
        tree.file("base/dir/child.bin", b"base child");
        tree.file("base/dir/grand/leaf.bin", b"base leaf");
        tree.file("base/dir/sibling.bin", b"base sibling");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        tree.file("overlay/data/dir/overlay-child.bin", b"overlay child");
        tree.dir("overlay/data/only-dir");
        tree.file("overlay/data/only-dir/nested.bin", b"nested");
        tree.file("overlay/staging/partial.tmp", b"unpublished");
        tree.file("overlay/whiteouts/ghost.bin", b"");

        assert_eq!(
            listing(&overlay, ""),
            vec![
                entry("dir", EntryKind::Directory),
                entry("only-dir", EntryKind::Directory),
                entry("top.bin", EntryKind::File),
            ],
            "the root lists only immediate visible children"
        );
        assert_eq!(
            listing(&overlay, "dir"),
            vec![
                entry("child.bin", EntryKind::File),
                entry("grand", EntryKind::Directory),
                entry("overlay-child.bin", EntryKind::File),
                entry("sibling.bin", EntryKind::File),
            ]
        );
        assert_eq!(
            listing(&overlay, "only-dir"),
            vec![entry("nested.bin", EntryKind::File)]
        );

        let root_entries = listing(&overlay, "");
        let root_names = names(&root_entries);
        for hidden in [
            "staging",
            "data",
            "whiteouts",
            ".lock",
            ".record",
            "partial.tmp",
            "ghost.bin",
        ] {
            assert!(
                !root_names.contains(&hidden),
                "the listing exposes no internal, staged or marker name: {hidden}"
            );
        }
        let dir_entries = listing(&overlay, "dir");
        let dir_names = names(&dir_entries);
        assert!(
            !dir_names.contains(&"leaf.bin"),
            "a listing never walks into a grandchild directory"
        );
        assert!(
            !dir_names.contains(&r"grand\leaf.bin"),
            "a listing never emits a descendant path"
        );
        drop(overlay);

        assert_eq!(tree.manifest("base"), base_before);
    }

    #[test]
    fn list_dir_refuses_a_reparse_hidden_behind_an_overlay_directory() {
        let tree = TempTree::new("directory-list-reparse");
        let base = tree.dir("base");
        let sentinel = tree.off_root_sentinel();
        tree.junction("outside", "base/shadow");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        tree.dir("overlay/data/shadow");

        match refused_listing(&overlay, "shadow") {
            OverlayError::ReparseEntry { path } => assert!(
                path.ends_with("shadow"),
                "the refusal names the hidden base reparse, got {}",
                path.display()
            ),
            other => panic!(
                "a base junction shadowed by an overlay directory must not be enumerated, got {other}"
            ),
        }
        assert_eq!(
            tree.read("outside/sentinel.txt"),
            sentinel,
            "the off-root junction target is untouched"
        );
        drop(overlay);

        assert_eq!(tree.manifest("base"), base_before);
    }

    #[test]
    fn new_directories_have_no_copied_children() {
        let tree = TempTree::new("directory-create");
        let base = tree.dir("base");
        tree.file("base/dir/child.bin", b"base child");
        tree.file("base/dir/nested/leaf.bin", b"base leaf");
        tree.file("base/file.bin", b"base file");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        created(&overlay, r"dir\created");
        created(&overlay, r"dir\made");
        created(&overlay, r"dir\made\deep");
        assert_eq!(
            tree.manifest("overlay/data/dir"),
            vec![
                ("created".to_owned(), None),
                ("made".to_owned(), None),
                ("made\\deep".to_owned(), None),
            ],
            "materialized parents hold only the new directories, not the base children"
        );
        assert_eq!(
            tree.manifest("overlay/data/dir/made"),
            vec![("deep".to_owned(), None)]
        );
        assert_eq!(
            tree.manifest("overlay/data/dir/created"),
            Vec::<(String, Option<Vec<u8>>)>::new(),
            "the new directory is empty"
        );
        let expected = vec![
            entry("child.bin", EntryKind::File),
            entry("created", EntryKind::Directory),
            entry("made", EntryKind::Directory),
            entry("nested", EntryKind::Directory),
        ];
        assert_eq!(
            listing(&overlay, "dir"),
            expected,
            "the listing merges base children with the overlay directories"
        );
        assert_eq!(
            listing(&overlay, r"dir\made"),
            vec![entry("deep", EntryKind::Directory)]
        );
        assert!(
            listing(&overlay, r"dir\created").is_empty(),
            "the newly created directory has no children"
        );
        match create_dir(&overlay, r"dir\created") {
            Err(OverlayError::AlreadyExists { .. }) => {}
            other => panic!("a visible directory must not be created again, got {other:?}"),
        }
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        assert_eq!(
            listing(&overlay, "dir"),
            expected,
            "the created directories survive a reopen"
        );
        drop(overlay);

        assert_eq!(tree.manifest("base"), base_before);
    }

    #[test]
    fn delete_reports_busy_while_a_handle_is_open() {
        let tree = TempTree::new("directory-delete-busy");
        let base = tree.dir("base");
        tree.file("base/held.bin", b"base held");
        tree.file("base/other.bin", b"base other");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        let held = match overlay.open_read(&parse("held.bin")) {
            Ok(file) => file,
            Err(error) => panic!("a base file opens for reading: {error}"),
        };
        match delete(&overlay, "HELD.bin") {
            Err(OverlayError::Busy { path }) => assert_eq!(
                path,
                Path::new("HELD.bin"),
                "the busy result names the requested spelling"
            ),
            other => panic!("a live handle must make the deletion busy, got {other:?}"),
        }
        deleted(&overlay, "other.bin");
        drop(held);
        deleted(&overlay, "held.bin");
        absent(&overlay, "held.bin");
        absent(&overlay, "other.bin");
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        absent(&overlay, "held.bin");
        absent(&overlay, "other.bin");
        drop(overlay);

        assert_eq!(tree.manifest("base"), base_before);
    }

    #[test]
    fn delete_refuses_a_live_stream() {
        // A CRT stream holds only a plain native handle, so the overlay's leases never see it. The data file must still
        // be protected while that stream is open, exactly as native Windows protects it.
        let tree = TempTree::new("directory-delete-live-stream");
        let base = tree.dir("base");
        tree.file("base/seed.bin", b"seed");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        write_new(&overlay, "stream.bin", b"stream bytes");
        // A plain native handle, as UCRT's duplicate is: it holds no overlay lease.
        let mut stream = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(tree.join("overlay/data/stream.bin"))
        {
            Ok(file) => file,
            Err(error) => panic!("the fixture opens the data file directly: {error}"),
        };

        match delete(&overlay, "stream.bin") {
            Err(OverlayError::Busy { path }) => assert_eq!(path, Path::new("stream.bin")),
            other => panic!("a live stream must make the delete busy, got {other:?}"),
        }
        assert!(
            tree.join("overlay/data/stream.bin").is_file(),
            "the refused delete leaves the data file in place"
        );
        if let Err(error) = stream.write_all(b" after") {
            panic!("the stream still writes after the refused delete: {error}");
        }
        if let Err(error) = stream.flush() {
            panic!("the stream still flushes after the refused delete: {error}");
        }
        drop(stream);

        deleted(&overlay, "stream.bin");
        assert!(
            !tree.join("overlay/data/stream.bin").exists(),
            "the delete succeeds once the stream closes"
        );
        absent(&overlay, "stream.bin");
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the refused and the completed delete leave the base unchanged"
        );
    }

    #[test]
    fn delete_succeeds_after_the_stream_closes() {
        let tree = TempTree::new("directory-delete-after-close");
        let base = tree.dir("base");
        tree.file("base/seed.bin", b"seed");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        write_new(&overlay, "closed.bin", b"closed bytes");
        // A live handle first refuses the delete, and the same path then succeeds once the handle is gone.
        let stream = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(tree.join("overlay/data/closed.bin"))
        {
            Ok(file) => file,
            Err(error) => panic!("the fixture opens the data file directly: {error}"),
        };
        match delete(&overlay, "closed.bin") {
            Err(OverlayError::Busy { .. }) => {}
            other => panic!("a live stream must make the delete busy, got {other:?}"),
        }
        drop(stream);

        deleted(&overlay, "closed.bin");
        assert!(
            !tree.join("overlay/data/closed.bin").exists(),
            "the delete removes the data file once the stream has closed"
        );
        assert!(
            tree.manifest("overlay/whiteouts").is_empty(),
            "an overlay-only delete publishes no marker"
        );
        absent(&overlay, "closed.bin");
        drop(overlay);
        assert_eq!(tree.manifest("base"), base_before);
    }

    #[test]
    fn directory_operations_refuse_unsupported_v1_shapes() {
        let tree = TempTree::new("directory-unsupported");
        let base = tree.dir("base");
        tree.file("base/dir/child.bin", b"base child");
        tree.file("base/file.bin", b"base file");
        tree.file("base/other.bin", b"base other");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        for input in ["dir", ""] {
            match delete(&overlay, input) {
                Err(OverlayError::Unsupported { .. }) => {}
                other => {
                    panic!("v1 does not remove a directory (requested {input:?}), got {other:?}")
                }
            }
        }
        created(&overlay, "new-dir");
        match delete(&overlay, "new-dir") {
            Err(OverlayError::Unsupported { .. }) => {}
            other => panic!("v1 does not remove an overlay directory, got {other:?}"),
        }

        deleted(&overlay, "file.bin");
        match create_dir(&overlay, "file.bin") {
            Err(OverlayError::Unsupported { .. }) => {}
            other => panic!(
                "a file-to-directory replacement over a marker is unsupported in v1, got {other:?}"
            ),
        }
        tree.file("overlay/whiteouts/absent-dir", b"");
        match create_dir(&overlay, "absent-dir") {
            Err(OverlayError::Unsupported { .. }) => {}
            other => panic!(
                "a directory over a whiteouted absent name is unsupported in v1, got {other:?}"
            ),
        }

        match create_dir(&overlay, "") {
            Err(OverlayError::AlreadyExists { .. }) => {}
            other => panic!("the namespace root already exists, got {other:?}"),
        }
        for input in ["dir", "new-dir", "other.bin"] {
            match create_dir(&overlay, input) {
                Err(OverlayError::AlreadyExists { .. }) => {}
                other => {
                    panic!("creating the visible {input:?} must be AlreadyExists, got {other:?}")
                }
            }
        }
        match create_dir(&overlay, "missing/child") {
            Err(OverlayError::NotFound { .. }) => {}
            other => panic!("a missing parent must be NotFound, got {other:?}"),
        }
        match create_dir(&overlay, "other.bin/child") {
            Err(OverlayError::NotADirectory { .. }) => {}
            other => panic!("a file parent must be NotADirectory, got {other:?}"),
        }

        let whiteouts_before = tree.manifest("overlay/whiteouts");
        let data_before = tree.manifest("overlay/data");
        let staging_before = tree.manifest("overlay/staging");
        for input in ["file.bin", "absent-delete.bin"] {
            match delete(&overlay, input) {
                Err(OverlayError::NotFound { .. }) => {}
                other => panic!("deleting the absent {input:?} must be NotFound, got {other:?}"),
            }
        }
        assert_eq!(
            tree.manifest("overlay/whiteouts"),
            whiteouts_before,
            "a refused delete changes no marker"
        );
        assert_eq!(
            tree.manifest("overlay/data"),
            data_before,
            "a refused delete changes no data entry"
        );
        assert_eq!(
            tree.manifest("overlay/staging"),
            staging_before,
            "a refused delete stages nothing"
        );
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "no refused operation changes the base"
        );
    }

    fn remove_dir(overlay: &Overlay, input: &str) -> Result<(), OverlayError> {
        overlay.remove_dir(&parse(input))
    }

    fn removed(overlay: &Overlay, input: &str) {
        if let Err(error) = remove_dir(overlay, input) {
            panic!("removing the directory {input:?} failed: {error}");
        }
    }

    #[test]
    fn remove_dir_refuses_non_empty() {
        let tree = TempTree::new("directory-remove-nonempty");
        let base = tree.dir("base");
        tree.file("base/dir/child.bin", b"base child");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        match remove_dir(&overlay, "dir") {
            Err(error) => {
                assert_eq!(
                    error.win32(),
                    145,
                    "a non-empty merged directory must report ERROR_DIR_NOT_EMPTY"
                );
            }
            Ok(()) => panic!("the non-empty directory must not be removed"),
        }
        match remove_dir(&overlay, "") {
            Err(error) => {
                assert_eq!(
                    error.win32(),
                    50,
                    "the title root cannot be removed, so it reports ERROR_NOT_SUPPORTED"
                );
            }
            Ok(()) => panic!("the title root must not be removed"),
        }
        match remove_dir(&overlay, "dir") {
            Err(OverlayError::DirectoryNotEmpty { path }) => {
                assert_eq!(path, Path::new("dir"));
            }
            other => panic!("a non-empty base directory must be DirectoryNotEmpty, got {other:?}"),
        }
        created(&overlay, "made");
        write_new(&overlay, r"made\child.bin", b"overlay child");
        match remove_dir(&overlay, "made") {
            Err(OverlayError::DirectoryNotEmpty { .. }) => {}
            other => {
                panic!("a non-empty overlay directory must be DirectoryNotEmpty, got {other:?}")
            }
        }
        assert!(tree.join("base/dir/child.bin").is_file());
        assert_eq!(
            listing(&overlay, "dir"),
            vec![entry("child.bin", EntryKind::File)],
            "the refused removal leaves the merged directory visible"
        );
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused directory removal changes no base entry"
        );
    }

    #[test]
    fn remove_dir_whiteouts_a_base_dir() {
        let tree = TempTree::new("directory-remove-whiteout");
        let base = tree.dir("base");
        tree.dir("base/empty-dir");
        tree.dir("base/kept-dir");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        removed(&overlay, "empty-dir");
        assert_eq!(
            tree.read("overlay/whiteouts/empty-dir"),
            Vec::<u8>::new(),
            "removing a base directory publishes the exact empty marker"
        );
        assert!(
            tree.join("base/empty-dir").is_dir(),
            "the base directory itself is never removed"
        );
        assert_eq!(
            names(&listing(&overlay, "")),
            vec!["kept-dir"],
            "the parent listing omits the removed base directory"
        );
        match remove_dir(&overlay, "empty-dir") {
            Err(OverlayError::NotFound { path }) => assert_eq!(path, Path::new("empty-dir")),
            other => panic!("a whiteouted directory is absent, got {other:?}"),
        }
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        assert_eq!(
            names(&listing(&overlay, "")),
            vec!["kept-dir"],
            "the removed base directory stays hidden after a reopen"
        );
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "removing a base directory never changes the base"
        );
    }

    #[test]
    fn remove_dir_after_a_whiteouted_child() {
        let tree = TempTree::new("directory-remove-after-child-whiteout");
        let base = tree.dir("base");
        tree.file("base/dir/child.bin", b"base child");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        deleted(&overlay, r"dir\child.bin");
        removed(&overlay, "dir");
        assert!(
            names(&listing(&overlay, "")).is_empty(),
            "the removed base directory disappears from the parent listing"
        );
        absent(&overlay, "dir");
        assert!(
            tree.join("base/dir").is_dir(),
            "the base directory itself is never removed"
        );
        assert_eq!(
            tree.read("base/dir/child.bin"),
            b"base child",
            "the base child behind the nested marker is untouched"
        );
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        assert!(
            names(&listing(&overlay, "")).is_empty(),
            "the removed base directory stays hidden after a reopen"
        );
        absent(&overlay, "dir");
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the base paths and bytes are identical after the removals"
        );
    }

    #[test]
    fn remove_dir_bottom_up_over_nested_whiteouts() {
        let tree = TempTree::new("directory-remove-bottom-up");
        let base = tree.dir("base");
        tree.file("base/parent/child/leaf.bin", b"base leaf");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        deleted(&overlay, r"parent\child\leaf.bin");
        removed(&overlay, r"parent\child");
        assert!(
            listing(&overlay, "parent").is_empty(),
            "the whiteouted child directory leaves its parent empty"
        );
        removed(&overlay, "parent");
        assert!(
            names(&listing(&overlay, "")).is_empty(),
            "the removed parent disappears from the root listing"
        );
        absent(&overlay, "parent");
        absent(&overlay, r"parent\child");
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        assert!(
            names(&listing(&overlay, "")).is_empty(),
            "the bottom-up removal stays hidden after a reopen"
        );
        absent(&overlay, "parent");
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the bottom-up removal never changes the base"
        );
    }

    #[test]
    fn remove_dir_overlay_only_leaves_no_whiteout() {
        let tree = TempTree::new("directory-remove-overlay-only");
        let base = tree.dir("base");
        tree.file("base/keep.bin", b"base keep");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        created(&overlay, "made");
        removed(&overlay, "made");
        assert!(
            !tree.join("overlay/data/made").exists(),
            "the overlay directory leaves the data area"
        );
        assert!(
            tree.manifest("overlay/whiteouts").is_empty(),
            "an overlay-only directory removal publishes no marker"
        );
        assert_eq!(
            names(&listing(&overlay, "")),
            vec!["keep.bin"],
            "the removed overlay directory disappears from the parent listing"
        );
        absent(&overlay, "made");
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        absent(&overlay, "made");
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "an overlay-only directory removal never changes the base"
        );
    }

    #[test]
    fn remove_dir_refuses_a_regular_file() {
        let tree = TempTree::new("directory-remove-file");
        let base = tree.dir("base");
        tree.file("base/file.bin", b"base file");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        let data_before = tree.manifest("overlay/data");
        let whiteouts_before = tree.manifest("overlay/whiteouts");
        let staging_before = tree.manifest("overlay/staging");
        match remove_dir(&overlay, "file.bin") {
            Err(error) => {
                assert!(matches!(error, OverlayError::NotADirectory { .. }));
                assert_eq!(
                    error.win32(),
                    87,
                    "removing a regular file reports ERROR_INVALID_PARAMETER"
                );
            }
            Ok(()) => panic!("a regular file cannot be removed as a directory"),
        }
        assert_eq!(
            read_file(&overlay, "file.bin"),
            b"base file",
            "the refused removal leaves the file visible"
        );
        assert_eq!(tree.manifest("overlay/data"), data_before);
        assert_eq!(tree.manifest("overlay/whiteouts"), whiteouts_before);
        assert_eq!(tree.manifest("overlay/staging"), staging_before);
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the refused removal never changes the base"
        );
    }

    #[test]
    fn create_dir_under_a_whiteouted_parent_is_not_found() {
        let tree = TempTree::new("directory-create-whiteout-parent");
        let base = tree.dir("base");
        tree.file("base/base.bin", b"base file");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        deleted(&overlay, "base.bin");
        let marker_before = tree.read("overlay/whiteouts/base.bin");
        let data_before = tree.manifest("overlay/data");
        let staging_before = tree.manifest("overlay/staging");

        match create_dir(&overlay, r"base.bin\child") {
            Err(OverlayError::NotFound { .. }) => {}
            other => panic!("a whiteouted parent must be NotFound, got {other:?}"),
        }
        assert_eq!(
            tree.read("overlay/whiteouts/base.bin"),
            marker_before,
            "the parent's marker is unchanged"
        );
        assert_eq!(
            tree.manifest("overlay/data"),
            data_before,
            "no directory is created under a whiteouted parent"
        );
        assert_eq!(
            tree.manifest("overlay/staging"),
            staging_before,
            "no staging work is created"
        );
        assert!(
            !tree.join("overlay/data/base.bin").exists(),
            "the whiteouted parent has no overlay directory"
        );
        drop(overlay);

        assert_eq!(tree.manifest("base"), base_before);
    }
}
