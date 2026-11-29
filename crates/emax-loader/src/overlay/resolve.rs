//! Layer selection for the merged overlay view: published overlay entry, exact whiteout, then base entry.
//!
//! Every candidate is opened through the checked namespace, so a reparse point, a short-name alias and a regular
//! file where a directory is required become typed errors instead of falling through to the next layer. Only a
//! genuinely absent name continues the lookup. A base entry is always opened read-only; resolving a name creates no
//! overlay content.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(test)]
use std::os::windows::io::{AsHandle, BorrowedHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::overlay::EntryKind;
use crate::overlay::error::OverlayError;
use crate::overlay::lease::Lease;
use crate::overlay::path::OverlayPath;
use crate::overlay::store::{Overlay, Session};
use crate::overlay::winfs::{EntryAccess, open_checked};

const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PATH_NOT_FOUND: i32 = 3;
/// `ERROR_GEN_FAILURE`: used only when a standard-library I/O error carries no Win32 code.
const ERROR_GEN_FAILURE: i32 = 31;

/// Where a visible existing entry comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResolvedEntry {
    /// A published entry in the overlay's data area.
    Overlay { kind: EntryKind },
    /// An exact whiteout marker: the name is visibly absent even if the base has it.
    Whiteout,
    /// An entry of the read-only base layer.
    Base { kind: EntryKind },
    /// No layer has the name.
    Missing,
}

/// How an opened handle may be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileAccess {
    /// A read-only handle.
    Read,
    /// A handle that reads and writes from the start of the file.
    ReadWrite,
    /// A handle that reads and writes, positioned at the end of the file.
    Append,
}

/// A handle on a visible regular file.
///
/// A handle owns its path lease and a session reference. Fields drop in declaration order, so the Windows file
/// handle closes before the lease and the session lock are released.
pub struct OverlayFile {
    /// Declared first so the OS handle closes before the lease and the session are released.
    file: File,
    #[allow(dead_code)] // Held to release the path lease when the handle closes.
    lease: Lease,
    #[allow(dead_code)] // Held so a live handle keeps the session lock after the `Overlay` drops.
    session: Arc<Session>,
    access: FileAccess,
}

impl OverlayFile {
    pub(crate) fn new(file: File, lease: Lease, session: Arc<Session>, access: FileAccess) -> Self {
        Self {
            file,
            lease,
            session,
            access,
        }
    }

    /// Flushes buffered writes to the operating system.
    ///
    /// A handle opened for reading does not write, so flushing it is refused rather than touching the handle.
    pub fn flush(&mut self) -> io::Result<()> {
        self.require_writable()?;
        self.file.flush()
    }

    /// A borrowed native handle to the open file; the owner cannot close or move while the borrow lives.
    #[cfg(test)] // Consumed by the file-hook bridge before this gate is removed.
    pub(crate) fn raw_handle(&self) -> BorrowedHandle<'_> {
        self.file.as_handle()
    }

    /// Whether this handle accepts writes.
    #[cfg(test)] // Consumed by the file-hook bridge before this gate is removed.
    pub(crate) fn writable(&self) -> bool {
        self.access != FileAccess::Read
    }

    fn require_writable(&self) -> io::Result<()> {
        if self.access == FileAccess::Read {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the overlay handle was opened for reading",
            ));
        }
        Ok(())
    }
}

impl Read for OverlayFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.file.read(buffer)
    }
}

impl Write for OverlayFile {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.require_writable()?;
        if self.access == FileAccess::Append {
            // An append handle may seek and read; every write still belongs at EOF. The exclusive
            // lease taken by `open_write` keeps another writer from changing that EOF underneath us.
            self.file.seek(SeekFrom::End(0))?;
        }
        self.file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.require_writable()?;
        self.file.flush()
    }
}

impl Seek for OverlayFile {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

impl Overlay {
    /// Opens a visible regular file for reading through the merged view.
    ///
    /// The handle holds a shared lease on the logical path for as long as it lives, so case aliases of the same
    /// name contend for one key. A whiteout or an absent name is [`OverlayError::NotFound`]; a visible directory is
    /// [`OverlayError::NotAFile`]; and a component that is a regular file is [`OverlayError::NotADirectory`]. A base
    /// file is opened read-only and creates no overlay content.
    pub fn open_read(&self, path: &OverlayPath) -> Result<OverlayFile, OverlayError> {
        let session = self.session();
        let lease = session.try_read_lease(path)?;
        let entry = match resolve(session, path)? {
            ResolvedEntry::Overlay { kind } => {
                require_file(kind, path)?;
                open_checked(session.data(), path.as_relative_path(), EntryAccess::Read)?
            }
            ResolvedEntry::Base { kind } => {
                require_file(kind, path)?;
                session.roots().open_base(path)?
            }
            ResolvedEntry::Whiteout | ResolvedEntry::Missing => {
                return Err(OverlayError::NotFound {
                    path: logical(path),
                });
            }
        };
        if entry.kind() != EntryKind::File {
            return Err(OverlayError::NotAFile {
                path: logical(path),
            });
        }
        Ok(OverlayFile::new(
            entry.into_file(),
            lease,
            Arc::clone(session),
            FileAccess::Read,
        ))
    }
}

/// Resolves `path` through the merged view: published overlay entry, exact whiteout, then base entry.
pub(crate) fn resolve(
    session: &Session,
    path: &OverlayPath,
) -> Result<ResolvedEntry, OverlayError> {
    let relative = path.as_relative_path();
    if let Some(kind) = lookup(session.data(), relative, path)? {
        return Ok(ResolvedEntry::Overlay { kind });
    }
    if whiteout_marker(session, path)? {
        return Ok(ResolvedEntry::Whiteout);
    }
    if let Some(kind) = lookup(session.roots().base(), relative, path)? {
        return Ok(ResolvedEntry::Base { kind });
    }
    Ok(ResolvedEntry::Missing)
}

/// The checked base-layer lookup: it ignores the overlay and its whiteouts.
///
/// This is the lookup a deletion uses to decide whether a whiteout is needed for a base entry that a visible
/// overlay entry still shadows.
pub(crate) fn resolve_base(
    session: &Session,
    path: &OverlayPath,
) -> Result<Option<EntryKind>, OverlayError> {
    lookup(session.roots().base(), path.as_relative_path(), path)
}

/// Whether an exact whiteout marker exists for `path`, validating a regular marker's shape.
///
/// A directory at the exact whiteout path is a parent container for nested markers, not a marker for this name, so
/// it reports no whiteout and lets the base entry show (v1 has no directory whiteouts). A non-empty file, a file with
/// more than one hard link, or a reparse point at the exact path is not a state this format produces and is refused.
pub(crate) fn whiteout_marker(session: &Session, path: &OverlayPath) -> Result<bool, OverlayError> {
    let marker = session.whiteouts().join(path.as_relative_path());
    match open_checked(
        session.whiteouts(),
        path.as_relative_path(),
        EntryAccess::Read,
    ) {
        Ok(entry) => {
            if entry.kind() == EntryKind::Directory {
                return Ok(false);
            }
            let size = entry
                .file()
                .metadata()
                .map_err(|error| OverlayError::Io {
                    operation: "measure a whiteout marker",
                    path: marker.clone(),
                    code: error.raw_os_error().unwrap_or(ERROR_GEN_FAILURE),
                })?
                .len();
            if size != 0 {
                return Err(OverlayError::UnsupportedFormat {
                    path: marker,
                    detail: "a whiteout marker is not empty",
                });
            }
            if entry.links() > 1 {
                return Err(OverlayError::UnsupportedFormat {
                    path: marker,
                    detail: "a whiteout marker has more than one hard link",
                });
            }
            Ok(true)
        }
        // The final component is the marker itself; an ancestor reparse stays a backing error.
        Err(OverlayError::ReparseEntry { path: reparse }) if reparse == marker => {
            Err(OverlayError::UnsupportedFormat {
                path: marker,
                detail: "a whiteout marker is a reparse point",
            })
        }
        Err(error) if is_absence(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The checked kind of `relative` under one layer root, or `None` when the layer genuinely lacks the name.
pub(crate) fn lookup(
    root: &Path,
    relative: &Path,
    path: &OverlayPath,
) -> Result<Option<EntryKind>, OverlayError> {
    match open_checked(root, relative, EntryAccess::Read) {
        Ok(entry) => Ok(Some(entry.kind())),
        Err(error) => {
            if blocking_file(root, relative)? {
                return Err(OverlayError::NotADirectory {
                    path: logical(path),
                });
            }
            if is_absence(&error) {
                return Ok(None);
            }
            Err(error)
        }
    }
}

/// Whether a proper component of `relative` is a regular file under `root`.
///
/// A checked open refuses a path that traverses a regular file, but the failing step can report a code that does not
/// name the collision, so the answer is read from the components themselves. A missing component means no file
/// blocks the path.
fn blocking_file(root: &Path, relative: &Path) -> Result<bool, OverlayError> {
    let components: Vec<_> = relative.components().collect();
    let mut prefix = PathBuf::new();
    for component in &components[..components.len().saturating_sub(1)] {
        prefix.push(component.as_os_str());
        match open_checked(root, &prefix, EntryAccess::Read) {
            Ok(entry) => {
                if entry.kind() == EntryKind::File {
                    return Ok(true);
                }
            }
            Err(error) if is_absence(&error) => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn require_file(kind: EntryKind, path: &OverlayPath) -> Result<(), OverlayError> {
    if kind == EntryKind::Directory {
        return Err(OverlayError::NotAFile {
            path: logical(path),
        });
    }
    Ok(())
}

pub(crate) fn is_absence(error: &OverlayError) -> bool {
    matches!(
        error,
        OverlayError::Io { code, .. }
            if *code == ERROR_FILE_NOT_FOUND || *code == ERROR_PATH_NOT_FOUND
    )
}

fn logical(path: &OverlayPath) -> PathBuf {
    path.as_relative_path().to_path_buf()
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek, SeekFrom};
    use std::path::Path;

    use crate::overlay::EntryKind;
    use crate::overlay::error::OverlayError;
    use crate::overlay::path::OverlayPath;
    use crate::overlay::store::Overlay;
    use crate::overlay::test_support::{TempTree, manifest};

    use super::{ResolvedEntry, resolve, resolve_base};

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

    fn resolved(overlay: &Overlay, input: &str) -> ResolvedEntry {
        match resolve(overlay.session(), &parse(input)) {
            Ok(entry) => entry,
            Err(error) => panic!("resolving {input:?} failed: {error}"),
        }
    }

    fn refused(overlay: &Overlay, input: &str) -> OverlayError {
        match resolve(overlay.session(), &parse(input)) {
            Ok(entry) => panic!("resolving {input:?} should fail, got {entry:?}"),
            Err(error) => error,
        }
    }

    #[test]
    fn resolve_uses_overlay_then_whiteout_then_base() {
        let tree = TempTree::new("resolve-order");
        let base = tree.dir("base");
        tree.file("base/only-base.bin", b"base only");
        tree.file("base/shadowed.bin", b"base shadowed");
        tree.file("base/hidden.bin", b"base hidden");
        tree.file("base/dir/child.bin", b"base child");
        tree.dir("base/base-only-dir");
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        tree.file("overlay/data/shadowed.bin", b"overlay shadowed");
        tree.file("overlay/whiteouts/hidden.bin", b"");
        tree.dir("overlay/data/overlay-only-dir");
        tree.file("overlay/data/overlay-only.bin", b"overlay only");
        let base_before = tree.manifest("base");

        assert_eq!(
            resolved(&overlay, "shadowed.bin"),
            ResolvedEntry::Overlay {
                kind: EntryKind::File
            },
            "a published overlay file wins over the base file"
        );
        assert_eq!(
            resolved(&overlay, "hidden.bin"),
            ResolvedEntry::Whiteout,
            "an exact whiteout hides the base file"
        );
        assert_eq!(
            resolved(&overlay, "only-base.bin"),
            ResolvedEntry::Base {
                kind: EntryKind::File
            }
        );
        assert_eq!(
            resolved(&overlay, "overlay-only.bin"),
            ResolvedEntry::Overlay {
                kind: EntryKind::File
            }
        );
        assert_eq!(
            resolved(&overlay, "overlay-only-dir"),
            ResolvedEntry::Overlay {
                kind: EntryKind::Directory
            }
        );
        assert_eq!(
            resolved(&overlay, "base-only-dir"),
            ResolvedEntry::Base {
                kind: EntryKind::Directory
            }
        );
        assert_eq!(
            resolved(&overlay, "dir"),
            ResolvedEntry::Base {
                kind: EntryKind::Directory
            }
        );
        assert_eq!(
            resolved(&overlay, "dir/child.bin"),
            ResolvedEntry::Base {
                kind: EntryKind::File
            }
        );
        assert_eq!(resolved(&overlay, "missing.bin"), ResolvedEntry::Missing);
        assert_eq!(
            resolved(&overlay, "dir/missing.bin"),
            ResolvedEntry::Missing
        );
        match resolve(overlay.session(), &OverlayPath::root()) {
            Ok(ResolvedEntry::Overlay {
                kind: EntryKind::Directory,
            }) => {}
            other => panic!("the merged root should be an overlay directory, got {other:?}"),
        }

        let mut shadowed = match overlay.open_read(&parse("shadowed.bin")) {
            Ok(file) => file,
            Err(error) => panic!("the visible overlay file opens: {error}"),
        };
        let mut bytes = Vec::new();
        shadowed
            .read_to_end(&mut bytes)
            .expect("reading the overlay file succeeds");
        assert_eq!(
            bytes, b"overlay shadowed",
            "the overlay layer supplies the read"
        );
        drop(shadowed);

        let mut base_file = match overlay.open_read(&parse("only-base.bin")) {
            Ok(file) => file,
            Err(error) => panic!("a base-only file opens: {error}"),
        };
        bytes.clear();
        base_file
            .read_to_end(&mut bytes)
            .expect("reading the base file succeeds");
        assert_eq!(bytes, b"base only");
        drop(base_file);

        match overlay.open_read(&parse("dir/child.bin")) {
            Ok(mut file) => {
                bytes.clear();
                file.read_to_end(&mut bytes)
                    .expect("reading a merged child succeeds");
                assert_eq!(bytes, b"base child");
            }
            Err(error) => panic!("a child of a merged directory opens: {error}"),
        }
        match overlay.open_read(&parse("hidden.bin")) {
            Err(OverlayError::NotFound { path }) => assert_eq!(path, Path::new("hidden.bin")),
            Ok(_) => panic!("a whiteouted name must not open"),
            Err(error) => panic!("a whiteouted name is absent, got {error}"),
        }
        match overlay.open_read(&parse("missing.bin")) {
            Err(OverlayError::NotFound { .. }) => {}
            Ok(_) => panic!("a missing name must not open"),
            Err(error) => panic!("a missing name is absent, got {error}"),
        }
        match overlay.open_read(&parse("dir")) {
            Err(OverlayError::NotAFile { path }) => assert_eq!(path, Path::new("dir")),
            Ok(_) => panic!("a visible directory must not open for reading"),
            Err(error) => panic!("a visible directory is not a file, got {error}"),
        }

        match resolve_base(overlay.session(), &parse("shadowed.bin")) {
            Ok(Some(EntryKind::File)) => {}
            other => panic!("the checked base lookup ignores overlay content, got {other:?}"),
        }
        match resolve_base(overlay.session(), &parse("hidden.bin")) {
            Ok(Some(EntryKind::File)) => {}
            other => panic!("the checked base lookup ignores whiteouts, got {other:?}"),
        }
        match resolve_base(overlay.session(), &parse("missing.bin")) {
            Ok(None) => {}
            other => panic!("an absent base entry is None, got {other:?}"),
        }

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "resolution and reads never change the base"
        );
    }

    #[test]
    fn resolve_never_falls_back_after_a_backing_error() {
        let tree = TempTree::new("resolve-errors");
        let base = tree.dir("base");
        tree.file("base/linked.bin", b"base linked");
        tree.file("base/collide/child.bin", b"base child");
        tree.file("base/nonempty.bin", b"base nonempty");
        tree.file("base/directory-marker.bin", b"base directory marker");
        tree.file("base/junction-marker.bin", b"base junction marker");
        tree.file("base/marker-source.bin", b"");
        let sentinel = tree.off_root_sentinel();
        let outside_before = manifest(&tree.join("outside"));
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        tree.junction("outside", "overlay/data/linked.bin");
        tree.file("overlay/data/collide", b"overlay file at a directory name");
        tree.file("overlay/whiteouts/nonempty.bin", b"not an empty marker");
        tree.dir("overlay/whiteouts/directory-marker.bin");
        tree.junction("outside", "overlay/whiteouts/junction-marker.bin");
        tree.dir("overlay/whiteouts");
        tree.hard_link("base/marker-source.bin", "overlay/whiteouts/marker.bin");
        let base_before = tree.manifest("base");
        let whiteouts_before = tree.manifest("overlay/whiteouts");

        match refused(&overlay, "linked.bin") {
            OverlayError::ReparseEntry { .. } => {}
            other => panic!("a reparse in the overlay must not fall back to the base, got {other}"),
        }
        for (input, case) in [
            (
                r"linked.bin\missing\child.bin",
                "a data-layer reparse before a missing descendant",
            ),
            (
                r"junction-marker.bin\missing\child.bin",
                "a whiteout-layer reparse before a missing descendant",
            ),
        ] {
            match refused(&overlay, input) {
                OverlayError::ReparseEntry { .. } => {}
                other => panic!("{case} must stay a reparse refusal, got {other}"),
            }
        }
        match overlay.list_dir(&parse(r"linked.bin\missing\child.bin")) {
            Err(OverlayError::ReparseEntry { .. }) => {}
            Ok(_) => panic!("a listing below a reparse must not succeed"),
            Err(error) => panic!("a listing below a reparse must stay typed, got {error}"),
        }
        match refused(&overlay, "collide/child.bin") {
            OverlayError::NotADirectory { path } => {
                assert_eq!(path, Path::new(r"collide\child.bin"))
            }
            other => panic!(
                "an overlay file where a directory is required must be a typed collision, got {other}"
            ),
        }
        for (input, case) in [
            ("nonempty.bin", "a non-empty marker"),
            ("junction-marker.bin", "a reparse marker"),
        ] {
            match refused(&overlay, input) {
                OverlayError::UnsupportedFormat { path, .. } => assert!(
                    path.starts_with(overlay.session().whiteouts()),
                    "the {case} refusal names the whiteout tree, got {}",
                    path.display()
                ),
                other => panic!("{case} must be unsupported, not a base fallback, got {other}"),
            }
        }
        match refused(&overlay, "marker.bin") {
            OverlayError::UnsupportedFormat { path, detail } => {
                assert_eq!(detail, "a whiteout marker has more than one hard link");
                assert!(
                    path.starts_with(overlay.session().whiteouts()),
                    "the multi-link marker refusal names the whiteout tree, got {}",
                    path.display()
                );
            }
            other => panic!("a multi-link marker must be unsupported, got {other}"),
        }
        match overlay.open_read(&parse("marker.bin")) {
            Err(OverlayError::UnsupportedFormat { .. }) => {}
            Ok(_) => panic!("a multi-link marker must not open or fall back"),
            Err(error) => panic!("a multi-link marker must stay unsupported, got {error}"),
        }
        assert_eq!(
            resolved(&overlay, "directory-marker.bin"),
            ResolvedEntry::Base {
                kind: EntryKind::File
            },
            "a directory at the exact whiteout path is a parent container, not a marker (R16)"
        );
        let mut directory_marker = match overlay.open_read(&parse("directory-marker.bin")) {
            Ok(file) => file,
            Err(error) => panic!("a directory marker path must not hide the base file: {error}"),
        };
        let mut directory_marker_bytes = Vec::new();
        directory_marker
            .read_to_end(&mut directory_marker_bytes)
            .expect("reading the base file below a directory marker path succeeds");
        assert_eq!(directory_marker_bytes, b"base directory marker");
        drop(directory_marker);

        match overlay.open_read(&parse("linked.bin")) {
            Err(OverlayError::ReparseEntry { .. }) => {}
            Ok(_) => panic!("a reparse entry must not open"),
            Err(error) => panic!("a reparse entry must stay a reparse error, got {error}"),
        }
        match overlay.open_read(&parse("collide/child.bin")) {
            Err(OverlayError::NotADirectory { .. }) => {}
            Ok(_) => panic!("a file component must not open as a directory"),
            Err(error) => panic!("a file component must stay a typed collision, got {error}"),
        }
        match overlay.open_read(&parse("nonempty.bin")) {
            Err(OverlayError::UnsupportedFormat { .. }) => {}
            Ok(_) => panic!("a non-empty marker must not open or fall back"),
            Err(error) => panic!("a non-empty marker must stay unsupported, got {error}"),
        }

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a backing error never changes the base"
        );
        assert_eq!(
            manifest(&tree.join("outside")),
            outside_before,
            "the off-root junction target is unchanged"
        );
        assert_eq!(tree.read("outside/sentinel.txt"), sentinel);
        assert_eq!(
            tree.manifest("overlay/whiteouts"),
            whiteouts_before,
            "no refused resolve or read may change the whiteout tree"
        );
        assert_eq!(
            tree.read("base/marker-source.bin"),
            b"",
            "the base hard-link source stays empty"
        );
    }

    #[test]
    fn a_path_below_a_whiteouted_name_is_not_an_io_failure() {
        let tree = TempTree::new("resolve-whiteout-child");
        let base = tree.dir("base");
        tree.file("base/base.bin", b"base file");
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        let base_before = tree.manifest("base");

        match overlay.delete_file(&parse("base.bin")) {
            Ok(()) => {}
            Err(error) => panic!("deleting a base file should publish a whiteout: {error}"),
        }
        assert_eq!(
            tree.read("overlay/whiteouts/base.bin"),
            b"",
            "the deletion published an exact marker"
        );
        let whiteouts_after_delete = tree.manifest("overlay/whiteouts");

        match overlay.open_read(&parse("base.bin/child")) {
            Err(OverlayError::NotFound { .. } | OverlayError::NotADirectory { .. }) => {}
            Ok(_) => panic!("a child below a whiteouted name must not open"),
            Err(OverlayError::Io { .. }) => {
                panic!("a child below a whiteouted name leaked a raw I/O failure")
            }
            Err(error) => panic!(
                "a child below a whiteouted name must be NotFound or NotADirectory, got {error}"
            ),
        }

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "resolving below a whiteout changes nothing in the base"
        );
        assert_eq!(
            tree.manifest("overlay/whiteouts"),
            whiteouts_after_delete,
            "resolving below a whiteout changes no marker"
        );
    }

    #[test]
    fn base_read_creates_no_overlay_content() {
        let tree = TempTree::new("base-read");
        let base = tree.dir("base");
        tree.file("base/read.bin", b"base read contents");
        tree.dir("base/plain-dir");
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        let base_before = tree.manifest("base");
        let overlay_before = tree.manifest("overlay");

        let mut file = match overlay.open_read(&parse("read.bin")) {
            Ok(file) => file,
            Err(error) => panic!("a base file opens for reading: {error}"),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .expect("reading the base file succeeds");
        assert_eq!(bytes, b"base read contents");
        assert_eq!(
            file.seek(SeekFrom::Start(0))
                .expect("seeking a read handle succeeds"),
            0
        );
        let mut again = Vec::new();
        file.read_to_end(&mut again)
            .expect("reading the base file a second time succeeds");
        assert_eq!(
            again, b"base read contents",
            "the handle reads from the start after a seek"
        );
        drop(file);

        match overlay.open_read(&parse("plain-dir")) {
            Err(OverlayError::NotAFile { .. }) => {}
            Ok(_) => panic!("a visible directory must not open for reading"),
            Err(error) => panic!("a visible directory is not a file, got {error}"),
        }
        match overlay.open_read(&parse("absent.bin")) {
            Err(OverlayError::NotFound { .. }) => {}
            Ok(_) => panic!("an absent name must not open"),
            Err(error) => panic!("an absent name is not visible, got {error}"),
        }

        assert!(
            tree.manifest("overlay/data").is_empty(),
            "a base read creates no published overlay file"
        );
        assert!(
            tree.manifest("overlay/whiteouts").is_empty(),
            "a base read creates no whiteout marker"
        );
        assert!(
            tree.manifest("overlay/staging").is_empty(),
            "a base read creates no staging work"
        );
        assert_eq!(
            tree.manifest("overlay"),
            overlay_before,
            "a base read changes nothing under the overlay root"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a base read changes nothing in the base"
        );
        assert_eq!(tree.read("base/read.bin"), b"base read contents");
    }
}
