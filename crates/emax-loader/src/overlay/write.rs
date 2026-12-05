//! Writable opens, renames and attribute changes over the overlay namespace.
//!
//! A writable open claims the exclusive lease for its logical path before it decides whether a copy is needed, so two
//! spellings of one name cannot both publish. A base file is streamed once into an independent staging file with a
//! fixed 64 KiB buffer and published with a rename only after the copy and its flush succeed. The staged handle is
//! kept across the rename, so the caller receives a usable handle without reopening a published path. Rename and
//! attribute changes reuse the same copy-up and whiteout primitives, and report attributes through the winning layer's
//! own handle.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
    FILE_FLAGS_AND_ATTRIBUTES, MOVE_FILE_FLAGS, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
    SetFileAttributesW,
};
use windows::core::PCWSTR;

use crate::overlay::EntryKind;
use crate::overlay::directory::publish_whiteout;
use crate::overlay::error::OverlayError;
use crate::overlay::path::OverlayPath;
use crate::overlay::resolve::{FileAccess, OverlayFile, ResolvedEntry, resolve, resolve_base};
use crate::overlay::store::{Overlay, Session};
use crate::overlay::winfs::{EntryAccess, open_checked, probe_live_handle};

/// The fixed working storage a first copy-up streams with.
const COPY_BUFFER_LEN: usize = 64 * 1024;
/// How many staging names one open tries before it reports the collision.
const STAGING_ATTEMPTS: u32 = 8;
const ERROR_FILE_EXISTS: i32 = 80;
const ERROR_ALREADY_EXISTS: i32 = 183;
/// `ERROR_GEN_FAILURE`: used only when a standard-library I/O error carries no Win32 code.
const ERROR_GEN_FAILURE: i32 = 31;

/// The attribute bits [`Overlay::set_attributes`] accepts.
const SETTABLE_ATTRIBUTES: u32 = FILE_ATTRIBUTE_READONLY.0
    | FILE_ATTRIBUTE_HIDDEN.0
    | FILE_ATTRIBUTE_ARCHIVE.0
    | FILE_ATTRIBUTE_NORMAL.0;

static NEXT_STAGED: AtomicU64 = AtomicU64::new(0);

/// What a writable open does with the name's current merged state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteDisposition {
    /// The name must already be visible as a regular file.
    OpenExisting,
    /// The name must not be visible; an exact whiteout still counts as absent.
    CreateNew,
    /// An existing regular file is opened, otherwise an empty one is created.
    OpenOrCreate,
    /// An empty writable entry replaces whatever the name held.
    Replace,
    /// The name must be visible as a regular file, and its contents are discarded.
    Truncate,
}

/// How a writable handle may be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteAccess {
    /// Read and write from the start of the file.
    ReadWrite,
    /// Read and write, positioned at the end of the file.
    Append,
}

/// The attributes, size and FILETIME stamps a visible entry reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileInfo {
    /// The `FILE_ATTRIBUTE_*` bits the winning layer's handle reports.
    pub attributes: u32,
    /// The entry size in bytes, as the handle reports it.
    pub size: u64,
    /// The creation timestamp as a raw `FILETIME` value.
    pub creation: u64,
    /// The last-access timestamp as a raw `FILETIME` value.
    pub access: u64,
    /// The last-write timestamp as a raw `FILETIME` value.
    pub write: u64,
}

/// What the disposition table decided for one visible state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// Open the published overlay file in place.
    Open,
    /// Empty the published overlay file in place.
    Truncate,
    /// Stream the base file into a new published overlay file.
    CopyUp,
    /// Publish an empty overlay file.
    CreateEmpty,
}

impl Overlay {
    /// Opens `path` for writing through the merged view.
    ///
    /// The handle holds the exclusive lease on the logical path while it lives, so case aliases of one name contend
    /// for one key and a second writer or first copy cannot publish concurrently. A content-preserving open of a
    /// base-only file streams that file once into staging and publishes it; an already published file is opened in
    /// place and copies no base bytes. Append positions the handle at the end of the preserved contents.
    pub fn open_write(
        &self,
        path: &OverlayPath,
        disposition: WriteDisposition,
        access: WriteAccess,
    ) -> Result<OverlayFile, OverlayError> {
        let session = self.session();
        let lease = session.try_write_lease(path)?;
        let entry = resolve(session, path)?;
        let action = plan(entry, disposition, path)?;
        let mut file = match action {
            Action::Open => open_published(session, path)?,
            Action::Truncate => {
                let file = open_published(session, path)?;
                file.set_len(0).map_err(|error| {
                    io_error(
                        "empty a published overlay file",
                        &session.data().join(path.as_relative_path()),
                        &error,
                    )
                })?;
                file
            }
            Action::CopyUp => copy_up(session, path)?,
            Action::CreateEmpty => create_empty(session, path)?,
        };
        let position = match access {
            WriteAccess::ReadWrite => SeekFrom::Start(0),
            WriteAccess::Append => SeekFrom::End(0),
        };
        if let Err(error) = file.seek(position) {
            return Err(io_error(
                "position a writable overlay file",
                &session.data().join(path.as_relative_path()),
                &error,
            ));
        }
        let file_access = match access {
            WriteAccess::ReadWrite => FileAccess::ReadWrite,
            WriteAccess::Append => FileAccess::Append,
        };
        Ok(OverlayFile::new(
            file,
            lease,
            Arc::clone(session),
            file_access,
        ))
    }

    /// Renames a visible regular file through the merged view.
    ///
    /// Both paths take exclusive leases in [`OverlayPath::identity`] order, so two concurrent renames of the same pair
    /// cannot deadlock; one shared identity takes a single lease. An unchanged spelling is a validated no-op, and a
    /// different spelling of the same identity is a case-only rename: the destination is the source itself, so it is
    /// never an occupied target and `replace` does not refuse it. The operation refuses directories and the title
    /// root with [`OverlayError::Unsupported`]. A base-only source is copied up first, the base source's exact
    /// whiteout is published before the overlay file moves, and a move that then fails leaves the overlay source
    /// winning over the marker. Without `replace`, a destination of a different identity returns
    /// [`OverlayError::TargetExists`] before any mutation. With `replace`, an overlay destination is replaced and a
    /// base-only destination is shadowed by the moved overlay file.
    pub fn rename(
        &self,
        from: &OverlayPath,
        to: &OverlayPath,
        replace: bool,
    ) -> Result<(), OverlayError> {
        if from.is_root() || to.is_root() {
            return Err(unsupported(from, "the title root cannot be renamed"));
        }
        let session = self.session();
        if from.identity() == to.identity() {
            let _lease = session.try_write_lease(from)?;
            if from.as_relative_path() == to.as_relative_path() {
                return require_rename_source(session, from);
            }
            return rename_locked(session, from, to, replace, true);
        }
        let _leases = if from.identity() < to.identity() {
            (session.try_write_lease(from)?, session.try_write_lease(to)?)
        } else {
            (session.try_write_lease(to)?, session.try_write_lease(from)?)
        };
        rename_locked(session, from, to, replace, false)
    }

    /// Sets the supported attributes on a visible regular file.
    ///
    /// Only `READONLY`, `HIDDEN`, `ARCHIVE` and `NORMAL` are accepted; any other bit is
    /// [`OverlayError::InvalidParameter`] before a lease, copy or handle is touched. A base-only file is copied up
    /// first and the copy-up handle is closed before the attribute call, so the base is never changed. A directory is
    /// [`OverlayError::NotAFile`] and an absent name is [`OverlayError::NotFound`].
    pub fn set_attributes(&self, path: &OverlayPath, attributes: u32) -> Result<(), OverlayError> {
        if attributes & !SETTABLE_ATTRIBUTES != 0 {
            return Err(OverlayError::InvalidParameter {
                path: logical(path),
                detail: "an unsupported file attribute bit",
            });
        }
        let session = self.session();
        let _lease = session.try_write_lease(path)?;
        let layer = resolve(session, path)?;
        match layer {
            ResolvedEntry::Overlay { kind } | ResolvedEntry::Base { kind } => {
                if kind != EntryKind::File {
                    return Err(OverlayError::NotAFile {
                        path: logical(path),
                    });
                }
            }
            ResolvedEntry::Whiteout | ResolvedEntry::Missing => return Err(not_found(path)),
        }
        if matches!(layer, ResolvedEntry::Base { .. }) {
            drop(copy_up(session, path)?);
        }
        let overlay_path = session.data().join(path.as_relative_path());
        let wide = verbatim_wide_path(&overlay_path);
        // SAFETY: `wide` is a null-terminated UTF-16 copy of a live path that outlives the call, and `attributes` was
        // narrowed to the Win32 attribute mask accepted above before any file was created or changed.
        unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(attributes)) }
            .map_err(|error| OverlayError::Io {
                operation: "set file attributes",
                path: overlay_path,
                code: win32_code(&error),
            })
    }

    /// Reads the attributes, size and timestamps of a visible entry through the merged view.
    ///
    /// The winning layer is opened through its checked entry handle, never a bare path metadata call, so a reparse
    /// point or short-name alias stays a typed error. The read takes no path lease: native attribute queries answer
    /// while another handle holds the file open, and the checked handles share read, write and delete. The title root
    /// and directories answer with the handle's own metadata, including `FILE_ATTRIBUTE_DIRECTORY`; a whiteout or an
    /// absent name is [`OverlayError::NotFound`].
    pub fn attributes(&self, path: &OverlayPath) -> Result<FileInfo, OverlayError> {
        let session = self.session();
        let (root, entry) = match resolve(session, path)? {
            ResolvedEntry::Overlay { .. } => (
                session.data(),
                open_checked(session.data(), path.as_relative_path(), EntryAccess::Read)?,
            ),
            ResolvedEntry::Base { .. } => {
                (session.roots().base(), session.roots().open_base(path)?)
            }
            ResolvedEntry::Whiteout | ResolvedEntry::Missing => return Err(not_found(path)),
        };
        let source = root.join(path.as_relative_path());
        let metadata = entry
            .file()
            .metadata()
            .map_err(|error| io_error("read file attributes", &source, &error))?;
        Ok(FileInfo {
            attributes: metadata.file_attributes(),
            size: metadata.file_size(),
            creation: metadata.creation_time(),
            access: metadata.last_access_time(),
            write: metadata.last_write_time(),
        })
    }
}

/// The rename plan for one pair of path identities, with the leases already held.
///
/// `same_file` says the two spellings share one identity, so a visible destination is the source itself and only a
/// case-only rename of its spelling remains; it is not a target the caller failed to allow replacing.
fn rename_locked(
    session: &Session,
    from: &OverlayPath,
    to: &OverlayPath,
    replace: bool,
    same_file: bool,
) -> Result<(), OverlayError> {
    let source = resolve(session, from)?;
    let source_kind = match source {
        ResolvedEntry::Overlay { kind } | ResolvedEntry::Base { kind } => kind,
        ResolvedEntry::Whiteout | ResolvedEntry::Missing => return Err(not_found(from)),
    };
    require_rename_file(source_kind, from)?;
    let target = resolve(session, to)?;
    match target {
        ResolvedEntry::Overlay { kind } | ResolvedEntry::Base { kind } => {
            require_rename_file(kind, to)?;
            if !replace && !same_file {
                return Err(OverlayError::TargetExists { path: logical(to) });
            }
        }
        ResolvedEntry::Whiteout | ResolvedEntry::Missing => {}
    }
    require_rename_parent(session, to)?;
    probe_rename_target(session, &source, from)?;
    probe_rename_target(session, &target, to)?;
    if matches!(source, ResolvedEntry::Base { .. }) {
        drop(copy_up(session, from)?);
    }
    if resolve_base(session, from)? == Some(EntryKind::File) {
        publish_whiteout(session, from)?;
    }
    materialize_parents(session.data(), to)?;
    let data_from = session.data().join(from.as_relative_path());
    let data_to = session.data().join(to.as_relative_path());
    move_data_file(&data_from, &data_to, to, replace)
}

/// Refuses a rename whose visible source or destination still has a live native handle.
///
/// A rename moves the name away from, or onto, one exact file; a live handle without sharing delete makes native
/// Windows report `ERROR_SHARING_VIOLATION`. A whiteout or missing entry holds no file to probe.
fn probe_rename_target(
    session: &Session,
    entry: &ResolvedEntry,
    path: &OverlayPath,
) -> Result<(), OverlayError> {
    let root = match entry {
        ResolvedEntry::Overlay { .. } => session.data(),
        ResolvedEntry::Base { .. } => session.roots().base(),
        ResolvedEntry::Whiteout | ResolvedEntry::Missing => return Ok(()),
    };
    probe_live_handle(root, path.as_relative_path(), path)
}

/// The unchanged-spelling rename source check: a visible regular file, or the typed refusal.
fn require_rename_source(session: &Session, path: &OverlayPath) -> Result<(), OverlayError> {
    let kind = match resolve(session, path)? {
        ResolvedEntry::Overlay { kind } | ResolvedEntry::Base { kind } => kind,
        ResolvedEntry::Whiteout | ResolvedEntry::Missing => return Err(not_found(path)),
    };
    require_rename_file(kind, path)
}

fn require_rename_file(kind: EntryKind, path: &OverlayPath) -> Result<(), OverlayError> {
    if kind == EntryKind::Directory {
        return Err(unsupported(path, "directory rename is not supported"));
    }
    Ok(())
}

/// The destination parent must be a visible directory; a rename never materializes a missing namespace.
fn require_rename_parent(session: &Session, to: &OverlayPath) -> Result<(), OverlayError> {
    let parent = to.as_relative_path().parent().unwrap_or(Path::new(""));
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    let parent_path = OverlayPath::parse(parent)?;
    match resolve(session, &parent_path)? {
        ResolvedEntry::Overlay { kind } | ResolvedEntry::Base { kind } => {
            if kind != EntryKind::Directory {
                return Err(OverlayError::NotADirectory { path: logical(to) });
            }
            Ok(())
        }
        ResolvedEntry::Whiteout | ResolvedEntry::Missing => {
            Err(OverlayError::NotFound { path: logical(to) })
        }
    }
}

/// Moves one overlay data file onto another name, replacing only when the caller allowed it.
fn move_data_file(
    from: &Path,
    to: &Path,
    target: &OverlayPath,
    replace: bool,
) -> Result<(), OverlayError> {
    let source = verbatim_wide_path(from);
    let destination = verbatim_wide_path(to);
    let flags = if replace {
        MOVEFILE_REPLACE_EXISTING
    } else {
        MOVE_FILE_FLAGS(0)
    };
    // SAFETY: both buffers are null-terminated UTF-16 copies of live paths that outlive the call; the flags never ask
    // for delayed-until-reboot movement and only add replacement when the caller allowed it.
    match unsafe { MoveFileExW(PCWSTR(source.as_ptr()), PCWSTR(destination.as_ptr()), flags) } {
        Ok(()) => Ok(()),
        Err(error) => {
            let code = win32_code(&error);
            if !replace && (code == ERROR_FILE_EXISTS || code == ERROR_ALREADY_EXISTS) {
                Err(OverlayError::TargetExists {
                    path: logical(target),
                })
            } else {
                Err(OverlayError::Io {
                    operation: "rename an overlay file",
                    path: to.to_path_buf(),
                    code,
                })
            }
        }
    }
}

/// The disposition table: what a writable open does for one visible state.
fn plan(
    entry: ResolvedEntry,
    disposition: WriteDisposition,
    path: &OverlayPath,
) -> Result<Action, OverlayError> {
    match disposition {
        WriteDisposition::OpenExisting => match entry {
            ResolvedEntry::Overlay { kind } => {
                require_visible_file(kind, path)?;
                Ok(Action::Open)
            }
            ResolvedEntry::Base { kind } => {
                require_visible_file(kind, path)?;
                Ok(Action::CopyUp)
            }
            ResolvedEntry::Whiteout | ResolvedEntry::Missing => Err(not_found(path)),
        },
        WriteDisposition::CreateNew => match entry {
            ResolvedEntry::Overlay { .. } | ResolvedEntry::Base { .. } => {
                Err(OverlayError::AlreadyExists {
                    path: logical(path),
                })
            }
            ResolvedEntry::Whiteout | ResolvedEntry::Missing => Ok(Action::CreateEmpty),
        },
        WriteDisposition::OpenOrCreate => match entry {
            ResolvedEntry::Overlay { kind } => {
                require_visible_file(kind, path)?;
                Ok(Action::Open)
            }
            ResolvedEntry::Base { kind } => {
                require_visible_file(kind, path)?;
                Ok(Action::CopyUp)
            }
            ResolvedEntry::Whiteout | ResolvedEntry::Missing => Ok(Action::CreateEmpty),
        },
        WriteDisposition::Replace => match entry {
            ResolvedEntry::Overlay { kind } => {
                require_visible_file(kind, path)?;
                Ok(Action::Truncate)
            }
            ResolvedEntry::Base { kind } => {
                require_visible_file(kind, path)?;
                Ok(Action::CreateEmpty)
            }
            ResolvedEntry::Whiteout | ResolvedEntry::Missing => Ok(Action::CreateEmpty),
        },
        WriteDisposition::Truncate => match entry {
            ResolvedEntry::Overlay { kind } => {
                require_visible_file(kind, path)?;
                Ok(Action::Truncate)
            }
            ResolvedEntry::Base { kind } => {
                require_visible_file(kind, path)?;
                Ok(Action::CreateEmpty)
            }
            ResolvedEntry::Whiteout | ResolvedEntry::Missing => Err(not_found(path)),
        },
    }
}

fn require_visible_file(kind: EntryKind, path: &OverlayPath) -> Result<(), OverlayError> {
    if kind == EntryKind::Directory {
        return Err(OverlayError::NotAFile {
            path: logical(path),
        });
    }
    Ok(())
}

/// Opens the published overlay file for mutation; it is the handle the caller keeps.
fn open_published(session: &Session, path: &OverlayPath) -> Result<File, OverlayError> {
    let entry = open_checked(session.data(), path.as_relative_path(), EntryAccess::Mutate)?;
    if entry.kind() != EntryKind::File {
        return Err(OverlayError::NotAFile {
            path: logical(path),
        });
    }
    Ok(entry.into_file())
}

/// Streams the base file once into a staged independent file and publishes it.
fn copy_up(session: &Session, path: &OverlayPath) -> Result<File, OverlayError> {
    let destination = session.data().join(path.as_relative_path());
    materialize_parents(session.data(), path)?;
    let (mut staged, staged_path) = create_staged(session)?;
    let guard = StagingFile::new(staged_path);
    stream_base(session, path, &mut staged, guard.path())?;
    publish_staged(guard.path(), &destination, path)?;
    note_copy_up();
    guard.disarm();
    Ok(staged)
}

/// Publishes an empty overlay file without reading any base bytes.
fn create_empty(session: &Session, path: &OverlayPath) -> Result<File, OverlayError> {
    let destination = session.data().join(path.as_relative_path());
    materialize_parents(session.data(), path)?;
    let (staged, staged_path) = create_staged(session)?;
    let guard = StagingFile::new(staged_path);
    publish_staged(guard.path(), &destination, path)?;
    guard.disarm();
    Ok(staged)
}

/// Copies each base byte once, with fixed working storage, and flushes the staged file before publication.
fn stream_base(
    session: &Session,
    path: &OverlayPath,
    staged: &mut File,
    staged_path: &Path,
) -> Result<(), OverlayError> {
    let base_path = session.roots().base().join(path.as_relative_path());
    let entry = session.roots().open_base(path)?;
    if entry.kind() != EntryKind::File {
        return Err(OverlayError::NotAFile {
            path: logical(path),
        });
    }
    let mut base = entry.into_file();
    let mut buffer = vec![0u8; COPY_BUFFER_LEN];
    let mut streamed = 0u64;
    loop {
        let read = base
            .read(&mut buffer)
            .map_err(|error| io_error("read a base file for copy-up", &base_path, &error))?;
        if read == 0 {
            break;
        }
        staged
            .write_all(&buffer[..read])
            .map_err(|error| io_error("stream a base file into staging", staged_path, &error))?;
        let read = read as u64;
        streamed += read;
        note_streamed(read);
        crash_point("staged_copy");
        if let Some(error) = injected_failure(streamed, staged_path) {
            return Err(error);
        }
        stall_after_chunk();
    }
    staged
        .sync_all()
        .map_err(|error| io_error("flush a staged copy", staged_path, &error))?;
    Ok(())
}

/// Creates the overlay directories a published destination needs, verifying each one.
fn materialize_parents(data: &Path, path: &OverlayPath) -> Result<(), OverlayError> {
    let components: Vec<_> = path.as_relative_path().components().collect();
    let mut prefix = PathBuf::new();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        prefix.push(component.as_os_str());
        let directory = data.join(&prefix);
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(io_error("create an overlay directory", &directory, &error));
            }
        }
        let entry = open_checked(data, &prefix, EntryAccess::Read)?;
        if entry.kind() != EntryKind::Directory {
            return Err(OverlayError::NotADirectory {
                path: logical(path),
            });
        }
    }
    Ok(())
}

/// Creates an empty independent file in the staging area.
fn create_staged(session: &Session) -> Result<(File, PathBuf), OverlayError> {
    let mut attempted = session.staging().to_path_buf();
    for _ in 0..STAGING_ATTEMPTS {
        let serial = NEXT_STAGED.fetch_add(1, Ordering::Relaxed);
        attempted = session
            .staging()
            .join(format!("copy-{:08x}-{serial:016x}.tmp", std::process::id()));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&attempted)
        {
            Ok(file) => return Ok((file, attempted)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error("create a staged copy", &attempted, &error)),
        }
    }
    Err(OverlayError::Io {
        operation: "create a staged copy",
        path: attempted,
        code: ERROR_ALREADY_EXISTS,
    })
}

/// Publishes a staged file at `destination` with a same-volume rename that never replaces a visible entry.
fn publish_staged(
    staged: &Path,
    destination: &Path,
    path: &OverlayPath,
) -> Result<(), OverlayError> {
    let source = verbatim_wide_path(staged);
    let target = verbatim_wide_path(destination);
    // SAFETY: both buffers are null-terminated UTF-16 copies of live paths that outlive the call, and the flags omit
    // `MOVEFILE_REPLACE_EXISTING`, so a destination that appeared after the copy cannot be replaced.
    match unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(target.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    } {
        Ok(()) => Ok(()),
        Err(error) => {
            let code = win32_code(&error);
            if code == ERROR_FILE_EXISTS || code == ERROR_ALREADY_EXISTS {
                Err(OverlayError::AlreadyExists {
                    path: logical(path),
                })
            } else {
                Err(OverlayError::Io {
                    operation: "publish a staged overlay file",
                    path: destination.to_path_buf(),
                    code,
                })
            }
        }
    }
}

/// A staged file removed when its operation fails before publication.
struct StagingFile {
    path: PathBuf,
}

impl StagingFile {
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

impl Drop for StagingFile {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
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
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::overlay::error::OverlayError;

    /// `ERROR_WRITE_FAULT`: the typed code a test-only injected copy failure reports.
    const ERROR_WRITE_FAULT: i32 = 29;
    /// A stalled copy is released or gives up after this bound, so a broken fixture cannot hang the runner.
    const STALL_BOUND: Duration = Duration::from_secs(30);

    static COPY_UPS: AtomicU64 = AtomicU64::new(0);
    static BASE_BYTES: AtomicU64 = AtomicU64::new(0);
    static FAIL_AFTER: AtomicU64 = AtomicU64::new(u64::MAX);
    static STALL: Mutex<Option<Arc<CopyStall>>> = Mutex::new(None);

    /// A deterministic rendezvous a copy reaches after its first chunk and leaves when the test releases it.
    pub(crate) struct CopyStall {
        reached: Sender<()>,
        release: Mutex<Receiver<()>>,
    }

    /// The test's ends of a [`CopyStall`].
    pub(crate) struct CopyStallControl {
        pub(crate) reached: Receiver<()>,
        pub(crate) release: Sender<()>,
    }

    impl CopyStall {
        pub(crate) fn new() -> (Arc<Self>, CopyStallControl) {
            let (reached_tx, reached_rx) = channel();
            let (release_tx, release_rx) = channel();
            (
                Arc::new(Self {
                    reached: reached_tx,
                    release: Mutex::new(release_rx),
                }),
                CopyStallControl {
                    reached: reached_rx,
                    release: release_tx,
                },
            )
        }

        fn wait(&self) {
            let _ = self.reached.send(());
            let release = self
                .release
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = release.recv_timeout(STALL_BOUND);
        }
    }

    pub(super) fn reset() {
        COPY_UPS.store(0, Ordering::Relaxed);
        BASE_BYTES.store(0, Ordering::Relaxed);
        FAIL_AFTER.store(u64::MAX, Ordering::Relaxed);
        *STALL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    pub(super) fn stats() -> (u64, u64) {
        (
            COPY_UPS.load(Ordering::Relaxed),
            BASE_BYTES.load(Ordering::Relaxed),
        )
    }

    pub(super) fn fail_after(bytes: u64) {
        FAIL_AFTER.store(bytes, Ordering::Relaxed);
    }

    pub(super) fn stall_next(stall: Arc<CopyStall>) {
        *STALL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stall);
    }

    pub(super) fn note_streamed(bytes: u64) {
        BASE_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(super) fn note_copy_up() {
        COPY_UPS.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn injected_failure(streamed: u64, staged: &Path) -> Option<OverlayError> {
        if streamed < FAIL_AFTER.load(Ordering::Relaxed) {
            return None;
        }
        Some(OverlayError::Io {
            operation: "stream a base file into staging",
            path: staged.to_path_buf(),
            code: ERROR_WRITE_FAULT,
        })
    }

    pub(super) fn stall_after_chunk() {
        let stall = STALL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(stall) = stall {
            stall.wait();
        }
    }
}

#[cfg(test)]
use seams::{injected_failure, note_copy_up, note_streamed, stall_after_chunk};

#[cfg(test)]
use crate::overlay::test_support::crash_point;

/// The deterministic copy-up counters, visible to the overlay recovery tests only.
#[cfg(test)]
pub(crate) fn copy_up_stats() -> (u64, u64) {
    seams::stats()
}

/// Resets the deterministic copy-up counters between measured operations.
#[cfg(test)]
pub(crate) fn reset_copy_up_stats() {
    seams::reset();
}

#[cfg(not(test))]
#[inline]
fn crash_point(_phase: &str) {}

#[cfg(not(test))]
#[inline]
fn note_streamed(_bytes: u64) {}

#[cfg(not(test))]
#[inline]
fn note_copy_up() {}

#[cfg(not(test))]
#[inline]
fn injected_failure(_streamed: u64, _staged: &Path) -> Option<OverlayError> {
    None
}

#[cfg(not(test))]
#[inline]
fn stall_after_chunk() {}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::windows::fs::MetadataExt;
    use std::path::Path;
    use std::sync::{Mutex, MutexGuard};
    use std::thread;
    use std::time::Duration;

    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM,
    };

    use crate::overlay::error::OverlayError;
    use crate::overlay::path::OverlayPath;
    use crate::overlay::resolve::{ResolvedEntry, resolve};
    use crate::overlay::store::Overlay;
    use crate::overlay::test_support::{TempTree, manifest, short_path};

    use super::seams::{CopyStall, fail_after, reset, stall_next, stats};
    use super::{FileInfo, OverlayFile, WriteAccess, WriteDisposition, publish_staged};

    const STALL_TIMEOUT: Duration = Duration::from_secs(10);

    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> MutexGuard<'static, ()> {
        match SERIAL.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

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

    fn writable(
        overlay: &Overlay,
        input: &str,
        disposition: WriteDisposition,
        access: WriteAccess,
    ) -> Result<OverlayFile, OverlayError> {
        overlay.open_write(&parse(input), disposition, access)
    }

    fn opened(
        overlay: &Overlay,
        input: &str,
        disposition: WriteDisposition,
        access: WriteAccess,
    ) -> OverlayFile {
        match writable(overlay, input, disposition, access) {
            Ok(file) => file,
            Err(error) => {
                panic!("a writable open of {input:?} with {disposition:?} should succeed: {error}")
            }
        }
    }

    fn refused(
        overlay: &Overlay,
        input: &str,
        disposition: WriteDisposition,
        access: WriteAccess,
    ) -> OverlayError {
        match writable(overlay, input, disposition, access) {
            Ok(_) => panic!("a writable open of {input:?} with {disposition:?} should be refused"),
            Err(error) => error,
        }
    }

    fn read_all(file: &mut OverlayFile) -> Vec<u8> {
        if let Err(error) = file.seek(SeekFrom::Start(0)) {
            panic!("seeking an overlay handle to its start failed: {error}");
        }
        let mut bytes = Vec::new();
        if let Err(error) = file.read_to_end(&mut bytes) {
            panic!("reading an overlay handle failed: {error}");
        }
        bytes
    }

    fn contents(overlay: &Overlay, input: &str) -> Vec<u8> {
        let mut file = match overlay.open_read(&parse(input)) {
            Ok(file) => file,
            Err(error) => panic!("{input:?} should be readable: {error}"),
        };
        read_all(&mut file)
    }

    fn write(file: &mut OverlayFile, bytes: &[u8]) {
        if let Err(error) = file.write_all(bytes) {
            panic!("writing an overlay handle failed: {error}");
        }
        if let Err(error) = file.flush() {
            panic!("flushing an overlay handle failed: {error}");
        }
    }

    fn write_at_end(file: &mut OverlayFile, bytes: &[u8]) {
        if let Err(error) = file.seek(SeekFrom::End(0)) {
            panic!("seeking an overlay handle to its end failed: {error}");
        }
        write(file, bytes);
    }

    fn rows(count: usize) -> Vec<u8> {
        (0..count).map(|index| (index % 251) as u8).collect()
    }

    #[test]
    fn first_writable_open_copies_once_and_reopen_copies_nothing() {
        let _serial = serial();
        let tree = TempTree::new("write-copy-once");
        let base = tree.dir("base");
        let payload = rows(1024 * 1024);
        tree.file("base/big.bin", &payload);
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        let base_before = tree.manifest("base");

        reset();
        let mut first = opened(
            &overlay,
            "big.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        );
        assert_eq!(
            stats(),
            (1, payload.len() as u64),
            "the first content-preserving open copies the base once"
        );
        assert_eq!(
            read_all(&mut first),
            payload,
            "the writable handle starts with the base contents"
        );
        write_at_end(&mut first, b"tail");
        drop(first);

        reset();
        let mut repeat = opened(
            &overlay,
            "big.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        );
        assert_eq!(
            stats(),
            (0, 0),
            "a repeat open of the materialized file copies nothing"
        );
        let mut expected = payload.clone();
        expected.extend_from_slice(b"tail");
        assert_eq!(read_all(&mut repeat), expected);
        drop(repeat);

        drop(overlay);
        reset();
        let reopened = open(&base, &overlay_dir);
        let mut file = opened(
            &reopened,
            "big.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        );
        assert_eq!(stats(), (0, 0), "a reopen of the session copies nothing");
        assert_eq!(
            read_all(&mut file),
            expected,
            "the published copy survives a reopen"
        );
        drop(file);
        drop(reopened);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "copy-up never changes the base"
        );
        assert_eq!(
            tree.read("overlay/data/big.bin"),
            expected,
            "the published copy holds the base bytes plus the write"
        );
    }

    #[test]
    fn append_writes_go_to_end_after_seek_and_read() {
        let _serial = serial();
        let tree = TempTree::new("write-append-position");
        let base = tree.dir("base");
        let payload = rows(64);
        tree.file("base/append-copy.bin", &payload);
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);

        reset();
        let mut copied = opened(
            &overlay,
            "append-copy.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::Append,
        );
        assert_eq!(stats(), (1, payload.len() as u64));
        assert_eq!(copied.seek(SeekFrom::Start(0)).expect("seek start"), 0);
        let mut head = [0u8; 4];
        copied.read_exact(&mut head).expect("read the first bytes");
        assert_eq!(head, payload[..4], "reading moves the cursor");
        write(&mut copied, b"-tail");
        drop(copied);
        let mut expected = payload.clone();
        expected.extend_from_slice(b"-tail");
        assert_eq!(
            tree.read("overlay/data/append-copy.bin"),
            expected,
            "an append write after a seek/read still lands at EOF"
        );

        tree.file("overlay/data/append-published.bin", b"published head");
        reset();
        let mut published = opened(
            &overlay,
            "append-published.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::Append,
        );
        assert_eq!(stats(), (0, 0));
        assert_eq!(published.seek(SeekFrom::Start(0)).expect("seek start"), 0);
        let mut prefix = [0u8; 3];
        published
            .read_exact(&mut prefix)
            .expect("read the published prefix");
        assert_eq!(&prefix, b"pub");
        write(&mut published, b" added");
        drop(published);
        assert_eq!(
            tree.read("overlay/data/append-published.bin"),
            b"published head added",
            "an already-published append handle also writes at EOF"
        );
    }

    #[test]
    fn create_new_under_a_short_name_ancestor_is_refused() {
        let _serial = serial();
        let tree = TempTree::new("write-short-ancestor");
        let base = tree.dir("base");
        let long_dir = tree.dir("base/LongDirectoryName");
        let Some(short_dir) = short_path(&long_dir) else {
            return;
        };
        let Some(short_base) = short_path(&base) else {
            return;
        };
        let Ok(short_relative) = short_dir.strip_prefix(&short_base) else {
            return;
        };
        if short_relative == Path::new("LongDirectoryName") {
            return;
        }
        let target = short_relative.join("new.bin");
        let input = target.to_string_lossy().into_owned();
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        let base_before = tree.manifest("base");

        match writable(
            &overlay,
            &input,
            WriteDisposition::CreateNew,
            WriteAccess::ReadWrite,
        ) {
            Err(OverlayError::ShortNameAlias { .. }) => {}
            Ok(_) => panic!("a create under a short-name ancestor must be refused"),
            Err(error) => panic!("a short-name ancestor must be a typed refusal, got {error}"),
        }
        assert!(
            !tree.join("overlay/data").join(short_relative).exists(),
            "a refused create must not materialize the alias directory"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused create must not change the base"
        );
    }

    #[test]
    fn truncate_and_replace_copy_zero_base_bytes() {
        let _serial = serial();
        let tree = TempTree::new("write-empty");
        let base = tree.dir("base");
        tree.file("base/truncate.bin", &rows(256 * 1024));
        tree.file("base/replace.bin", &rows(128 * 1024));
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        let base_before = tree.manifest("base");

        reset();
        let mut truncated = opened(
            &overlay,
            "truncate.bin",
            WriteDisposition::Truncate,
            WriteAccess::ReadWrite,
        );
        assert_eq!(
            stats(),
            (0, 0),
            "truncating a base file copies zero base bytes"
        );
        assert!(
            read_all(&mut truncated).is_empty(),
            "a truncating open starts empty"
        );
        write(&mut truncated, b"truncated and rewritten");
        assert_eq!(read_all(&mut truncated), b"truncated and rewritten");
        drop(truncated);

        reset();
        let mut replaced = opened(
            &overlay,
            "replace.bin",
            WriteDisposition::Replace,
            WriteAccess::ReadWrite,
        );
        assert_eq!(
            stats(),
            (0, 0),
            "replacing a base file copies zero base bytes"
        );
        assert!(
            read_all(&mut replaced).is_empty(),
            "a replacing open starts empty"
        );
        write(&mut replaced, b"replacement");
        drop(replaced);

        reset();
        let mut absent = opened(
            &overlay,
            "absent.bin",
            WriteDisposition::Replace,
            WriteAccess::ReadWrite,
        );
        assert_eq!(stats(), (0, 0));
        assert!(read_all(&mut absent).is_empty());
        write(&mut absent, b"absent replaced");
        drop(absent);
        assert_eq!(contents(&overlay, "absent.bin"), b"absent replaced");

        match refused(
            &overlay,
            "also-absent.bin",
            WriteDisposition::Truncate,
            WriteAccess::ReadWrite,
        ) {
            OverlayError::NotFound { .. } => {}
            other => panic!("truncation requires a visible file, got {other}"),
        }

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "truncate and replace never change the base"
        );
        assert_eq!(
            tree.read("overlay/data/truncate.bin"),
            b"truncated and rewritten"
        );
        assert_eq!(tree.read("overlay/data/replace.bin"), b"replacement");
    }

    #[test]
    fn write_dispositions_respect_merged_visibility() {
        let _serial = serial();
        let tree = TempTree::new("write-dispositions");
        let base = tree.dir("base");
        tree.file("base/visible.bin", b"base visible");
        tree.file("base/hidden.bin", b"base hidden");
        tree.file("base/shadowed.bin", b"base shadowed");
        tree.file("base/append.bin", b"head");
        tree.file("base/whiteout-only.bin", b"base whiteout only");
        tree.file("base/truncate.bin", b"base truncate");
        tree.file("base/base-only-new.bin", b"base only new");
        tree.file("base/dir/child.bin", b"child");
        tree.file("base/nested/deep/child.bin", b"nested child");
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        tree.file("overlay/data/shadowed.bin", b"overlay shadowed");
        tree.dir("overlay/data/overlay-dir");
        tree.file("overlay/whiteouts/hidden.bin", b"");
        tree.file("overlay/whiteouts/whiteout-only.bin", b"");
        let base_before = tree.manifest("base");

        reset();
        let mut visible = opened(
            &overlay,
            "visible.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        );
        assert_eq!(stats().0, 1, "the base file is copied up once");
        assert_eq!(stats().1, b"base visible".len() as u64);
        assert_eq!(read_all(&mut visible), b"base visible");
        drop(visible);

        match refused(
            &overlay,
            "missing.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        ) {
            OverlayError::NotFound { path } => assert_eq!(path, Path::new("missing.bin")),
            other => panic!("a missing name does not open, got {other}"),
        }
        for disposition in [WriteDisposition::OpenExisting, WriteDisposition::Truncate] {
            match refused(&overlay, "hidden.bin", disposition, WriteAccess::ReadWrite) {
                OverlayError::NotFound { .. } => {}
                other => panic!("a whiteout is absent for {disposition:?}, got {other}"),
            }
        }
        for input in ["dir", "overlay-dir"] {
            match refused(
                &overlay,
                input,
                WriteDisposition::OpenExisting,
                WriteAccess::ReadWrite,
            ) {
                OverlayError::NotAFile { path } => assert_eq!(path, Path::new(input)),
                other => panic!("{input:?} is a directory, got {other}"),
            }
        }
        match overlay.open_write(
            &OverlayPath::root(),
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        ) {
            Err(OverlayError::NotAFile { .. }) => {}
            Ok(_) => panic!("the title root must not open as a writable file"),
            Err(other) => panic!("the title root is a directory, got {other}"),
        }

        reset();
        let mut opened_base = opened(
            &overlay,
            "base-only-new.bin",
            WriteDisposition::OpenOrCreate,
            WriteAccess::ReadWrite,
        );
        assert_eq!(
            stats(),
            (1, b"base only new".len() as u64),
            "open-or-create copies a base-only file once"
        );
        assert_eq!(
            read_all(&mut opened_base),
            b"base only new",
            "open-or-create preserves the base bytes"
        );
        drop(opened_base);

        for input in ["visible.bin", "base-only-new.bin", "shadowed.bin", "dir"] {
            match refused(
                &overlay,
                input,
                WriteDisposition::CreateNew,
                WriteAccess::ReadWrite,
            ) {
                OverlayError::AlreadyExists { path } => assert_eq!(path, Path::new(input)),
                other => panic!("create-new over the visible {input:?} fails, got {other}"),
            }
        }

        reset();
        let mut created = opened(
            &overlay,
            "hidden.bin",
            WriteDisposition::CreateNew,
            WriteAccess::ReadWrite,
        );
        assert_eq!(stats(), (0, 0), "create-new copies no base bytes");
        assert!(
            read_all(&mut created).is_empty(),
            "create-new over a whiteout starts empty"
        );
        write(&mut created, b"created after whiteout");
        drop(created);
        assert!(
            tree.join("overlay/whiteouts/hidden.bin").exists(),
            "create-new keeps the whiteout marker"
        );
        assert_eq!(
            contents(&overlay, "hidden.bin"),
            b"created after whiteout",
            "the new overlay entry wins over the retained whiteout"
        );

        let mut new_file = opened(
            &overlay,
            "new.bin",
            WriteDisposition::CreateNew,
            WriteAccess::ReadWrite,
        );
        write(&mut new_file, b"new file");
        drop(new_file);
        assert_eq!(contents(&overlay, "new.bin"), b"new file");

        let mut preserved = opened(
            &overlay,
            "shadowed.bin",
            WriteDisposition::OpenOrCreate,
            WriteAccess::ReadWrite,
        );
        assert_eq!(
            read_all(&mut preserved),
            b"overlay shadowed",
            "open-or-create preserves an existing overlay entry"
        );
        write_at_end(&mut preserved, b" tail");
        drop(preserved);
        assert_eq!(contents(&overlay, "shadowed.bin"), b"overlay shadowed tail");

        reset();
        let mut whiteout_created = opened(
            &overlay,
            "whiteout-only.bin",
            WriteDisposition::OpenOrCreate,
            WriteAccess::ReadWrite,
        );
        assert_eq!(stats(), (0, 0));
        assert!(read_all(&mut whiteout_created).is_empty());
        write(&mut whiteout_created, b"created over whiteout");
        drop(whiteout_created);
        assert_eq!(
            contents(&overlay, "whiteout-only.bin"),
            b"created over whiteout"
        );

        let mut fresh = opened(
            &overlay,
            "fresh.bin",
            WriteDisposition::OpenOrCreate,
            WriteAccess::ReadWrite,
        );
        assert!(read_all(&mut fresh).is_empty());
        drop(fresh);
        match refused(
            &overlay,
            "dir",
            WriteDisposition::OpenOrCreate,
            WriteAccess::ReadWrite,
        ) {
            OverlayError::NotAFile { .. } => {}
            other => panic!("a visible directory does not open, got {other}"),
        }

        reset();
        let mut replaced = opened(
            &overlay,
            "shadowed.bin",
            WriteDisposition::Replace,
            WriteAccess::ReadWrite,
        );
        assert_eq!(stats(), (0, 0));
        assert!(
            read_all(&mut replaced).is_empty(),
            "replace empties an existing overlay entry"
        );
        write(&mut replaced, b"replaced overlay");
        drop(replaced);
        assert_eq!(contents(&overlay, "shadowed.bin"), b"replaced overlay");

        reset();
        let mut replaced_base = opened(
            &overlay,
            "truncate.bin",
            WriteDisposition::Replace,
            WriteAccess::ReadWrite,
        );
        assert_eq!(stats(), (0, 0), "replace never copies base bytes");
        assert!(read_all(&mut replaced_base).is_empty());
        drop(replaced_base);
        for (input, disposition) in [
            ("dir", WriteDisposition::Replace),
            ("overlay-dir", WriteDisposition::Replace),
            ("dir", WriteDisposition::Truncate),
        ] {
            match refused(&overlay, input, disposition, WriteAccess::ReadWrite) {
                OverlayError::NotAFile { .. } => {}
                other => panic!("{input:?} is a directory for {disposition:?}, got {other}"),
            }
        }

        let mut in_place = opened(
            &overlay,
            "shadowed.bin",
            WriteDisposition::Truncate,
            WriteAccess::ReadWrite,
        );
        assert!(
            read_all(&mut in_place).is_empty(),
            "truncate empties an existing overlay entry in place"
        );
        write(&mut in_place, b"truncated in place");
        drop(in_place);
        assert_eq!(contents(&overlay, "shadowed.bin"), b"truncated in place");

        reset();
        let mut appending = opened(
            &overlay,
            "append.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::Append,
        );
        assert_eq!(
            stats(),
            (1, b"head".len() as u64),
            "append copies the base contents once"
        );
        write(&mut appending, b"tail");
        drop(appending);
        assert_eq!(
            tree.read("overlay/data/append.bin"),
            b"headtail",
            "append writes after the preserved bytes"
        );

        tree.file("overlay/data/overlay-append.bin", b"overlay head");
        let mut overlay_append = opened(
            &overlay,
            "overlay-append.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::Append,
        );
        write(&mut overlay_append, b"tail");
        drop(overlay_append);
        assert_eq!(
            tree.read("overlay/data/overlay-append.bin"),
            b"overlay headtail"
        );

        let mut read_only = match overlay.open_read(&parse("visible.bin")) {
            Ok(file) => file,
            Err(error) => panic!("a visible file opens for reading: {error}"),
        };
        assert!(
            read_only.write(b"no").is_err(),
            "a read handle refuses to write"
        );
        assert!(
            read_only.flush().is_err(),
            "a read handle refuses to flush writes"
        );
        assert_eq!(read_all(&mut read_only), b"base visible");

        reset();
        let mut nested = opened(
            &overlay,
            r"nested\deep\child.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        );
        assert_eq!(stats(), (1, b"nested child".len() as u64));
        assert_eq!(read_all(&mut nested), b"nested child");
        drop(nested);
        assert_eq!(
            tree.read(r"overlay/data/nested/deep/child.bin"),
            b"nested child",
            "copy-up materializes the missing overlay parents"
        );

        let mut nested_new = opened(
            &overlay,
            r"created\deep.bin",
            WriteDisposition::CreateNew,
            WriteAccess::ReadWrite,
        );
        write(&mut nested_new, b"nested new");
        drop(nested_new);
        assert_eq!(contents(&overlay, r"created\deep.bin"), b"nested new");

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "no disposition ever changes the base"
        );
    }

    #[test]
    fn write_never_follows_a_reparse_component_off_root() {
        let _serial = serial();
        let tree = TempTree::new("write-reparse");
        let base = tree.dir("base");
        tree.file("base/nested/child.bin", b"base nested child");
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        let sentinel = tree.off_root_sentinel();
        tree.junction("outside", "overlay/data/nested");
        let base_before = tree.manifest("base");
        let outside_before = manifest(&tree.join("outside"));

        for (input, disposition) in [
            ("nested/child.bin", WriteDisposition::OpenExisting),
            ("nested/new.bin", WriteDisposition::CreateNew),
        ] {
            match refused(&overlay, input, disposition, WriteAccess::ReadWrite) {
                OverlayError::ReparseEntry { .. } => {}
                other => panic!("{input:?} must not follow the junction, got {other}"),
            }
        }

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused write path leaves the base untouched"
        );
        assert_eq!(
            manifest(&tree.join("outside")),
            outside_before,
            "a refused write path leaves the off-root target untouched"
        );
        assert_eq!(tree.read("outside/sentinel.txt"), sentinel);
        assert!(
            tree.manifest("overlay/staging").is_empty(),
            "a refused write path stages nothing"
        );
    }

    #[test]
    fn failed_copy_never_publishes_partial_data() {
        let _serial = serial();
        let tree = TempTree::new("write-copy-failure");
        let base = tree.dir("base");
        let payload = rows(1024 * 1024);
        tree.file("base/partial.bin", &payload);
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        let base_before = tree.manifest("base");

        reset();
        fail_after(128 * 1024);
        match writable(
            &overlay,
            "partial.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        ) {
            Err(OverlayError::Io { .. }) => {}
            Ok(_) => panic!("a failed copy must not return a handle"),
            Err(other) => panic!("a failed copy is a typed I/O failure, got {other}"),
        }
        let (copies, bytes) = stats();
        assert_eq!(copies, 0, "a failed copy is not a successful copy-up");
        assert!(
            bytes > 0 && bytes < payload.len() as u64,
            "the copy stopped after its byte budget, streamed {bytes}"
        );

        assert!(
            !tree.join("overlay/data/partial.bin").exists(),
            "a failed copy publishes no data entry"
        );
        assert!(
            tree.manifest("overlay/staging").is_empty(),
            "a failed copy releases its staging work"
        );
        assert_eq!(
            contents(&overlay, "partial.bin"),
            payload,
            "the base view stays visible after the failure"
        );

        reset();
        let mut retried = opened(
            &overlay,
            "partial.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        );
        assert_eq!(stats(), (1, payload.len() as u64));
        assert_eq!(read_all(&mut retried), payload);
        drop(retried);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a failed copy never changes the base"
        );
        assert_eq!(tree.read("overlay/data/partial.bin"), payload);
    }

    #[test]
    fn a_stalled_copy_does_not_block_an_unrelated_writer() {
        let _serial = serial();
        let tree = TempTree::new("write-stall");
        let base = tree.dir("base");
        let stalled_bytes = rows(1024 * 1024);
        tree.file("base/stalled.bin", &stalled_bytes);
        tree.file("base/other.bin", b"other base");
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        let base_before = tree.manifest("base");

        reset();
        let (stall, control) = CopyStall::new();
        stall_next(stall);

        let (theirs, mine, still_base, unpublished, staged) = thread::scope(|scope| {
            let theirs = scope.spawn(|| {
                writable(
                    &overlay,
                    "stalled.bin",
                    WriteDisposition::OpenExisting,
                    WriteAccess::ReadWrite,
                )
            });
            control
                .reached
                .recv_timeout(STALL_TIMEOUT)
                .expect("the copy should reach its first chunk");
            let still_base = matches!(
                resolve(overlay.session(), &parse("stalled.bin")),
                Ok(ResolvedEntry::Base { .. })
            );
            let unpublished = !tree.join("overlay/data/stalled.bin").exists();
            let staged = tree.manifest("overlay/staging").len();
            let mine = writable(
                &overlay,
                "other.bin",
                WriteDisposition::OpenExisting,
                WriteAccess::ReadWrite,
            );
            control
                .release
                .send(())
                .expect("the stalled copy should still be waiting");
            (theirs.join(), mine, still_base, unpublished, staged)
        });

        let mut theirs = match theirs {
            Ok(Ok(file)) => file,
            Ok(Err(error)) => panic!("the stalled writer should finish: {error}"),
            Err(_) => panic!("the stalled writer panicked"),
        };
        assert!(still_base, "an unpublished copy leaves the base visible");
        assert!(unpublished, "a stalled copy publishes nothing");
        assert_eq!(staged, 1, "the stalled copy has one staged work file");
        let mut mine = match mine {
            Ok(file) => file,
            Err(error) => panic!("the unrelated writer must finish during the copy: {error}"),
        };
        assert_eq!(
            read_all(&mut mine),
            b"other base",
            "the unrelated writer copies its own base bytes"
        );
        write_at_end(&mut mine, b" done");
        drop(mine);
        assert_eq!(
            read_all(&mut theirs),
            stalled_bytes,
            "the stalled writer publishes the preserved base bytes"
        );
        drop(theirs);

        assert_eq!(
            stats(),
            (2, (stalled_bytes.len() + b"other base".len()) as u64),
            "both copies complete once"
        );
        assert_eq!(tree.read("overlay/data/other.bin"), b"other base done");
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "neither copy changes the base"
        );
    }

    #[test]
    fn losing_writer_and_case_alias_cannot_publish_over_the_winner() {
        let _serial = serial();
        let tree = TempTree::new("write-loser");
        let base = tree.dir("base");
        let winner_bytes = rows(1024 * 1024);
        tree.file("base/winner.bin", &winner_bytes);
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);

        reset();
        let (stall, control) = CopyStall::new();
        stall_next(stall);
        let (winner, alias, same, still_base, unpublished) = thread::scope(|scope| {
            let winner = scope.spawn(|| {
                writable(
                    &overlay,
                    "winner.bin",
                    WriteDisposition::OpenExisting,
                    WriteAccess::ReadWrite,
                )
            });
            control
                .reached
                .recv_timeout(STALL_TIMEOUT)
                .expect("the copy should reach its first chunk");
            let still_base = matches!(
                resolve(overlay.session(), &parse("winner.bin")),
                Ok(ResolvedEntry::Base { .. })
            );
            let unpublished = !tree.join("overlay/data/winner.bin").exists();
            let alias = writable(
                &overlay,
                "WINNER.BIN",
                WriteDisposition::OpenExisting,
                WriteAccess::ReadWrite,
            );
            let same = writable(
                &overlay,
                "winner.bin",
                WriteDisposition::CreateNew,
                WriteAccess::ReadWrite,
            );
            control
                .release
                .send(())
                .expect("the stalled copy should still be waiting");
            (winner.join(), alias, same, still_base, unpublished)
        });

        assert!(still_base, "an unpublished copy leaves the base visible");
        assert!(unpublished, "a losing writer publishes nothing");
        for (result, case) in [(alias, "case alias"), (same, "second writer")] {
            match result {
                Err(OverlayError::Busy { .. }) => {}
                Ok(_) => panic!("{case} must not open while the first writer holds the path"),
                Err(other) => panic!("{case} must report busy, got {other}"),
            }
        }
        let mut winner = match winner {
            Ok(Ok(file)) => file,
            Ok(Err(error)) => panic!("the winning writer should finish: {error}"),
            Err(_) => panic!("the winning writer panicked"),
        };
        assert_eq!(stats(), (1, winner_bytes.len() as u64));
        assert_eq!(read_all(&mut winner), winner_bytes);
        drop(winner);

        reset();
        let mut alias_open = opened(
            &overlay,
            "Winner.Bin",
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        );
        assert_eq!(
            stats(),
            (0, 0),
            "an existing overlay winner is opened, not copied again"
        );
        assert_eq!(read_all(&mut alias_open), winner_bytes);
        drop(alias_open);

        let staged = tree.file("overlay/staging/collision.tmp", b"loser bytes");
        let destination = tree.file("overlay/data/collision.bin", b"winner bytes");
        match publish_staged(&staged, &destination, &parse("collision.bin")) {
            Err(OverlayError::AlreadyExists { .. }) => {}
            other => panic!("a competing publication must fail, got {other:?}"),
        }
        assert_eq!(
            tree.read("overlay/data/collision.bin"),
            b"winner bytes",
            "a losing publication never replaces the winner"
        );
    }

    #[test]
    fn rename_refuses_a_live_stream() {
        // The destination's data file is protected while a plain native handle holds it, as native Windows does.
        let tree = TempTree::new("write-rename-live-stream");
        let base = tree.dir("base");
        tree.file("base/source.bin", b"base source");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        write_new(&overlay, "held.bin", b"held bytes");
        let mut held = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(tree.join("overlay/data/held.bin"))
        {
            Ok(file) => file,
            Err(error) => panic!("the fixture opens the destination directly: {error}"),
        };
        let data_before = tree.manifest("overlay/data");
        let whiteouts_before = tree.manifest("overlay/whiteouts");
        let staging_before = tree.manifest("overlay/staging");

        match rename(&overlay, "source.bin", "held.bin", true) {
            Err(OverlayError::Busy { path }) => assert_eq!(
                path,
                Path::new("held.bin"),
                "the busy result names the destination"
            ),
            other => panic!("a live destination stream must make the rename busy, got {other:?}"),
        }
        assert_eq!(
            read_file(&overlay, "source.bin"),
            b"base source",
            "the refused rename leaves the source visible"
        );
        assert_eq!(
            tree.manifest("overlay/data"),
            data_before,
            "the refused rename publishes no data entry"
        );
        assert_eq!(
            tree.manifest("overlay/whiteouts"),
            whiteouts_before,
            "the refused rename publishes no whiteout"
        );
        assert_eq!(
            tree.manifest("overlay/staging"),
            staging_before,
            "the refused rename stages nothing"
        );
        if let Err(error) = held.write_all(b" after") {
            panic!("the destination stream still writes: {error}");
        }
        if let Err(error) = held.flush() {
            panic!("the destination stream still flushes: {error}");
        }
        drop(held);

        renamed(&overlay, "source.bin", "held.bin", true);
        assert_eq!(
            read_file(&overlay, "held.bin"),
            b"base source",
            "the rename succeeds once the destination stream closes"
        );
        absent(&overlay, "source.bin");
        drop(overlay);
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the refused and the completed rename leave the base unchanged"
        );
    }

    #[test]
    fn rename_refuses_a_live_source_stream() {
        let tree = TempTree::new("write-rename-live-source");
        let base = tree.dir("base");
        tree.file("base/seed.bin", b"seed");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        write_new(&overlay, "live-source.bin", b"live source");
        let source = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(tree.join("overlay/data/live-source.bin"))
        {
            Ok(file) => file,
            Err(error) => panic!("the fixture opens the source directly: {error}"),
        };
        let data_before = tree.manifest("overlay/data");
        let whiteouts_before = tree.manifest("overlay/whiteouts");

        match rename(&overlay, "live-source.bin", "moved.bin", false) {
            Err(OverlayError::Busy { path }) => assert_eq!(path, Path::new("live-source.bin")),
            other => panic!("a live source stream must make the rename busy, got {other:?}"),
        }
        assert_eq!(
            tree.manifest("overlay/data"),
            data_before,
            "the refused rename publishes no data entry"
        );
        assert_eq!(
            tree.manifest("overlay/whiteouts"),
            whiteouts_before,
            "the refused rename publishes no whiteout"
        );
        drop(source);

        renamed(&overlay, "live-source.bin", "moved.bin", false);
        assert_eq!(
            read_file(&overlay, "moved.bin"),
            b"live source",
            "the rename succeeds once the source stream closes"
        );
        absent(&overlay, "live-source.bin");
        drop(overlay);
        assert_eq!(tree.manifest("base"), base_before);
    }

    fn rename(overlay: &Overlay, from: &str, to: &str, replace: bool) -> Result<(), OverlayError> {
        overlay.rename(&parse(from), &parse(to), replace)
    }

    fn renamed(overlay: &Overlay, from: &str, to: &str, replace: bool) {
        if let Err(error) = rename(overlay, from, to, replace) {
            panic!("renaming {from:?} to {to:?} failed: {error}");
        }
    }

    fn set_attributes(overlay: &Overlay, input: &str, attributes: u32) -> Result<(), OverlayError> {
        overlay.set_attributes(&parse(input), attributes)
    }

    fn attributes(overlay: &Overlay, input: &str) -> Result<FileInfo, OverlayError> {
        overlay.attributes(&parse(input))
    }

    fn read_file(overlay: &Overlay, input: &str) -> Vec<u8> {
        let mut file = match overlay.open_read(&parse(input)) {
            Ok(file) => file,
            Err(error) => panic!("{input:?} should be readable: {error}"),
        };
        read_all(&mut file)
    }

    fn absent(overlay: &Overlay, input: &str) {
        match overlay.open_read(&parse(input)) {
            Err(OverlayError::NotFound { .. }) => {}
            Ok(_) => panic!("{input:?} must be absent from the merged view"),
            Err(error) => panic!("{input:?} must be absent, got {error}"),
        }
    }

    fn names(overlay: &Overlay, input: &str) -> Vec<String> {
        match overlay.list_dir(&parse(input)) {
            Ok(entries) => entries.into_iter().map(|entry| entry.name).collect(),
            Err(error) => panic!("listing {input:?} failed: {error}"),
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

    fn created(overlay: &Overlay, input: &str) {
        if let Err(error) = overlay.create_dir(&parse(input)) {
            panic!("creating {input:?} failed: {error}");
        }
    }

    #[test]
    fn rename_copies_up_and_whiteouts_the_base_source() {
        let tree = TempTree::new("write-rename-copy-up");
        let base = tree.dir("base");
        tree.file("base/from.bin", b"base source");
        tree.file("base/keep.bin", b"base keep");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        renamed(&overlay, "from.bin", "to.bin", false);
        assert_eq!(
            tree.read("overlay/data/to.bin"),
            b"base source",
            "the copy-up contents are moved to the target"
        );
        assert!(
            !tree.join("overlay/data/from.bin").exists(),
            "the source name leaves the data area"
        );
        assert_eq!(
            tree.read("overlay/whiteouts/from.bin"),
            Vec::<u8>::new(),
            "the base source gets its exact whiteout"
        );
        assert_eq!(
            read_file(&overlay, "to.bin"),
            b"base source",
            "the target is visible in the merged view"
        );
        absent(&overlay, "from.bin");
        assert_eq!(
            names(&overlay, ""),
            vec!["keep.bin".to_owned(), "to.bin".to_owned()],
            "the parent listing shows the target and not the source"
        );
        assert!(
            tree.join("base/from.bin").is_file(),
            "the base source file itself is untouched"
        );
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        absent(&overlay, "from.bin");
        assert_eq!(read_file(&overlay, "to.bin"), b"base source");
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a rename never changes the base"
        );
    }

    #[test]
    fn rename_without_replace_refuses_an_existing_target() {
        let tree = TempTree::new("write-rename-no-replace");
        let base = tree.dir("base");
        tree.file("base/from.bin", b"base source");
        tree.file("base/to.bin", b"base target");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        match rename(&overlay, "from.bin", "to.bin", false) {
            Err(OverlayError::TargetExists { path }) => {
                assert_eq!(path, Path::new("to.bin"));
                assert_eq!(
                    OverlayError::TargetExists {
                        path: Path::new("to.bin").to_path_buf()
                    }
                    .win32(),
                    183,
                    "a rename without replace reports ERROR_ALREADY_EXISTS"
                );
            }
            other => panic!("an existing target without replace must be refused, got {other:?}"),
        }
        assert_eq!(
            read_file(&overlay, "from.bin"),
            b"base source",
            "the source stays visible after the refusal"
        );
        assert_eq!(
            read_file(&overlay, "to.bin"),
            b"base target",
            "the target keeps its contents after the refusal"
        );
        assert!(
            tree.manifest("overlay/data").is_empty(),
            "the refused rename publishes no overlay file"
        );
        assert!(
            tree.manifest("overlay/whiteouts").is_empty(),
            "the refused rename publishes no whiteout"
        );
        assert!(
            tree.manifest("overlay/staging").is_empty(),
            "the refused rename stages nothing"
        );
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the refused rename changes nothing in the base"
        );
    }

    #[test]
    fn rename_with_replace_overwrites() {
        let tree = TempTree::new("write-rename-replace");
        let base = tree.dir("base");
        tree.file("base/from.bin", b"base source");
        tree.file("base/to.bin", b"base target");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        renamed(&overlay, "from.bin", "to.bin", true);
        assert_eq!(
            read_file(&overlay, "to.bin"),
            b"base source",
            "a replaced base target is shadowed by the moved overlay file"
        );
        assert_eq!(
            tree.read("overlay/data/to.bin"),
            b"base source",
            "the moved file holds the source bytes"
        );
        absent(&overlay, "from.bin");

        write_new(&overlay, "only-source.bin", b"overlay source");
        write_new(&overlay, "only-target.bin", b"overlay target");
        renamed(&overlay, "only-source.bin", "only-target.bin", true);
        assert_eq!(
            read_file(&overlay, "only-target.bin"),
            b"overlay source",
            "an existing overlay target is replaced"
        );
        assert!(
            !tree.join("overlay/data/only-source.bin").exists(),
            "the overlay source leaves the data area"
        );
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a replacing rename never changes the base"
        );
    }

    #[test]
    fn rename_refuses_directories() {
        let tree = TempTree::new("write-rename-directories");
        let base = tree.dir("base");
        tree.file("base/dir/child.bin", b"base child");
        tree.file("base/file.bin", b"base file");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        created(&overlay, "overlay-dir");
        let data_before = tree.manifest("overlay/data");
        let whiteouts_before = tree.manifest("overlay/whiteouts");
        for (from, to) in [
            ("dir", "moved-dir"),
            ("file.bin", "dir"),
            ("file.bin", "overlay-dir"),
            ("overlay-dir", "moved-overlay-dir"),
        ] {
            match rename(&overlay, from, to, false) {
                Err(error) => {
                    assert!(matches!(error, OverlayError::Unsupported { .. }));
                    assert_eq!(
                        error.win32(),
                        50,
                        "renaming a directory must report ERROR_NOT_SUPPORTED"
                    );
                }
                Ok(()) => panic!("the directory rename {from:?} -> {to:?} must be refused"),
            }
        }
        assert_eq!(
            tree.manifest("overlay/data"),
            data_before,
            "a refused directory rename publishes no data entry"
        );
        assert_eq!(
            tree.manifest("overlay/whiteouts"),
            whiteouts_before,
            "a refused directory rename publishes no whiteout"
        );
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused directory rename changes no base entry"
        );
    }

    #[test]
    fn set_attributes_copies_up() {
        let tree = TempTree::new("write-set-attributes");
        let base = tree.dir("base");
        tree.file("base/attr.bin", b"base attributes");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        if let Err(error) = set_attributes(&overlay, "attr.bin", FILE_ATTRIBUTE_HIDDEN.0) {
            panic!("setting attributes on a base file failed: {error}");
        }
        assert_eq!(
            tree.read("overlay/data/attr.bin"),
            b"base attributes",
            "the copy-up preserves the base bytes"
        );
        let copy_attributes = fs::metadata(tree.join("overlay/data/attr.bin"))
            .expect("the overlay copy has metadata")
            .file_attributes();
        assert_ne!(
            copy_attributes & FILE_ATTRIBUTE_HIDDEN.0,
            0,
            "the overlay copy carries the requested attribute"
        );
        let base_attributes = fs::metadata(tree.join("base/attr.bin"))
            .expect("the base file has metadata")
            .file_attributes();
        assert_eq!(
            base_attributes & FILE_ATTRIBUTE_HIDDEN.0,
            0,
            "the base file keeps its original attributes"
        );
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "setting attributes never changes the base"
        );
    }

    #[test]
    fn set_attributes_refuses_unknown_bits() {
        let tree = TempTree::new("write-set-attributes-refused");
        let base = tree.dir("base");
        tree.file("base/attr.bin", b"base attributes");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");
        let data_before = tree.manifest("overlay/data");
        let whiteouts_before = tree.manifest("overlay/whiteouts");
        let staging_before = tree.manifest("overlay/staging");

        let overlay = open(&base, &overlay_dir);
        match set_attributes(&overlay, "attr.bin", FILE_ATTRIBUTE_SYSTEM.0) {
            Err(OverlayError::InvalidParameter { path, .. }) => {
                assert_eq!(path, Path::new("attr.bin"));
                assert_eq!(
                    OverlayError::InvalidParameter {
                        path: Path::new("attr.bin").to_path_buf(),
                        detail: "an unsupported file attribute bit",
                    }
                    .win32(),
                    87,
                    "an unsupported attribute bit reports ERROR_INVALID_PARAMETER"
                );
            }
            other => panic!("FILE_ATTRIBUTE_SYSTEM must be refused, got {other:?}"),
        }
        assert_eq!(tree.manifest("overlay/data"), data_before);
        assert_eq!(tree.manifest("overlay/whiteouts"), whiteouts_before);
        assert_eq!(
            tree.manifest("overlay/staging"),
            staging_before,
            "the refused attribute change stages nothing"
        );
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused attribute change never changes the base"
        );
    }

    #[test]
    fn attributes_reports_not_found_for_a_whiteout() {
        let tree = TempTree::new("write-attributes-whiteout");
        let base = tree.dir("base");
        tree.file("base/gone.bin", b"base gone");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        if let Err(error) = overlay.delete_file(&parse("gone.bin")) {
            panic!("deleting the base file failed: {error}");
        }
        for input in ["gone.bin", "missing.bin"] {
            match attributes(&overlay, input) {
                Err(error) => {
                    assert!(matches!(error, OverlayError::NotFound { .. }));
                    assert_eq!(
                        error.win32(),
                        2,
                        "an absent name reports ERROR_FILE_NOT_FOUND"
                    );
                }
                Ok(info) => panic!("{input:?} must be absent, got {info:?}"),
            }
        }
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "reading attributes never changes the base"
        );
    }

    #[test]
    fn attributes_reports_base_overlay_and_directory_entries() {
        let tree = TempTree::new("write-attributes-entries");
        let base = tree.dir("base");
        tree.file("base/base-file.bin", b"base attributes");
        tree.file("base/base-dir/child.bin", b"base child");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        write_new(&overlay, "overlay-file.bin", b"overlay attributes");
        created(&overlay, "overlay-dir");

        let base_info = match attributes(&overlay, "base-file.bin") {
            Ok(info) => info,
            Err(error) => panic!("the base file has attributes: {error}"),
        };
        assert_eq!(base_info.size, b"base attributes".len() as u64);
        assert_eq!(
            base_info.attributes & FILE_ATTRIBUTE_DIRECTORY.0,
            0,
            "a regular file does not report FILE_ATTRIBUTE_DIRECTORY"
        );
        assert_ne!(base_info.creation, 0, "the creation time is a FILETIME");
        assert_ne!(base_info.access, 0, "the access time is a FILETIME");
        assert_ne!(base_info.write, 0, "the write time is a FILETIME");
        let base_metadata =
            fs::metadata(tree.join("base/base-file.bin")).expect("the base file has metadata");
        assert_eq!(base_info.creation, base_metadata.creation_time());
        assert_eq!(base_info.write, base_metadata.last_write_time());

        let overlay_info = match attributes(&overlay, "overlay-file.bin") {
            Ok(info) => info,
            Err(error) => panic!("the overlay file has attributes: {error}"),
        };
        assert_eq!(overlay_info.size, b"overlay attributes".len() as u64);
        assert_eq!(overlay_info.attributes & FILE_ATTRIBUTE_DIRECTORY.0, 0);
        assert_ne!(overlay_info.creation, 0);
        assert_ne!(overlay_info.write, 0);

        for (path, case) in [
            (OverlayPath::root(), "the title root"),
            (parse("base-dir"), "a base directory"),
            (parse("overlay-dir"), "an overlay directory"),
        ] {
            let info = match overlay.attributes(&path) {
                Ok(info) => info,
                Err(error) => panic!("{case} has attributes: {error}"),
            };
            assert_ne!(
                info.attributes & FILE_ATTRIBUTE_DIRECTORY.0,
                0,
                "{case} reports FILE_ATTRIBUTE_DIRECTORY"
            );
            assert_ne!(info.creation, 0, "{case} has a creation time");
            assert_ne!(info.access, 0, "{case} has an access time");
            assert_ne!(info.write, 0, "{case} has a write time");
        }
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "reading attributes of any entry never changes the base"
        );
    }

    #[test]
    fn rename_case_only_without_replace_succeeds() {
        let tree = TempTree::new("write-rename-case-only");
        let base = tree.dir("base");
        tree.file("base/a.txt", b"base a");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        renamed(&overlay, "a.txt", "A.txt", false);
        assert_eq!(
            tree.read("overlay/data/A.txt"),
            b"base a",
            "the copy-up is published under the new spelling"
        );
        assert_eq!(
            tree.read("overlay/whiteouts/a.txt"),
            Vec::<u8>::new(),
            "the base source gets its exact whiteout"
        );
        assert_eq!(
            read_file(&overlay, "A.txt"),
            b"base a",
            "the new spelling is visible with the base bytes"
        );
        assert_eq!(
            names(&overlay, ""),
            vec!["A.txt".to_owned()],
            "the parent listing shows one name, with the new spelling"
        );
        assert!(
            tree.join("base/a.txt").is_file(),
            "the base source file itself is untouched"
        );
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        assert_eq!(
            names(&overlay, ""),
            vec!["A.txt".to_owned()],
            "the case-only rename survives a reopen"
        );
        assert_eq!(read_file(&overlay, "A.txt"), b"base a");
        renamed(&overlay, "a.txt", "A.txt", false);
        assert_eq!(
            names(&overlay, ""),
            vec!["A.txt".to_owned()],
            "repeating the case-only rename succeeds without changing the listing"
        );
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a case-only rename never changes the base"
        );
    }

    #[test]
    fn rename_refuses_destination_parents() {
        let tree = TempTree::new("write-rename-parents");
        let base = tree.dir("base");
        tree.file("base/keep.bin", b"base keep");
        tree.file("base/file.bin", b"base file");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        let data_before = tree.manifest("overlay/data");
        let whiteouts_before = tree.manifest("overlay/whiteouts");
        let staging_before = tree.manifest("overlay/staging");
        match rename(&overlay, "keep.bin", r"missing\child.bin", false) {
            Err(error) => {
                assert!(matches!(error, OverlayError::NotFound { .. }));
                assert_eq!(
                    error.win32(),
                    2,
                    "a missing destination parent reports ERROR_FILE_NOT_FOUND"
                );
            }
            Ok(()) => panic!("a rename never materializes a missing destination parent"),
        }
        match rename(&overlay, "keep.bin", r"file.bin\child.bin", false) {
            Err(error) => {
                assert!(matches!(error, OverlayError::NotADirectory { .. }));
                assert_eq!(
                    error.win32(),
                    87,
                    "a file destination parent reports ERROR_INVALID_PARAMETER"
                );
            }
            Ok(()) => panic!("a file cannot be a rename destination parent"),
        }
        assert_eq!(
            read_file(&overlay, "keep.bin"),
            b"base keep",
            "the source stays visible after both refusals"
        );
        assert_eq!(
            tree.manifest("overlay/data"),
            data_before,
            "a refused rename publishes no data entry"
        );
        assert_eq!(
            tree.manifest("overlay/whiteouts"),
            whiteouts_before,
            "a refused rename publishes no whiteout"
        );
        assert_eq!(
            tree.manifest("overlay/staging"),
            staging_before,
            "a refused rename stages nothing"
        );
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused rename never changes the base"
        );
    }

    #[test]
    fn rename_overlay_shadowing_a_base_source_whiteouts_the_base() {
        let tree = TempTree::new("write-rename-shadow-source");
        let base = tree.dir("base");
        tree.file("base/from.bin", b"base source");
        tree.file("base/keep.bin", b"base keep");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        let mut shadowing = opened(
            &overlay,
            "from.bin",
            WriteDisposition::Truncate,
            WriteAccess::ReadWrite,
        );
        write(&mut shadowing, b"overlay source");
        drop(shadowing);
        renamed(&overlay, "from.bin", "to.bin", false);
        assert_eq!(
            tree.read("overlay/whiteouts/from.bin"),
            Vec::<u8>::new(),
            "the base source behind the shadowing overlay file gets its whiteout"
        );
        assert_eq!(
            tree.read("overlay/data/to.bin"),
            b"overlay source",
            "the shadowing overlay file moves to the target"
        );
        assert!(
            !tree.join("overlay/data/from.bin").exists(),
            "the source name leaves the data area"
        );
        assert_eq!(read_file(&overlay, "to.bin"), b"overlay source");
        absent(&overlay, "from.bin");
        assert_eq!(
            names(&overlay, ""),
            vec!["keep.bin".to_owned(), "to.bin".to_owned()],
            "the parent listing shows the target and not the source"
        );
        drop(overlay);

        let overlay = open(&base, &overlay_dir);
        absent(&overlay, "from.bin");
        assert_eq!(read_file(&overlay, "to.bin"), b"overlay source");
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "renaming a shadowing overlay file never changes the base"
        );
    }

    #[test]
    fn set_attributes_refuses_a_directory() {
        let tree = TempTree::new("write-set-attributes-directory");
        let base = tree.dir("base");
        tree.file("base/dir/child.bin", b"base child");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        let data_before = tree.manifest("overlay/data");
        let whiteouts_before = tree.manifest("overlay/whiteouts");
        let staging_before = tree.manifest("overlay/staging");
        match set_attributes(&overlay, "dir", FILE_ATTRIBUTE_HIDDEN.0) {
            Err(error) => {
                assert!(matches!(error, OverlayError::NotAFile { .. }));
                assert_eq!(
                    error.win32(),
                    87,
                    "setting attributes on a directory reports ERROR_INVALID_PARAMETER"
                );
            }
            Ok(()) => panic!("a directory has no file attribute to set through this operation"),
        }
        assert_eq!(tree.manifest("overlay/data"), data_before);
        assert_eq!(tree.manifest("overlay/whiteouts"), whiteouts_before);
        assert_eq!(tree.manifest("overlay/staging"), staging_before);
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused attribute change never changes the base"
        );
    }

    #[test]
    fn attributes_succeeds_while_a_write_handle_is_open() {
        let tree = TempTree::new("write-attributes-open-handle");
        let base = tree.dir("base");
        tree.file("base/held.bin", b"base held bytes");
        let overlay_dir = tree.dir("overlay");
        let base_before = tree.manifest("base");

        let overlay = open(&base, &overlay_dir);
        let handle = opened(
            &overlay,
            "held.bin",
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        );
        let info = match attributes(&overlay, "held.bin") {
            Ok(info) => info,
            Err(error) => panic!("attributes must answer while a write handle is open: {error}"),
        };
        let copy = fs::metadata(tree.join("overlay/data/held.bin")).expect("the copy has metadata");
        assert_eq!(
            info.size,
            copy.file_size(),
            "the read names the winning overlay copy while the writer holds the lease"
        );
        assert_eq!(info.attributes, copy.file_attributes());
        assert_eq!(info.size, b"base held bytes".len() as u64);
        assert_eq!(
            info.attributes & FILE_ATTRIBUTE_DIRECTORY.0,
            0,
            "a held regular file does not report FILE_ATTRIBUTE_DIRECTORY"
        );
        drop(handle);

        let info = match attributes(&overlay, "held.bin") {
            Ok(info) => info,
            Err(error) => panic!("attributes after the writer closes still answers: {error}"),
        };
        assert_eq!(info.size, b"base held bytes".len() as u64);
        drop(overlay);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "reading attributes with a live write handle never changes the base"
        );
    }
}
