//! The private overlay session: exclusive root lock, versioned root record and state areas.
//!
//! A session claims one existing overlay directory for as long as any handle to it lives. The root record identifies
//! the base directory by volume and file ID and is published only after the data, whiteout and staging directories
//! exist. Reopening validates that fixed metadata and discards unpublished staging work; it never scans the published
//! data or whiteout trees.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
    MOVE_FILE_FLAGS, MoveFileExW,
};
use windows::core::{Error as WindowsError, PCWSTR};

use crate::overlay::error::{BackingFault, OverlayError};
use crate::overlay::lease::LeaseTable;
use crate::overlay::path::ordinal_eq;
use crate::overlay::winfs::{CheckedRoots, RootIdentity};

const LOCK_NAME: &str = ".lock";
const RECORD_NAME: &str = ".record";
const RECORD_TMP_NAME: &str = ".record.tmp";
const DATA_NAME: &str = "data";
const WHITEOUTS_NAME: &str = "whiteouts";
const STAGING_NAME: &str = "staging";

/// `EMAXA3OV`, version 1, base volume serial, base file ID, reserved zero.
const RECORD_LEN: usize = 32;
const RECORD_MAGIC: [u8; 8] = *b"EMAXA3OV";
const RECORD_VERSION: u32 = 1;

/// `ERROR_GEN_FAILURE`: used only when a standard-library I/O error carries no Win32 code.
const ERROR_GEN_FAILURE: i32 = 31;
const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_LOCK_VIOLATION: i32 = 33;

/// Test-observable directory enumeration probe for the overlay's backing trees.
///
/// In a test build the probe counts each enumeration by area, so a reopen can be checked against its work bounds and
/// the merged listing's data/base reads are visible to tests. A release build compiles straight to `fs::read_dir`;
/// there is no counter, state or behavior change.
pub(crate) mod scan_probe {
    use std::fs;
    use std::io;
    use std::path::Path;

    #[cfg(test)]
    use std::sync::atomic::{AtomicU64, Ordering};

    /// The overlay area one directory enumeration belongs to.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum ScanArea {
        Data,
        /// No v1 code path enumerates the whiteout tree; the counter stays defined but is not presented as evidence.
        #[allow(dead_code)]
        Whiteouts,
        Base,
        Staging,
        Root,
    }

    /// Counts one enumeration of `path` as belonging to `area`, then performs it.
    pub(crate) fn read_dir(path: &Path, area: ScanArea) -> io::Result<fs::ReadDir> {
        #[cfg(test)]
        note(area);
        #[cfg(not(test))]
        let _ = area;
        fs::read_dir(path)
    }

    #[cfg(test)]
    static DATA: AtomicU64 = AtomicU64::new(0);
    #[cfg(test)]
    static WHITEOUTS: AtomicU64 = AtomicU64::new(0);
    #[cfg(test)]
    static BASE: AtomicU64 = AtomicU64::new(0);
    #[cfg(test)]
    static STAGING: AtomicU64 = AtomicU64::new(0);
    #[cfg(test)]
    static ROOT: AtomicU64 = AtomicU64::new(0);

    #[cfg(test)]
    fn note(area: ScanArea) {
        let counter = match area {
            ScanArea::Data => &DATA,
            ScanArea::Whiteouts => &WHITEOUTS,
            ScanArea::Base => &BASE,
            ScanArea::Staging => &STAGING,
            ScanArea::Root => &ROOT,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// The directory enumerations one observed operation performed, by overlay area.
    #[cfg(test)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct ScanCounts {
        pub(crate) data: u64,
        pub(crate) whiteouts: u64,
        pub(crate) base: u64,
        pub(crate) staging: u64,
        pub(crate) root: u64,
    }

    #[cfg(test)]
    impl ScanCounts {
        fn get(&self, area: ScanArea) -> u64 {
            match area {
                ScanArea::Data => self.data,
                ScanArea::Whiteouts => self.whiteouts,
                ScanArea::Base => self.base,
                ScanArea::Staging => self.staging,
                ScanArea::Root => self.root,
            }
        }
    }

    /// Resets every per-area counter before a measured operation.
    #[cfg(test)]
    pub(crate) fn reset() {
        DATA.store(0, Ordering::Relaxed);
        WHITEOUTS.store(0, Ordering::Relaxed);
        BASE.store(0, Ordering::Relaxed);
        STAGING.store(0, Ordering::Relaxed);
        ROOT.store(0, Ordering::Relaxed);
    }

    /// The directory enumerations since the last reset.
    #[cfg(test)]
    pub(crate) fn counts() -> ScanCounts {
        ScanCounts {
            data: DATA.load(Ordering::Relaxed),
            whiteouts: WHITEOUTS.load(Ordering::Relaxed),
            base: BASE.load(Ordering::Relaxed),
            staging: STAGING.load(Ordering::Relaxed),
            root: ROOT.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    mod tests {
        use crate::overlay::test_support::TempTree;

        use super::{ScanArea, counts, read_dir, reset};

        const AREAS: [ScanArea; 5] = [
            ScanArea::Data,
            ScanArea::Whiteouts,
            ScanArea::Base,
            ScanArea::Staging,
            ScanArea::Root,
        ];

        #[test]
        fn each_scan_area_increments_its_counter() {
            let tree = TempTree::new("scan-probe");
            let directory = tree.dir("empty");
            for area in AREAS {
                reset();
                let entries = match read_dir(&directory, area) {
                    Ok(entries) => entries,
                    Err(error) => panic!("reading the scan-probe fixture failed: {error}"),
                };
                assert_eq!(entries.count(), 0, "the probe fixture directory is empty");
                let observed = counts();
                assert_eq!(observed.get(area), 1, "{area:?} is counted once");
                for other in AREAS {
                    if other != area {
                        assert_eq!(
                            observed.get(other),
                            0,
                            "{other:?} is not counted by a {area:?} read"
                        );
                    }
                }
            }
            reset();
        }
    }
}

/// A live overlay session over one base installation.
pub struct Overlay {
    session: Arc<Session>,
}

impl Overlay {
    /// Claims `overlay` for `base`, initializing its fixed state on first use and validating it afterwards.
    ///
    /// The overlay directory must already exist; opening creates nothing in `base`. The root is inspected before the
    /// session lock is created, so an unrelated directory is refused without modification. A live session over the
    /// same root returns [`OverlayError::Busy`]. A published record that names a different base returns
    /// [`OverlayError::BaseMismatch`] before any state is created or changed.
    pub fn open(base: &Path, overlay: &Path) -> Result<Self, OverlayError> {
        let roots = CheckedRoots::open(base, overlay)?;
        let root = roots.overlay().to_path_buf();
        let volume_serial = roots.overlay_identity().volume_serial;

        let contents = scan_root(&roots)?;
        if let Some(stored) = read_record(&roots)? {
            refuse_published_tmp(&root)?;
            ensure_base_matches(stored, &roots)?;
            for name in [DATA_NAME, WHITEOUTS_NAME, STAGING_NAME] {
                check_state_dir(&root.join(name), volume_serial, StateDirCheck::Required)?;
            }
            check_root_file(
                &root.join(LOCK_NAME),
                "the session lock is not a regular file",
            )?;
            let lock = claim_lock(&root)?;
            discard_staging(&root.join(STAGING_NAME), volume_serial)?;
            return Ok(Self::from_parts(roots, lock));
        }

        // An interrupted initialization claims `.lock` before it creates any state, so recognized state without
        // that lock is not this format's unfinished setup and is refused before anything is created.
        if let Some(unexpected) = contents.unexpected_without_lock() {
            return Err(unsupported(
                unexpected,
                "an overlay root without a session lock holds state this format did not create",
            ));
        }

        check_root_file(
            &root.join(LOCK_NAME),
            "the session lock is not a regular file",
        )?;
        check_root_file(
            &root.join(RECORD_TMP_NAME),
            "the unpublished root record is not a regular file",
        )?;
        for name in [DATA_NAME, WHITEOUTS_NAME, STAGING_NAME] {
            check_state_dir(&root.join(name), volume_serial, StateDirCheck::Optional)?;
        }
        let lock = claim_lock(&root)?;

        // Another session can publish its record between the inspection above and the lock claim, so the decision
        // whether to initialize is repeated while the root is exclusively held.
        if let Some(stored) = read_record(&roots)? {
            refuse_published_tmp(&root)?;
            ensure_base_matches(stored, &roots)?;
            for name in [DATA_NAME, WHITEOUTS_NAME, STAGING_NAME] {
                check_state_dir(&root.join(name), volume_serial, StateDirCheck::Required)?;
            }
            discard_staging(&root.join(STAGING_NAME), volume_serial)?;
            return Ok(Self::from_parts(roots, lock));
        }

        for name in [DATA_NAME, WHITEOUTS_NAME, STAGING_NAME] {
            check_state_dir(&root.join(name), volume_serial, StateDirCheck::Create)?;
        }
        remove_record_tmp(&root)?;
        // Validate and clean staging under the lock before publishing the record. A refused cleanup must
        // leave the root unbound so the caller can repair it and retry initialization.
        discard_staging(&root.join(STAGING_NAME), volume_serial)?;
        publish_record(&root, roots.base_identity())?;
        Ok(Self::from_parts(roots, lock))
    }

    fn from_parts(roots: CheckedRoots, lock: File) -> Self {
        Self {
            session: Arc::new(Session::new(roots, lock)),
        }
    }

    /// The session shared with the file handles opened from this overlay.
    #[allow(dead_code)] // Consumed by the resolver and writable-open tasks.
    pub(crate) fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// The verified base installation directory: the title directory every title path is relative to.
    pub(crate) fn base(&self) -> &Path {
        self.session.roots().base()
    }
}

/// The live ownership of one overlay root.
///
/// A file handle that keeps `Arc<Session>` alive keeps both the session lock and the verified roots pinned, even
/// after the [`Overlay`] that opened it is dropped.
pub(crate) struct Session {
    roots: CheckedRoots,
    /// Held for its side effect: the OS denies a second session while this handle lives.
    #[allow(dead_code)]
    lock: File,
    data: PathBuf,
    whiteouts: PathBuf,
    staging: PathBuf,
    leases: Arc<LeaseTable>,
}

impl Session {
    fn new(roots: CheckedRoots, lock: File) -> Self {
        let data = roots.overlay().join(DATA_NAME);
        let whiteouts = roots.overlay().join(WHITEOUTS_NAME);
        let staging = roots.overlay().join(STAGING_NAME);
        Self {
            roots,
            lock,
            data,
            whiteouts,
            staging,
            leases: LeaseTable::new(),
        }
    }
}

#[allow(dead_code)] // Consumed by the resolver, writer and directory tasks.
impl Session {
    /// The verified base and overlay roots.
    pub(crate) fn roots(&self) -> &CheckedRoots {
        &self.roots
    }

    /// Where published overlay files live.
    pub(crate) fn data(&self) -> &Path {
        &self.data
    }

    /// Where exact-path whiteout markers live.
    pub(crate) fn whiteouts(&self) -> &Path {
        &self.whiteouts
    }

    /// Where copy-up and publication work in progress lives.
    pub(crate) fn staging(&self) -> &Path {
        &self.staging
    }

    /// The logical path leases shared with every handle opened from this session.
    pub(crate) fn leases(&self) -> &Arc<LeaseTable> {
        &self.leases
    }
}

/// Whether a state directory may be absent.
#[derive(Clone, Copy)]
enum StateDirCheck {
    /// The root is being initialized, so a missing directory is finished below the lock.
    Optional,
    /// A published record promises the directory, so a missing one is a format failure.
    Required,
    /// Initialization owns the root, so a missing directory is created and validated.
    Create,
}

/// An entry's type, link state and filesystem identity, read from one handle that does not follow a reparse point.
struct EntryInfo {
    attributes: u32,
    links: u32,
    size: u64,
    identity: RootIdentity,
}

impl EntryInfo {
    fn is_reparse(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }

    fn is_directory(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
    }
}

/// The fixed state names an overlay root holds, found before the lock is claimed.
#[derive(Default)]
struct RootContents {
    lock: Option<PathBuf>,
    record_tmp: Option<PathBuf>,
    data: Option<PathBuf>,
    whiteouts: Option<PathBuf>,
    staging: Option<PathBuf>,
}

impl RootContents {
    /// A root without a session lock may only be empty or already have a published record: an interrupted
    /// initialization claims `.lock` before it creates any state, so any other state was not written by this
    /// format.
    fn unexpected_without_lock(&self) -> Option<&Path> {
        if self.lock.is_some() {
            return None;
        }
        [
            self.data.as_deref(),
            self.whiteouts.as_deref(),
            self.staging.as_deref(),
            self.record_tmp.as_deref(),
        ]
        .into_iter()
        .flatten()
        .next()
    }
}

/// Refuses an overlay root that holds any name this format does not define, and records the fixed names it does
/// hold so a partial initialization can be distinguished from an unrelated directory.
///
/// This runs before the lock file is created so a directory that merely looks like an overlay is never modified.
fn scan_root(roots: &CheckedRoots) -> Result<RootContents, OverlayError> {
    let root = roots.overlay();
    let mut contents = RootContents::default();
    let entries = scan_probe::read_dir(root, scan_probe::ScanArea::Root)
        .map_err(|error| io_error("read the overlay root", root, &error))?;
    for entry in entries {
        let entry = entry.map_err(|error| io_error("read an overlay root entry", root, &error))?;
        let name = entry.file_name();
        let path = entry.path();
        if name_matches(&name, LOCK_NAME) {
            contents.lock = Some(path);
        } else if name_matches(&name, RECORD_TMP_NAME) {
            contents.record_tmp = Some(path);
        } else if name_matches(&name, DATA_NAME) {
            contents.data = Some(path);
        } else if name_matches(&name, WHITEOUTS_NAME) {
            contents.whiteouts = Some(path);
        } else if name_matches(&name, STAGING_NAME) {
            contents.staging = Some(path);
        } else if !name_matches(&name, RECORD_NAME) {
            return Err(OverlayError::UnsupportedFormat {
                path,
                detail: "the overlay root contains an entry this format does not define",
            });
        }
    }
    Ok(contents)
}

fn name_matches(name: &OsStr, candidate: &str) -> bool {
    let name: Vec<u16> = name.encode_wide().collect();
    let candidate: Vec<u16> = candidate.encode_utf16().collect();
    ordinal_eq(&name, &candidate)
}

/// Reads and validates the published root record, if this overlay has one.
fn read_record(roots: &CheckedRoots) -> Result<Option<RootIdentity>, OverlayError> {
    let path = roots.overlay().join(RECORD_NAME);
    let Some(info) = entry_info_optional(&path, "inspect the overlay root record")? else {
        return Ok(None);
    };
    if info.is_reparse() || info.is_directory() {
        return Err(unsupported(&path, "the root record is not a regular file"));
    }
    if info.links > 1 {
        return Err(unsupported(
            &path,
            "the root record has more than one hard link",
        ));
    }
    if info.size != RECORD_LEN as u64 {
        return Err(unsupported(&path, "the root record is not 32 bytes"));
    }
    let bytes =
        fs::read(&path).map_err(|error| io_error("read the overlay root record", &path, &error))?;
    decode_record(&path, &bytes).map(Some)
}

/// Refuses a published overlay that still holds an unpublished record beside its record.
///
/// The publish is one non-replacing rename, so a crash cannot leave both files; the pair is not a state this
/// format produces, and the unpublished file is left in place for the operator.
fn refuse_published_tmp(root: &Path) -> Result<(), OverlayError> {
    let path = root.join(RECORD_TMP_NAME);
    if entry_info_optional(&path, "inspect the unpublished root record")?.is_some() {
        return Err(unsupported(
            &path,
            "a published overlay still holds an unpublished root record",
        ));
    }
    Ok(())
}

fn decode_record(path: &Path, bytes: &[u8]) -> Result<RootIdentity, OverlayError> {
    if bytes.len() != RECORD_LEN {
        return Err(unsupported(path, "the root record is not 32 bytes"));
    }
    if bytes[0..8] != RECORD_MAGIC {
        return Err(unsupported(path, "the root record magic is not EMAXA3OV"));
    }
    if u32_at(bytes, 8) != RECORD_VERSION {
        return Err(unsupported(path, "the root record version is not 1"));
    }
    if u64_at(bytes, 24) != 0 {
        return Err(unsupported(
            path,
            "the root record reserved field is not zero",
        ));
    }
    Ok(RootIdentity {
        volume_serial: u32_at(bytes, 12),
        file_id: u64_at(bytes, 16),
    })
}

fn encode_record(identity: RootIdentity) -> [u8; RECORD_LEN] {
    let mut bytes = [0u8; RECORD_LEN];
    bytes[0..8].copy_from_slice(&RECORD_MAGIC);
    bytes[8..12].copy_from_slice(&RECORD_VERSION.to_le_bytes());
    bytes[12..16].copy_from_slice(&identity.volume_serial.to_le_bytes());
    bytes[16..24].copy_from_slice(&identity.file_id.to_le_bytes());
    bytes
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    let mut value = [0u8; 8];
    value.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(value)
}

fn ensure_base_matches(stored: RootIdentity, roots: &CheckedRoots) -> Result<(), OverlayError> {
    let actual = roots.base_identity();
    if stored == actual {
        Ok(())
    } else {
        Err(OverlayError::BaseMismatch {
            expected: stored.into(),
            actual: actual.into(),
        })
    }
}

/// Claims the exclusive session lock, mapping a held lock to a typed busy result.
fn claim_lock(root: &Path) -> Result<File, OverlayError> {
    let path = root.join(LOCK_NAME);
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(&path)
    {
        Ok(file) => Ok(file),
        Err(error)
            if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION)
                || error.raw_os_error() == Some(ERROR_LOCK_VIOLATION) =>
        {
            Err(OverlayError::Busy { path })
        }
        Err(error) => Err(io_error("claim the overlay session lock", &path, &error)),
    }
}

fn check_root_file(path: &Path, detail: &'static str) -> Result<(), OverlayError> {
    let Some(info) = entry_info_optional(path, "inspect a fixed overlay root entry")? else {
        return Ok(());
    };
    if info.is_reparse() || info.is_directory() {
        return Err(unsupported(path, detail));
    }
    if info.links > 1 {
        return Err(unsupported(
            path,
            "a fixed overlay root entry has more than one hard link",
        ));
    }
    Ok(())
}

/// Validates a state directory, creating it when initialization owns the root.
fn check_state_dir(
    path: &Path,
    volume_serial: u32,
    check: StateDirCheck,
) -> Result<(), OverlayError> {
    let Some(info) = entry_info_optional(path, "inspect a state directory")? else {
        return match check {
            StateDirCheck::Optional => Ok(()),
            StateDirCheck::Required => Err(unsupported(
                path,
                "a published overlay is missing a state directory",
            )),
            StateDirCheck::Create => {
                fs::create_dir(path)
                    .map_err(|error| io_error("create a state directory", path, &error))?;
                let info = entry_info(path, "inspect a state directory")?;
                validate_state_dir(path, volume_serial, &info)
            }
        };
    };
    validate_state_dir(path, volume_serial, &info)
}

fn validate_state_dir(
    path: &Path,
    volume_serial: u32,
    info: &EntryInfo,
) -> Result<(), OverlayError> {
    if info.is_reparse() {
        return Err(OverlayError::UnsupportedBacking {
            path: path.to_path_buf(),
            fault: BackingFault::ReparsePoint,
        });
    }
    if !info.is_directory() {
        return Err(OverlayError::UnsupportedBacking {
            path: path.to_path_buf(),
            fault: BackingFault::NotDirectory,
        });
    }
    if info.identity.volume_serial != volume_serial {
        return Err(unsupported(
            path,
            "a state directory is not on the overlay root's volume",
        ));
    }
    Ok(())
}

fn remove_record_tmp(root: &Path) -> Result<(), OverlayError> {
    let path = root.join(RECORD_TMP_NAME);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(
            "discard the unpublished root record",
            &path,
            &error,
        )),
    }
}

/// Writes the fixed record beside its final name, flushes it, and renames it without replacing an existing record.
fn publish_record(root: &Path, identity: RootIdentity) -> Result<(), OverlayError> {
    let staged = root.join(RECORD_TMP_NAME);
    let record = root.join(RECORD_NAME);
    let bytes = encode_record(identity);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .map_err(|error| io_error("stage the overlay root record", &staged, &error))?;
    file.write_all(&bytes)
        .map_err(|error| io_error("write the overlay root record", &staged, &error))?;
    file.sync_all()
        .map_err(|error| io_error("flush the overlay root record", &staged, &error))?;
    drop(file);
    move_without_replace(&staged, &record)
}

fn move_without_replace(from: &Path, to: &Path) -> Result<(), OverlayError> {
    let source = verbatim_wide_path(from);
    let target = verbatim_wide_path(to);
    // SAFETY: both buffers are null-terminated UTF-16 copies of live paths that outlive the call, and the flags omit
    // `MOVEFILE_REPLACE_EXISTING`, so an existing published record cannot be replaced.
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(target.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    }
    .map_err(|error| OverlayError::Io {
        operation: "publish the overlay root record",
        path: to.to_path_buf(),
        code: win32_code(&error),
    })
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

/// Discards unpublished staging files after validating every entry.
///
/// The whole area is inspected before anything is deleted: a reparse point, a directory or a multi-link file means the
/// staging area cannot be identified as this session's unpublished work, so a refused reopen leaves all of it in place.
/// The published `data` and `whiteouts` trees are never enumerated here.
fn discard_staging(staging: &Path, volume_serial: u32) -> Result<(), OverlayError> {
    let mut discard = Vec::new();
    let entries = scan_probe::read_dir(staging, scan_probe::ScanArea::Staging)
        .map_err(|error| io_error("read the staging area", staging, &error))?;
    for entry in entries {
        let entry = entry.map_err(|error| io_error("read a staging entry", staging, &error))?;
        let path = entry.path();
        let info = entry_info(&path, "inspect a staging entry")?;
        if info.is_reparse() {
            return Err(staging_refusal(path, "the staged entry is a reparse point"));
        }
        if info.is_directory() {
            return Err(staging_refusal(path, "the staged entry is a directory"));
        }
        if info.links > 1 {
            return Err(staging_refusal(
                path,
                "the staged entry has more than one hard link",
            ));
        }
        if info.identity.volume_serial != volume_serial {
            return Err(staging_refusal(
                path,
                "the staged entry is not on the overlay volume",
            ));
        }
        if is_unpublished_staging_name(&entry.file_name()) {
            discard.push(path);
        }
    }
    for path in discard {
        fs::remove_file(&path)
            .map_err(|error| io_error("discard a staged entry", &path, &error))?;
    }
    Ok(())
}

/// Whether `name` is one of this format's staged work names.
///
/// The staging area is private, but cleanup still discards only objects this format can identify. Unknown regular
/// files are preserved rather than removed, which also keeps an interrupted init from deleting unrelated content.
fn is_unpublished_staging_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let Some(stem) = name.strip_suffix(".tmp") else {
        return false;
    };
    let Some(rest) = stem
        .strip_prefix("copy-")
        .or_else(|| stem.strip_prefix("whiteout-"))
    else {
        return false;
    };
    let bytes = rest.as_bytes();
    bytes.len() == 25
        && bytes[8] == b'-'
        && bytes[..8].iter().all(u8::is_ascii_hexdigit)
        && bytes[9..].iter().all(u8::is_ascii_hexdigit)
}

fn staging_refusal(path: PathBuf, detail: &'static str) -> OverlayError {
    OverlayError::StagingEntry { path, detail }
}

fn entry_info(path: &Path, operation: &'static str) -> Result<EntryInfo, OverlayError> {
    query_info(path).map_err(|error| io_error(operation, path, &error))
}

fn entry_info_optional(
    path: &Path,
    operation: &'static str,
) -> Result<Option<EntryInfo>, OverlayError> {
    match query_info(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(operation, path, &error)),
    }
}

/// Reads type, link count, size and identity from a handle opened with `FILE_FLAG_OPEN_REPARSE_POINT`.
///
/// `FILE_READ_ATTRIBUTES` is enough to open a name another session holds with no sharing.
fn query_info(path: &Path) -> std::io::Result<EntryInfo> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` owns a live handle for the duration of the call, and `info` is a live writable structure of the
    // exact type `GetFileInformationByHandle` writes.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|error| std::io::Error::from_raw_os_error(win32_code(&error)))?;
    Ok(EntryInfo {
        attributes: info.dwFileAttributes,
        links: info.nNumberOfLinks,
        size: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
        identity: RootIdentity {
            volume_serial: info.dwVolumeSerialNumber,
            file_id: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        },
    })
}

fn io_error(operation: &'static str, path: &Path, error: &std::io::Error) -> OverlayError {
    OverlayError::Io {
        operation,
        path: path.to_path_buf(),
        code: error.raw_os_error().unwrap_or(ERROR_GEN_FAILURE),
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

fn unsupported(path: &Path, detail: &'static str) -> OverlayError {
    OverlayError::UnsupportedFormat {
        path: path.to_path_buf(),
        detail,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::os::windows::fs::MetadataExt;
    use std::path::Path;
    use std::sync::{Arc, Barrier};
    use std::thread;

    use crate::overlay::error::{BackingFault, BaseIdentity, OverlayError};
    use crate::overlay::test_support::{TempTree, manifest};
    use crate::overlay::winfs::{CheckedRoots, RootIdentity};

    use super::Overlay;
    use super::scan_probe::{self, ScanArea};

    const LOCK_FILE: &str = ".lock";
    const RECORD_FILE: &str = ".record";
    const RECORD_TMP_FILE: &str = ".record.tmp";
    const DATA_DIR: &str = "data";
    const WHITEOUTS_DIR: &str = "whiteouts";
    const STAGING_DIR: &str = "staging";
    const RECORD_LEN: usize = 32;
    const RECORD_MAGIC: &[u8; 8] = b"EMAXA3OV";
    const RECORD_VERSION: u32 = 1;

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

    fn base_identity(base: &Path, overlay: &Path) -> RootIdentity {
        match CheckedRoots::open(base, overlay) {
            Ok(roots) => roots.base_identity(),
            Err(error) => panic!("the fixture roots are plain: {error}"),
        }
    }

    fn record_bytes(overlay: &Path) -> Vec<u8> {
        match fs::read(overlay.join(RECORD_FILE)) {
            Ok(bytes) => bytes,
            Err(error) => panic!("reading the overlay root record failed: {error}"),
        }
    }

    fn record_identity(overlay: &Path) -> RootIdentity {
        let bytes = record_bytes(overlay);
        assert_eq!(
            bytes.len(),
            RECORD_LEN,
            "the root record is the fixed 32-byte layout"
        );
        assert_eq!(&bytes[0..8], RECORD_MAGIC, "the root record magic");
        assert_eq!(
            u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            RECORD_VERSION,
            "the root record version"
        );
        assert_eq!(&bytes[24..32], &[0u8; 8], "the reserved field is zero");
        RootIdentity {
            volume_serial: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            file_id: u64::from_le_bytes([
                bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22],
                bytes[23],
            ]),
        }
    }

    fn record_write_time(overlay: &Path) -> u64 {
        match fs::metadata(overlay.join(RECORD_FILE)) {
            Ok(metadata) => metadata.last_write_time(),
            Err(error) => panic!("reading the overlay root record's metadata failed: {error}"),
        }
    }

    fn staged_names(staging: &Path) -> Vec<String> {
        let entries = match scan_probe::read_dir(staging, ScanArea::Staging) {
            Ok(entries) => entries,
            Err(error) => panic!("reading {} failed: {error}", staging.display()),
        };
        let mut names: Vec<String> = entries
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn file_name_matches(path: &Path, expected: &str) -> bool {
        path.file_name() == Some(OsStr::new(expected))
    }

    fn simultaneous_openers(base: &Path, overlay: &Path) -> (Vec<Overlay>, usize) {
        let barrier = Arc::new(Barrier::new(2));
        let mut contenders = Vec::new();
        for _ in 0..2 {
            let base = base.to_path_buf();
            let overlay = overlay.to_path_buf();
            let barrier = Arc::clone(&barrier);
            contenders.push(thread::spawn(move || {
                barrier.wait();
                Overlay::open(&base, &overlay)
            }));
        }
        let mut owners = Vec::new();
        let mut busy = 0;
        for contender in contenders {
            match contender.join() {
                Ok(Ok(overlay)) => owners.push(overlay),
                Ok(Err(OverlayError::Busy { .. })) => busy += 1,
                Ok(Err(error)) => panic!("a simultaneous contender failed unexpectedly: {error}"),
                Err(_) => panic!("a simultaneous contender panicked"),
            }
        }
        (owners, busy)
    }

    #[test]
    fn overlay_session_reopens_with_its_base_identity() {
        let tree = TempTree::new("session");
        let base = tree.dir("base");
        tree.file("base/title.bin", b"read-only title bytes");
        let overlay = tree.dir("overlay");
        let identity = base_identity(&base, &overlay);
        let base_before = tree.manifest("base");

        let first = open(&base, &overlay);
        assert_eq!(
            first.session().roots().base_identity(),
            identity,
            "the session keeps the verified base identity"
        );
        assert_eq!(
            record_identity(&overlay),
            identity,
            "the record names the base root"
        );
        for path in [
            first.session().data(),
            first.session().whiteouts(),
            first.session().staging(),
        ] {
            assert!(path.is_dir(), "{} is a state directory", path.display());
        }
        assert!(overlay.join(LOCK_FILE).is_file(), "the session lock exists");
        drop(first);

        tree.file("overlay/data/published.bin", b"published overlay bytes");
        tree.file("overlay/whiteouts/title.bin", b"");
        let record_before = record_bytes(&overlay);
        let write_time_before = record_write_time(&overlay);
        let tree_before = tree.manifest("");

        let reopened = open(&base, &overlay);
        assert_eq!(
            reopened.session().roots().base_identity(),
            identity,
            "a reopen keeps the base identity"
        );
        drop(reopened);
        assert_eq!(
            record_bytes(&overlay),
            record_before,
            "a reopen never rewrites the record"
        );
        assert_eq!(
            record_write_time(&overlay),
            write_time_before,
            "a reopen never touches the record's write time"
        );
        assert_eq!(tree.manifest(""), tree_before, "a reopen changes nothing");

        let other = tree.dir("other");
        let other_identity = base_identity(&other, &overlay);
        let write_time_before_refusal = record_write_time(&overlay);
        let before_refusal = tree.manifest("");
        match Overlay::open(&other, &overlay) {
            Err(OverlayError::BaseMismatch { expected, actual }) => {
                assert_eq!(
                    expected,
                    BaseIdentity::from(identity),
                    "expected is the identity stored in the record"
                );
                assert_eq!(
                    actual,
                    BaseIdentity::from(other_identity),
                    "actual is the base supplied now"
                );
            }
            Ok(_) => panic!("a different base must not reuse the overlay"),
            Err(error) => panic!("a different base must be a typed mismatch, got {error}"),
        }
        assert_eq!(
            tree.manifest(""),
            before_refusal,
            "a rejected base identity changes nothing"
        );
        assert_eq!(
            record_write_time(&overlay),
            write_time_before_refusal,
            "a rejected base identity leaves the record's write time untouched"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the read-only base is byte-identical"
        );
    }

    #[test]
    fn second_overlay_session_is_busy() {
        let tree = TempTree::new("busy");
        let base = tree.dir("base");
        let overlay = tree.dir("overlay");

        let first = open(&base, &overlay);
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::Busy { path }) => {
                assert!(
                    file_name_matches(&path, LOCK_FILE),
                    "the busy result names the session lock, got {}",
                    path.display()
                );
            }
            Ok(_) => panic!("a second session must not share the overlay root"),
            Err(error) => panic!("a second session must be busy, got {error}"),
        }
        drop(first);
        drop(open(&base, &overlay));

        let (owners, busy) = simultaneous_openers(&base, &overlay);
        assert_eq!(
            owners.len(),
            1,
            "exactly one simultaneous contender owns the overlay"
        );
        assert_eq!(busy, 1, "the other simultaneous contender is busy");
        drop(owners);
        drop(open(&base, &overlay));

        let fresh = tree.dir("fresh");
        let (owners, busy) = simultaneous_openers(&base, &fresh);
        assert_eq!(
            owners.len(),
            1,
            "exactly one contender initializes an empty root"
        );
        assert_eq!(busy, 1, "the other contender is busy during initialization");
        assert_eq!(
            record_identity(&fresh),
            base_identity(&base, &fresh),
            "the winning initializer publishes a valid record"
        );
        for name in [DATA_DIR, WHITEOUTS_DIR, STAGING_DIR] {
            assert!(
                fresh.join(name).is_dir(),
                "{name} exists after initialization"
            );
        }
        drop(owners);
        drop(open(&base, &fresh));
    }

    #[test]
    fn root_metadata_refuses_hard_links() {
        let tree = TempTree::new("metadata-links");
        let base = tree.dir("base");
        let overlay = tree.dir("overlay");
        drop(open(&base, &overlay));
        let outside = tree.dir("outside");

        let record_before = record_bytes(&overlay);
        tree.hard_link("overlay/.record", "outside/record-link");
        let before = tree.manifest("");
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::UnsupportedFormat { path, .. }) => assert!(
                file_name_matches(&path, RECORD_FILE),
                "the refusal names the linked root record, got {}",
                path.display()
            ),
            Ok(_) => panic!("a linked root record must be refused"),
            Err(error) => panic!("a linked root record must be a format refusal, got {error}"),
        }
        assert_eq!(record_bytes(&overlay), record_before);
        assert_eq!(tree.read("outside/record-link"), record_before);
        assert_eq!(
            tree.manifest(""),
            before,
            "refusing a linked record changes nothing"
        );
        fs::remove_file(outside.join("record-link")).expect("remove the record link");

        tree.hard_link("overlay/.lock", "outside/lock-link");
        let before = tree.manifest("");
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::UnsupportedFormat { path, .. }) => assert!(
                file_name_matches(&path, LOCK_FILE),
                "the refusal names the linked session lock, got {}",
                path.display()
            ),
            Ok(_) => panic!("a linked session lock must be refused"),
            Err(error) => panic!("a linked session lock must be a format refusal, got {error}"),
        }
        assert_eq!(
            tree.manifest(""),
            before,
            "refusing a linked lock changes nothing"
        );
        fs::remove_file(outside.join("lock-link")).expect("remove the lock link");

        let partial = tree.dir("partial");
        tree.dir("partial/data");
        tree.dir("partial/whiteouts");
        tree.dir("partial/staging");
        tree.file("partial/.lock", b"");
        let pending = tree.file("partial/.record.tmp", b"unpublished record");
        tree.hard_link("partial/.record.tmp", "outside/tmp-link");
        let before = tree.manifest("");
        match Overlay::open(&base, &partial) {
            Err(OverlayError::UnsupportedFormat { path, .. }) => assert!(
                file_name_matches(&path, RECORD_TMP_FILE),
                "the refusal names the linked unpublished record, got {}",
                path.display()
            ),
            Ok(_) => panic!("a linked unpublished record must be refused"),
            Err(error) => {
                panic!("a linked unpublished record must be a format refusal, got {error}")
            }
        }
        assert_eq!(tree.read("outside/tmp-link"), b"unpublished record");
        assert_eq!(tree.read("partial/.record.tmp"), b"unpublished record");
        assert!(
            !tree.join("partial/.record").exists(),
            "no record was published"
        );
        assert_eq!(
            tree.manifest(""),
            before,
            "refusing a linked tmp changes nothing"
        );
        fs::remove_file(outside.join("tmp-link")).expect("remove the tmp link");
        drop(pending);

        drop(open(&base, &partial));
        assert!(tree.join("partial/.record").is_file());
    }

    #[test]
    fn initialization_refuses_invalid_staging_before_binding() {
        let tree = TempTree::new("staging-before-bind");
        let base = tree.dir("base");
        let overlay = tree.dir("overlay");
        tree.dir("overlay/data");
        tree.dir("overlay/whiteouts");
        tree.dir("overlay/staging");
        tree.file("overlay/.lock", b"");
        let outside = tree.dir("outside");
        let sentinel = tree.off_root_sentinel();
        tree.junction("outside", "overlay/staging/hop");
        let outside_before = manifest(&outside);
        let before = tree.manifest("");

        match Overlay::open(&base, &overlay) {
            Err(OverlayError::StagingEntry { path, .. }) => assert!(
                file_name_matches(&path, "hop"),
                "the refusal names the invalid staged object, got {}",
                path.display()
            ),
            Ok(_) => panic!("invalid staging must not be published as a session"),
            Err(error) => panic!("invalid staging must be a staging refusal, got {error}"),
        }
        assert!(
            !overlay.join(".record").exists(),
            "a failed initialization leaves the root unbound"
        );
        assert_eq!(
            tree.manifest(""),
            before,
            "a failed initialization changes no root or staging bytes"
        );
        assert_eq!(
            manifest(&outside),
            outside_before,
            "the staged reparse target is unchanged"
        );
        assert_eq!(tree.read("outside/sentinel.txt"), sentinel);

        fs::remove_dir(overlay.join("staging/hop")).expect("remove the staged junction");
        drop(open(&base, &overlay));
        assert!(
            overlay.join(".record").is_file(),
            "recovery publishes the record after the invalid entry is removed"
        );
    }

    #[test]
    fn overlay_init_refuses_unknown_state_without_modifying_it() {
        let tree = TempTree::new("unknown-init");
        let base = tree.dir("base");
        let overlay = tree.dir("overlay");
        tree.file("overlay/notes.txt", b"an unrelated file");

        let before = tree.manifest("");
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::UnsupportedFormat { path, .. }) => {
                assert!(
                    file_name_matches(&path, "notes.txt"),
                    "the refusal names the unexpected entry, got {}",
                    path.display()
                );
            }
            Ok(_) => panic!("an unrecognized overlay root must be refused"),
            Err(error) => {
                panic!("an unrecognized overlay root must be a format refusal, got {error}")
            }
        }
        assert_eq!(tree.manifest(""), before, "a refused root is not modified");
        assert!(
            !overlay.join(LOCK_FILE).exists(),
            "a refused root gets no lock file"
        );

        fs::remove_file(overlay.join("notes.txt")).expect("remove the unexpected entry");

        tree.file("overlay/data/kept.bin", b"data without a session lock");
        let before = tree.manifest("");
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::UnsupportedFormat { path, .. }) => {
                assert!(
                    file_name_matches(&path, DATA_DIR),
                    "the refusal names the unlocked state, got {}",
                    path.display()
                );
            }
            Ok(_) => panic!("state without a session lock must not be adopted"),
            Err(error) => {
                panic!("state without a session lock must be a format refusal, got {error}")
            }
        }
        assert_eq!(
            tree.manifest(""),
            before,
            "a refused unlocked root is not modified"
        );
        assert!(
            !overlay.join(LOCK_FILE).exists(),
            "a refused root gets no lock file"
        );
        assert_eq!(
            tree.read("overlay/data/kept.bin"),
            b"data without a session lock"
        );
        fs::remove_file(overlay.join("data/kept.bin")).expect("remove the unlocked data file");
        fs::remove_dir(overlay.join("data")).expect("remove the unlocked data directory");

        tree.file("overlay/data/kept.bin", b"data from an interrupted setup");
        tree.file("overlay/.record.tmp", b"an unpublished record");
        tree.file("overlay/.lock", b"");

        let completed = open(&base, &overlay);
        let identity = base_identity(&base, &overlay);
        assert_eq!(
            record_identity(&overlay),
            identity,
            "the completed record names the base"
        );
        assert!(
            !overlay.join(RECORD_TMP_FILE).exists(),
            "the unpublished record is discarded"
        );
        assert_eq!(
            tree.read("overlay/data/kept.bin"),
            b"data from an interrupted setup",
            "data written during the interrupted setup is not discarded"
        );
        assert!(
            overlay.join(WHITEOUTS_DIR).is_dir(),
            "the missing state directory is created"
        );
        assert!(overlay.join(STAGING_DIR).is_dir());
        assert_eq!(
            staged_names(&overlay.join(STAGING_DIR)),
            Vec::<String>::new()
        );
        drop(completed);

        tree.file("overlay/.record.tmp", b"a stale unpublished record");
        let before = tree.manifest("");
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::UnsupportedFormat { path, .. }) => {
                assert!(
                    file_name_matches(&path, RECORD_TMP_FILE),
                    "the refusal names the unpublished record, got {}",
                    path.display()
                );
            }
            Ok(_) => panic!("a published record beside an unpublished one must be refused"),
            Err(error) => panic!(
                "a published record beside an unpublished one must be a format refusal, got {error}"
            ),
        }
        assert_eq!(
            tree.manifest(""),
            before,
            "a refused published record is not modified"
        );
        assert!(
            overlay.join(RECORD_TMP_FILE).exists(),
            "the unpublished record is not removed"
        );
        fs::remove_file(overlay.join(RECORD_TMP_FILE))
            .expect("remove the stale unpublished record");

        let original = record_bytes(&overlay);
        let mut future = original.clone();
        future[8..12].copy_from_slice(&2u32.to_le_bytes());
        fs::write(overlay.join(RECORD_FILE), &future).expect("write a future-version record");
        let before = tree.manifest("");
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::UnsupportedFormat { path, .. }) => {
                assert!(
                    file_name_matches(&path, RECORD_FILE),
                    "the refusal names the unsupported record, got {}",
                    path.display()
                );
            }
            Ok(_) => panic!("a record version this build does not know must be refused"),
            Err(error) => panic!("an unknown record version must be a format refusal, got {error}"),
        }
        assert_eq!(
            tree.manifest(""),
            before,
            "a refused record version changes nothing"
        );
        fs::write(overlay.join(RECORD_FILE), &original).expect("restore the root record");

        fs::remove_dir(overlay.join(WHITEOUTS_DIR)).expect("remove a published state directory");
        let record_before = record_bytes(&overlay);
        let before = tree.manifest("");
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::UnsupportedFormat { path, .. }) => {
                assert!(
                    file_name_matches(&path, WHITEOUTS_DIR),
                    "the refusal names the missing state directory, got {}",
                    path.display()
                );
            }
            Ok(_) => panic!("a published overlay with a missing state directory must be refused"),
            Err(error) => panic!(
                "a published overlay with a missing state directory must be a format refusal, got {error}"
            ),
        }
        assert_eq!(
            tree.manifest(""),
            before,
            "a refused reopen leaves the root unchanged"
        );
        assert_eq!(record_bytes(&overlay), record_before);
        assert!(
            !overlay.join(WHITEOUTS_DIR).exists(),
            "the missing state directory is not recreated"
        );

        tree.file("overlay/whiteouts", b"not a directory");
        let before = tree.manifest("");
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::UnsupportedBacking {
                path,
                fault: BackingFault::NotDirectory,
            }) => {
                assert!(
                    file_name_matches(&path, WHITEOUTS_DIR),
                    "the refusal names the invalid state entry, got {}",
                    path.display()
                );
            }
            Ok(_) => panic!("a published overlay with a non-directory state entry must be refused"),
            Err(error) => panic!(
                "a published overlay with a non-directory state entry must be a backing refusal, got {error}"
            ),
        }
        assert_eq!(
            tree.manifest(""),
            before,
            "a refused reopen leaves the root unchanged"
        );
    }

    #[test]
    fn reopen_discards_only_unpublished_staging() {
        let tree = TempTree::new("staging");
        let base = tree.dir("base");
        tree.file("base/title.bin", b"read-only title bytes");
        let overlay = tree.dir("overlay");
        drop(open(&base, &overlay));

        tree.file("overlay/data/keep.bin", b"published overlay bytes");
        tree.file("overlay/whiteouts/title.bin", b"");
        tree.file(
            "overlay/staging/copy-00000000-0000000000000002.tmp",
            b"an unpublished copy",
        );
        tree.file(
            "overlay/staging/whiteout-00000000-0000000000000003.tmp",
            b"",
        );
        tree.file("overlay/staging/notes.txt", b"not this format's work");
        let outside = tree.dir("outside");
        let sentinel = tree.off_root_sentinel();
        let data_before = tree.manifest("overlay/data");
        let whiteouts_before = tree.manifest("overlay/whiteouts");
        let record_before = record_bytes(&overlay);

        let reopened = open(&base, &overlay);
        assert_eq!(
            staged_names(&overlay.join(STAGING_DIR)),
            vec!["notes.txt".to_owned()],
            "only identifiable unpublished staging files are discarded"
        );
        assert_eq!(
            tree.read("overlay/staging/notes.txt"),
            b"not this format's work",
            "an unknown staging entry is preserved"
        );
        assert_eq!(
            tree.manifest("overlay/data"),
            data_before,
            "the data tree is never scanned or changed"
        );
        assert_eq!(
            tree.manifest("overlay/whiteouts"),
            whiteouts_before,
            "the whiteout tree is never scanned or changed"
        );
        assert_eq!(
            record_bytes(&overlay),
            record_before,
            "the root record is not rewritten"
        );
        drop(reopened);

        tree.junction("outside", "overlay/staging/hop");
        tree.file(
            "overlay/staging/copy-00000000-0000000000000004.tmp",
            b"a valid staged file",
        );
        let outside_before = manifest(&outside);
        let before = tree.manifest("");
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::StagingEntry { path, .. }) => {
                assert!(
                    file_name_matches(&path, "hop"),
                    "the refusal names the staged reparse point, got {}",
                    path.display()
                );
            }
            Ok(_) => panic!("a staged reparse point must be refused"),
            Err(error) => panic!("a staged reparse point must be a staging refusal, got {error}"),
        }
        assert_eq!(
            tree.manifest(""),
            before,
            "a refused reopen leaves every staged object in place"
        );
        assert_eq!(
            manifest(&outside),
            outside_before,
            "the reparse target is unchanged"
        );
        assert_eq!(tree.read("outside/sentinel.txt"), sentinel);
        fs::remove_dir(overlay.join("staging").join("hop")).expect("remove the staged junction");
        fs::remove_file(
            overlay
                .join("staging")
                .join("copy-00000000-0000000000000004.tmp"),
        )
        .expect("remove the staged file");

        tree.file(
            "overlay/staging/copy-00000000-0000000000000005.tmp",
            b"shared staged bytes",
        );
        tree.hard_link(
            "overlay/staging/copy-00000000-0000000000000005.tmp",
            "overlay/staging/copy-00000000-0000000000000006.tmp",
        );
        tree.file(
            "overlay/staging/copy-00000000-0000000000000007.tmp",
            b"a valid staged file",
        );
        let before = tree.manifest("");
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::StagingEntry { path, .. }) => {
                assert!(
                    file_name_matches(&path, "copy-00000000-0000000000000005.tmp")
                        || file_name_matches(&path, "copy-00000000-0000000000000006.tmp"),
                    "the refusal names one of the linked staged files, got {}",
                    path.display()
                );
            }
            Ok(_) => panic!("a multi-link staged file must be refused"),
            Err(error) => panic!("a multi-link staged file must be a staging refusal, got {error}"),
        }
        assert_eq!(
            tree.manifest(""),
            before,
            "a refused reopen discards nothing"
        );
        assert!(
            overlay
                .join("staging/copy-00000000-0000000000000007.tmp")
                .exists(),
            "a regular staged file survives a refused reopen"
        );
        assert_eq!(
            tree.read("overlay/staging/copy-00000000-0000000000000005.tmp"),
            b"shared staged bytes",
            "a linked staged file keeps its bytes"
        );
        fs::remove_file(overlay.join("staging/copy-00000000-0000000000000006.tmp"))
            .expect("remove the second link");
        fs::remove_file(overlay.join("staging/copy-00000000-0000000000000005.tmp"))
            .expect("remove the shared file");
        fs::remove_file(overlay.join("staging/copy-00000000-0000000000000007.tmp"))
            .expect("remove the valid staged file");

        tree.dir("overlay/staging/unpublished-dir");
        tree.file(
            "overlay/staging/copy-00000000-0000000000000008.tmp",
            b"another valid staged file",
        );
        let before = tree.manifest("");
        match Overlay::open(&base, &overlay) {
            Err(OverlayError::StagingEntry { path, .. }) => {
                assert!(
                    file_name_matches(&path, "unpublished-dir"),
                    "the refusal names the staged directory, got {}",
                    path.display()
                );
            }
            Ok(_) => panic!("a staged directory must be refused"),
            Err(error) => panic!("a staged directory must be a staging refusal, got {error}"),
        }
        assert_eq!(
            tree.manifest(""),
            before,
            "a refused reopen discards nothing"
        );
        assert!(
            overlay
                .join("staging/copy-00000000-0000000000000008.tmp")
                .exists(),
            "a regular staged file survives a refused reopen"
        );
        fs::remove_dir(overlay.join("staging/unpublished-dir"))
            .expect("remove the staged directory");

        let reopened = open(&base, &overlay);
        assert_eq!(
            staged_names(&overlay.join(STAGING_DIR)),
            vec!["notes.txt".to_owned()],
            "the remaining identifiable staged file is discarded and the unknown entry is preserved"
        );
        assert_eq!(
            tree.manifest("overlay/data"),
            data_before,
            "startup cleanup never changes the data tree"
        );
        assert_eq!(
            tree.manifest("overlay/whiteouts"),
            whiteouts_before,
            "startup cleanup never changes the whiteout tree"
        );
        assert_eq!(
            tree.read("overlay/data/keep.bin"),
            b"published overlay bytes"
        );
        assert!(overlay.join("whiteouts/title.bin").exists());
        drop(reopened);
    }
}
