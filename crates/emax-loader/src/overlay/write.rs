//! Writable opens: the disposition table, bounded copy-up into staging and same-volume publication.
//!
//! A writable open claims the exclusive lease for its logical path before it decides whether a copy is needed, so two
//! spellings of one name cannot both publish. A base file is streamed once into an independent staging file with a
//! fixed 64 KiB buffer and published with a rename only after the copy and its flush succeed. The staged handle is
//! kept across the rename, so the caller receives a usable handle without reopening a published path.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
use windows::core::PCWSTR;

use crate::overlay::EntryKind;
use crate::overlay::error::OverlayError;
use crate::overlay::path::OverlayPath;
use crate::overlay::resolve::{FileAccess, OverlayFile, ResolvedEntry, resolve};
use crate::overlay::store::{Overlay, Session};
use crate::overlay::winfs::{EntryAccess, open_checked};

/// The fixed working storage a first copy-up streams with.
const COPY_BUFFER_LEN: usize = 64 * 1024;
/// How many staging names one open tries before it reports the collision.
const STAGING_ATTEMPTS: u32 = 8;
const ERROR_FILE_EXISTS: i32 = 80;
const ERROR_ALREADY_EXISTS: i32 = 183;
/// `ERROR_GEN_FAILURE`: used only when a standard-library I/O error carries no Win32 code.
const ERROR_GEN_FAILURE: i32 = 31;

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
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::Path;
    use std::sync::{Mutex, MutexGuard};
    use std::thread;
    use std::time::Duration;

    use crate::overlay::error::OverlayError;
    use crate::overlay::path::OverlayPath;
    use crate::overlay::resolve::{ResolvedEntry, resolve};
    use crate::overlay::store::Overlay;
    use crate::overlay::test_support::{TempTree, manifest, short_path};

    use super::seams::{CopyStall, fail_after, reset, stall_next, stats};
    use super::{OverlayFile, WriteAccess, WriteDisposition, publish_staged};

    const STALL_TIMEOUT: Duration = Duration::from_secs(10);

    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> MutexGuard<'static, ()> {
        match SERIAL.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn parse(input: &str) -> OverlayPath {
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
}
