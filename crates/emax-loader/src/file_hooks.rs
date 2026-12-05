//! Synchronous KERNELBASE file hooks over the copy-on-write overlay or a read-only title tree.
//!
//! The six `kernelbase` imports (`CreateFileW`, `ReadFile`, `WriteFile`, `CloseHandle`, `DeleteFileW` and
//! `GetLastError`), the `api-ms-win-core-file-l1-1-0` file-contract names (`CreateFileW`, `ReadFile`, `WriteFile`,
//! `DeleteFileW`, the directory, attribute, find and free-space calls), the file-l2 `MoveFileExW` and the
//! `api-ms-win-core-handle-l1-1-0` handle contract's `CloseHandle` are bound to the wrappers here in every boot mode:
//! the handle contract is answered whether or not an overlay was mounted. Under an overlay, a successful open keeps the
//! core's [`OverlayFile`] in a process-local registry keyed by the real synchronous Win32 handle value, so the title's
//! own handle is both the registry key and the handle the native I/O calls use. Without an overlay, reads are opened
//! natively under the title directory and every create, write and delete is refused with `ERROR_ACCESS_DENIED` before
//! the filesystem sees it. Reads and writes go through the native synchronous ABI on that handle; a close waits for
//! admitted I/O, then releases the native handle before the lease and session reference the core holds. A handle the
//! registry does not own is a caller-owned native handle and closes through the native `CloseHandle`, so routing the
//! handle contract here never closes a hook-issued handle behind the registry's back.
//!
//! Find calls keep their snapshot in a second registry whose tagged keys are disjoint from every file-handle key, so a
//! find handle is never read as a file and a file handle is never advanced or closed by the find contract.
//!
//! The registry lock covers membership only. Each entry owns a lock that serializes I/O and close for that handle, so
//! an operation captures the entry under the registry lock and then checks its liveness under the entry lock. A closed
//! entry stays closed even if Windows later reuses its numeric handle value for a new entry.

use std::cmp::Ordering as CmpOrdering;
use std::collections::HashMap;
use std::ffi::{OsString, c_void};
use std::fs;
use std::io::ErrorKind;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use emax_hle::imports::{ImportKey, Rule, RuleKind, RuleSource};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_DIRECTORY, ERROR_FILE_NOT_FOUND,
    ERROR_FILENAME_EXCED_RANGE, ERROR_GEN_FAILURE, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER,
    ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED, ERROR_PATH_NOT_FOUND, FILETIME, GENERIC_ALL,
    GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, SetLastError,
    WIN32_ERROR,
};
use windows::Win32::Globalization::{
    CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringOrdinal,
};
use windows::Win32::Storage::FileSystem::{
    CREATE_ALWAYS, CREATE_NEW, DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL,
    FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA,
    GetDiskFreeSpaceExW, GetFileAttributesExW, GetFileAttributesW, GetFileExInfoStandard,
    INVALID_FILE_ATTRIBUTES, MOVEFILE_COPY_ALLOWED, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, OPEN_ALWAYS, OPEN_EXISTING, WIN32_FILE_ATTRIBUTE_DATA,
    WIN32_FIND_DATAW, WRITE_DAC, WRITE_OWNER,
};
use windows::Win32::System::SystemServices::MAXIMUM_ALLOWED;
use windows::core::PCWSTR;

use crate::overlay::{
    EntryKind, FileInfo, Overlay, OverlayError, OverlayFile, OverlayPath, WriteAccess,
    WriteDisposition,
};

/// The one hook table a dedicated host publishes for the life of the process.
static INSTALLED: OnceLock<FileHooks> = OnceLock::new();

/// How one boot serves the title's file calls.
pub(crate) enum Mode {
    /// Copy-on-write through a mounted overlay. `root` is the title directory exactly as the operator's descriptor
    /// spelled it, which is the prefix the title builds its absolute paths from; the overlay's verified base is the
    /// same directory in its final long spelling, so a translation accepts either.
    Overlay { overlay: Overlay, root: PathBuf },
    /// Native reads under `root`, with every write refused before it reaches the installation.
    ReadOnly { root: PathBuf },
}

impl Mode {
    /// Maps one title path against this boot's roots.
    fn translate_path(&self, raw: &[u16]) -> Result<OverlayPath, PathRefusal> {
        match self {
            Self::Overlay { overlay, root } => translate_roots(raw, root, Some(overlay.base())),
            Self::ReadOnly { root } => translate(raw, root),
        }
    }
}

/// The process-local ownership of every title handle the hooks handed out.
pub(crate) struct FileHooks {
    mode: Mode,
    registry: Mutex<HashMap<HandleKey, Arc<Entry>>>,
    /// The find-handle registry: a key space disjoint from `registry`'s file-handle keys.
    finds: Mutex<HashMap<usize, Arc<FindEntry>>>,
    /// The source of find-handle values; see [`find_handle`] for the tag that keeps them out of the file keys.
    next_find: AtomicU64,
    #[cfg(test)]
    stall: Mutex<Option<Arc<test_seam::IoStall>>>,
}

/// One live registry entry: the open file and the lock that serializes its I/O and close.
struct Entry {
    state: Mutex<Option<EntryFile>>,
}

/// A handle this process issued: an overlay-owned file or a native read-only open.
enum EntryFile {
    Overlay(OverlayFile),
    /// The native handle closes when this entry drops, which is the `CloseHandle` the hook reports.
    Native(OwnedHandle),
}

impl EntryFile {
    /// The native handle both kinds of entry drive their synchronous I/O through.
    fn native_handle(&self) -> HANDLE {
        match self {
            Self::Overlay(file) => HANDLE(file.raw_handle().as_raw_handle()),
            Self::Native(handle) => HANDLE(handle.as_raw_handle()),
        }
    }

    /// Whether the entry was opened for writing; a read-only native handle never is.
    fn writable(&self) -> bool {
        match self {
            Self::Overlay(file) => file.writable(),
            Self::Native(_) => false,
        }
    }
}

/// The numeric Win32 handle value one registry entry is keyed by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct HandleKey(usize);

impl HandleKey {
    fn of(handle: HANDLE) -> Self {
        Self(handle.0 as usize)
    }

    fn handle(self) -> HANDLE {
        HANDLE(self.0 as *mut c_void)
    }
}

/// The accepted `CreateFileW` tuples, resolved to one core open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenPlan {
    /// `GENERIC_READ` + `FILE_SHARE_READ` + `OPEN_EXISTING`.
    Read,
    /// `GENERIC_READ | GENERIC_WRITE` + no sharing + `OPEN_EXISTING`.
    ReadWriteExisting,
    /// `GENERIC_READ | GENERIC_WRITE` + no sharing + `CREATE_NEW`.
    ReadWriteCreateNew,
    /// `GENERIC_READ | GENERIC_WRITE` + no sharing + `CREATE_ALWAYS`: the CRT's `fopen(.., "w")` tuple.
    ReadWriteReplace,
    /// `GENERIC_READ | GENERIC_WRITE` + no sharing + `OPEN_ALWAYS`: the CRT's `fopen(.., "a")` tuple.
    ReadWriteOpenOrCreate,
}

/// One find handle's snapshot: the records captured at `FindFirstFileW` and the cursor `FindNextFileW` advances.
struct FindEntry {
    records: Vec<FindRecord>,
    next: Mutex<usize>,
}

/// One captured `WIN32_FIND_DATAW` record, kept as raw UTF-16 so the title's spelling is never lossy.
struct FindRecord {
    name: Vec<u16>,
    attributes: u32,
    size: u64,
    creation: u64,
    access: u64,
    write: u64,
}

/// The low two bits every find handle sets.
///
/// Windows kernel handles are 4-byte aligned, so both low bits are zero on every handle `CreateFileW` returns, and
/// [`INVALID_HANDLE_VALUE`] is all ones. A value with `0b11` in its low bits therefore names no file or kernel handle
/// and no registry can mistake one contract's handle for the other's.
const FIND_HANDLE_TAG: usize = 0b11;

/// The longest file name a `WIN32_FIND_DATAW::cFileName` can carry before its terminator.
const MAX_FIND_NAME: usize = 259;

/// `CP_ACP` (`winnls.h`): the system's ANSI code page, which `GetFileAttributesA` converts through.
const CP_ACP: u32 = 0;

/// The `MoveFileExW` flags the overlay rename accepts; any other bit, including `MOVEFILE_DELAY_UNTIL_REBOOT`, is
/// `ERROR_NOT_SUPPORTED`.
const MOVE_FILE_ALLOWED: u32 =
    MOVEFILE_REPLACE_EXISTING.0 | MOVEFILE_COPY_ALLOWED.0 | MOVEFILE_WRITE_THROUGH.0;

/// The access rights a read-only boot refuses: each one can create, write, delete or re-permission the file, and
/// `MAXIMUM_ALLOWED` could be resolved to any of them.
const WRITE_ACCESS: u32 = GENERIC_WRITE.0
    | GENERIC_ALL.0
    | MAXIMUM_ALLOWED
    | DELETE.0
    | WRITE_DAC.0
    | WRITE_OWNER.0
    | FILE_WRITE_DATA.0
    | FILE_APPEND_DATA.0
    | FILE_WRITE_EA.0
    | FILE_WRITE_ATTRIBUTES.0;

impl FileHooks {
    /// Creates the hook state for one boot mode. Nothing is published until [`install`].
    pub(crate) fn new(mode: Mode) -> FileHooks {
        FileHooks {
            mode,
            registry: Mutex::new(HashMap::new()),
            finds: Mutex::new(HashMap::new()),
            next_find: AtomicU64::new(0),
            #[cfg(test)]
            stall: Mutex::new(None),
        }
    }

    /// Maps one title path against this boot's roots.
    ///
    /// The title's own spelling comes first because that is what the title's absolute paths carry; an overlay boot's
    /// verified long spelling is the fallback for an image the filesystem resolves differently (a junction, an 8.3
    /// alias, or a non-normalised path).
    fn translate(&self, raw: &[u16]) -> Result<OverlayPath, PathRefusal> {
        self.mode.translate_path(raw)
    }

    /// The shared body of `CreateFileW`: validate the tuple and flags, translate the path, then open through the boot
    /// mode.
    ///
    /// The tuple is checked before any core call, so an unsupported access, sharing, disposition, security, template
    /// or flag combination can never publish a copy-up. An overlapped open is refused before either boot mode sees it,
    /// so a read-only boot reports `ERROR_NOT_SUPPORTED`, never the write refusal. A failure returns
    /// [`INVALID_HANDLE_VALUE`] with the mapped Win32 error set; on success the real native handle is both the returned
    /// value and the registry key.
    ///
    /// # Safety
    /// `name` is null or points to a NUL-terminated UTF-16 string; `security` and `template` are only inspected for
    /// null and never dereferenced.
    #[allow(clippy::too_many_arguments)] // Mirrors the CreateFileW ABI parameter for parameter.
    pub(crate) unsafe fn create_file(
        &self,
        name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security: *const c_void,
        disposition: u32,
        flags: u32,
        template: HANDLE,
    ) -> HANDLE {
        if name.is_null() {
            return fail_handle(ERROR_INVALID_PARAMETER.0);
        }
        if !security.is_null() || !template.0.is_null() {
            return fail_handle(ERROR_NOT_SUPPORTED.0);
        }
        if flags & FILE_FLAG_OVERLAPPED.0 != 0 {
            record_overlapped_refusal("open");
            return fail_handle(ERROR_NOT_SUPPORTED.0);
        }
        if flags != 0 && flags != FILE_ATTRIBUTE_NORMAL.0 {
            return fail_handle(ERROR_NOT_SUPPORTED.0);
        }
        // SAFETY: the caller supplies a NUL-terminated UTF-16 title path.
        let raw = match unsafe { scan_path(name) } {
            Ok(raw) => raw,
            Err(code) => return fail_handle(code),
        };
        let path = match self.translate(raw) {
            Ok(path) => path,
            Err(refusal) => return fail_handle(refusal.win32()),
        };
        match &self.mode {
            Mode::Overlay { overlay, .. } => {
                self.overlay_create(overlay, &path, desired_access, share_mode, disposition)
            }
            Mode::ReadOnly { root } => {
                self.read_only_create(root, &path, desired_access, share_mode, disposition, flags)
            }
        }
    }

    /// Opens one translated path through the overlay under the subset's exact tuple.
    fn overlay_create(
        &self,
        overlay: &Overlay,
        path: &OverlayPath,
        desired_access: u32,
        share_mode: u32,
        disposition: u32,
    ) -> HANDLE {
        let plan = match (desired_access, share_mode, disposition) {
            (access, share, disposition)
                if access == GENERIC_READ.0
                    && share == FILE_SHARE_READ.0
                    && disposition == OPEN_EXISTING.0 =>
            {
                OpenPlan::Read
            }
            (access, share, disposition)
                if access == (GENERIC_READ.0 | GENERIC_WRITE.0)
                    && share == 0
                    && disposition == OPEN_EXISTING.0 =>
            {
                OpenPlan::ReadWriteExisting
            }
            (access, share, disposition)
                if access == (GENERIC_READ.0 | GENERIC_WRITE.0)
                    && share == 0
                    && disposition == CREATE_NEW.0 =>
            {
                OpenPlan::ReadWriteCreateNew
            }
            (access, share, disposition)
                if access == (GENERIC_READ.0 | GENERIC_WRITE.0)
                    && share == 0
                    && disposition == CREATE_ALWAYS.0 =>
            {
                OpenPlan::ReadWriteReplace
            }
            (access, share, disposition)
                if access == (GENERIC_READ.0 | GENERIC_WRITE.0)
                    && share == 0
                    && disposition == OPEN_ALWAYS.0 =>
            {
                OpenPlan::ReadWriteOpenOrCreate
            }
            _ => return fail_handle(ERROR_NOT_SUPPORTED.0),
        };
        let opened = match plan {
            OpenPlan::Read => overlay.open_read(path),
            OpenPlan::ReadWriteExisting => {
                overlay.open_write(path, WriteDisposition::OpenExisting, WriteAccess::ReadWrite)
            }
            OpenPlan::ReadWriteCreateNew => {
                overlay.open_write(path, WriteDisposition::CreateNew, WriteAccess::ReadWrite)
            }
            OpenPlan::ReadWriteReplace => {
                overlay.open_write(path, WriteDisposition::Replace, WriteAccess::ReadWrite)
            }
            OpenPlan::ReadWriteOpenOrCreate => {
                overlay.open_write(path, WriteDisposition::OpenOrCreate, WriteAccess::ReadWrite)
            }
        };
        let file = match opened {
            Ok(file) => file,
            Err(error) => {
                let code = win32_code(&error);
                drop(error);
                return fail_handle(code);
            }
        };
        let key = HandleKey::of(HANDLE(file.raw_handle().as_raw_handle()));
        self.register(key, EntryFile::Overlay(file))
    }

    /// Opens one translated path natively under the read-only root; every create, write or delete disposition is
    /// refused before the filesystem sees it.
    fn read_only_create(
        &self,
        root: &Path,
        path: &OverlayPath,
        desired_access: u32,
        share_mode: u32,
        disposition: u32,
        flags: u32,
    ) -> HANDLE {
        if disposition != OPEN_EXISTING.0 || desired_access & WRITE_ACCESS != 0 {
            return self.refuse_write("create");
        }
        let native = root.join(path.as_relative_path());
        let wide: Vec<u16> = native
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a NUL-terminated path that outlives the call, the optional pointers are null, and the
        // requested tuple is the read-only one just checked.
        let handle = unsafe {
            kernel32::CreateFileW(
                wide.as_ptr(),
                desired_access,
                share_mode,
                ptr::null(),
                disposition,
                flags,
                HANDLE(ptr::null_mut()),
            )
        };
        if handle.is_invalid() {
            // SAFETY: GetLastError reads only the calling thread's error code.
            return fail_handle(unsafe { GetLastError() }.0);
        }
        // SAFETY: `CreateFileW` just returned a live handle this call owns; `OwnedHandle` becomes its only owner, and
        // dropping the registry entry is then the one native close.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        let key = HandleKey::of(HANDLE(handle.as_raw_handle()));
        self.register(key, EntryFile::Native(handle))
    }

    /// Registers one owned entry and returns the handle value the title receives.
    fn register(&self, key: HandleKey, file: EntryFile) -> HANDLE {
        let entry = Arc::new(Entry {
            state: Mutex::new(Some(file)),
        });
        let mut registry = lock(&self.registry);
        if let Some(displaced) = registry.insert(key, Arc::clone(&entry)) {
            // A live native handle value cannot collide with a registered one, so this is an internal failure:
            // restore the original entry instead of closing it through the collision. The rejected entry releases its
            // own file when this returns.
            registry.insert(key, displaced);
            drop(registry);
            return fail_handle(ERROR_GEN_FAILURE.0);
        }
        drop(registry);
        key.handle()
    }

    /// Refuses one write-class open or delete in a read-only boot, with one counted event.
    fn refuse_write(&self, operation: &'static str) -> HANDLE {
        record_write_refusal(operation);
        fail_handle(ERROR_ACCESS_DENIED.0)
    }

    /// The shared body of `ReadFile`, using the native synchronous ABI on the registered handle.
    ///
    /// A null count output and a non-null `OVERLAPPED` are refused before touching core state. The caller's count is
    /// zeroed on every failure, the native error is preserved across cleanup, and last error is set last.
    ///
    /// # Safety
    /// `buffer` is null or valid for writes of `length` bytes, `count` is null or a live writable `u32`, and
    /// `overlapped` is only inspected for null.
    pub(crate) unsafe fn read_file(
        &self,
        handle: HANDLE,
        buffer: *mut u8,
        length: u32,
        count: *mut u32,
        overlapped: *mut c_void,
    ) -> i32 {
        let Some(count) = ptr::NonNull::new(count) else {
            return fail_bool(ERROR_INVALID_PARAMETER.0);
        };
        // SAFETY: a non-null `lpNumberOfBytesRead` is the caller's writable DWORD.
        unsafe { count.write(0) };
        if !overlapped.is_null() {
            record_overlapped_refusal("read");
            return fail_bool(ERROR_NOT_SUPPORTED.0);
        }
        let Some(entry) = self.entry(handle) else {
            return fail_bool(ERROR_INVALID_HANDLE.0);
        };
        let mut guard = lock(&entry.state);
        let Some(file) = guard.as_mut() else {
            return fail_bool(ERROR_INVALID_HANDLE.0);
        };
        self.stall_after_admission();
        let native = file.native_handle();
        // SAFETY: the entry keeps the owning handle alive for the call; the caller supplies a buffer valid for
        // `length` bytes, a live count pointer and a null `OVERLAPPED`.
        let ok =
            unsafe { kernel32::ReadFile(native, buffer, length, count.as_ptr(), ptr::null_mut()) };
        if ok == 0 {
            // SAFETY: GetLastError reads only the calling thread's error code.
            let code = unsafe { GetLastError() }.0;
            // SAFETY: a native failure never counts, so the caller's DWORD is zeroed again before cleanup.
            unsafe { count.write(0) };
            drop(guard);
            return fail_bool(code);
        }
        1
    }

    /// The shared body of `WriteFile`, using the native synchronous ABI on the registered handle.
    ///
    /// A read-only core handle is refused with `ERROR_ACCESS_DENIED`; the same output and last-error rules as
    /// [`FileHooks::read_file`] apply.
    ///
    /// # Safety
    /// `buffer` is null or valid for reads of `length` bytes, `count` is null or a live writable `u32`, and
    /// `overlapped` is only inspected for null.
    pub(crate) unsafe fn write_file(
        &self,
        handle: HANDLE,
        buffer: *const u8,
        length: u32,
        count: *mut u32,
        overlapped: *mut c_void,
    ) -> i32 {
        let Some(count) = ptr::NonNull::new(count) else {
            return fail_bool(ERROR_INVALID_PARAMETER.0);
        };
        // SAFETY: a non-null `lpNumberOfBytesWritten` is the caller's writable DWORD.
        unsafe { count.write(0) };
        if !overlapped.is_null() {
            record_overlapped_refusal("write");
            return fail_bool(ERROR_NOT_SUPPORTED.0);
        }
        let Some(entry) = self.entry(handle) else {
            return fail_bool(ERROR_INVALID_HANDLE.0);
        };
        let mut guard = lock(&entry.state);
        let Some(file) = guard.as_mut() else {
            return fail_bool(ERROR_INVALID_HANDLE.0);
        };
        if !file.writable() {
            return fail_bool(ERROR_ACCESS_DENIED.0);
        }
        self.stall_after_admission();
        let native = file.native_handle();
        // SAFETY: the entry keeps the owning handle alive for the call; the caller supplies a buffer valid for
        // `length` bytes, a live count pointer and a null `OVERLAPPED`.
        let ok =
            unsafe { kernel32::WriteFile(native, buffer, length, count.as_ptr(), ptr::null_mut()) };
        if ok == 0 {
            // SAFETY: GetLastError reads only the calling thread's error code.
            let code = unsafe { GetLastError() }.0;
            // SAFETY: a native failure never counts, so the caller's DWORD is zeroed again before cleanup.
            unsafe { count.write(0) };
            drop(guard);
            return fail_bool(code);
        }
        1
    }

    /// The shared body of `CloseHandle`: registry handles through the entry lock, every other handle natively.
    ///
    /// The entry leaves the registry before the wait, so a new operation on the same value is rejected rather than
    /// racing the release. Dropping the core owner closes the native handle before it releases the path lease and its
    /// session reference; dropping a native read-only owner is the native close itself. A handle the registry never
    /// issued is a caller-owned native handle (an event, a thread, a file the hooks did not open), so the native close
    /// runs and its result and last error are returned unchanged. A repeated close is therefore a registry miss and is
    /// delegated natively, exactly as Win32: a double close is the caller's bug and fails with the native error, not a
    /// hook rejection.
    pub(crate) fn close_handle(&self, handle: HANDLE) -> i32 {
        let entry = lock(&self.registry).remove(&HandleKey::of(handle));
        let Some(entry) = entry else {
            // SAFETY: a handle the registry never issued is the caller's own kernel handle, and the native close
            // either closes it or reports why it cannot.
            return match unsafe { CloseHandle(handle) } {
                Ok(()) => 1,
                Err(_) => {
                    // SAFETY: GetLastError reads only the calling thread's error code.
                    fail_bool(unsafe { GetLastError() }.0)
                }
            };
        };
        let mut guard = lock(&entry.state);
        let Some(file) = guard.take() else {
            return fail_bool(ERROR_INVALID_HANDLE.0);
        };
        drop(file);
        drop(guard);
        1
    }

    /// The shared body of `DeleteFileW`: the same path validation and lease rules as every other hook.
    ///
    /// An overlay boot publishes a whiteout through the core. A read-only boot refuses the delete with
    /// `ERROR_ACCESS_DENIED` and one counted event, so the base tree is never touched.
    ///
    /// # Safety
    /// `name` is null or points to a NUL-terminated UTF-16 string.
    pub(crate) unsafe fn delete_file(&self, name: *const u16) -> i32 {
        if name.is_null() {
            return fail_bool(ERROR_INVALID_PARAMETER.0);
        }
        // SAFETY: the caller supplies a NUL-terminated UTF-16 title path.
        let raw = match unsafe { scan_path(name) } {
            Ok(raw) => raw,
            Err(code) => return fail_bool(code),
        };
        let path = match self.translate(raw) {
            Ok(path) => path,
            Err(refusal) => return fail_bool(refusal.win32()),
        };
        match &self.mode {
            Mode::Overlay { overlay, .. } => match overlay.delete_file(&path) {
                Ok(()) => 1,
                Err(error) => {
                    let code = match &error {
                        OverlayError::Unsupported { .. } => ERROR_ACCESS_DENIED.0,
                        _ => win32_code(&error),
                    };
                    drop(error);
                    fail_bool(code)
                }
            },
            Mode::ReadOnly { .. } => {
                record_write_refusal("delete");
                fail_bool(ERROR_ACCESS_DENIED.0)
            }
        }
    }

    /// The shared body of `CreateDirectoryW`: path validation, then the overlay's directory creation in an overlay
    /// boot or one counted refusal in a read-only boot.
    ///
    /// An overlay name visible in the merged view is `ERROR_ALREADY_EXISTS` (183), the documented
    /// `CreateDirectoryW` answer, rather than the core's `ERROR_FILE_EXISTS` (80), which is `CreateFileW`'s.
    ///
    /// # Safety
    /// `name` is null or points to a NUL-terminated UTF-16 string; `security` is never dereferenced.
    pub(crate) unsafe fn create_directory(
        &self,
        name: *const u16,
        _security: *const c_void,
    ) -> i32 {
        if name.is_null() {
            return fail_bool(ERROR_INVALID_PARAMETER.0);
        }
        // SAFETY: the caller supplies a NUL-terminated UTF-16 title path.
        let raw = match unsafe { scan_path(name) } {
            Ok(raw) => raw,
            Err(code) => return fail_bool(code),
        };
        let path = match self.translate(raw) {
            Ok(path) => path,
            Err(refusal) => return fail_bool(refusal.win32()),
        };
        match &self.mode {
            Mode::Overlay { overlay, .. } => match overlay.create_dir(&path) {
                Ok(()) => 1,
                Err(error) => {
                    let code = match &error {
                        OverlayError::AlreadyExists { .. } => ERROR_ALREADY_EXISTS.0,
                        _ => win32_code(&error),
                    };
                    drop(error);
                    fail_bool(code)
                }
            },
            Mode::ReadOnly { .. } => {
                record_write_refusal("create-directory");
                fail_bool(ERROR_ACCESS_DENIED.0)
            }
        }
    }

    /// The shared body of `RemoveDirectoryW`: the overlay removes a visible empty directory, a read-only boot
    /// refuses the removal, and the namespace root always answers `ERROR_ACCESS_DENIED`.
    ///
    /// A regular file is `ERROR_DIRECTORY` (267), the documented `RemoveDirectoryW` answer; the core's
    /// `ERROR_INVALID_PARAMETER` is `CreateDirectoryW`'s mapping, not this hook's.
    ///
    /// # Safety
    /// `name` is null or points to a NUL-terminated UTF-16 string.
    pub(crate) unsafe fn remove_directory(&self, name: *const u16) -> i32 {
        if name.is_null() {
            return fail_bool(ERROR_INVALID_PARAMETER.0);
        }
        // SAFETY: the caller supplies a NUL-terminated UTF-16 title path.
        let raw = match unsafe { scan_path(name) } {
            Ok(raw) => raw,
            Err(code) => return fail_bool(code),
        };
        let path = match self.translate(raw) {
            Ok(path) => path,
            Err(refusal) => return fail_bool(refusal.win32()),
        };
        match &self.mode {
            Mode::Overlay { overlay, .. } => {
                if path.is_root() {
                    return fail_bool(ERROR_ACCESS_DENIED.0);
                }
                match overlay.remove_dir(&path) {
                    Ok(()) => 1,
                    Err(error) => {
                        let code = match &error {
                            OverlayError::NotADirectory { .. } => ERROR_DIRECTORY.0,
                            _ => win32_code(&error),
                        };
                        drop(error);
                        fail_bool(code)
                    }
                }
            }
            Mode::ReadOnly { .. } => {
                record_write_refusal("remove-directory");
                fail_bool(ERROR_ACCESS_DENIED.0)
            }
        }
    }

    /// The shared body of `GetFileAttributesW`: the merged view in an overlay boot, the mapped path natively in a
    /// read-only boot. A failure returns [`INVALID_FILE_ATTRIBUTES`] with the mapped Win32 error set.
    ///
    /// # Safety
    /// `name` is null or points to a NUL-terminated UTF-16 string.
    pub(crate) unsafe fn get_file_attributes(&self, name: *const u16) -> u32 {
        if name.is_null() {
            return fail_attributes(ERROR_INVALID_PARAMETER.0);
        }
        // SAFETY: the caller supplies a NUL-terminated UTF-16 title path.
        let raw = match unsafe { scan_path(name) } {
            Ok(raw) => raw,
            Err(code) => return fail_attributes(code),
        };
        let path = match self.translate(raw) {
            Ok(path) => path,
            Err(refusal) => return fail_attributes(refusal.win32()),
        };
        match &self.mode {
            Mode::Overlay { overlay, .. } => match overlay.attributes(&path) {
                Ok(info) => info.attributes,
                Err(error) => {
                    let code = win32_code(&error);
                    drop(error);
                    fail_attributes(code)
                }
            },
            Mode::ReadOnly { root } => {
                let native = wide_path(&root.join(path.as_relative_path()));
                // SAFETY: `native` is a live NUL-terminated UTF-16 path.
                let attributes = unsafe { GetFileAttributesW(PCWSTR(native.as_ptr())) };
                if attributes == INVALID_FILE_ATTRIBUTES {
                    // SAFETY: GetLastError reads only the calling thread's error code.
                    return fail_attributes(unsafe { GetLastError() }.0);
                }
                attributes
            }
        }
    }

    /// The shared body of `GetFileAttributesA`: convert through `CP_ACP` exactly as K's `GetModuleFileNameA` does,
    /// bounded by the path limit, then use the wide path.
    ///
    /// # Safety
    /// `name` is null or points to a NUL-terminated ANSI string.
    pub(crate) unsafe fn get_file_attributes_a(&self, name: *const u8) -> u32 {
        if name.is_null() {
            return fail_attributes(ERROR_INVALID_PARAMETER.0);
        }
        // SAFETY: the caller supplies a NUL-terminated ANSI title path.
        if let Err(code) = unsafe { scan_ansi(name) } {
            return fail_attributes(code);
        }
        // SAFETY: the scan above proved a NUL-terminated ANSI title path.
        let wide = match unsafe { ansi_to_wide(name) } {
            Ok(wide) => wide,
            Err(code) => return fail_attributes(code),
        };
        // SAFETY: `wide` is a NUL-terminated UTF-16 title path.
        unsafe { self.get_file_attributes(wide.as_ptr()) }
    }

    /// The shared body of `GetFileAttributesExW`: only `GetFileExInfoStandard` and a non-null output are accepted;
    /// the overlay fills the record from its merged view, a read-only boot queries the mapped path natively.
    ///
    /// # Safety
    /// `name` is null or points to a NUL-terminated UTF-16 string, and `info` is null or points to a live writable
    /// `WIN32_FILE_ATTRIBUTE_DATA`.
    pub(crate) unsafe fn get_file_attributes_ex(
        &self,
        name: *const u16,
        level: i32,
        info: *mut c_void,
    ) -> i32 {
        if name.is_null() || info.is_null() || level != GetFileExInfoStandard.0 {
            return fail_bool(ERROR_INVALID_PARAMETER.0);
        }
        // SAFETY: the caller supplies a NUL-terminated UTF-16 title path.
        let raw = match unsafe { scan_path(name) } {
            Ok(raw) => raw,
            Err(code) => return fail_bool(code),
        };
        let path = match self.translate(raw) {
            Ok(path) => path,
            Err(refusal) => return fail_bool(refusal.win32()),
        };
        match &self.mode {
            Mode::Overlay { overlay, .. } => match overlay.attributes(&path) {
                Ok(file) => {
                    let data = WIN32_FILE_ATTRIBUTE_DATA {
                        dwFileAttributes: file.attributes,
                        ftCreationTime: filetime(file.creation),
                        ftLastAccessTime: filetime(file.access),
                        ftLastWriteTime: filetime(file.write),
                        nFileSizeHigh: (file.size >> 32) as u32,
                        nFileSizeLow: file.size as u32,
                    };
                    // SAFETY: `info` is non-null and the caller contract makes it a writable
                    // `WIN32_FILE_ATTRIBUTE_DATA`.
                    unsafe { info.cast::<WIN32_FILE_ATTRIBUTE_DATA>().write(data) };
                    1
                }
                Err(error) => {
                    let code = win32_code(&error);
                    drop(error);
                    fail_bool(code)
                }
            },
            Mode::ReadOnly { root } => {
                let native = wide_path(&root.join(path.as_relative_path()));
                // SAFETY: `native` is NUL-terminated and `info` is a live output buffer; only level 0 was accepted.
                match unsafe {
                    GetFileAttributesExW(PCWSTR(native.as_ptr()), GetFileExInfoStandard, info)
                } {
                    Ok(()) => 1,
                    Err(_) => {
                        // SAFETY: GetLastError reads only the calling thread's error code.
                        fail_bool(unsafe { GetLastError() }.0)
                    }
                }
            }
        }
    }

    /// The shared body of `SetFileAttributesW`: the overlay sets the supported attributes on a file, a read-only
    /// boot refuses the change with one counted event, and a directory stays `ERROR_INVALID_PARAMETER` (87) because
    /// the overlay's attribute operation is file-only.
    ///
    /// # Safety
    /// `name` is null or points to a NUL-terminated UTF-16 string.
    pub(crate) unsafe fn set_file_attributes(&self, name: *const u16, attributes: u32) -> i32 {
        if name.is_null() {
            return fail_bool(ERROR_INVALID_PARAMETER.0);
        }
        // SAFETY: the caller supplies a NUL-terminated UTF-16 title path.
        let raw = match unsafe { scan_path(name) } {
            Ok(raw) => raw,
            Err(code) => return fail_bool(code),
        };
        let path = match self.translate(raw) {
            Ok(path) => path,
            Err(refusal) => return fail_bool(refusal.win32()),
        };
        match &self.mode {
            Mode::Overlay { overlay, .. } => match overlay.set_attributes(&path, attributes) {
                Ok(()) => 1,
                Err(error) => {
                    let code = win32_code(&error);
                    drop(error);
                    fail_bool(code)
                }
            },
            Mode::ReadOnly { .. } => {
                record_write_refusal("set-attributes");
                fail_bool(ERROR_ACCESS_DENIED.0)
            }
        }
    }

    /// The shared body of `MoveFileExW`: both paths are validated first; an overlay boot accepts only
    /// `MOVEFILE_REPLACE_EXISTING`, `MOVEFILE_COPY_ALLOWED` and `MOVEFILE_WRITE_THROUGH`, and a read-only boot
    /// refuses the move with one counted event.
    ///
    /// # Safety
    /// `existing` and `new` are null or point to NUL-terminated UTF-16 strings.
    pub(crate) unsafe fn move_file_ex(
        &self,
        existing: *const u16,
        new: *const u16,
        flags: u32,
    ) -> i32 {
        if existing.is_null() || new.is_null() {
            return fail_bool(ERROR_INVALID_PARAMETER.0);
        }
        // SAFETY: the caller supplies NUL-terminated UTF-16 title paths.
        let from_raw = match unsafe { scan_path(existing) } {
            Ok(raw) => raw,
            Err(code) => return fail_bool(code),
        };
        // SAFETY: the caller supplies NUL-terminated UTF-16 title paths.
        let to_raw = match unsafe { scan_path(new) } {
            Ok(raw) => raw,
            Err(code) => return fail_bool(code),
        };
        let from = match self.translate(from_raw) {
            Ok(path) => path,
            Err(refusal) => return fail_bool(refusal.win32()),
        };
        let to = match self.translate(to_raw) {
            Ok(path) => path,
            Err(refusal) => return fail_bool(refusal.win32()),
        };
        match &self.mode {
            Mode::Overlay { overlay, .. } => {
                if flags & !MOVE_FILE_ALLOWED != 0 {
                    return fail_bool(ERROR_NOT_SUPPORTED.0);
                }
                let replace = flags & MOVEFILE_REPLACE_EXISTING.0 != 0;
                match overlay.rename(&from, &to, replace) {
                    Ok(()) => 1,
                    Err(error) => {
                        let code = win32_code(&error);
                        drop(error);
                        fail_bool(code)
                    }
                }
            }
            Mode::ReadOnly { .. } => {
                record_write_refusal("move");
                fail_bool(ERROR_ACCESS_DENIED.0)
            }
        }
    }

    /// The shared body of `GetDiskFreeSpaceExW`: translate the mapped path, then query the volume that holds the
    /// overlay data area (overlay boot) or the title directory (read-only boot). Null outputs are left unwritten.
    ///
    /// # Safety
    /// `name` is null or points to a NUL-terminated UTF-16 string, and each output is null or a live writable `u64`.
    pub(crate) unsafe fn disk_free_space(
        &self,
        name: *const u16,
        free_available: *mut u64,
        total: *mut u64,
        total_free: *mut u64,
    ) -> i32 {
        if name.is_null() {
            return fail_bool(ERROR_INVALID_PARAMETER.0);
        }
        // SAFETY: the caller supplies a NUL-terminated UTF-16 title path.
        let raw = match unsafe { scan_path(name) } {
            Ok(raw) => raw,
            Err(code) => return fail_bool(code),
        };
        if let Err(refusal) = self.translate(raw) {
            return fail_bool(refusal.win32());
        }
        let volume = match &self.mode {
            Mode::Overlay { overlay, .. } => overlay.session().data().to_path_buf(),
            Mode::ReadOnly { root } => root.clone(),
        };
        let volume = wide_path(&volume);
        // SAFETY: `volume` is a live NUL-terminated directory path; each output is either null or the caller's live
        // writable `u64`.
        let result = unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(volume.as_ptr()),
                (!free_available.is_null()).then_some(free_available),
                (!total.is_null()).then_some(total),
                (!total_free.is_null()).then_some(total_free),
            )
        };
        match result {
            Ok(()) => 1,
            Err(_) => {
                // SAFETY: GetLastError reads only the calling thread's error code.
                fail_bool(unsafe { GetLastError() }.0)
            }
        }
    }

    /// The shared body of `FindFirstFileW`: split the name into a directory and a pattern, take the directory's
    /// snapshot through the boot mode, filter it with [`wildcard_match`], and publish one find handle.
    ///
    /// The directory prefix goes through [`translate`], so the title directory, the console drive and relative paths
    /// map exactly as every other path call. The final component is a wildcard pattern and is never parsed as a path.
    /// A missing or whiteouted directory is `ERROR_FILE_NOT_FOUND`; a visible file where the directory must be is
    /// `ERROR_DIRECTORY` (267). A pattern that matches nothing is `ERROR_FILE_NOT_FOUND` and publishes no registry
    /// entry, so the title cannot close a handle it never received.
    ///
    /// # Safety
    /// `name` is null or points to a NUL-terminated UTF-16 string; `data` is null or points to a live writable
    /// `WIN32_FIND_DATAW`.
    pub(crate) unsafe fn find_first_file(
        &self,
        name: *const u16,
        data: *mut WIN32_FIND_DATAW,
    ) -> HANDLE {
        if name.is_null() || data.is_null() {
            return fail_handle(ERROR_INVALID_PARAMETER.0);
        }
        // SAFETY: the caller supplies a NUL-terminated UTF-16 title path.
        let raw = match unsafe { scan_path(name) } {
            Ok(raw) => raw,
            Err(code) => return fail_handle(code),
        };
        let (directory, pattern) = match find_split(raw, self) {
            Ok(parts) => parts,
            Err(code) => return fail_handle(code),
        };
        let records = match &self.mode {
            Mode::Overlay { overlay, .. } => overlay_find_records(overlay, &directory, pattern),
            Mode::ReadOnly { root } => read_only_find_records(root, &directory, pattern),
        };
        let records = match records {
            Ok(records) => records,
            Err(code) => return fail_handle(code),
        };
        let Some(first) = records.first() else {
            return fail_handle(ERROR_FILE_NOT_FOUND.0);
        };
        let first = find_data(first);
        let handle = find_handle(self.next_find.fetch_add(1, Ordering::Relaxed));
        let entry = Arc::new(FindEntry {
            records,
            next: Mutex::new(1),
        });
        let key = find_key(handle);
        let mut registry = lock(&self.finds);
        if let Some(displaced) = registry.insert(key, Arc::clone(&entry)) {
            // The tagged counter cannot repeat a live key, so this is an internal failure: restore the original
            // entry rather than closing it through the collision. The rejected entry drops when this returns.
            registry.insert(key, displaced);
            drop(registry);
            return fail_handle(ERROR_GEN_FAILURE.0);
        }
        drop(registry);
        // SAFETY: `data` is non-null and the caller contract makes it a live writable `WIN32_FIND_DATAW`; the
        // snapshot entry stays live in the find registry.
        unsafe { data.write(first) };
        handle
    }

    /// The shared body of `FindNextFileW`: copy the next record from the snapshot, or report the exhausted end.
    ///
    /// The cursor stays at the end once the records are exhausted, so a repeated call keeps answering
    /// `ERROR_NO_MORE_FILES`. A handle the find registry never issued is `ERROR_INVALID_HANDLE`; the file registry is
    /// never consulted, so a file handle is refused rather than advanced.
    ///
    /// # Safety
    /// `handle` is the caller's find handle; `data` is null or points to a live writable `WIN32_FIND_DATAW`.
    pub(crate) unsafe fn find_next_file(&self, handle: HANDLE, data: *mut WIN32_FIND_DATAW) -> i32 {
        if data.is_null() {
            return fail_bool(ERROR_INVALID_PARAMETER.0);
        }
        let Some(entry) = self.find_entry(handle) else {
            return fail_bool(ERROR_INVALID_HANDLE.0);
        };
        let mut next = lock(&entry.next);
        let Some(record) = entry.records.get(*next) else {
            return fail_bool(ERROR_NO_MORE_FILES.0);
        };
        let record = find_data(record);
        *next += 1;
        drop(next);
        // SAFETY: `data` is non-null and the caller contract makes it a live writable `WIN32_FIND_DATAW`.
        unsafe { data.write(record) };
        1
    }

    /// The shared body of `FindClose`: release one find handle.
    ///
    /// Only the find registry is consulted, so a file handle is `ERROR_INVALID_HANDLE` rather than a native close;
    /// a second close of the same value fails the same way because the first removed its only entry.
    pub(crate) fn find_close(&self, handle: HANDLE) -> i32 {
        if lock(&self.finds).remove(&find_key(handle)).is_some() {
            1
        } else {
            fail_bool(ERROR_INVALID_HANDLE.0)
        }
    }

    /// Captures one find entry under the find registry lock.
    fn find_entry(&self, handle: HANDLE) -> Option<Arc<FindEntry>> {
        lock(&self.finds).get(&find_key(handle)).cloned()
    }

    /// Captures one owned registry entry under the membership lock; liveness is checked by the caller under the
    /// entry lock.
    fn entry(&self, handle: HANDLE) -> Option<Arc<Entry>> {
        lock(&self.registry).get(&HandleKey::of(handle)).cloned()
    }

    #[cfg(test)]
    fn stall_after_admission(&self) {
        let stall = lock(&self.stall).take();
        if let Some(stall) = stall {
            stall.wait();
        }
    }

    #[cfg(not(test))]
    fn stall_after_admission(&self) {}

    #[cfg(test)]
    pub(crate) fn stall_next_io(&self, stall: Arc<test_seam::IoStall>) {
        *lock(&self.stall) = Some(stall);
    }
}

/// Publishes the one hook table a dedicated host uses for the rest of the process.
///
/// The first call wins; a second call is refused and drops its argument, so the published table is never replaced.
pub(crate) fn install(hooks: FileHooks) -> bool {
    INSTALLED.set(hooks).is_ok()
}

/// Resolves the six `kernelbase` imports, the file contracts' path and find calls and the handle contract's
/// `CloseHandle` to their hook addresses in every boot mode.
///
/// DLL names follow the binder's ASCII case-insensitive, optional-`.dll` convention. The file contract is
/// `api-ms-win-core-file-l1-1-0`; `api-ms-win-core-file-l2-1-0` answers only `MoveFileExW`; the handle contract is
/// `api-ms-win-core-handle-l1-1-0`, whose only answered name is `CloseHandle`. `GetLastError` stays
/// `kernelbase`-only, and no other name under the handle contract resolves. Names are compared exactly and ordinals
/// never match. Every other DLL, spelling or symbol is `None`, so the caller keeps its existing lookup and
/// unresolved-import behaviour.
pub(crate) fn lookup(dll: &str, key: ImportKey<'_>) -> Option<RuleSource> {
    let kernelbase = is_kernelbase(dll);
    let file_contract = names_dll(dll, "api-ms-win-core-file-l1-1-0");
    let file_l2_contract = names_dll(dll, "api-ms-win-core-file-l2-1-0");
    let handle_contract = names_dll(dll, "api-ms-win-core-handle-l1-1-0");
    if !kernelbase && !file_contract && !file_l2_contract && !handle_contract {
        return None;
    }
    let address = match key {
        ImportKey::Name("CreateFileW") if kernelbase || file_contract => create_file_w as *const (),
        ImportKey::Name("ReadFile") if kernelbase || file_contract => read_file_w as *const (),
        ImportKey::Name("WriteFile") if kernelbase || file_contract => write_file_w as *const (),
        ImportKey::Name("CloseHandle") if kernelbase || handle_contract => {
            close_handle_w as *const ()
        }
        ImportKey::Name("DeleteFileW") if kernelbase || file_contract => delete_file_w as *const (),
        ImportKey::Name("GetLastError") if kernelbase => get_last_error_w as *const (),
        ImportKey::Name("CreateDirectoryW") if file_contract => create_directory_w as *const (),
        ImportKey::Name("RemoveDirectoryW") if file_contract => remove_directory_w as *const (),
        ImportKey::Name("GetFileAttributesW") if file_contract => {
            get_file_attributes_w as *const ()
        }
        ImportKey::Name("GetFileAttributesA") if file_contract => {
            get_file_attributes_a_w as *const ()
        }
        ImportKey::Name("GetFileAttributesExW") if file_contract => {
            get_file_attributes_ex_w as *const ()
        }
        ImportKey::Name("SetFileAttributesW") if file_contract => {
            set_file_attributes_w as *const ()
        }
        ImportKey::Name("MoveFileExW") if file_l2_contract => move_file_ex_w as *const (),
        ImportKey::Name("GetDiskFreeSpaceExW") if file_contract => {
            get_disk_free_space_ex_w as *const ()
        }
        ImportKey::Name("FindFirstFileW") if file_contract => find_first_file_w as *const (),
        ImportKey::Name("FindNextFileW") if file_contract => find_next_file_w as *const (),
        ImportKey::Name("FindClose") if file_contract => find_close_w as *const (),
        ImportKey::Name(_) | ImportKey::Ordinal(_) => return None,
    };
    Some(RuleSource {
        kind: RuleKind::Hle,
        rule: Rule::Hle(address),
    })
}

/// The file entry points this boot publishes to `emax-hle`, in the raw-handle shape [`emax_hle::title::FileApi`]
/// names.
///
/// The pointers are the same hook wrappers the import table binds; `overlay` says which boot mode installed them. The
/// two wrappers whose Win32 signatures carry `HANDLE` convert the published `*mut c_void` shape at the boundary, and
/// the delete and attributes fields match directly.
pub(crate) fn api(overlay: bool) -> emax_hle::title::FileApi {
    emax_hle::title::FileApi {
        create_file_w: api_create_file_w,
        close_handle: api_close_handle,
        delete_file_w,
        get_file_attributes_ex_w,
        overlay,
    }
}

/// # Safety
/// As `CreateFileW`: `name` is null or a NUL-terminated UTF-16 path, and `template` is a null or live handle value the
/// hook only inspects for null.
unsafe extern "system" fn api_create_file_w(
    name: *const u16,
    desired_access: u32,
    share_mode: u32,
    security: *const c_void,
    disposition: u32,
    flags: u32,
    template: *mut c_void,
) -> *mut c_void {
    // SAFETY: this is the CreateFileW x64 calling convention with the template handle carried as a raw pointer, the
    // shape `FileApi` names; `create_file_w` re-checks every argument before it touches core state.
    unsafe {
        create_file_w(
            name,
            desired_access,
            share_mode,
            security,
            disposition,
            flags,
            HANDLE(template),
        )
        .0
    }
}

/// # Safety
/// As `CloseHandle`: `handle` is a live handle, or one the caller owns and wants closed natively.
unsafe extern "system" fn api_close_handle(handle: *mut c_void) -> i32 {
    close_handle_w(HANDLE(handle))
}

/// Whether `dll` names `kernelbase` under the binder's ASCII case and optional-`.dll` convention.
fn is_kernelbase(dll: &str) -> bool {
    names_dll(dll, "kernelbase")
}

/// Whether `dll` names `stem` under the binder's ASCII case and optional-`.dll` convention.
fn names_dll(dll: &str, stem: &str) -> bool {
    let keep = dll.len().saturating_sub(".dll".len());
    let named = match dll.get(keep..) {
        Some(tail) if tail.eq_ignore_ascii_case(".dll") => match dll.get(..keep) {
            Some(named) => named,
            None => return false,
        },
        _ => dll,
    };
    named.eq_ignore_ascii_case(stem)
}

/// The platform root one console drive letter mounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Root {
    Title,
}

/// The console's mount table: `G:\` is the title package's own drive.
const CONSOLE_DRIVES: &[(u16, Root)] = &[(b'G' as u16, Root::Title)];

/// Why a title path cannot be made title-relative, with the Win32 error the hook reports for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PathRefusal {
    /// A drive other than the title's own directory or a console drive.
    Drive(u16),
    /// A UNC share.
    Unc,
    /// A `\\?\` or `\\.\` device path.
    Device,
    /// A path whose first component is `..`.
    RelativeUp,
    /// The remainder's own validated-path code, passed through unchanged.
    Invalid(u32),
}

impl PathRefusal {
    fn win32(&self) -> u32 {
        match self {
            Self::Invalid(code) => *code,
            Self::Drive(_) | Self::Unc | Self::Device | Self::RelativeUp => ERROR_PATH_NOT_FOUND.0,
        }
    }
}

/// The number of title paths the translator has refused.
///
/// The count and the event are the whole record: a refusal carries only its class, and no path, file name or title
/// string enters either.
static REFUSALS: AtomicU64 = AtomicU64::new(0);

fn record_refusal(refusal: PathRefusal) {
    REFUSALS.fetch_add(1, Ordering::Relaxed);
    match refusal {
        PathRefusal::Drive(letter) => tracing::debug!(
            class = "drive",
            drive = %char::from_u32(u32::from(letter)).unwrap_or('?'),
            "title path refused"
        ),
        PathRefusal::Unc => tracing::debug!(class = "unc", "title path refused"),
        PathRefusal::Device => tracing::debug!(class = "device", "title path refused"),
        PathRefusal::RelativeUp => tracing::debug!(class = "relative-up", "title path refused"),
        PathRefusal::Invalid(code) => {
            tracing::debug!(class = "invalid", code, "title path refused")
        }
    }
}

/// The refusal count, for tests of the counted-event contract.
#[cfg(test)]
pub(crate) fn refusal_events() -> u64 {
    REFUSALS.load(Ordering::Relaxed)
}

/// The number of write calls a read-only boot has refused.
///
/// The count and the event are the whole record: an entry carries only its class and operation, never a path, file
/// name or title string.
static WRITE_REFUSALS: AtomicU64 = AtomicU64::new(0);

fn record_write_refusal(operation: &'static str) {
    WRITE_REFUSALS.fetch_add(1, Ordering::Relaxed);
    tracing::debug!(class = "read-only-write", operation, "title write refused");
}

/// The write-refusal count, for tests of the counted-event contract.
#[cfg(test)]
pub(crate) fn write_refusal_events() -> u64 {
    WRITE_REFUSALS.load(Ordering::Relaxed)
}

/// The number of overlapped opens, reads and writes the hooks have refused.
///
/// The count and the event are the whole record: an entry carries only its class token (`open`, `read` or `write`),
/// never a path, file name or title string.
static OVERLAPPED_REFUSALS: AtomicU64 = AtomicU64::new(0);

fn record_overlapped_refusal(class: &'static str) {
    OVERLAPPED_REFUSALS.fetch_add(1, Ordering::Relaxed);
    tracing::debug!(class, "overlapped I/O refused");
}

/// The overlapped-refusal count, for tests of the counted-event contract.
#[cfg(test)]
pub(crate) fn overlapped_refusal_events() -> u64 {
    OVERLAPPED_REFUSALS.load(Ordering::Relaxed)
}

/// Whether this process has published its one hook table, for tests of the publication gate.
#[cfg(test)]
pub(crate) fn installed() -> bool {
    INSTALLED.get().is_some()
}

/// Maps one title path to the title-relative overlay path it names.
///
/// A path under the title's own absolute directory, under the overlay's verified spelling of it, or under a
/// [`CONSOLE_DRIVES`] mount is stripped to its remainder; an already relative path is passed through. Every other
/// root is refused with [`ERROR_PATH_NOT_FOUND`](PathRefusal::win32), except a remainder the core's path validator
/// rejects, whose own code is passed through. A refusal is counted and emits one event, and no path text enters
/// either.
pub(crate) fn translate(raw: &[u16], title_dir: &Path) -> Result<OverlayPath, PathRefusal> {
    translate_roots(raw, title_dir, None)
}

/// Maps one title path against the title's own spelling of its directory and, for an overlay boot, the verified
/// final long spelling of the same directory.
///
/// The two spellings name one directory; a title builds its absolute paths from the operator's descriptor, which a
/// junction, an 8.3 alias or a non-normalised spelling can leave different from the verified path. Both are tried,
/// in that order, so the remainder is the same whichever spelling the title used.
fn translate_roots(
    raw: &[u16],
    title_dir: &Path,
    verified: Option<&Path>,
) -> Result<OverlayPath, PathRefusal> {
    let result = translate_inner(raw, title_dir, verified);
    if let Err(refusal) = &result {
        record_refusal(*refusal);
    }
    result
}

fn translate_inner(
    raw: &[u16],
    title_dir: &Path,
    verified: Option<&Path>,
) -> Result<OverlayPath, PathRefusal> {
    let stripped =
        strip_title_dir(raw, title_dir).or_else(|| verified.and_then(|v| strip_title_dir(raw, v)));
    if let Some(remainder) = stripped {
        return if remainder.is_empty() {
            Ok(OverlayPath::root())
        } else {
            finish_path(&remainder)
        };
    }
    if is_device_path(raw) {
        return Err(PathRefusal::Device);
    }
    if starts_with_unc(raw) {
        return Err(PathRefusal::Unc);
    }
    if let Some(letter) = absolute_drive(raw) {
        let upper = ascii_upper(letter);
        let console = CONSOLE_DRIVES
            .iter()
            .any(|(drive, root)| *root == Root::Title && *drive == upper);
        if console {
            return if raw.len() == 3 {
                Ok(OverlayPath::root())
            } else {
                finish_path(&raw[3..])
            };
        }
        return Err(PathRefusal::Drive(upper));
    }
    if let Some(letter) = drive_letter(raw) {
        return Err(PathRefusal::Drive(ascii_upper(letter)));
    }
    finish_path(raw)
}

/// Turns the remainder after a root strip into the core's validated path, mapping its refusal to `Invalid`.
fn finish_path(units: &[u16]) -> Result<OverlayPath, PathRefusal> {
    if starts_with_parent(units) {
        return Err(PathRefusal::RelativeUp);
    }
    let owned = OsString::from_wide(units);
    OverlayPath::parse(Path::new(&owned)).map_err(|error| PathRefusal::Invalid(win32_code(&error)))
}

/// Strips the title directory's own prefix, returning the remainder, or `None` when `raw` is outside it.
///
/// The comparison is component-wise and case-insensitive (the Windows ordinal comparison), so mixed case and either
/// separator match. The directory itself, with or without one trailing separator, leaves an empty remainder.
fn strip_title_dir(raw: &[u16], title_dir: &Path) -> Option<Vec<u16>> {
    let title: Vec<u16> = title_dir.as_os_str().encode_wide().collect();
    let title_parts = components(&title);
    let mut title_len = title_parts.len();
    while title_len > 0 && title_parts[title_len - 1].is_empty() {
        title_len -= 1;
    }
    if title_len == 0 {
        return None;
    }
    let raw_parts = components(raw);
    if raw_parts.len() < title_len {
        return None;
    }
    for (raw_part, title_part) in raw_parts.iter().zip(&title_parts[..title_len]) {
        if !ordinal_eq(raw_part, title_part) {
            return None;
        }
    }
    let remainder = &raw_parts[title_len..];
    if remainder.is_empty() || (remainder.len() == 1 && remainder[0].is_empty()) {
        return Some(Vec::new());
    }
    let mut units = Vec::new();
    for (index, part) in remainder.iter().enumerate() {
        if index > 0 {
            units.push(b'\\' as u16);
        }
        units.extend_from_slice(part);
    }
    Some(units)
}

/// Splits a wide path on both Win32 separators without collapsing repeated ones.
fn components(units: &[u16]) -> Vec<&[u16]> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (index, unit) in units.iter().enumerate() {
        if is_separator(*unit) {
            parts.push(&units[start..index]);
            start = index + 1;
        }
    }
    parts.push(&units[start..]);
    parts
}

fn is_separator(unit: u16) -> bool {
    unit == b'\\' as u16 || unit == b'/' as u16
}

/// Windows' case-insensitive ordinal comparison over two same-length spans.
fn ordinal_eq(left: &[u16], right: &[u16]) -> bool {
    if left.is_empty() || right.is_empty() {
        return left.is_empty() && right.is_empty();
    }
    // SAFETY: both slices are live UTF-16 spans and the call reads only their stated lengths.
    unsafe { CompareStringOrdinal(left, right, true) == CSTR_EQUAL }
}

fn is_device_path(units: &[u16]) -> bool {
    units.len() >= 4
        && is_separator(units[0])
        && is_separator(units[1])
        && (units[2] == b'?' as u16 || units[2] == b'.' as u16)
        && is_separator(units[3])
}

fn starts_with_unc(units: &[u16]) -> bool {
    units.len() >= 2 && is_separator(units[0]) && is_separator(units[1])
}

fn starts_with_parent(units: &[u16]) -> bool {
    units.len() >= 2
        && units[0] == b'.' as u16
        && units[1] == b'.' as u16
        && (units.len() == 2 || is_separator(units[2]))
}

/// The ASCII drive letter of an `X:` prefix, in either case.
fn drive_letter(units: &[u16]) -> Option<u16> {
    if units.len() < 2 || units[1] != b':' as u16 {
        return None;
    }
    let letter = units[0];
    let alpha = (b'a' as u16..=b'z' as u16).contains(&letter)
        || (b'A' as u16..=b'Z' as u16).contains(&letter);
    alpha.then_some(letter)
}

/// The drive letter of an absolute `X:\` or `X:/` path.
fn absolute_drive(units: &[u16]) -> Option<u16> {
    let letter = drive_letter(units)?;
    (units.len() >= 3 && is_separator(units[2])).then_some(letter)
}

fn ascii_upper(unit: u16) -> u16 {
    if (b'a' as u16..=b'z' as u16).contains(&unit) {
        unit - (b'a' as u16 - b'A' as u16)
    } else {
        unit
    }
}

/// Scans a NUL-terminated UTF-16 title path, bounded by the core's path limit plus its terminator, and returns the
/// units before the terminator: the translator never sees the NUL.
///
/// # Safety
/// `name` is non-null and points to a readable, NUL-terminated UTF-16 string that stays live for the returned borrow.
unsafe fn scan_path<'a>(name: *const u16) -> Result<&'a [u16], u32> {
    let mut length = 0usize;
    loop {
        if length > OverlayPath::MAX_PATH_UNITS {
            return Err(ERROR_FILENAME_EXCED_RANGE.0);
        }
        // SAFETY: the bounded scan reads at most the core limit plus its terminator from the caller's string.
        if unsafe { *name.add(length) } == 0 {
            break;
        }
        length += 1;
    }
    // SAFETY: the scan proved that `length` readable UTF-16 units precede the terminator; the caller keeps the string
    // live for the whole call and the borrow is consumed before it ends.
    Ok(unsafe { std::slice::from_raw_parts(name, length) })
}

/// Scans a NUL-terminated ANSI title path, bounded by the core's path limit in bytes, and returns the bytes before
/// the terminator.
///
/// # Safety
/// `name` is non-null and points to a readable, NUL-terminated byte string that stays live for the returned borrow.
unsafe fn scan_ansi<'a>(name: *const u8) -> Result<&'a [u8], u32> {
    let mut length = 0usize;
    loop {
        if length > OverlayPath::MAX_PATH_UNITS {
            return Err(ERROR_FILENAME_EXCED_RANGE.0);
        }
        // SAFETY: the bounded scan reads at most the core limit plus its terminator from the caller's string.
        if unsafe { *name.add(length) } == 0 {
            break;
        }
        length += 1;
    }
    // SAFETY: the scan proved that `length` readable bytes precede the terminator; the caller keeps the string live
    // for the whole call and the borrow is consumed before it ends.
    Ok(unsafe { std::slice::from_raw_parts(name, length) })
}

/// Converts one ANSI title path to a NUL-terminated UTF-16 buffer through `CP_ACP`, the way K's `GetModuleFileNameA`
/// does.
///
/// # Safety
/// `name` is non-null and points to a readable, NUL-terminated ANSI string.
unsafe fn ansi_to_wide(name: *const u8) -> Result<Vec<u16>, u32> {
    // SAFETY: the caller guarantees a NUL-terminated ANSI string; a null output with a zero length is the size query.
    let required =
        unsafe { kernel32::MultiByteToWideChar(CP_ACP, 0, name, -1, ptr::null_mut(), 0) };
    if required <= 0 {
        return Err(ERROR_INVALID_PARAMETER.0);
    }
    let mut wide = vec![0u16; required as usize];
    // SAFETY: `wide` is writable for its whole length, which the call is told.
    let written = unsafe {
        kernel32::MultiByteToWideChar(CP_ACP, 0, name, -1, wide.as_mut_ptr(), wide.len() as i32)
    };
    if written <= 0 {
        return Err(ERROR_INVALID_PARAMETER.0);
    }
    wide.truncate(written as usize);
    if wide.last() != Some(&0) {
        return Err(ERROR_INVALID_PARAMETER.0);
    }
    Ok(wide)
}

/// `path` as a NUL-terminated UTF-16 buffer for a native call.
fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// One raw `FILETIME` value as the Win32 record spells it.
fn filetime(value: u64) -> FILETIME {
    FILETIME {
        dwLowDateTime: value as u32,
        dwHighDateTime: (value >> 32) as u32,
    }
}

/// The find handle one serial names.
///
/// The shift moves the counter out of the low bits and [`FIND_HANDLE_TAG`] fills them, so the value is never 4-byte
/// aligned and never [`INVALID_HANDLE_VALUE`]. The counter's low 62 bits are the key; a wrap needs 2^62 calls.
fn find_handle(serial: u64) -> HANDLE {
    let value = ((serial as usize) << 2) | FIND_HANDLE_TAG;
    HANDLE(value as *mut c_void)
}

/// The registry key one find handle names.
fn find_key(handle: HANDLE) -> usize {
    handle.0 as usize
}

/// Splits a `FindFirstFileW` name at its last separator into the directory to enumerate and the pattern to apply.
///
/// An empty prefix is the title root and a bare drive prefix is that drive's root, so the translator sees an
/// absolute path. The prefix goes through the boot's translator, so it accepts the same roots as every other path
/// call. The pattern is returned untouched: it is a wildcard expression, never a title path, so a wildcard in it is
/// expected and a wildcard in the prefix is left for [`translate_roots`] to refuse.
fn find_split<'a>(raw: &'a [u16], hooks: &FileHooks) -> Result<(OverlayPath, &'a [u16]), u32> {
    let (prefix, pattern) = match raw.iter().rposition(|unit| is_separator(*unit)) {
        Some(index) => (&raw[..index], &raw[index + 1..]),
        None => (&raw[..0], raw),
    };
    if pattern.is_empty() {
        return Err(ERROR_INVALID_PARAMETER.0);
    }
    if prefix.is_empty() {
        return Ok((OverlayPath::root(), pattern));
    }
    let directory = if prefix.len() == 2 && drive_letter(prefix).is_some() {
        let mut absolute = Vec::with_capacity(3);
        absolute.extend_from_slice(prefix);
        absolute.push(b'\\' as u16);
        hooks
            .translate(&absolute)
            .map_err(|refusal| refusal.win32())?
    } else {
        hooks.translate(prefix).map_err(|refusal| refusal.win32())?
    };
    Ok((directory, pattern))
}

/// One captured record as the caller's `WIN32_FIND_DATAW`.
///
/// The name is copied without its terminator, because the record default zeroes every remaining unit including
/// `cAlternateFileName`, `dwReserved0` and `dwReserved1`.
fn find_data(record: &FindRecord) -> WIN32_FIND_DATAW {
    let mut data = WIN32_FIND_DATAW {
        dwFileAttributes: record.attributes,
        ftCreationTime: filetime(record.creation),
        ftLastAccessTime: filetime(record.access),
        ftLastWriteTime: filetime(record.write),
        nFileSizeHigh: (record.size >> 32) as u32,
        nFileSizeLow: record.size as u32,
        ..Default::default()
    };
    data.cFileName[..record.name.len()].copy_from_slice(&record.name);
    data
}

/// Captures one record, refusing a name that cannot fit the Win32 record rather than truncating it.
fn find_record(name: &[u16], info: &FileInfo) -> Result<FindRecord, u32> {
    if name.len() > MAX_FIND_NAME {
        return Err(ERROR_FILENAME_EXCED_RANGE.0);
    }
    Ok(FindRecord {
        name: name.to_vec(),
        attributes: info.attributes,
        size: info.size,
        creation: info.creation,
        access: info.access,
        write: info.write,
    })
}

/// The merged listing of one overlay directory, filtered by pattern and captured as records.
///
/// A visible file where the directory must be is `ERROR_DIRECTORY` (267), the documented `FindFirstFileW` answer;
/// every other core failure keeps its mapped code. Directory children report size zero, as the Win32 record does.
fn overlay_find_records(
    overlay: &Overlay,
    directory: &OverlayPath,
    pattern: &[u16],
) -> Result<Vec<FindRecord>, u32> {
    let children = match overlay.list_dir(directory) {
        Ok(children) => children,
        Err(error) => {
            let code = match &error {
                OverlayError::NotADirectory { .. } => ERROR_DIRECTORY.0,
                _ => win32_code(&error),
            };
            drop(error);
            return Err(code);
        }
    };
    let mut records = Vec::new();
    for child in children {
        let name: Vec<u16> = child.name.encode_utf16().collect();
        if !wildcard_match(pattern, &name) {
            continue;
        }
        let relative = directory.as_relative_path().join(&child.name);
        let path = match OverlayPath::parse(&relative) {
            Ok(path) => path,
            Err(error) => return Err(win32_code(&error)),
        };
        let info = match overlay.attributes(&path) {
            Ok(info) => info,
            Err(error) => return Err(win32_code(&error)),
        };
        let info = FileInfo {
            size: if child.kind == EntryKind::Directory {
                0
            } else {
                info.size
            },
            ..info
        };
        records.push(find_record(&name, &info)?);
    }
    Ok(records)
}

/// The native listing of one directory under a read-only title root, filtered by pattern and captured as records.
///
/// The directory's own kind is checked before enumeration so a visible file answers `ERROR_DIRECTORY` (267) rather
/// than an incidental native code, and a missing directory keeps `ERROR_FILE_NOT_FOUND`. Names are sorted with the
/// same case-insensitive ordinal order the overlay's listing uses.
fn read_only_find_records(
    root: &Path,
    directory: &OverlayPath,
    pattern: &[u16],
) -> Result<Vec<FindRecord>, u32> {
    let native = root.join(directory.as_relative_path());
    match fs::metadata(&native) {
        Ok(metadata) if !metadata.is_dir() => return Err(ERROR_DIRECTORY.0),
        Ok(_) => {}
        Err(error) => return Err(read_only_error(&error)),
    }
    let entries = match fs::read_dir(&native) {
        Ok(entries) => entries,
        Err(error) => return Err(read_only_error(&error)),
    };
    let mut records = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => return Err(read_only_error(&error)),
        };
        let name: Vec<u16> = entry.file_name().encode_wide().collect();
        if !wildcard_match(pattern, &name) {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) => return Err(read_only_error(&error)),
        };
        let info = FileInfo {
            attributes: metadata.file_attributes(),
            size: if metadata.is_dir() {
                0
            } else {
                metadata.file_size()
            },
            creation: metadata.creation_time(),
            access: metadata.last_access_time(),
            write: metadata.last_write_time(),
        };
        records.push(find_record(&name, &info)?);
    }
    records.sort_by(|left, right| compare_names(&left.name, &right.name));
    Ok(records)
}

/// Maps one native directory-enumeration failure to the `FindFirstFileW` contract.
fn read_only_error(error: &std::io::Error) -> u32 {
    if error.kind() == ErrorKind::NotFound {
        return ERROR_FILE_NOT_FOUND.0;
    }
    match error.raw_os_error() {
        Some(code) => match u32::try_from(code) {
            Ok(code) => code,
            Err(_) => ERROR_GEN_FAILURE.0,
        },
        None => ERROR_GEN_FAILURE.0,
    }
}

/// Orders two names the way Windows' case-insensitive ordinal comparison does, with raw units breaking aliases.
fn compare_names(left: &[u16], right: &[u16]) -> CmpOrdering {
    // SAFETY: both slices are live UTF-16 spans and the call reads only their stated lengths.
    match unsafe { CompareStringOrdinal(left, right, true) } {
        CSTR_LESS_THAN => CmpOrdering::Less,
        CSTR_GREATER_THAN => CmpOrdering::Greater,
        // A case alias or a failed comparison falls back to the raw units, which keeps the order total.
        _ => left.cmp(right),
    }
}

/// Whether `name` matches one Win32 wildcard component.
///
/// Matching is case-insensitive and supports `*` and `?`. `*.*` and `*` both match every name, including names
/// without a dot, which keeps the Win32 legacy rule. `*` matches any run of units, `?` exactly one, and every other
/// unit matches itself; a dot is an ordinary literal.
pub(crate) fn wildcard_match(pattern: &[u16], name: &[u16]) -> bool {
    if pattern == [b'*' as u16] || pattern == [b'*' as u16, b'.' as u16, b'*' as u16] {
        return true;
    }
    let mut pattern_at = 0usize;
    let mut name_at = 0usize;
    let mut star = None;
    let mut star_name = 0usize;
    while name_at < name.len() {
        if pattern_at < pattern.len() && pattern[pattern_at] == b'*' as u16 {
            star = Some(pattern_at);
            pattern_at += 1;
            star_name = name_at;
        } else if pattern_at < pattern.len()
            && (pattern[pattern_at] == b'?' as u16
                || unit_matches(pattern[pattern_at], name[name_at]))
        {
            pattern_at += 1;
            name_at += 1;
        } else if let Some(star_at) = star {
            pattern_at = star_at + 1;
            star_name += 1;
            name_at = star_name;
        } else {
            return false;
        }
    }
    while pattern_at < pattern.len() && pattern[pattern_at] == b'*' as u16 {
        pattern_at += 1;
    }
    pattern_at == pattern.len()
}

/// Whether two units are the same character under Windows' case-insensitive ordinal comparison.
fn unit_matches(pattern: u16, name: u16) -> bool {
    if pattern == name {
        return true;
    }
    if pattern < 0x80 && name < 0x80 {
        return ascii_upper(pattern) == ascii_upper(name);
    }
    if is_surrogate(pattern) || is_surrogate(name) {
        // Windows' ordinal upcase table folds only BMP code units, so a surrogate is compared exactly.
        return false;
    }
    // SAFETY: both one-unit slices are live and the call reads only that one unit.
    unsafe { CompareStringOrdinal(&[pattern], &[name], true) == CSTR_EQUAL }
}

fn is_surrogate(unit: u16) -> bool {
    (0xD800..=0xDFFF).contains(&unit)
}

/// Maps one typed core failure to the subset's Win32 error.
fn win32_code(error: &OverlayError) -> u32 {
    error.win32()
}

/// Sets the calling thread's last error; the last Win32 action before a hook returns a failure.
fn set_last_error(code: u32) {
    // SAFETY: SetLastError writes only the calling thread's error code.
    unsafe { SetLastError(WIN32_ERROR(code)) };
}

fn fail_handle(code: u32) -> HANDLE {
    set_last_error(code);
    INVALID_HANDLE_VALUE
}

fn fail_bool(code: u32) -> i32 {
    set_last_error(code);
    0
}

fn fail_attributes(code: u32) -> u32 {
    set_last_error(code);
    INVALID_FILE_ATTRIBUTES
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

unsafe extern "system" fn create_file_w(
    name: *const u16,
    desired_access: u32,
    share_mode: u32,
    security: *const c_void,
    disposition: u32,
    flags: u32,
    template: HANDLE,
) -> HANDLE {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the CreateFileW x64 ABI; the hook re-checks
        // every argument shape before touching core state.
        Some(hooks) => unsafe {
            hooks.create_file(
                name,
                desired_access,
                share_mode,
                security,
                disposition,
                flags,
                template,
            )
        },
        None => fail_handle(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn read_file_w(
    handle: HANDLE,
    buffer: *mut u8,
    length: u32,
    count: *mut u32,
    overlapped: *mut c_void,
) -> i32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the ReadFile x64 ABI; the hook validates the
        // argument shapes before touching core state.
        Some(hooks) => unsafe { hooks.read_file(handle, buffer, length, count, overlapped) },
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn write_file_w(
    handle: HANDLE,
    buffer: *const u8,
    length: u32,
    count: *mut u32,
    overlapped: *mut c_void,
) -> i32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the WriteFile x64 ABI; the hook validates the
        // argument shapes before touching core state.
        Some(hooks) => unsafe { hooks.write_file(handle, buffer, length, count, overlapped) },
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

extern "system" fn close_handle_w(handle: HANDLE) -> i32 {
    match INSTALLED.get() {
        Some(hooks) => hooks.close_handle(handle),
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn delete_file_w(name: *const u16) -> i32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the DeleteFileW x64 ABI; the hook validates the
        // path before touching core state.
        Some(hooks) => unsafe { hooks.delete_file(name) },
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn create_directory_w(name: *const u16, security: *const c_void) -> i32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the CreateDirectoryW x64 ABI; the hook validates
        // the path and never dereferences `security`.
        Some(hooks) => unsafe { hooks.create_directory(name, security) },
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn remove_directory_w(name: *const u16) -> i32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the RemoveDirectoryW x64 ABI; the hook validates
        // the path before touching core state.
        Some(hooks) => unsafe { hooks.remove_directory(name) },
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn get_file_attributes_w(name: *const u16) -> u32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the GetFileAttributesW x64 ABI; the hook
        // validates the path before touching core state.
        Some(hooks) => unsafe { hooks.get_file_attributes(name) },
        None => fail_attributes(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn get_file_attributes_a_w(name: *const u8) -> u32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the GetFileAttributesA x64 ABI; the hook
        // validates the ANSI path before converting it.
        Some(hooks) => unsafe { hooks.get_file_attributes_a(name) },
        None => fail_attributes(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn get_file_attributes_ex_w(
    name: *const u16,
    level: i32,
    info: *mut c_void,
) -> i32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the GetFileAttributesExW x64 ABI; the hook
        // validates the path, level and output before touching core state.
        Some(hooks) => unsafe { hooks.get_file_attributes_ex(name, level, info) },
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn set_file_attributes_w(name: *const u16, attributes: u32) -> i32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the SetFileAttributesW x64 ABI; the hook
        // validates the path before touching core state.
        Some(hooks) => unsafe { hooks.set_file_attributes(name, attributes) },
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn move_file_ex_w(existing: *const u16, new: *const u16, flags: u32) -> i32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the MoveFileExW x64 ABI; the hook validates both
        // paths before touching core state.
        Some(hooks) => unsafe { hooks.move_file_ex(existing, new, flags) },
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn get_disk_free_space_ex_w(
    name: *const u16,
    free_available: *mut u64,
    total: *mut u64,
    total_free: *mut u64,
) -> i32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the GetDiskFreeSpaceExW x64 ABI; the hook
        // validates the path and only writes the outputs the caller supplied.
        Some(hooks) => unsafe { hooks.disk_free_space(name, free_available, total, total_free) },
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn find_first_file_w(
    name: *const u16,
    data: *mut WIN32_FIND_DATAW,
) -> HANDLE {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the FindFirstFileW x64 ABI; the hook validates
        // the name and record pointer before touching core state.
        Some(hooks) => unsafe { hooks.find_first_file(name, data) },
        None => fail_handle(ERROR_NOT_SUPPORTED.0),
    }
}

unsafe extern "system" fn find_next_file_w(handle: HANDLE, data: *mut WIN32_FIND_DATAW) -> i32 {
    match INSTALLED.get() {
        // SAFETY: the title calls this through its import table with the FindNextFileW x64 ABI; the hook validates
        // the record pointer before touching core state.
        Some(hooks) => unsafe { hooks.find_next_file(handle, data) },
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

extern "system" fn find_close_w(handle: HANDLE) -> i32 {
    match INSTALLED.get() {
        Some(hooks) => hooks.find_close(handle),
        None => fail_bool(ERROR_NOT_SUPPORTED.0),
    }
}

extern "system" fn get_last_error_w() -> u32 {
    // SAFETY: GetLastError takes no pointer arguments and reads only the calling thread's error code.
    unsafe { GetLastError() }.0
}

/// The native synchronous file functions, declared with raw pointers so a read can fill an uninitialized caller
/// buffer; the workspace `windows` feature set does not include `Win32_System_IO`, which gates those wrappers.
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
    windows::core::link!("kernel32.dll" "system" fn ReadFile(
        hfile: HANDLE,
        lpbuffer: *mut u8,
        nnumberofbytestoread: u32,
        lpnumberofbytesread: *mut u32,
        lpoverlapped: *mut c_void,
    ) -> i32);
    windows::core::link!("kernel32.dll" "system" fn WriteFile(
        hfile: HANDLE,
        lpbuffer: *const u8,
        nnumberofbytestowrite: u32,
        lpnumberofbyteswritten: *mut u32,
        lpoverlapped: *mut c_void,
    ) -> i32);
    windows::core::link!("kernel32.dll" "system" fn MultiByteToWideChar(
        codepage: u32,
        dwflags: u32,
        lpmultibytestring: *const u8,
        cbmultibyte: i32,
        lpwidecharstring: *mut u16,
        cchwidechar: i32,
    ) -> i32);
}

#[cfg(test)]
pub(crate) mod test_seam {
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// A stalled operation releases itself after this bound, so a broken fixture cannot hang the test runner.
    const STALL_BOUND: Duration = Duration::from_secs(30);

    /// A deterministic rendezvous one admitted operation reaches and leaves when the test releases it.
    pub(crate) struct IoStall {
        reached: Mutex<Sender<()>>,
        release: Mutex<Receiver<()>>,
    }

    /// The test's ends of an [`IoStall`].
    pub(crate) struct IoStallControl {
        pub(crate) reached: Receiver<()>,
        pub(crate) release: Sender<()>,
    }

    impl IoStall {
        pub(crate) fn new() -> (Arc<Self>, IoStallControl) {
            let (reached_tx, reached_rx) = channel();
            let (release_tx, release_rx) = channel();
            (
                Arc::new(Self {
                    reached: Mutex::new(reached_tx),
                    release: Mutex::new(release_rx),
                }),
                IoStallControl {
                    reached: reached_rx,
                    release: release_tx,
                },
            )
        }

        pub(super) fn wait(&self) {
            let reached = self
                .reached
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = reached.send(());
            drop(reached);
            let released = self
                .release
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = released.recv_timeout(STALL_BOUND);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{CString, c_void};
    use std::fs::{self, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::windows::io::{AsRawHandle, IntoRawHandle};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::ptr;
    use std::sync::Arc;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;
    use std::time::{Duration, Instant};

    use emax_pe::ImportEntry;
    use windows::Win32::Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_DIR_NOT_EMPTY, ERROR_DIRECTORY, ERROR_FILE_EXISTS,
        ERROR_FILE_NOT_FOUND, ERROR_INVALID_NAME, ERROR_NO_MORE_FILES, ERROR_SHARING_VIOLATION,
        GetHandleInformation, GetLastError as native_get_last_error,
    };
    use windows::Win32::Globalization::GetACP;
    use windows::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY,
        FILE_BEGIN, FILE_FLAG_OVERLAPPED, GetFileSizeEx, INVALID_FILE_ATTRIBUTES,
        MOVEFILE_COPY_ALLOWED, MOVEFILE_DELAY_UNTIL_REBOOT, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH, OPEN_ALWAYS, SetFilePointerEx, TRUNCATE_EXISTING,
        WIN32_FILE_ATTRIBUTE_DATA, WIN32_FIND_DATAW,
    };

    use crate::bind::classify_default_import;
    use crate::events::BindRule;
    use crate::overlay::test_support::{TempTree, manifest};

    use super::test_seam::IoStall;
    use super::*;

    /// How long a stalled handler may wait for its test before it releases itself.
    const HOLD_BOUND: Duration = Duration::from_secs(10);
    /// How long a close is allowed to sit before the test declares it did not wait.
    const CLOSE_WAIT: Duration = Duration::from_millis(250);
    const CHILD_BOUND: Duration = Duration::from_secs(30);
    const CHILD_POLL: Duration = Duration::from_millis(10);
    const ABI_CHILD: &str = "file_hooks::tests::abi_child";
    const ABI_BASE_ENV: &str = "EMAX_TEST_FILE_HOOKS_BASE";
    const ABI_OVERLAY_ENV: &str = "EMAX_TEST_FILE_HOOKS_OVERLAY";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn path_units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn translate_text(text: &str, title_dir: &Path) -> Result<OverlayPath, PathRefusal> {
        translate(&path_units(text), title_dir)
    }

    fn null_handle() -> HANDLE {
        HANDLE(ptr::null_mut())
    }

    fn last_error() -> u32 {
        // SAFETY: GetLastError takes no pointer arguments and reads only the calling thread's error code.
        unsafe { native_get_last_error() }.0
    }

    /// The optional `CreateFileW` arguments a test can vary independently.
    #[derive(Clone, Copy)]
    struct CreateArgs {
        security: *const c_void,
        flags: u32,
        template: HANDLE,
    }

    impl CreateArgs {
        fn plain() -> Self {
            Self {
                security: ptr::null(),
                flags: 0,
                template: null_handle(),
            }
        }
    }

    fn create_full(
        hooks: &FileHooks,
        name: &[u16],
        access: u32,
        share: u32,
        disposition: u32,
        args: CreateArgs,
    ) -> HANDLE {
        // SAFETY: the fixture passes a NUL-terminated UTF-16 name and a null or live non-dereferenced pointer for
        // every optional argument, exactly the contract the hook documents.
        unsafe {
            hooks.create_file(
                name.as_ptr(),
                access,
                share,
                args.security,
                disposition,
                args.flags,
                args.template,
            )
        }
    }

    fn create(hooks: &FileHooks, name: &str, access: u32, share: u32, disposition: u32) -> HANDLE {
        let name = wide(name);
        create_full(
            hooks,
            &name,
            access,
            share,
            disposition,
            CreateArgs::plain(),
        )
    }

    fn opened(hooks: &FileHooks, name: &str, access: u32, share: u32, disposition: u32) -> HANDLE {
        let handle = create(hooks, name, access, share, disposition);
        assert!(
            !handle.is_invalid(),
            "{name:?} must open through the hook (error {})",
            last_error()
        );
        handle
    }

    fn read(hooks: &FileHooks, handle: HANDLE, buffer: &mut [u8]) -> (i32, u32) {
        let mut count = 0u32;
        // SAFETY: the buffer is live for the call and the count is a live writable u32.
        let ok = unsafe {
            hooks.read_file(
                handle,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut count,
                ptr::null_mut(),
            )
        };
        (ok, count)
    }

    fn write(hooks: &FileHooks, handle: HANDLE, bytes: &[u8]) -> (i32, u32) {
        let mut count = 0u32;
        // SAFETY: the byte slice is live for the call and the count is a live writable u32.
        let ok = unsafe {
            hooks.write_file(
                handle,
                bytes.as_ptr(),
                bytes.len() as u32,
                &mut count,
                ptr::null_mut(),
            )
        };
        (ok, count)
    }

    fn parse(input: &str) -> OverlayPath {
        match OverlayPath::parse(Path::new(input)) {
            Ok(path) => path,
            Err(error) => panic!("{input:?} should be a valid title path: {error}"),
        }
    }

    fn hooks_for(tree: &TempTree) -> FileHooks {
        let base = tree.dir("base");
        let overlay_dir = tree.dir("overlay");
        let overlay = match Overlay::open(&base, &overlay_dir) {
            Ok(overlay) => overlay,
            Err(error) => panic!("opening the fixture overlay failed: {error}"),
        };
        FileHooks::new(Mode::Overlay {
            overlay,
            root: base,
        })
    }

    /// Hook state over `base` whose raw title root is `root`, so a test can pin the two-root translation with a
    /// spelling the filesystem would normalise differently.
    fn hooks_with_root(tree: &TempTree, base: &Path, root: PathBuf) -> FileHooks {
        let overlay_dir = tree.dir("overlay");
        let overlay = match Overlay::open(base, &overlay_dir) {
            Ok(overlay) => overlay,
            Err(error) => panic!("opening the fixture overlay failed: {error}"),
        };
        FileHooks::new(Mode::Overlay { overlay, root })
    }

    fn read_only_hooks(root: &Path) -> FileHooks {
        FileHooks::new(Mode::ReadOnly {
            root: root.to_path_buf(),
        })
    }

    fn make_directory(hooks: &FileHooks, name: &str) -> i32 {
        let name = wide(name);
        // SAFETY: the name is a live NUL-terminated UTF-16 string and the security pointer is null.
        unsafe { hooks.create_directory(name.as_ptr(), ptr::null()) }
    }

    fn remove_directory(hooks: &FileHooks, name: &str) -> i32 {
        let name = wide(name);
        // SAFETY: the name is a live NUL-terminated UTF-16 string.
        unsafe { hooks.remove_directory(name.as_ptr()) }
    }

    fn attributes_w(hooks: &FileHooks, name: &str) -> u32 {
        let name = wide(name);
        // SAFETY: the name is a live NUL-terminated UTF-16 string.
        unsafe { hooks.get_file_attributes(name.as_ptr()) }
    }

    fn attributes_a(hooks: &FileHooks, name: &[u8]) -> u32 {
        // SAFETY: the name is a live NUL-terminated ANSI string.
        unsafe { hooks.get_file_attributes_a(name.as_ptr()) }
    }

    fn attributes_ex(
        hooks: &FileHooks,
        name: &str,
        level: i32,
    ) -> (i32, WIN32_FILE_ATTRIBUTE_DATA) {
        let name = wide(name);
        let mut info = WIN32_FILE_ATTRIBUTE_DATA::default();
        // SAFETY: the name is a live NUL-terminated UTF-16 string and `info` is a live writable output buffer.
        let ok = unsafe {
            hooks.get_file_attributes_ex(name.as_ptr(), level, ptr::addr_of_mut!(info).cast())
        };
        (ok, info)
    }

    fn set_attributes(hooks: &FileHooks, name: &str, attributes: u32) -> i32 {
        let name = wide(name);
        // SAFETY: the name is a live NUL-terminated UTF-16 string.
        unsafe { hooks.set_file_attributes(name.as_ptr(), attributes) }
    }

    fn move_file(hooks: &FileHooks, from: &str, to: &str, flags: u32) -> i32 {
        let from = wide(from);
        let to = wide(to);
        // SAFETY: both names are live NUL-terminated UTF-16 strings.
        unsafe { hooks.move_file_ex(from.as_ptr(), to.as_ptr(), flags) }
    }

    fn disk_free(hooks: &FileHooks, name: &str) -> (i32, u64, u64, u64) {
        let name = wide(name);
        let mut free = 0u64;
        let mut total = 0u64;
        let mut total_free = 0u64;
        // SAFETY: the name is a live NUL-terminated UTF-16 string and all three outputs are live writable u64s.
        let ok =
            unsafe { hooks.disk_free_space(name.as_ptr(), &mut free, &mut total, &mut total_free) };
        (ok, free, total, total_free)
    }

    fn find_first(hooks: &FileHooks, name: &str) -> (HANDLE, WIN32_FIND_DATAW) {
        let name = wide(name);
        let mut data = WIN32_FIND_DATAW::default();
        // SAFETY: `name` is a live NUL-terminated UTF-16 string and `data` is a live writable record.
        let handle = unsafe { hooks.find_first_file(name.as_ptr(), &mut data) };
        (handle, data)
    }

    fn find_next(hooks: &FileHooks, handle: HANDLE) -> (i32, WIN32_FIND_DATAW) {
        let mut data = WIN32_FIND_DATAW::default();
        // SAFETY: `handle` is the caller's find handle and `data` is a live writable record.
        let ok = unsafe { hooks.find_next_file(handle, &mut data) };
        (ok, data)
    }

    fn find_name(data: &WIN32_FIND_DATAW) -> String {
        let length = data
            .cFileName
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(data.cFileName.len());
        String::from_utf16_lossy(&data.cFileName[..length])
    }

    fn find_size(data: &WIN32_FIND_DATAW) -> u64 {
        (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow)
    }

    fn find_all(hooks: &FileHooks, name: &str) -> Vec<WIN32_FIND_DATAW> {
        let (handle, first) = find_first(hooks, name);
        assert!(
            !handle.is_invalid(),
            "{name:?} must find at least one entry (error {})",
            last_error()
        );
        let mut found = vec![first];
        loop {
            let (ok, data) = find_next(hooks, handle);
            if ok == 0 {
                assert_eq!(
                    last_error(),
                    ERROR_NO_MORE_FILES.0,
                    "an exhausted enumeration reports ERROR_NO_MORE_FILES"
                );
                break;
            }
            found.push(data);
        }
        assert_eq!(hooks.find_close(handle), 1, "the find handle closes");
        found
    }

    /// The ASCII plus code-page-1252 bytes of a title path, with a terminator; only `é` is non-ASCII.
    fn ansi_path(name: &str) -> Vec<u8> {
        let mut bytes: Vec<u8> = name
            .encode_utf16()
            .map(|unit| match u8::try_from(unit) {
                Ok(byte) => byte,
                Err(_) if unit == 0x00E9 => 0xE9,
                Err(_) => panic!("{name:?} is not representable in code page 1252"),
            })
            .collect();
        bytes.push(0);
        bytes
    }

    #[test]
    fn read_only_mode_reads_natively() {
        let tree = TempTree::new("file-hooks-read-only-read");
        tree.file("base/a.bin", b"native bytes");
        let base = tree.dir("base");
        let hooks = read_only_hooks(&base);
        let base_before = tree.manifest("base");

        let unmapped = create(
            &hooks,
            r"D:\a.bin",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        assert!(unmapped.is_invalid(), "an unmapped path cannot open");
        assert_eq!(last_error(), ERROR_PATH_NOT_FOUND.0);

        let handle = opened(
            &hooks,
            r"G:\a.bin",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        let mut buffer = [0u8; 16];
        assert_eq!(
            read(&hooks, handle, &mut buffer),
            (1, 12),
            "the native read handle serves the base bytes"
        );
        assert_eq!(&buffer[..12], b"native bytes");
        assert_eq!(
            write(&hooks, handle, b"X"),
            (0, 0),
            "a native read handle refuses every write"
        );
        assert_eq!(last_error(), ERROR_ACCESS_DENIED.0);
        assert_eq!(hooks.close_handle(handle), 1, "the native close succeeds");
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a native read changes nothing"
        );
    }

    #[test]
    fn read_only_mode_refuses_every_write() {
        let tree = TempTree::new("file-hooks-read-only-write");
        tree.file("base/a.bin", b"base bytes");
        let base = tree.dir("base");
        let hooks = read_only_hooks(&base);
        let base_before = tree.manifest("base");
        let refusals_before = write_refusal_events();
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = EventLog {
            events: Arc::clone(&events),
        };

        tracing::subscriber::with_default(subscriber, || {
            for (access, share, disposition) in [
                (GENERIC_WRITE.0, 0, OPEN_EXISTING.0),
                (GENERIC_READ.0 | GENERIC_WRITE.0, 0, CREATE_NEW.0),
                (GENERIC_READ.0 | GENERIC_WRITE.0, 0, CREATE_ALWAYS.0),
                (GENERIC_READ.0 | GENERIC_WRITE.0, 0, OPEN_ALWAYS.0),
                (GENERIC_READ.0 | GENERIC_WRITE.0, 0, TRUNCATE_EXISTING.0),
            ] {
                let handle = create(&hooks, r"G:\a.bin", access, share, disposition);
                assert!(
                    handle.is_invalid(),
                    "a write-class open is refused: access={access:#x} disposition={disposition}"
                );
                assert_eq!(last_error(), ERROR_ACCESS_DENIED.0);
            }
            let target = wide(r"G:\a.bin");
            // SAFETY: `target` is a live NUL-terminated UTF-16 name.
            assert_eq!(unsafe { hooks.delete_file(target.as_ptr()) }, 0);
            assert_eq!(last_error(), ERROR_ACCESS_DENIED.0);
        });

        let recorded = lock(&events);
        assert_eq!(
            recorded.len(),
            6,
            "one counted event per refused write: {recorded:?}"
        );
        for event in recorded.iter() {
            assert!(
                event.contains("class=read-only-write"),
                "the event names the refusal class: {event}"
            );
            for leaked in ["a.bin", "G:", "base", "base bytes"] {
                assert!(
                    !event.contains(leaked),
                    "the event must not carry path text: {event}"
                );
            }
        }
        assert_eq!(
            write_refusal_events(),
            refusals_before + 6,
            "every refused write also increments the counted stat"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "no refused write reaches the base tree"
        );
    }

    #[test]
    fn read_only_close_releases_the_registry_entry_for_the_next_open() {
        let tree = TempTree::new("file-hooks-read-only-close");
        tree.file("base/first.bin", b"first");
        tree.file("base/second.bin", b"second");
        let base = tree.dir("base");
        let hooks = read_only_hooks(&base);

        let first = opened(
            &hooks,
            r"G:\first.bin",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        assert_eq!(
            hooks.close_handle(first),
            1,
            "a hook-issued read-only handle closes through the registry"
        );
        assert!(
            lock(&hooks.registry).is_empty(),
            "the close removed the registry entry"
        );

        let second = opened(
            &hooks,
            r"G:\second.bin",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        let mut buffer = [0u8; 8];
        assert_eq!(
            read(&hooks, second, &mut buffer),
            (1, 6),
            "the next open reads the base bytes"
        );
        assert_eq!(&buffer[..6], b"second");
        assert_eq!(hooks.close_handle(second), 1);
    }

    mod ucrt {
        use std::ffi::c_void;

        windows::core::link!("ucrtbase.dll" "C" fn fwrite(
            buffer: *const c_void,
            size: usize,
            count: usize,
            stream: *mut c_void,
        ) -> usize);
        windows::core::link!("ucrtbase.dll" "C" fn fread(
            buffer: *mut c_void,
            size: usize,
            count: usize,
            stream: *mut c_void,
        ) -> usize);
        windows::core::link!("ucrtbase.dll" "C" fn fclose(stream: *mut c_void) -> i32);
        windows::core::link!("ucrtbase.dll" "C" fn _errno() -> *mut i32);
    }

    fn crt_open(name: &str, mode: &str) -> *mut c_void {
        let name = CString::new(name).expect("the test name has no NUL");
        let mode = CString::new(mode).expect("the test mode has no NUL");
        // SAFETY: both strings are NUL-terminated and outlive the call.
        unsafe { emax_hle::crt::fopen(name.as_ptr(), mode.as_ptr()) }
    }

    fn crt_close(stream: *mut c_void) -> i32 {
        // SAFETY: `stream` is one `crt_open` returned and is closed exactly once.
        unsafe { emax_hle::crt::fclose(stream) }
    }

    /// Installs the fixture tree's overlay hooks and publishes them as this process's file API.
    fn install_overlay(tree: &TempTree) {
        assert!(
            install(hooks_for(tree)),
            "this test process publishes the only hook table"
        );
        assert!(
            emax_hle::title::publish_file_api(api(true)),
            "this test process publishes the only file API"
        );
    }

    #[test]
    fn fopen_write_close_reopen() {
        // The spec's user-visible roundtrip: `fopen(w)` writes, `fclose`, and `fopen(r)` reads the bytes back. The
        // write lease is released inside `fopen` itself, not by `fclose`, so this test claims nothing about it;
        // `fopen_releases_the_overlay_lease_at_open` pins that guarantee.
        let tree = TempTree::new("file-hooks-crt-roundtrip");
        tree.file("base/seed.bin", b"seed");
        let base_before = tree.manifest("base");
        install_overlay(&tree);

        let payload = b"crt bytes";
        let stream = crt_open("x", "w");
        assert!(
            !stream.is_null(),
            "fopen(w) opens through the hooked CreateFileW"
        );
        // SAFETY: the payload is live for the call and the stream is the live FILE* the entry point returned.
        assert_eq!(
            unsafe { ucrt::fwrite(payload.as_ptr().cast(), 1, payload.len(), stream) },
            payload.len(),
            "fwrite reaches the overlay copy"
        );
        assert_eq!(crt_close(stream), 0);

        let stream = crt_open("x", "r");
        assert!(!stream.is_null(), "fopen(r) reopens the name");
        let mut buffer = [0u8; 16];
        // SAFETY: the buffer is live for the call and the stream is the live FILE*.
        let read = unsafe { ucrt::fread(buffer.as_mut_ptr().cast(), 1, buffer.len(), stream) };
        assert_eq!(
            &buffer[..read],
            payload,
            "the reopen reads the written bytes"
        );
        assert_eq!(crt_close(stream), 0);

        let stream = crt_open("x", "w");
        assert!(!stream.is_null(), "a later writer still opens the name");
        assert_eq!(crt_close(stream), 0);
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the CRT write never reaches the base tree"
        );
    }

    /// The overlay this fixture boot mounted, for a test that drives the core API directly.
    fn fixture_overlay(hooks: &FileHooks) -> &Overlay {
        match &hooks.mode {
            Mode::Overlay { overlay, .. } => overlay,
            Mode::ReadOnly { .. } => panic!("this fixture is an overlay boot"),
        }
    }

    #[test]
    fn fopen_releases_the_overlay_lease_at_open() {
        // The pin for the new guarantee: the hooked original closes as soon as UCRT owns the duplicate, so the write
        // lease is released inside `fopen`. A second open of the same path succeeds while the first stream is live,
        // the first stream can still be written, and no registry entry or hook-level lease remains.
        let tree = TempTree::new("file-hooks-crt-lease-at-open");
        tree.file("base/seed.bin", b"seed");
        let base_before = tree.manifest("base");
        install_overlay(&tree);
        let hooks = INSTALLED
            .get()
            .expect("this test installed the hook table before opening the stream");

        let first = crt_open("released.bin", "w");
        assert!(
            !first.is_null(),
            "the first writer opens the overlay copy: error {}",
            last_error()
        );
        assert!(
            lock(&hooks.registry).is_empty(),
            "fopen released its hooked handle before the stream was returned"
        );
        let second = crt_open("released.bin", "w");
        assert!(
            !second.is_null(),
            "a second open succeeds while the first stream is live: error {}",
            last_error()
        );
        let payload = b"still writable";
        // SAFETY: the payload is live for the call and the stream is the live FILE* the entry point returned.
        assert_eq!(
            unsafe { ucrt::fwrite(payload.as_ptr().cast(), 1, payload.len(), first) },
            payload.len(),
            "the first stream still writes after the lease was released"
        );
        let direct = match fixture_overlay(hooks).open_write(
            &parse("released.bin"),
            WriteDisposition::OpenExisting,
            WriteAccess::ReadWrite,
        ) {
            Ok(file) => file,
            Err(error) => {
                panic!("a hook-level open_write of the same path must succeed immediately: {error}")
            }
        };
        drop(direct);
        assert_eq!(crt_close(first), 0);
        assert_eq!(crt_close(second), 0);
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the released leases and closes leave the base tree unchanged"
        );
    }

    #[test]
    fn fopen_reports_eacces_when_a_hook_holds_the_write_lease() {
        // The UCRT mapping end to end: the hook refuses the open with `ERROR_SHARING_VIOLATION`, and `fopen` reports
        // `EACCES` for it.
        let tree = TempTree::new("file-hooks-crt-eacces");
        tree.file("base/seed.bin", b"seed");
        let base_before = tree.manifest("base");
        install_overlay(&tree);
        let hooks = INSTALLED
            .get()
            .expect("this test installed the hook table before the open");

        let held = match fixture_overlay(hooks).open_write(
            &parse("held.bin"),
            WriteDisposition::CreateNew,
            WriteAccess::ReadWrite,
        ) {
            Ok(file) => file,
            Err(error) => panic!("the fixture takes the write lease directly: {error}"),
        };
        let stream = crt_open("held.bin", "w");
        assert!(stream.is_null(), "fopen(w) refuses while the lease is held");
        // SAFETY: `_errno` returns the calling thread's live errno slot.
        assert_eq!(unsafe { *ucrt::_errno() }, 13, "EACCES");
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the refused stream leaves the base tree unchanged"
        );
        drop(held);
    }

    #[test]
    fn fopen_write_is_refused_read_only() {
        let tree = TempTree::new("file-hooks-crt-read-only");
        tree.file("base/seed.bin", b"seed");
        let base = tree.dir("base");
        let base_before = tree.manifest("base");
        assert!(
            install(FileHooks::new(Mode::ReadOnly { root: base.clone() })),
            "this test process publishes the only hook table"
        );
        assert!(
            emax_hle::title::publish_file_api(api(false)),
            "this test process publishes the only file API"
        );

        let stream = crt_open("x", "w");
        assert!(stream.is_null(), "a read-only boot refuses the create");
        // SAFETY: `_errno` returns the calling thread's live errno slot.
        assert_eq!(unsafe { *ucrt::_errno() }, 13, "EACCES");
        assert!(
            lock(
                &INSTALLED
                    .get()
                    .expect("this test installed the hook table")
                    .registry
            )
            .is_empty(),
            "a refused create publishes no registry entry"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused create leaves the base tree unchanged"
        );
    }

    #[test]
    fn fiopen_binary_preserves_crlf_and_creates_missing() {
        let tree = TempTree::new("file-hooks-crt-fiopen-binary");
        tree.file("base/text.bin", b"a\r\nb");
        let base_before = tree.manifest("base");
        install_overlay(&tree);

        let name = wide("text.bin");
        // SAFETY: the path and the mode bits are live values; the entry point owns the returned stream.
        let stream = unsafe { emax_hle::crt::fiopen_wide(name.as_ptr(), 0x01 | 0x20, 0) };
        assert!(!stream.is_null(), "in|binary opens the CRLF file");
        let mut buffer = [0u8; 8];
        // SAFETY: the buffer is live for the call and the stream is the live FILE*.
        let read = unsafe { ucrt::fread(buffer.as_mut_ptr().cast(), 1, buffer.len(), stream) };
        assert_eq!(
            (read, &buffer[..read]),
            (4, &b"a\r\nb"[..]),
            "binary mode keeps the carriage return"
        );
        assert_eq!(crt_close(stream), 0);

        let missing = wide("missing.bin");
        // SAFETY: the path and the mode bits are live values; the entry point owns the returned stream.
        let stream = unsafe { emax_hle::crt::fiopen_wide(missing.as_ptr(), 0x02 | 0x20, 0) };
        assert!(!stream.is_null(), "out|binary creates the missing file");
        assert_eq!(crt_close(stream), 0);
        assert!(
            tree.join("overlay/data/missing.bin").is_file(),
            "out|binary publishes the new file in the overlay"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the CRT binary opens never reach the base tree"
        );
    }

    #[test]
    fn wfopen_reads_a_wide_name_and_rejects_an_empty_mode() {
        let tree = TempTree::new("file-hooks-crt-wfopen");
        tree.file("base/wide.bin", b"wide bytes");
        let base_before = tree.manifest("base");
        install_overlay(&tree);

        let name = wide("wide.bin");
        let mode = wide("rb");
        // SAFETY: both strings are NUL-terminated and outlive the call; the entry point owns the stream.
        let stream = unsafe { emax_hle::crt::_wfopen(name.as_ptr(), mode.as_ptr()) };
        assert!(!stream.is_null(), "_wfopen opens a UTF-16 title path");
        let mut buffer = [0u8; 16];
        // SAFETY: the buffer is live for the call and the stream is the live FILE*.
        let read = unsafe { ucrt::fread(buffer.as_mut_ptr().cast(), 1, buffer.len(), stream) };
        assert_eq!(
            &buffer[..read],
            b"wide bytes",
            "the wide open reads the file's bytes"
        );
        assert_eq!(crt_close(stream), 0);

        let empty = wide("");
        // SAFETY: both strings are NUL-terminated and outlive the call; the entry point owns the stream.
        let stream = unsafe { emax_hle::crt::_wfopen(name.as_ptr(), empty.as_ptr()) };
        assert!(stream.is_null(), "an empty mode is refused");
        // SAFETY: `_errno` returns the calling thread's live errno slot.
        assert_eq!(unsafe { *ucrt::_errno() }, 22, "EINVAL");
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the wide opens never reach the base tree"
        );
    }

    #[test]
    fn fopen_stream_does_not_hold_the_overlay_lease() {
        // The hooked original is closed as soon as UCRT owns the duplicate, so the write lease is released at open:
        // a stream the CRT closes natively can never hold it, and a second stream opens while the first is live.
        let tree = TempTree::new("file-hooks-crt-lease");
        tree.file("base/seed.bin", b"seed");
        let base_before = tree.manifest("base");
        install_overlay(&tree);

        let first = crt_open("leased.bin", "w");
        assert!(!first.is_null(), "the first writer opens the overlay copy");
        let second = crt_open("leased.bin", "w");
        assert!(
            !second.is_null(),
            "the lease is released at open, so a second stream opens: error {}",
            last_error()
        );
        assert_eq!(crt_close(first), 0);
        assert_eq!(crt_close(second), 0);
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the leases and closes leave the base tree unchanged"
        );
    }

    #[test]
    fn fiopen_stream_closed_natively_releases_the_lease_and_the_registry() {
        let tree = TempTree::new("file-hooks-crt-native-close");
        tree.file("base/seed.bin", b"seed");
        let base_before = tree.manifest("base");
        install_overlay(&tree);

        let name = wide("native.bin");
        // SAFETY: the path and the mode bits are live values; the entry point owns the returned stream.
        let stream = unsafe { emax_hle::crt::fiopen_wide(name.as_ptr(), 0x02 | 0x20, 0) };
        assert!(
            !stream.is_null(),
            "out|binary creates the file through the hooks"
        );
        let payload = b"native";
        // SAFETY: the payload is live for the call and the stream is the FILE* the entry point returned.
        assert_eq!(
            unsafe { ucrt::fwrite(payload.as_ptr().cast(), 1, payload.len(), stream) },
            payload.len(),
            "fwrite reaches the overlay copy"
        );
        // `msvcp140` closes its streams inside the CRT DLL, where only the native `fclose` is visible; the stream
        // must survive that path without leaving a registry entry or a write lease behind.
        // SAFETY: `stream` is the live FILE* the entry point returned and is closed exactly once here.
        assert_eq!(unsafe { ucrt::fclose(stream) }, 0);

        let hooks = INSTALLED
            .get()
            .expect("this test installed the hook table before opening the stream");
        assert!(
            lock(&hooks.registry).is_empty(),
            "a natively closed stream leaves no registry entry"
        );

        let reopened = crt_open("native.bin", "w");
        assert!(
            !reopened.is_null(),
            "a later open of the same path succeeds without the lease: error {}",
            last_error()
        );
        assert_eq!(crt_close(reopened), 0);
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the native close and the reopen leave the base tree unchanged"
        );
    }

    #[test]
    fn wstat64_reports_the_merged_view() {
        // `sys/stat.h` type and permission bits, as UCRT's `convert_to_stat_mode` produces them.
        const S_IFDIR: u16 = 0x4000;
        const S_IFREG: u16 = 0x8000;
        const S_IREAD: u16 = 0x0100;
        const S_IWRITE: u16 = 0x0080;
        let propagate = |bits: u16| bits | (bits >> 3) | (bits >> 6);

        let tree = TempTree::new("file-hooks-crt-wstat64");
        tree.file("base/data/a.bin", b"base bytes");
        tree.file("base/folder/child.bin", b"child");
        tree.file("base/readonly.bin", b"read only");
        let base_before = tree.manifest("base");
        install_overlay(&tree);
        let hooks = INSTALLED
            .get()
            .expect("this test installed the hook table before the queries");

        let (ok, info) = attributes_ex(hooks, r"G:\data\a.bin", 0);
        assert_eq!(ok, 1, "GetFileAttributesExW answers for the visible file");
        let mut stat = emax_hle::crt::Stat64::default();
        let name = wide(r"G:\data\a.bin");
        // SAFETY: `name` is NUL-terminated and `stat` is a live writable output.
        assert_eq!(
            unsafe { emax_hle::crt::_wstat64(name.as_ptr(), &mut stat) },
            0,
            "_wstat64 answers for the same visible file"
        );
        let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
        assert_eq!(stat.st_size, i64::try_from(size).unwrap_or(i64::MAX));
        assert_eq!(
            stat.st_mode,
            S_IFREG | propagate(S_IREAD | S_IWRITE),
            "a writable regular file is read | write, propagated"
        );
        let ticks = (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
            | u64::from(info.ftLastWriteTime.dwLowDateTime);
        let seconds = i64::try_from(ticks / 10_000_000).unwrap_or(i64::MAX) - 11_644_473_600;
        assert_eq!(stat.st_mtime, seconds, "the write time is the attributes'");

        let directory = wide(r"G:\folder");
        let mut directory_stat = emax_hle::crt::Stat64::default();
        // SAFETY: `directory` is NUL-terminated and `directory_stat` is a live writable output.
        assert_eq!(
            unsafe { emax_hle::crt::_wstat64(directory.as_ptr(), &mut directory_stat) },
            0,
            "_wstat64 answers for a visible directory"
        );
        assert_eq!(
            directory_stat.st_mode & 0xF000,
            S_IFDIR,
            "a visible directory carries _S_IFDIR"
        );

        assert_eq!(
            set_attributes(hooks, r"G:\readonly.bin", FILE_ATTRIBUTE_READONLY.0),
            1,
            "SetFileAttributesW copies the base file up before it changes anything"
        );
        let readonly = wide(r"G:\readonly.bin");
        let mut readonly_stat = emax_hle::crt::Stat64::default();
        // SAFETY: `readonly` is NUL-terminated and `readonly_stat` is a live writable output.
        assert_eq!(
            unsafe { emax_hle::crt::_wstat64(readonly.as_ptr(), &mut readonly_stat) },
            0
        );
        assert_eq!(
            readonly_stat.st_mode,
            S_IFREG | propagate(S_IREAD),
            "FILE_ATTRIBUTE_READONLY clears _S_IWRITE in the merged view"
        );

        let gone = wide(r"G:\data\a.bin");
        // SAFETY: `gone` is a live NUL-terminated UTF-16 name.
        assert_eq!(unsafe { hooks.delete_file(gone.as_ptr()) }, 1);
        let mut gone_stat = emax_hle::crt::Stat64::default();
        // SAFETY: `name` is NUL-terminated and `gone_stat` is a live writable output.
        assert_eq!(
            unsafe { emax_hle::crt::_wstat64(name.as_ptr(), &mut gone_stat) },
            -1,
            "a whiteouted file has no stat"
        );
        // SAFETY: `_errno` returns the calling thread's live errno slot.
        assert_eq!(unsafe { *ucrt::_errno() }, 2, "ENOENT");
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the stat and attribute queries leave the base tree unchanged"
        );
    }

    #[test]
    fn remove_whiteouts_a_base_file_through_the_hooks() {
        let tree = TempTree::new("file-hooks-crt-remove");
        tree.file("base/data/gone.bin", b"gone");
        let base_before = tree.manifest("base");
        install_overlay(&tree);
        let hooks = INSTALLED
            .get()
            .expect("this test installed the hook table before the delete");

        let name = CString::new(r"G:\data\gone.bin").expect("the test name has no NUL");
        // SAFETY: `name` is NUL-terminated and outlives the call.
        assert_eq!(
            unsafe { emax_hle::crt::remove(name.as_ptr()) },
            0,
            "remove deletes through the loader's delete hook"
        );
        assert!(
            tree.join("overlay/whiteouts/data/gone.bin").is_file(),
            "the delete published the exact whiteout marker"
        );
        assert_eq!(
            attributes_w(hooks, r"G:\data\gone.bin"),
            INVALID_FILE_ATTRIBUTES,
            "the merged view no longer has the name"
        );
        assert_eq!(last_error(), ERROR_FILE_NOT_FOUND.0);
        assert_eq!(
            tree.read("base/data/gone.bin"),
            b"gone",
            "the base file still holds its bytes"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "remove never writes the base tree"
        );
    }

    /// The Critical's regression: an overlay boot carries the title's own spelling of its directory beside the
    /// overlay's verified one, and a path under either maps to the same remainder.
    #[test]
    fn translate_accepts_the_raw_title_root_and_the_verified_base() {
        let tree = TempTree::new("file-hooks-two-roots");
        tree.file("base/data/a.bin", b"a");
        let base = tree.dir("base");
        // A normalisation difference rather than a junction: `base\sub\..` names the same directory the filesystem
        // reports as `base`, and `sub` need not exist for the comparison.
        let raw_root = base.join("sub").join("..");
        let hooks = hooks_with_root(&tree, &base, raw_root.clone());
        let overlay = match &hooks.mode {
            Mode::Overlay { overlay, .. } => overlay,
            Mode::ReadOnly { .. } => panic!("the fixture is an overlay boot"),
        };

        let raw_input = format!(r"{}\data\a.bin", raw_root.display());
        let raw_units: Vec<u16> = raw_input.encode_utf16().collect();
        let mapped = match hooks.translate(&raw_units) {
            Ok(path) => path,
            Err(refusal) => panic!("a path under the title's own root must map: {refusal:?}"),
        };
        assert_eq!(
            mapped.as_relative_path(),
            Path::new(r"data\a.bin"),
            "the raw title root is stripped to the same remainder"
        );

        let verified_input = format!(r"{}\data\a.bin", overlay.base().display());
        let verified_units: Vec<u16> = verified_input.encode_utf16().collect();
        let mapped = match hooks.translate(&verified_units) {
            Ok(path) => path,
            Err(refusal) => panic!("a path under the verified base must map: {refusal:?}"),
        };
        assert_eq!(
            mapped.as_relative_path(),
            Path::new(r"data\a.bin"),
            "the verified spelling maps to the same remainder"
        );

        let outside: Vec<u16> = r"C:\Elsewhere\data\a.bin".encode_utf16().collect();
        assert_eq!(
            hooks.translate(&outside),
            Err(PathRefusal::Drive(b'C' as u16)),
            "a path under neither root is still refused with its drive class"
        );

        let console: Vec<u16> = r"G:\data\a.bin".encode_utf16().collect();
        assert_eq!(
            hooks
                .translate(&console)
                .map(|path| path.as_relative_path().to_path_buf()),
            Ok(PathBuf::from(r"data\a.bin")),
            "CONSOLE_DRIVES still applies"
        );
    }

    #[test]
    fn fopen_over_long_name_reports_enoent() {
        let tree = TempTree::new("file-hooks-crt-long-name");
        tree.file("base/seed.bin", b"seed");
        let base_before = tree.manifest("base");
        install_overlay(&tree);

        let name = "a".repeat(0x8000);
        let stream = crt_open(&name, "r");
        assert!(
            stream.is_null(),
            "the path conversion refuses the over-long name"
        );
        // SAFETY: `_errno` returns the calling thread's live errno slot.
        assert_eq!(
            unsafe { *ucrt::_errno() },
            2,
            "ENOENT for ERROR_FILENAME_EXCED_RANGE"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the refused open leaves the base tree unchanged"
        );
    }

    #[test]
    fn delete_file_succeeds_after_the_stream_closes() {
        let tree = TempTree::new("file-hooks-delete-after-close");
        tree.file("base/seed.bin", b"seed");
        let base_before = tree.manifest("base");
        install_overlay(&tree);

        let payload = b"closed stream";
        let stream = crt_open("closed.bin", "w");
        assert!(!stream.is_null(), "the fixture stream opens");
        // SAFETY: the payload is live for the call and the stream is the live FILE*.
        assert_eq!(
            unsafe { ucrt::fwrite(payload.as_ptr().cast(), 1, payload.len(), stream) },
            payload.len()
        );
        assert_eq!(crt_close(stream), 0);

        let name = wide("closed.bin");
        // SAFETY: `name` is a live NUL-terminated UTF-16 title path.
        assert_eq!(
            unsafe { delete_file_w(name.as_ptr()) },
            1,
            "the delete succeeds once the stream has closed"
        );
        assert!(
            !tree.join("overlay/data/closed.bin").exists(),
            "the closed stream's data file is gone"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the delete leaves the base tree unchanged"
        );
    }

    #[test]
    fn delete_file_refuses_a_live_stream() {
        // A live stream holds a native handle with no overlay lease, so the data file is protected by the live-handle
        // probe alone. Native UCRT `fopen` streams give 32 on delete; the overlay's streams share delete, so the probe
        // is what makes this call answer 32 too, keeping `fopen`→`remove` consistent with native UCRT for a different
        // underlying reason.
        let tree = TempTree::new("file-hooks-delete-live-stream");
        tree.file("base/seed.bin", b"seed");
        let base_before = tree.manifest("base");
        install_overlay(&tree);

        let payload = b"live stream bytes";
        let stream = crt_open("live.bin", "w");
        assert!(!stream.is_null(), "the fixture stream opens");
        // SAFETY: the payload is live for the call and the stream is the live FILE*.
        assert_eq!(
            unsafe { ucrt::fwrite(payload.as_ptr().cast(), 1, payload.len(), stream) },
            payload.len()
        );

        let name = wide("live.bin");
        // SAFETY: `name` is a live NUL-terminated UTF-16 title path.
        assert_eq!(
            unsafe { delete_file_w(name.as_ptr()) },
            0,
            "a delete against a live stream is refused"
        );
        assert_eq!(
            last_error(),
            ERROR_SHARING_VIOLATION.0,
            "the refusal reports the native sharing violation"
        );
        assert!(
            tree.join("overlay/data/live.bin").is_file(),
            "the live stream's data file is still present"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the refused delete leaves the base tree unchanged"
        );

        assert_eq!(crt_close(stream), 0);
        // SAFETY: `name` is a live NUL-terminated UTF-16 title path.
        assert_eq!(
            unsafe { delete_file_w(name.as_ptr()) },
            1,
            "the same delete succeeds once the stream closes"
        );
        assert!(!tree.join("overlay/data/live.bin").exists());
    }

    #[test]
    fn rename_refuses_a_live_stream() {
        let tree = TempTree::new("file-hooks-rename-live-stream");
        tree.file("base/seed.bin", b"seed");
        let base_before = tree.manifest("base");
        install_overlay(&tree);

        let payload = b"renamed under a stream";
        let held = crt_open("held.bin", "w");
        assert!(!held.is_null(), "the destination stream opens");
        // SAFETY: the payload is live for the call and the stream is the live FILE*.
        assert_eq!(
            unsafe { ucrt::fwrite(payload.as_ptr().cast(), 1, payload.len(), held) },
            payload.len()
        );

        let source = wide("seed.bin");
        let destination = wide("held.bin");
        // SAFETY: both names are live NUL-terminated UTF-16 title paths.
        assert_eq!(
            unsafe {
                move_file_ex_w(
                    source.as_ptr(),
                    destination.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING.0,
                )
            },
            0,
            "a rename onto a live stream is refused"
        );
        assert_eq!(
            last_error(),
            ERROR_SHARING_VIOLATION.0,
            "the refusal reports the native sharing violation"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the refused rename leaves the base tree unchanged"
        );
        assert!(
            tree.join("overlay/data/held.bin").is_file(),
            "the live stream's data file is still present"
        );

        assert_eq!(crt_close(held), 0);
        // SAFETY: both names are live NUL-terminated UTF-16 title paths.
        assert_eq!(
            unsafe {
                move_file_ex_w(
                    source.as_ptr(),
                    destination.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING.0,
                )
            },
            1,
            "the same rename succeeds once the stream closes"
        );
        assert_eq!(
            tree.read("overlay/data/held.bin"),
            b"seed",
            "the completed rename moves the source bytes onto the destination"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the completed rename leaves the base tree unchanged"
        );
    }

    #[test]
    fn path_hooks_roundtrip_under_overlay() {
        let tree = TempTree::new("file-hooks-path-roundtrip");
        tree.file("base/data/source.bin", b"source bytes");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");
        let attributes = FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0;

        assert_eq!(
            make_directory(&hooks, r"G:\created"),
            1,
            "CreateDirectoryW materializes an overlay directory"
        );
        assert!(
            tree.join("overlay/data/created").is_dir(),
            "the directory is published under the overlay data area"
        );
        assert!(
            !tree.join("base/created").exists(),
            "CreateDirectoryW never writes the base tree"
        );

        assert_eq!(
            set_attributes(&hooks, r"G:\data\source.bin", attributes),
            1,
            "SetFileAttributesW copies up the base file and sets its attributes"
        );
        let observed = attributes_w(&hooks, r"G:\data\source.bin");
        assert!(
            observed & attributes == attributes,
            "GetFileAttributesW reads the attributes back: {observed:#x}"
        );

        assert_eq!(
            move_file(&hooks, r"G:\data\source.bin", r"G:\data\renamed.bin", 0),
            1,
            "MoveFileExW renames the visible file"
        );
        assert_eq!(
            attributes_w(&hooks, r"G:\data\source.bin"),
            INVALID_FILE_ATTRIBUTES,
            "the source name is gone"
        );
        assert_eq!(last_error(), ERROR_FILE_NOT_FOUND.0);

        let (ok, info) = attributes_ex(&hooks, r"G:\data\renamed.bin", 0);
        assert_eq!(ok, 1, "GetFileAttributesExW answers for the moved file");
        assert_eq!(
            info.dwFileAttributes & attributes,
            attributes,
            "the extended attributes agree with the plain query"
        );
        assert_eq!(
            (info.nFileSizeHigh, info.nFileSizeLow),
            (0, 12),
            "the extended information carries the visible size"
        );
        assert!(
            info.ftLastWriteTime.dwLowDateTime != 0 || info.ftLastWriteTime.dwHighDateTime != 0,
            "the extended information carries a last-write FILETIME"
        );
        assert!(
            info.ftCreationTime.dwLowDateTime != 0 || info.ftCreationTime.dwHighDateTime != 0,
            "the extended information carries a creation FILETIME"
        );
        assert!(
            info.ftLastAccessTime.dwLowDateTime != 0 || info.ftLastAccessTime.dwHighDateTime != 0,
            "the extended information carries a last-access FILETIME"
        );

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the path hook workload never changes the base"
        );
    }

    #[test]
    fn create_directory_on_an_existing_name_reports_already_exists() {
        let tree = TempTree::new("file-hooks-create-dir-exists");
        tree.file("base/data/a.bin", b"a");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        assert_eq!(make_directory(&hooks, r"G:\data"), 0);
        assert_eq!(
            last_error(),
            ERROR_ALREADY_EXISTS.0,
            "an existing visible directory is ERROR_ALREADY_EXISTS, not CreateFileW's code"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused CreateDirectoryW changes nothing"
        );
    }

    #[test]
    fn remove_directory_maps_its_operation_specific_errors() {
        let tree = TempTree::new("file-hooks-remove-dir-errors");
        tree.file("base/data/a.bin", b"a");
        tree.file("base/full/child.bin", b"child");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        assert_eq!(remove_directory(&hooks, r"G:\data\a.bin"), 0);
        assert_eq!(
            last_error(),
            ERROR_DIRECTORY.0,
            "a regular file is ERROR_DIRECTORY for RemoveDirectoryW"
        );
        let directory = wide(r"G:\data");
        // SAFETY: `directory` is a live NUL-terminated UTF-16 name.
        assert_eq!(unsafe { hooks.delete_file(directory.as_ptr()) }, 0);
        assert_eq!(
            last_error(),
            ERROR_ACCESS_DENIED.0,
            "DeleteFileW on a directory is access denied, not the core's not-supported code"
        );
        assert_eq!(
            set_attributes(&hooks, r"G:\data", FILE_ATTRIBUTE_HIDDEN.0),
            0
        );
        assert_eq!(
            last_error(),
            ERROR_INVALID_PARAMETER.0,
            "SetFileAttributesW on a directory stays ERROR_INVALID_PARAMETER"
        );
        assert_eq!(remove_directory(&hooks, r"G:\"), 0);
        assert_eq!(
            last_error(),
            ERROR_ACCESS_DENIED.0,
            "the title root cannot be removed"
        );
        assert_eq!(remove_directory(&hooks, r"G:\full"), 0);
        assert_eq!(
            last_error(),
            ERROR_DIR_NOT_EMPTY.0,
            "a non-empty directory is ERROR_DIR_NOT_EMPTY"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the refused removals change nothing"
        );
    }

    #[test]
    fn move_file_ex_refuses_delay_until_reboot_and_accepts_the_reviewed_flags() {
        let tree = TempTree::new("file-hooks-move-flags");
        tree.file("base/data/source.bin", b"source");
        tree.file("base/data/copy.bin", b"copy");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        for flags in [
            MOVEFILE_DELAY_UNTIL_REBOOT.0,
            MOVEFILE_DELAY_UNTIL_REBOOT.0 | 0x10,
        ] {
            assert_eq!(
                move_file(&hooks, r"G:\data\source.bin", r"G:\data\target.bin", flags),
                0,
                "flags {flags:#x} are not supported"
            );
            assert_eq!(last_error(), ERROR_NOT_SUPPORTED.0);
        }
        assert!(
            !tree.join("overlay/data/data/target.bin").exists(),
            "a refused MoveFileExW publishes nothing"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused MoveFileExW changes nothing"
        );

        assert_eq!(
            move_file(
                &hooks,
                r"G:\data\copy.bin",
                r"G:\data\moved.bin",
                MOVEFILE_COPY_ALLOWED.0 | MOVEFILE_WRITE_THROUGH.0
            ),
            1,
            "MOVEFILE_COPY_ALLOWED and MOVEFILE_WRITE_THROUGH are accepted"
        );
        assert_eq!(
            tree.read("overlay/data/data/moved.bin"),
            b"copy",
            "the accepted move carries the visible bytes"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the accepted move never changes the base"
        );
    }

    #[test]
    fn move_file_ex_replace_flag_controls_an_existing_target() {
        let tree = TempTree::new("file-hooks-move-existing-target");
        tree.file("base/data/source.bin", b"source bytes");
        tree.file("base/data/target.bin", b"target bytes");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        assert_eq!(
            move_file(&hooks, r"G:\data\source.bin", r"G:\data\target.bin", 0),
            0,
            "an existing target is refused without MOVEFILE_REPLACE_EXISTING"
        );
        assert_eq!(last_error(), ERROR_ALREADY_EXISTS.0);
        assert_eq!(
            tree.read("base/data/source.bin"),
            b"source bytes",
            "the refused move leaves the source untouched"
        );
        assert_eq!(
            tree.read("base/data/target.bin"),
            b"target bytes",
            "the refused move leaves the target untouched"
        );
        assert!(
            !tree.join("overlay/data/data/target.bin").exists(),
            "the refused move publishes nothing"
        );

        assert_eq!(
            move_file(
                &hooks,
                r"G:\data\source.bin",
                r"G:\data\target.bin",
                MOVEFILE_REPLACE_EXISTING.0
            ),
            1,
            "MOVEFILE_REPLACE_EXISTING overwrites the visible target"
        );
        assert_eq!(
            tree.read("overlay/data/data/target.bin"),
            b"source bytes",
            "the replaced target carries the source bytes"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "neither move changes the base"
        );
    }

    #[test]
    fn get_file_attributes_ex_accepts_only_the_standard_level() {
        let tree = TempTree::new("file-hooks-attributes-ex-level");
        tree.file("base/a.bin", b"a");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let (ok, _) = attributes_ex(&hooks, r"G:\a.bin", 1);
        assert_eq!(ok, 0, "level 1 is not the standard information level");
        assert_eq!(last_error(), ERROR_INVALID_PARAMETER.0);

        let name = wide(r"G:\a.bin");
        // SAFETY: the name is a live NUL-terminated UTF-16 string; the null output is the invalid shape under test.
        let ok = unsafe { hooks.get_file_attributes_ex(name.as_ptr(), 0, ptr::null_mut()) };
        assert_eq!(ok, 0, "a null output buffer is refused");
        assert_eq!(last_error(), ERROR_INVALID_PARAMETER.0);
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused GetFileAttributesExW changes nothing"
        );
    }

    #[test]
    fn get_file_attributes_ex_reports_not_found_for_whiteout_and_missing() {
        let tree = TempTree::new("file-hooks-attributes-ex-not-found");
        tree.file("base/data/a.bin", b"a");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let name = wide(r"G:\data\a.bin");
        // SAFETY: `name` is a live NUL-terminated UTF-16 title path.
        assert_eq!(
            unsafe { hooks.delete_file(name.as_ptr()) },
            1,
            "DeleteFileW whiteouts the base file"
        );

        for path in [r"G:\data\a.bin", r"G:\data\never-existed.bin"] {
            let (ok, info) = attributes_ex(&hooks, path, 0);
            assert_eq!(ok, 0, "{path:?} must not answer");
            assert_eq!(
                last_error(),
                ERROR_FILE_NOT_FOUND.0,
                "{path:?} maps the overlay's not-found arm"
            );
            assert_eq!(
                info.dwFileAttributes, 0,
                "the failed query leaves the record untouched"
            );
        }

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the whiteout and the failed queries change nothing in the base"
        );
    }

    #[test]
    fn disk_free_space_reports_the_overlay_volume() {
        let tree = TempTree::new("file-hooks-disk-free");
        tree.file("base/a.bin", b"a");
        let hooks = hooks_for(&tree);

        let (ok, free, total, total_free) = disk_free(&hooks, r"G:\a.bin");
        assert_eq!(ok, 1, "GetDiskFreeSpaceExW answers for a mapped file");
        assert!(free > 0, "the volume has free bytes available: {free}");
        assert!(total >= free, "total {total} is at least free {free}");
        assert!(
            total_free > 0,
            "the volume has total free bytes: {total_free}"
        );

        let (ok, _, missing_total, _) = disk_free(&hooks, r"G:\missing.bin");
        assert_eq!(
            ok, 1,
            "the query names a volume, so a mapped path that does not exist still answers"
        );
        assert_eq!(
            missing_total, total,
            "a missing name reports the same volume as an existing one"
        );

        let (ok, free, total, total_free) = disk_free(&hooks, r"D:\x");
        assert_eq!(ok, 0, "an unmapped drive is refused");
        assert_eq!(last_error(), ERROR_PATH_NOT_FOUND.0);
        assert_eq!(
            (free, total, total_free),
            (0, 0, 0),
            "a refused query writes no output a caller could mistake for success"
        );

        let name = wide(r"G:\");
        let mut total_only = 0u64;
        // SAFETY: the name is live and the only non-null output is a live writable u64.
        let ok = unsafe {
            hooks.disk_free_space(
                name.as_ptr(),
                ptr::null_mut(),
                &mut total_only,
                ptr::null_mut(),
            )
        };
        assert_eq!(ok, 1, "null outputs are accepted");
        assert!(total_only > 0, "the requested total is written");
    }

    #[test]
    fn get_file_attributes_a_converts_through_the_ansi_code_page() {
        assert_eq!(
            // SAFETY: GetACP takes no arguments and returns the system ANSI code page.
            unsafe { GetACP() },
            1252,
            "this test pins code page 1252; the environment reports a different ANSI code page"
        );
        let tree = TempTree::new("file-hooks-attributes-a");
        tree.file("base/café.bin", b"cafe");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let ansi = ansi_path(r"G:\café.bin");
        let observed = attributes_a(&hooks, &ansi);
        assert_ne!(
            observed,
            INVALID_FILE_ATTRIBUTES,
            "the A hook converts through CP_ACP: error {}",
            last_error()
        );
        assert_eq!(
            observed,
            attributes_w(&hooks, r"G:\café.bin"),
            "the A and W hooks agree on the converted name"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "an attribute query changes nothing"
        );
    }

    #[test]
    fn get_file_attributes_a_reports_unmapped_and_over_long_names() {
        let tree = TempTree::new("file-hooks-attributes-a-failures");
        tree.file("base/a.bin", b"a");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        assert_eq!(
            attributes_a(&hooks, b"D:\\x\0"),
            INVALID_FILE_ATTRIBUTES,
            "an unmapped drive has no attributes"
        );
        assert_eq!(last_error(), ERROR_PATH_NOT_FOUND.0);

        let too_long = "a".repeat(OverlayPath::MAX_PATH_UNITS + 1);
        assert_eq!(
            attributes_a(&hooks, &ansi_path(&too_long)),
            INVALID_FILE_ATTRIBUTES,
            "an over-long ANSI name is refused"
        );
        assert_eq!(last_error(), ERROR_FILENAME_EXCED_RANGE.0);

        // The bounded scan must stop at the core limit plus its terminator, so a buffer of exactly that many
        // bytes with no terminator inside is refused without reading past it.
        let unterminated = vec![b'a'; OverlayPath::MAX_PATH_UNITS + 1];
        assert_eq!(
            attributes_a(&hooks, &unterminated),
            INVALID_FILE_ATTRIBUTES,
            "an unterminated ANSI name is refused"
        );
        assert_eq!(last_error(), ERROR_FILENAME_EXCED_RANGE.0);
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a refused attribute query changes nothing"
        );
    }

    #[test]
    fn read_only_path_hooks_refuse_writes_and_answer_queries() {
        let tree = TempTree::new("file-hooks-read-only-path");
        tree.file("base/data/a.bin", b"base bytes");
        tree.dir("base/folder");
        let base = tree.dir("base");
        let hooks = read_only_hooks(&base);
        let base_before = tree.manifest("base");
        let refusals_before = write_refusal_events();

        assert_eq!(make_directory(&hooks, r"G:\created"), 0);
        assert_eq!(last_error(), ERROR_ACCESS_DENIED.0);
        assert_eq!(remove_directory(&hooks, r"G:\folder"), 0);
        assert_eq!(last_error(), ERROR_ACCESS_DENIED.0);
        assert_eq!(
            set_attributes(&hooks, r"G:\data\a.bin", FILE_ATTRIBUTE_HIDDEN.0),
            0
        );
        assert_eq!(last_error(), ERROR_ACCESS_DENIED.0);
        assert_eq!(move_file(&hooks, r"G:\data\a.bin", r"G:\data\b.bin", 0), 0);
        assert_eq!(last_error(), ERROR_ACCESS_DENIED.0);

        let observed = attributes_w(&hooks, r"G:\data\a.bin");
        assert_ne!(
            observed, INVALID_FILE_ATTRIBUTES,
            "GetFileAttributesW answers natively"
        );
        assert_eq!(observed & FILE_ATTRIBUTE_HIDDEN.0, 0);
        assert_eq!(
            attributes_a(&hooks, b"G:\\data\\a.bin\0"),
            observed,
            "GetFileAttributesA shares the W path"
        );
        let (ok, info) = attributes_ex(&hooks, r"G:\data\a.bin", 0);
        assert_eq!(ok, 1, "GetFileAttributesExW answers natively");
        assert_eq!(
            (info.nFileSizeHigh, info.nFileSizeLow),
            (0, 10),
            "the extended information carries the base size"
        );
        let (ok, free, total, _) = disk_free(&hooks, r"G:\data\a.bin");
        assert_eq!(ok, 1, "GetDiskFreeSpaceExW answers natively");
        assert!(free > 0, "the title volume has free bytes: {free}");
        assert!(total >= free, "total {total} is at least free {free}");

        assert_eq!(
            write_refusal_events(),
            refusals_before + 4,
            "every refused write emits one counted event"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the read-only path hooks leave the base byte-identical"
        );
    }

    #[test]
    fn handle_calls_work_on_hook_handles() {
        let tree = TempTree::new("file-hooks-handle-calls");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");
        let handle = opened(
            &hooks,
            "handle.bin",
            GENERIC_READ.0 | GENERIC_WRITE.0,
            0,
            CREATE_NEW.0,
        );
        assert_eq!(write(&hooks, handle, b"ABC"), (1, 3));

        // SAFETY: `handle` is a live handle the hook issued, and no output pointer is requested.
        let seek = unsafe { SetFilePointerEx(handle, 0, None, FILE_BEGIN) };
        assert!(
            seek.is_ok(),
            "native SetFilePointerEx works on a hook handle: {seek:?}"
        );
        let mut size = -1i64;
        // SAFETY: `handle` is live and `size` is a live writable i64.
        let size_result = unsafe { GetFileSizeEx(handle, &mut size) };
        assert!(
            size_result.is_ok(),
            "native GetFileSizeEx works on a hook handle: {size_result:?}"
        );
        assert_eq!(size, 3, "the native size is the bytes the hook wrote");
        assert_eq!(hooks.close_handle(handle), 1);
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the handle calls changed nothing outside the overlay"
        );
    }

    #[test]
    fn overlapped_open_is_refused() {
        let tree = TempTree::new("file-hooks-overlapped");
        tree.file("base/a.bin", b"base");
        let overlay_hooks = hooks_for(&tree);
        let read_only = read_only_hooks(&tree.dir("base"));
        let before = tree.manifest("");
        let refusals_before = overlapped_refusal_events();
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = EventLog {
            events: Arc::clone(&events),
        };

        tracing::subscriber::with_default(subscriber, || {
            for (label, hooks) in [("overlay", &overlay_hooks), ("read-only", &read_only)] {
                let name = wide(r"G:\a.bin");
                let handle = create_full(
                    hooks,
                    &name,
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    0,
                    CREATE_NEW.0,
                    CreateArgs {
                        flags: FILE_FLAG_OVERLAPPED.0,
                        ..CreateArgs::plain()
                    },
                );
                assert!(
                    handle.is_invalid(),
                    "{label}: an overlapped open is refused before any write refusal"
                );
                assert_eq!(last_error(), ERROR_NOT_SUPPORTED.0, "{label}");
            }
        });

        assert_eq!(
            overlapped_refusal_events(),
            refusals_before + 2,
            "each refused overlapped open increments the counter once"
        );
        let recorded = lock(&events);
        assert_eq!(
            recorded.len(),
            2,
            "one event per refused open: {recorded:?}"
        );
        for event in recorded.iter() {
            assert!(
                event.contains("class=open;"),
                "the event carries only the class token: {event}"
            );
            for leaked in ["a.bin", "G:", "base", "overlay", "read-only"] {
                assert!(
                    !event.contains(leaked),
                    "the event must not carry path text: {event}"
                );
            }
        }
        drop(recorded);
        assert_eq!(
            tree.manifest(""),
            before,
            "a refused overlapped open changes neither tree"
        );
        assert!(
            !tree.join("overlay/data/a.bin").exists(),
            "a refused overlapped open publishes no copy-up"
        );
    }

    #[test]
    fn overlapped_read_and_write_are_counted_refusals() {
        let tree = TempTree::new("file-hooks-overlapped-io");
        tree.file("base/a.bin", b"base");
        let hooks = hooks_for(&tree);
        let handle = opened(
            &hooks,
            r"G:\a.bin",
            GENERIC_READ.0 | GENERIC_WRITE.0,
            0,
            OPEN_EXISTING.0,
        );
        let before = tree.manifest("");
        let refusals_before = overlapped_refusal_events();
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = EventLog {
            events: Arc::clone(&events),
        };

        tracing::subscriber::with_default(subscriber, || {
            let mut buffer = [0u8; 4];
            let mut count = 9u32;
            let mut overlapped = [0u64; 8];
            // SAFETY: the buffer and count are live; the non-null OVERLAPPED-shaped storage is only inspected for null.
            let ok = unsafe {
                hooks.read_file(
                    handle,
                    buffer.as_mut_ptr(),
                    1,
                    &mut count,
                    overlapped.as_mut_ptr().cast(),
                )
            };
            assert_eq!((ok, count), (0, 0), "an overlapped read is refused");
            assert_eq!(last_error(), ERROR_NOT_SUPPORTED.0);

            let mut count = 9u32;
            // SAFETY: the byte literal and count are live; the OVERLAPPED-shaped storage is only inspected for null.
            let ok = unsafe {
                hooks.write_file(
                    handle,
                    b"Z".as_ptr(),
                    1,
                    &mut count,
                    overlapped.as_mut_ptr().cast(),
                )
            };
            assert_eq!((ok, count), (0, 0), "an overlapped write is refused");
            assert_eq!(last_error(), ERROR_NOT_SUPPORTED.0);
        });

        assert_eq!(
            overlapped_refusal_events(),
            refusals_before + 2,
            "each refused overlapped call increments the counter once"
        );
        let recorded = lock(&events);
        assert_eq!(recorded.len(), 2, "one event per refusal: {recorded:?}");
        assert!(
            recorded[0].contains("class=read;"),
            "the read refusal names its class: {}",
            recorded[0]
        );
        assert!(
            recorded[1].contains("class=write;"),
            "the write refusal names its class: {}",
            recorded[1]
        );
        for event in recorded.iter() {
            for leaked in ["a.bin", "G:", "base"] {
                assert!(
                    !event.contains(leaked),
                    "the event must not carry path text: {event}"
                );
            }
        }
        drop(recorded);
        assert_eq!(hooks.close_handle(handle), 1);
        assert_eq!(
            tree.manifest(""),
            before,
            "a refused overlapped read or write changes neither tree"
        );
    }

    #[test]
    fn census_classifies_file_rows_as_hooks() {
        let by_name = |name: &str| ImportEntry::ByName {
            hint: 0,
            name: name.to_owned(),
        };
        for name in [
            "CreateFileW",
            "ReadFile",
            "WriteFile",
            "DeleteFileW",
            "FindFirstFileW",
            "FindNextFileW",
            "FindClose",
        ] {
            assert_eq!(
                classify_default_import("api-ms-win-core-file-l1-1-0", &by_name(name))
                    .expect("the census classifies the file contract"),
                BindRule::Hle,
                "the census must see the file hook for {name}"
            );
        }
        assert_eq!(
            classify_default_import("api-ms-win-core-handle-l1-1-0", &by_name("CloseHandle"))
                .expect("the census classifies the handle contract"),
            BindRule::Hle,
            "the census must see the close hook for the handle contract"
        );
        assert_eq!(
            classify_default_import("kernelx.dll", &by_name("VirtualAlloc"))
                .expect("the census classifies a shipped HLE row"),
            BindRule::Hle,
            "a non-file import keeps its existing classification"
        );
        assert_eq!(
            classify_default_import("emax-unknown.dll", &by_name("NoSuchImport"))
                .expect("the census classifies an unlisted row"),
            BindRule::Trap,
            "a non-file import with no rule still traps"
        );
    }

    #[test]
    fn wildcard_match_rules() {
        let cases: &[(&str, &str, bool)] = &[
            ("*.bin", "a.bin", true),
            ("*.bin", "A.BIN", true),
            ("*.BIN", "data.bin", true),
            ("*.bin", "a.bmp", false),
            ("*.bin", "bin", false),
            ("*.bin", "a.bin.txt", false),
            ("a?c", "abc", true),
            ("a?c", "aXc", true),
            ("a?c", "ac", false),
            ("a?c", "abbc", false),
            ("*.*", "a.bin", true),
            ("*.*", "README", true),
            ("*", "README", true),
            ("*", "a.bin", true),
            ("a.bin", "a.bin", true),
            ("a.bin", "A.BIN", true),
            ("a.bin", "a.binx", false),
            ("a.bin", "b.bin", false),
            ("data*", "database.bin", true),
            ("*bin", "a.bin", true),
            ("?", "a", true),
            ("?", "", false),
            ("", "", true),
        ];
        for (pattern, name, expected) in cases {
            let pattern: Vec<u16> = pattern.encode_utf16().collect();
            let name: Vec<u16> = name.encode_utf16().collect();
            assert_eq!(
                wildcard_match(&pattern, &name),
                *expected,
                "{pattern:?} against {name:?}"
            );
        }
    }

    #[test]
    fn find_merges_base_and_overlay() {
        let tree = TempTree::new("file-hooks-find-merged");
        tree.file("base/dir/whiteouted.bin", b"gone");
        tree.file("base/dir/shadowed.bin", b"base bytes");
        tree.file("base/dir/base-only.bin", b"base only");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let whiteout = wide(r"G:\dir\whiteouted.bin");
        // SAFETY: `whiteout` is a live NUL-terminated UTF-16 name.
        assert_eq!(unsafe { hooks.delete_file(whiteout.as_ptr()) }, 1);

        let shadow = opened(
            &hooks,
            r"G:\dir\shadowed.bin",
            GENERIC_READ.0 | GENERIC_WRITE.0,
            0,
            OPEN_EXISTING.0,
        );
        assert_eq!(write(&hooks, shadow, b"overlay wins"), (1, 12));
        assert_eq!(hooks.close_handle(shadow), 1);

        let found = find_all(&hooks, r"dir\*.bin");
        let sizes: Vec<(String, u64)> = found
            .iter()
            .map(|record| (find_name(record), find_size(record)))
            .collect();
        assert_eq!(
            sizes,
            [
                ("base-only.bin".to_owned(), 9),
                ("shadowed.bin".to_owned(), 12),
            ],
            "each visible name appears once, with the overlay's size"
        );
        assert_eq!(
            tree.read("overlay/data/dir/shadowed.bin"),
            b"overlay wins",
            "the overlay copy is the visible winner"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the merged listing never changes the base"
        );
    }

    #[test]
    fn find_next_ends_with_no_more_files() {
        let tree = TempTree::new("file-hooks-find-exhausted");
        tree.file("base/only.bin", b"only");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let (handle, first) = find_first(&hooks, r"*.bin");
        assert!(!handle.is_invalid(), "error {}", last_error());
        assert_eq!(find_name(&first), "only.bin");

        for attempt in 1..=2 {
            let (ok, _) = find_next(&hooks, handle);
            assert_eq!(ok, 0, "attempt {attempt} reports exhaustion");
            assert_eq!(last_error(), ERROR_NO_MORE_FILES.0, "attempt {attempt}");
        }
        assert_eq!(hooks.find_close(handle), 1);
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the enumeration changes nothing"
        );
    }

    #[test]
    fn find_handle_is_not_a_file_handle() {
        let tree = TempTree::new("file-hooks-find-distinct");
        tree.file("base/a.bin", b"a");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let (find, _) = find_first(&hooks, r"*.bin");
        assert!(!find.is_invalid(), "error {}", last_error());
        let file = opened(
            &hooks,
            "a.bin",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );

        let mut buffer = [0u8; 1];
        assert_eq!(
            read(&hooks, find, &mut buffer),
            (0, 0),
            "ReadFile does not accept a find handle"
        );
        assert_eq!(last_error(), ERROR_INVALID_HANDLE.0);
        assert_eq!(
            hooks.find_close(file),
            0,
            "FindClose does not accept a file handle"
        );
        assert_eq!(last_error(), ERROR_INVALID_HANDLE.0);
        assert_eq!(hooks.find_close(find), 1, "the find handle still closes");
        assert_eq!(hooks.close_handle(file), 1, "the file handle still closes");
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the contract checks change nothing"
        );
    }

    #[test]
    fn find_in_read_only_mode_lists_natively() {
        let tree = TempTree::new("file-hooks-find-read-only");
        tree.file("base/data/a.bin", b"aaaa");
        tree.file("base/data/b.bin", b"bbbbbb");
        tree.file("base/data/notes.txt", b"n");
        tree.dir("base/data/nested");
        let hooks = read_only_hooks(&tree.dir("base"));
        let base_before = tree.manifest("base");

        let found = find_all(&hooks, r"G:\data\*.bin");
        let names: Vec<String> = found.iter().map(find_name).collect();
        assert_eq!(names, ["a.bin", "b.bin"], "the native listing is sorted");
        let sizes: Vec<u64> = found.iter().map(find_size).collect();
        assert_eq!(sizes, [4, 6], "the native sizes are the base sizes");
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the read-only listing changes nothing"
        );
    }

    #[test]
    fn find_first_file_no_match() {
        let tree = TempTree::new("file-hooks-find-none");
        tree.file("base/a.bin", b"a");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let (handle, data) = find_first(&hooks, r"*.none");
        assert!(handle.is_invalid(), "a pattern with no match fails");
        assert_eq!(last_error(), ERROR_FILE_NOT_FOUND.0);
        assert!(
            lock(&hooks.finds).is_empty(),
            "a failed FindFirstFileW keeps no find entry"
        );
        assert_eq!(find_name(&data), "", "the record stays untouched");
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "a failed find changes nothing"
        );
    }

    #[test]
    fn find_first_file_refuses_invalid_parameters() {
        let tree = TempTree::new("file-hooks-find-invalid");
        tree.file("base/a.bin", b"a");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let mut data = WIN32_FIND_DATAW::default();
        // SAFETY: the null name is the invalid shape under test; `data` is a live writable record.
        let null_name = unsafe { hooks.find_first_file(ptr::null(), &mut data) };
        assert!(null_name.is_invalid());
        assert_eq!(last_error(), ERROR_INVALID_PARAMETER.0);

        let name = wide(r"*.bin");
        // SAFETY: `name` is a live NUL-terminated string; the null record is the invalid shape under test.
        let null_data = unsafe { hooks.find_first_file(name.as_ptr(), ptr::null_mut()) };
        assert!(null_data.is_invalid());
        assert_eq!(last_error(), ERROR_INVALID_PARAMETER.0);

        for empty in ["", r"G:\"] {
            let (handle, _) = find_first(&hooks, empty);
            assert!(handle.is_invalid(), "{empty:?} has no pattern");
            assert_eq!(last_error(), ERROR_INVALID_PARAMETER.0, "{empty:?}");
        }
        assert!(
            lock(&hooks.finds).is_empty(),
            "no refused call publishes a find entry"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "refused parameters change nothing"
        );
    }

    #[test]
    fn find_first_file_refuses_a_file_as_the_directory() {
        let tree = TempTree::new("file-hooks-find-file-dir");
        tree.file("base/a.bin", b"a");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let (handle, _) = find_first(&hooks, r"a.bin\*");
        assert!(handle.is_invalid(), "a visible file is not a directory");
        assert_eq!(last_error(), ERROR_DIRECTORY.0);
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the refused listing changes nothing"
        );
    }

    #[test]
    fn find_close_releases_handle() {
        let tree = TempTree::new("file-hooks-find-close");
        tree.file("base/a.bin", b"a");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let (handle, _) = find_first(&hooks, r"*.bin");
        assert!(!handle.is_invalid(), "error {}", last_error());
        assert_eq!(hooks.find_close(handle), 1, "the first close releases it");
        assert_eq!(hooks.find_close(handle), 0, "the second close fails");
        assert_eq!(last_error(), ERROR_INVALID_HANDLE.0);
        assert!(lock(&hooks.finds).is_empty());
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "closing a find changes nothing"
        );
    }

    #[test]
    fn find_lists_directories() {
        let tree = TempTree::new("file-hooks-find-directories");
        tree.dir("base/folder");
        tree.file("base/folder/inside.bin", b"inside");
        tree.file("base/plain.bin", b"plain");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let found = find_all(&hooks, "*");
        let names: Vec<String> = found.iter().map(find_name).collect();
        assert_eq!(names, ["folder", "plain.bin"]);

        let folder = found
            .iter()
            .find(|record| find_name(record) == "folder")
            .expect("the directory child is listed");
        assert_ne!(
            folder.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0,
            0,
            "the directory child carries FILE_ATTRIBUTE_DIRECTORY"
        );
        assert_eq!(find_size(folder), 0, "a directory reports size zero");
        assert!(
            folder.cAlternateFileName.iter().all(|unit| *unit == 0),
            "cAlternateFileName stays empty"
        );
        assert_eq!(
            (folder.dwReserved0, folder.dwReserved1),
            (0, 0),
            "the reserved fields stay zero"
        );
        let plain = found
            .iter()
            .find(|record| find_name(record) == "plain.bin")
            .expect("the file child is listed");
        assert_eq!(
            plain.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0,
            0,
            "a file child does not carry the directory bit"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the directory listing changes nothing"
        );
    }

    #[test]
    fn find_console_drive_root() {
        let tree = TempTree::new("file-hooks-find-root");
        tree.file("base/root.bin", b"root");
        tree.file("base/dir/nested.bin", b"nested");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let found = find_all(&hooks, r"G:\*.bin");
        let names: Vec<String> = found.iter().map(find_name).collect();
        assert_eq!(
            names,
            ["root.bin"],
            "a bare drive prefix names the title root and lists only its children"
        );
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the root listing changes nothing"
        );
    }

    #[test]
    fn translate_maps_title_dir_absolute_paths() {
        let title = Path::new(r"C:\Games\T");
        let mapped = translate_text(r"C:\Games\T\data\a.bin", title)
            .expect("a path under the title dir maps to a title-relative path");
        assert_eq!(mapped.as_relative_path(), Path::new(r"data\a.bin"));

        for own in [r"C:\Games\T", r"C:\Games\T\", r"c:\games\t"] {
            let path = translate_text(own, title).expect("the title dir itself maps to the root");
            assert!(path.is_root(), "{own:?} must map to the title root");
        }

        let upper = translate_text(r"C:\Games\T\data\a.bin", title)
            .expect("the title-dir prefix is case-insensitive");
        let lower = translate_text(r"c:\games\t\DATA\A.BIN", title)
            .expect("the title-dir prefix is case-insensitive");
        assert_eq!(lower, upper, "mixed case names one title path");
    }

    #[test]
    fn translate_maps_console_g_drive() {
        let title = Path::new(r"C:\Games\T");
        for console in [r"G:\data\a.bin", "g:/data/a.bin"] {
            let mapped = translate_text(console, title)
                .expect("the console's own drive maps to the title root");
            assert_eq!(mapped.as_relative_path(), Path::new(r"data\a.bin"));
        }
        assert!(
            translate_text(r"G:\", title)
                .expect("the console root maps to the title root")
                .is_root()
        );
    }

    #[test]
    fn translate_keeps_relative_paths() {
        let title = Path::new(r"C:\Games\T");
        let mapped = translate_text(r"data\a.bin", title)
            .expect("an already relative path stays relative to the title root");
        assert_eq!(mapped.as_relative_path(), Path::new(r"data\a.bin"));
    }

    #[test]
    fn translate_refuses_other_roots() {
        let title = Path::new(r"C:\Games\T");
        let cases: &[(&str, PathRefusal)] = &[
            (r"D:\x", PathRefusal::Drive(b'D' as u16)),
            (r"\\srv\s\x", PathRefusal::Unc),
            (r"\\?\C:\x", PathRefusal::Device),
            (r"\\.\pipe\x", PathRefusal::Device),
            (r"..\x", PathRefusal::RelativeUp),
            (r"G:\..\x", PathRefusal::RelativeUp),
            (r"C:\Other\x", PathRefusal::Drive(b'C' as u16)),
            (r"C:\Games\T2\data", PathRefusal::Drive(b'C' as u16)),
            (r"G:data\a.bin", PathRefusal::Drive(b'G' as u16)),
            ("", PathRefusal::Invalid(ERROR_INVALID_NAME.0)),
        ];
        for (input, expected) in cases {
            assert_eq!(
                translate_text(input, title),
                Err(*expected),
                "{input:?} must be refused as {expected:?}"
            );
        }
    }

    #[test]
    fn translate_maps_parse_refusals_and_counts_every_refusal() {
        let title = Path::new(r"C:\Games\T");
        let before = refusal_events();
        let too_long = "a".repeat(OverlayPath::MAX_PATH_UNITS + 1);
        let refusal = translate_text(&too_long, title).expect_err("an over-long path is refused");
        assert_eq!(refusal.win32(), ERROR_FILENAME_EXCED_RANGE.0);
        assert_eq!(
            translate_text(r"D:\x", title)
                .expect_err("an unmapped drive is refused")
                .win32(),
            ERROR_PATH_NOT_FOUND.0
        );
        assert_eq!(
            translate_text(r"\\srv\s\x", title)
                .expect_err("a UNC path is refused")
                .win32(),
            ERROR_PATH_NOT_FOUND.0
        );
        for refusal in [
            PathRefusal::Drive(b'D' as u16),
            PathRefusal::Unc,
            PathRefusal::Device,
            PathRefusal::RelativeUp,
        ] {
            assert_eq!(refusal.win32(), ERROR_PATH_NOT_FOUND.0);
        }
        assert_eq!(
            PathRefusal::Invalid(ERROR_INVALID_NAME.0).win32(),
            ERROR_INVALID_NAME.0,
            "an invalid remainder passes its own code through"
        );
        assert!(
            refusal_events() >= before + 3,
            "every refusal records one event"
        );
    }

    /// A minimal subscriber that records one event's fields as text in a shared buffer.
    struct EventLog {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl tracing::Subscriber for EventLog {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = FieldText(String::new());
            event.record(&mut fields);
            lock(&self.events).push(fields.0);
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// Renders every field of one event as `name=value;`.
    struct FieldText(String);

    impl tracing::field::Visit for FieldText {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            use std::fmt::Write as _;
            let _ = write!(self.0, "{}={};", field.name(), value);
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write as _;
            let _ = write!(self.0, "{}={:?};", field.name(), value);
        }
    }

    #[test]
    fn refusals_emit_one_event_without_path_text() {
        let title = Path::new(r"C:\Games\T");
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = EventLog {
            events: Arc::clone(&events),
        };
        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(
                translate_text(r"D:\secret-project\build\payload.bin", title),
                Err(PathRefusal::Drive(b'D' as u16)),
                "an unmapped drive is refused"
            );
        });
        let recorded = lock(&events);
        assert_eq!(recorded.len(), 1, "one event per refusal");
        assert!(recorded[0].contains("class=drive"), "{}", recorded[0]);
        assert!(recorded[0].contains("drive=D"), "{}", recorded[0]);
        for leaked in [r"D:\", "secret", "build", "payload", "Games"] {
            assert!(
                !recorded[0].contains(leaked),
                "the event must not carry path text: {}",
                recorded[0]
            );
        }
        drop(recorded);

        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = EventLog {
            events: Arc::clone(&events),
        };
        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(
                translate_text("secret.bin:stream", title),
                Err(PathRefusal::Invalid(ERROR_INVALID_NAME.0)),
                "an alternate stream name is refused as invalid"
            );
        });
        let recorded = lock(&events);
        assert_eq!(recorded.len(), 1, "one event per refusal");
        assert!(recorded[0].contains("class=invalid"), "{}", recorded[0]);
        assert!(
            recorded[0].contains(&format!("code={}", ERROR_INVALID_NAME.0)),
            "{}",
            recorded[0]
        );
        assert!(
            !recorded[0].contains("secret"),
            "the event must not carry path text: {}",
            recorded[0]
        );
    }

    /// Polls the membership registry until `key` is absent, or the bounded wait expires.
    fn wait_for_registry_removal(hooks: &FileHooks, key: HandleKey, bound: Duration) -> bool {
        let deadline = Instant::now() + bound;
        loop {
            if !lock(&hooks.registry).contains_key(&key) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn file_hooks_dispositions_and_access() {
        let tree = TempTree::new("file-hooks-access");
        tree.file("base/input.dat", b"ABCD");
        tree.file("base/taken.dat", b"taken");
        tree.file("base/retire.dat", b"OLD");
        let hooks = hooks_for(&tree);
        let base_before = tree.manifest("base");

        let handle = opened(
            &hooks,
            "input.dat",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        let mut buffer = [0u8; 8];
        assert_eq!(
            read(&hooks, handle, &mut buffer),
            (1, 4),
            "GENERIC_READ with FILE_SHARE_READ and OPEN_EXISTING reads the base file"
        );
        assert_eq!(&buffer[..4], b"ABCD");
        assert_eq!(
            read(&hooks, handle, &mut buffer),
            (1, 0),
            "EOF is success with a zero count"
        );
        assert_eq!(hooks.close_handle(handle), 1);

        let handle = opened(
            &hooks,
            "input.dat",
            GENERIC_READ.0 | GENERIC_WRITE.0,
            0,
            OPEN_EXISTING.0,
        );
        assert_eq!(
            write(&hooks, handle, b"XY"),
            (1, 2),
            "GENERIC_READ | GENERIC_WRITE with no sharing writes the copy-up"
        );
        assert_eq!(
            read(&hooks, handle, &mut buffer),
            (1, 2),
            "the read continues at the write position"
        );
        assert_eq!(&buffer[..2], b"CD");

        let read_only = opened(
            &hooks,
            "taken.dat",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        let mut count = 9u32;
        // SAFETY: the byte literal is live for the call and the count is a live writable u32.
        let ok =
            unsafe { hooks.write_file(read_only, b"Z".as_ptr(), 1, &mut count, ptr::null_mut()) };
        assert_eq!(
            (ok, count),
            (0, 0),
            "a read-only handle reports a zero count"
        );
        assert_eq!(last_error(), ERROR_ACCESS_DENIED.0);
        assert_eq!(hooks.close_handle(read_only), 1);
        assert_eq!(hooks.close_handle(handle), 1);
        assert_eq!(
            tree.read("overlay/data/input.dat"),
            b"XYCD",
            "the writable tuple published the copy-up with the write"
        );

        let handle = opened(
            &hooks,
            "new.dat",
            GENERIC_READ.0 | GENERIC_WRITE.0,
            0,
            CREATE_NEW.0,
        );
        assert_eq!(write(&hooks, handle, b"NEW"), (1, 3));
        assert_eq!(hooks.close_handle(handle), 1);
        assert_eq!(tree.read("overlay/data/new.dat"), b"NEW");

        let collision = create(
            &hooks,
            "taken.dat",
            GENERIC_READ.0 | GENERIC_WRITE.0,
            0,
            CREATE_NEW.0,
        );
        assert!(
            collision.is_invalid(),
            "create-new over a visible name fails"
        );
        assert_eq!(last_error(), ERROR_FILE_EXISTS.0);
        assert!(
            !tree.join("overlay/data/taken.dat").exists(),
            "a failed create-new publishes nothing"
        );
        assert_eq!(tree.read("base/taken.dat"), b"taken");

        let unsupported = create(
            &hooks,
            "input.dat",
            GENERIC_READ.0 | GENERIC_WRITE.0,
            0,
            TRUNCATE_EXISTING.0,
        );
        assert!(unsupported.is_invalid());
        assert_eq!(last_error(), ERROR_NOT_SUPPORTED.0);
        assert_eq!(
            tree.read("overlay/data/input.dat"),
            b"XYCD",
            "an unsupported disposition changes no published bytes"
        );

        let handle = opened(
            &hooks,
            "input.dat",
            GENERIC_READ.0 | GENERIC_WRITE.0,
            0,
            OPEN_ALWAYS.0,
        );
        assert_eq!(
            hooks.close_handle(handle),
            1,
            "the CRT open-or-create tuple opens the visible file"
        );
        let handle = opened(
            &hooks,
            "truncated.dat",
            GENERIC_READ.0 | GENERIC_WRITE.0,
            0,
            CREATE_ALWAYS.0,
        );
        assert_eq!(write(&hooks, handle, b"fresh"), (1, 5));
        assert_eq!(hooks.close_handle(handle), 1);
        assert_eq!(
            tree.read("overlay/data/truncated.dat"),
            b"fresh",
            "the CRT create-always tuple publishes a fresh overlay file"
        );

        let handle = opened(
            &hooks,
            "input.dat",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        let mut overlapped = [0u64; 8];
        let mut count = 9u32;
        // SAFETY: the buffer and count are live; the non-null OVERLAPPED-shaped storage is only inspected for nullness.
        let ok = unsafe {
            hooks.read_file(
                handle,
                buffer.as_mut_ptr(),
                1,
                &mut count,
                overlapped.as_mut_ptr().cast(),
            )
        };
        assert_eq!((ok, count), (0, 0), "overlapped I/O is refused");
        assert_eq!(last_error(), ERROR_NOT_SUPPORTED.0);
        // SAFETY: a null count output is the invalid shape under test; the buffer pointer is never used on failure.
        let ok = unsafe {
            hooks.read_file(
                handle,
                buffer.as_mut_ptr(),
                1,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        assert_eq!(ok, 0);
        assert_eq!(last_error(), ERROR_INVALID_PARAMETER.0);
        // SAFETY: a null count output is the invalid shape under test; the byte literal is never read on failure.
        let ok =
            unsafe { hooks.write_file(handle, b"Z".as_ptr(), 1, ptr::null_mut(), ptr::null_mut()) };
        assert_eq!(ok, 0);
        assert_eq!(last_error(), ERROR_INVALID_PARAMETER.0);
        assert_eq!(hooks.close_handle(handle), 1);

        let retire = wide("retire.dat");
        // SAFETY: `retire` is a live NUL-terminated UTF-16 name.
        let deleted = unsafe { hooks.delete_file(retire.as_ptr()) };
        assert_eq!(
            deleted, 1,
            "DeleteFileW publishes a whiteout for a base file"
        );
        assert!(
            tree.join("overlay/whiteouts/retire.dat").is_file(),
            "the deletion published the exact marker"
        );
        let absent = create(
            &hooks,
            "retire.dat",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        assert!(absent.is_invalid());
        assert_eq!(last_error(), ERROR_FILE_NOT_FOUND.0);
        assert_eq!(tree.read("base/retire.dat"), b"OLD");
        assert_eq!(
            tree.manifest("base"),
            base_before,
            "the hook workload never changes the base"
        );
    }

    #[test]
    fn file_hooks_rejects_paths_and_flags_before_mutation() {
        let tree = TempTree::new("file-hooks-reject");
        tree.file("base/Data/File.bin", b"alias");
        tree.file("base/existing.bin", b"existing");
        let hooks = hooks_for(&tree);
        tree.file("outside/sentinel.txt", b"off-root sentinel");
        let outside = tree.join("outside");
        let outside_before = manifest(&outside);
        let between_before = tree.manifest("");
        let base_before = tree.manifest("base");

        for (name, expected) in [
            (r"..\escape.bin", ERROR_PATH_NOT_FOUND.0),
            (r"data\..\escape.bin", ERROR_INVALID_NAME.0),
            (r"C:\title\data.bin", ERROR_PATH_NOT_FOUND.0),
            (r"\\server\share\file.bin", ERROR_PATH_NOT_FOUND.0),
            (r"\\?\C:\title\file.bin", ERROR_PATH_NOT_FOUND.0),
            (r"\rooted.bin", ERROR_INVALID_NAME.0),
            ("/rooted.bin", ERROR_INVALID_NAME.0),
            ("file.bin:stream", ERROR_INVALID_NAME.0),
            (":stream", ERROR_INVALID_NAME.0),
            ("CON", ERROR_INVALID_NAME.0),
            ("", ERROR_INVALID_NAME.0),
        ] {
            let path = wide(name);
            let handle = create_full(
                &hooks,
                &path,
                GENERIC_READ.0,
                FILE_SHARE_READ.0,
                OPEN_EXISTING.0,
                CreateArgs::plain(),
            );
            assert!(handle.is_invalid(), "{name:?} must not open");
            assert_eq!(last_error(), expected, "{name:?}");
            // SAFETY: `path` is a live NUL-terminated UTF-16 name.
            let deleted = unsafe { hooks.delete_file(path.as_ptr()) };
            assert_eq!(deleted, 0, "{name:?} must not delete");
            assert_eq!(last_error(), expected, "{name:?}");
        }

        let too_long = "a".repeat(OverlayPath::MAX_PATH_UNITS + 1);
        let path = wide(&too_long);
        let handle = create_full(
            &hooks,
            &path,
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
            CreateArgs::plain(),
        );
        assert!(handle.is_invalid());
        assert_eq!(last_error(), ERROR_FILENAME_EXCED_RANGE.0);
        // The bounded scan must stop at the core limit plus its terminator, so a buffer of exactly that many
        // units with no terminator inside is refused without reading past it.
        let unterminated = vec![u16::from(b'a'); OverlayPath::MAX_PATH_UNITS + 1];
        let handle = create_full(
            &hooks,
            &unterminated,
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
            CreateArgs::plain(),
        );
        assert!(handle.is_invalid());
        assert_eq!(
            last_error(),
            ERROR_FILENAME_EXCED_RANGE.0,
            "the NUL scan is bounded by the core limit"
        );
        assert_eq!(unsafe { hooks.delete_file(unterminated.as_ptr()) }, 0);
        assert_eq!(last_error(), ERROR_FILENAME_EXCED_RANGE.0);

        let marker = 0u8;
        let security = ptr::addr_of!(marker).cast::<c_void>();
        let template = HANDLE(ptr::addr_of!(marker) as *mut c_void);
        let existing = wide("existing.bin");
        for (access, share, disposition, security_attributes, flags, template_file) in [
            (
                GENERIC_WRITE.0,
                0,
                OPEN_EXISTING.0,
                ptr::null(),
                0u32,
                null_handle(),
            ),
            (
                GENERIC_READ.0,
                0,
                OPEN_EXISTING.0,
                ptr::null(),
                0,
                null_handle(),
            ),
            (
                GENERIC_READ.0,
                FILE_SHARE_READ.0 | 2,
                OPEN_EXISTING.0,
                ptr::null(),
                0,
                null_handle(),
            ),
            (
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ.0,
                OPEN_EXISTING.0,
                ptr::null(),
                0,
                null_handle(),
            ),
            (
                GENERIC_READ.0,
                FILE_SHARE_READ.0,
                OPEN_ALWAYS.0,
                ptr::null(),
                0,
                null_handle(),
            ),
            (
                GENERIC_READ.0,
                FILE_SHARE_READ.0,
                OPEN_EXISTING.0,
                security,
                0,
                null_handle(),
            ),
            (
                GENERIC_READ.0,
                FILE_SHARE_READ.0,
                OPEN_EXISTING.0,
                ptr::null(),
                FILE_ATTRIBUTE_HIDDEN.0,
                null_handle(),
            ),
            (
                GENERIC_READ.0,
                FILE_SHARE_READ.0,
                OPEN_EXISTING.0,
                ptr::null(),
                0,
                template,
            ),
            (0, 0, OPEN_EXISTING.0, ptr::null(), 0, null_handle()),
        ] {
            let handle = create_full(
                &hooks,
                &existing,
                access,
                share,
                disposition,
                CreateArgs {
                    security: security_attributes,
                    flags,
                    template: template_file,
                },
            );
            assert!(handle.is_invalid(), "the tuple must be refused");
            assert_eq!(last_error(), ERROR_NOT_SUPPORTED.0);
            assert!(
                !tree.join("overlay/data/existing.bin").exists(),
                "an unsupported tuple must not copy up"
            );
        }

        let reader = opened(
            &hooks,
            r"Data\File.bin",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        let writer = create(
            &hooks,
            r"data\file.BIN",
            GENERIC_READ.0 | GENERIC_WRITE.0,
            0,
            OPEN_EXISTING.0,
        );
        assert!(writer.is_invalid(), "a case alias contends for the lease");
        assert_eq!(last_error(), ERROR_SHARING_VIOLATION.0);
        let second_reader = opened(
            &hooks,
            r"DATA\FILE.BIN",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        let delete_alias = wide(r"data/file.bin");
        // SAFETY: `delete_alias` is a live NUL-terminated UTF-16 name.
        assert_eq!(unsafe { hooks.delete_file(delete_alias.as_ptr()) }, 0);
        assert_eq!(last_error(), ERROR_SHARING_VIOLATION.0);
        assert_eq!(
            tree.manifest(""),
            between_before,
            "refused creates and lease conflicts leave the tree unchanged"
        );
        assert_eq!(hooks.close_handle(reader), 1);
        assert_eq!(hooks.close_handle(second_reader), 1);

        let delete_alias = wide(r"DATA\FILE.BIN");
        // SAFETY: `delete_alias` is a live NUL-terminated UTF-16 name.
        assert_eq!(unsafe { hooks.delete_file(delete_alias.as_ptr()) }, 1);
        let markers = tree.manifest("overlay/whiteouts");
        assert!(
            markers
                .iter()
                .any(|(name, bytes)| name.eq_ignore_ascii_case(r"DATA\FILE.BIN")
                    && bytes.as_deref() == Some(&[])),
            "the successful deletion published the exact marker: {markers:?}"
        );
        assert!(
            create(
                &hooks,
                "Data/File.bin",
                GENERIC_READ.0,
                FILE_SHARE_READ.0,
                OPEN_EXISTING.0
            )
            .is_invalid()
        );
        assert_eq!(last_error(), ERROR_FILE_NOT_FOUND.0);

        assert_eq!(
            tree.manifest("base"),
            base_before,
            "no refused path or flag changed the base"
        );
        assert_eq!(
            manifest(&outside),
            outside_before,
            "the off-root tree is unchanged"
        );
        assert_eq!(tree.read("outside/sentinel.txt"), b"off-root sentinel");
    }

    #[test]
    fn file_hooks_close_waits_for_admitted_io() {
        let tree = TempTree::new("file-hooks-close");
        tree.file("base/held.bin", b"held");
        tree.file("base/reuse-a.bin", b"aaaa");
        tree.file("base/reuse-b.bin", b"bbbb");
        let base = tree.dir("base");
        let overlay_dir = tree.dir("overlay");
        let overlay = match Overlay::open(&base, &overlay_dir) {
            Ok(overlay) => overlay,
            Err(error) => panic!("opening the fixture overlay failed: {error}"),
        };
        let session = Arc::clone(overlay.session());
        let hooks = FileHooks::new(Mode::Overlay {
            overlay,
            root: base.clone(),
        });

        let handle = opened(
            &hooks,
            "held.bin",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        let (stall, control) = IoStall::new();
        hooks.stall_next_io(stall);
        let key = HandleKey::of(handle);

        let (admitted, registry_removed, close_waited, lease_held, read_result, close_result) =
            thread::scope(|scope| {
                let reader_hooks = &hooks;
                let reader = scope.spawn(move || {
                    let handle = key.handle();
                    let mut buffer = [0u8; 4];
                    let mut count = 0u32;
                    // SAFETY: the buffer and count are live for the call.
                    let ok = unsafe {
                        reader_hooks.read_file(
                            handle,
                            buffer.as_mut_ptr(),
                            4,
                            &mut count,
                            ptr::null_mut(),
                        )
                    };
                    (ok, count, buffer)
                });
                let admitted = control.reached.recv_timeout(HOLD_BOUND).is_ok();
                let (done_tx, done_rx) = mpsc::channel();
                let closer_hooks = &hooks;
                let closer = scope.spawn(move || {
                    let handle = key.handle();
                    let result = closer_hooks.close_handle(handle);
                    let _ = done_tx.send(());
                    result
                });
                let registry_removed =
                    admitted && wait_for_registry_removal(reader_hooks, key, HOLD_BOUND);
                let close_waited = registry_removed
                    && done_rx.recv_timeout(CLOSE_WAIT) == Err(RecvTimeoutError::Timeout);
                let lease_held = registry_removed
                    && matches!(
                        session.try_write_lease(&parse("HELD.bin")),
                        Err(OverlayError::Busy { .. })
                    );
                let _ = control.release.send(());
                let read_result = reader.join().ok();
                let close_result = closer.join().ok();
                (
                    admitted,
                    registry_removed,
                    close_waited,
                    lease_held,
                    read_result,
                    close_result,
                )
            });
        assert!(admitted, "the read must be admitted before it stalls");
        assert!(
            registry_removed,
            "CloseHandle must remove the registry entry before it waits for admitted I/O"
        );
        assert!(close_waited, "CloseHandle must wait for admitted I/O");
        assert!(lease_held, "the admitted read holds the logical lease");
        assert_eq!(read_result, Some((1, 4, *b"held")));
        assert_eq!(close_result, Some(1));
        assert!(
            session.try_write_lease(&parse("held.bin")).is_ok(),
            "the close releases the logical lease"
        );

        // The deterministic reuse seam: re-key a fresh entry onto the closed entry's key, as Windows would after a
        // handle-value reuse. The captured reference to the closed entry must stay closed, and the key must reach
        // only the new entry.
        let first = opened(
            &hooks,
            "reuse-a.bin",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        let first_key = HandleKey::of(first);
        let first_entry = {
            let registry = lock(&hooks.registry);
            match registry.get(&first_key) {
                Some(entry) => Arc::clone(entry),
                None => panic!("the first open must be registered"),
            }
        };
        assert_eq!(hooks.close_handle(first), 1);
        assert!(
            lock(&first_entry.state).is_none(),
            "a closed entry's state is released"
        );
        let second = opened(
            &hooks,
            "reuse-b.bin",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        let second_key = HandleKey::of(second);
        let second_entry = {
            let mut registry = lock(&hooks.registry);
            let entry = match registry.remove(&second_key) {
                Some(entry) => entry,
                None => panic!("the second open must be registered"),
            };
            registry.insert(first_key, Arc::clone(&entry));
            entry
        };
        assert!(
            !Arc::ptr_eq(&first_entry, &second_entry),
            "a reused key names a distinct entry"
        );
        assert!(
            lock(&first_entry.state).is_none(),
            "the closed entry stays closed when its key is reused"
        );
        let reused = first_key.handle();
        let mut buffer = [0u8; 4];
        assert_eq!(
            read(&hooks, reused, &mut buffer),
            (1, 4),
            "the reused key reaches the new entry"
        );
        assert_eq!(&buffer, b"bbbb");
        assert_eq!(hooks.close_handle(reused), 1);
    }

    #[test]
    fn close_hook_closes_foreign_handles_natively() {
        // Review Focus 5: a native handle the hooks never issued — here an event — closes through the overlay boot's
        // `CloseHandle` and returns TRUE, with the handle really gone afterwards.
        mod event {
            use std::ffi::c_void;

            use windows::Win32::Foundation::HANDLE;

            // The `windows` crate's `CreateEventW` is gated behind `Win32_Security`, a feature this crate does not
            // enable; the raw ABI needs no `SECURITY_ATTRIBUTES` type.
            windows::core::link!("kernel32.dll" "system" fn CreateEventW(
                lpeventattributes: *const c_void,
                bmanualreset: i32,
                binitialstate: i32,
                lpname: *const u16,
            ) -> HANDLE);
        }

        let tree = TempTree::new("file-hooks-foreign-close");
        let foreign_path = tree.file("base/foreign.bin", b"foreign");
        let overlay_hooks = hooks_for(&tree);
        let read_only = read_only_hooks(&tree.dir("base"));

        for (label, hooks) in [("overlay", &overlay_hooks), ("read-only", &read_only)] {
            // SAFETY: a null security pointer, no name, and the returned handle is the only reference the test owns.
            let event = unsafe { event::CreateEventW(ptr::null(), 1, 0, ptr::null()) };
            assert!(
                !event.is_invalid(),
                "{label}: the event fixture is creatable (error {})",
                last_error()
            );
            assert_eq!(
                hooks.close_handle(event),
                1,
                "{label}: a handle the registry never issued closes natively"
            );
            let mut flags = 0u32;
            // SAFETY: GetHandleInformation inspects the caller's handle value and writes one DWORD to `flags`.
            assert!(
                unsafe { GetHandleInformation(event, &mut flags) }.is_err(),
                "{label}: the native close actually closed the event handle"
            );

            let foreign = match std::fs::File::open(&foreign_path) {
                Ok(file) => file,
                Err(error) => panic!("{label}: opening the foreign fixture failed: {error}"),
            };
            let raw = HANDLE(foreign.into_raw_handle());
            assert_eq!(
                hooks.close_handle(raw),
                1,
                "{label}: a foreign file handle closes natively"
            );
            let mut flags = 0u32;
            // SAFETY: GetHandleInformation inspects the caller's handle value and writes one DWORD to `flags`.
            assert!(
                unsafe { GetHandleInformation(raw, &mut flags) }.is_err(),
                "{label}: the native close actually closed the file handle"
            );
        }
    }

    #[test]
    fn close_hook_preserves_a_native_close_failure() {
        // A repeated close is a registry miss and is delegated natively, exactly as Win32: the native failure and its
        // last error come back unchanged. A double close is the caller's bug, not a hook rejection.
        let tree = TempTree::new("file-hooks-close-twice");
        let path = tree.file("base/closed.bin", b"x");
        let hooks = hooks_for(&tree);
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) => panic!("opening the fixture failed: {error}"),
        };
        let raw = HANDLE(file.into_raw_handle());
        // SAFETY: `raw` is the only reference this test owns and is closed exactly once here.
        assert!(
            unsafe { CloseHandle(raw) }.is_ok(),
            "the fixture handle closes natively first"
        );

        assert_eq!(
            hooks.close_handle(raw),
            0,
            "the repeated close fails natively through the hook"
        );
        assert_eq!(
            last_error(),
            ERROR_INVALID_HANDLE.0,
            "the native close's last error is preserved"
        );
    }

    #[test]
    fn file_hooks_never_drives_foreign_reads_or_writes() {
        let tree = TempTree::new("file-hooks-foreign");
        tree.file("base/visible.bin", b"visible");
        let hooks = hooks_for(&tree);
        let foreign_path = tree.file("outside/foreign.bin", b"foreign bytes");
        let mut foreign = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(&foreign_path)
        {
            Ok(file) => file,
            Err(error) => panic!("opening the foreign fixture failed: {error}"),
        };
        let raw = HANDLE(foreign.as_raw_handle());

        let mut buffer = [0u8; 4];
        let mut count = 9u32;
        // SAFETY: the buffer and count are live for the refused call.
        let ok =
            unsafe { hooks.read_file(raw, buffer.as_mut_ptr(), 4, &mut count, ptr::null_mut()) };
        assert_eq!(
            (ok, count),
            (0, 0),
            "a foreign read is refused with a zero count"
        );
        assert_eq!(last_error(), ERROR_INVALID_HANDLE.0);
        let mut count = 9u32;
        // SAFETY: the byte literal and count are live for the refused call.
        let ok = unsafe { hooks.write_file(raw, b"X".as_ptr(), 1, &mut count, ptr::null_mut()) };
        assert_eq!(
            (ok, count),
            (0, 0),
            "a foreign write is refused with a zero count"
        );
        assert_eq!(last_error(), ERROR_INVALID_HANDLE.0);

        assert!(
            foreign.seek(SeekFrom::Start(0)).is_ok(),
            "the foreign owner still seeks"
        );
        let mut bytes = Vec::new();
        if let Err(error) = foreign.read_to_end(&mut bytes) {
            panic!("the foreign owner must still read: {error}");
        }
        assert_eq!(bytes, b"foreign bytes", "the foreign owner is untouched");
        if let Err(error) = foreign.seek(SeekFrom::End(0)) {
            panic!("seeking the foreign owner to its end failed: {error}");
        }
        if let Err(error) = foreign.write_all(b"!") {
            panic!("the foreign owner must still write: {error}");
        }
        if let Err(error) = foreign.flush() {
            panic!("flushing the foreign owner failed: {error}");
        }
        drop(foreign);
        assert_eq!(
            fs::read(&foreign_path).ok(),
            Some(b"foreign bytes!".to_vec())
        );

        let handle = opened(
            &hooks,
            "visible.bin",
            GENERIC_READ.0,
            FILE_SHARE_READ.0,
            OPEN_EXISTING.0,
        );
        assert_eq!(read(&hooks, handle, &mut buffer), (1, 4));
        assert_eq!(&buffer, b"visi");
        assert_eq!(hooks.close_handle(handle), 1);
    }

    #[test]
    fn file_hooks_abi_reports_last_error() {
        let tree = TempTree::new("file-hooks-abi");
        tree.file("base/read.dat", b"ABCD");
        tree.file("base/retire.dat", b"OLD");
        let base = tree.dir("base");
        let overlay_dir = tree.dir("overlay");
        let executable = match std::env::current_exe() {
            Ok(executable) => executable,
            Err(error) => panic!("locating the current test executable failed: {error}"),
        };
        let mut child = match Command::new(executable)
            .arg("--exact")
            .arg(ABI_CHILD)
            .arg("--nocapture")
            .env(ABI_BASE_ENV, &base)
            .env(ABI_OVERLAY_ENV, &overlay_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => panic!("spawning the ABI child failed: {error}"),
        };
        let status = wait_bounded(&mut child);
        let output = match child.wait_with_output() {
            Ok(output) => output,
            Err(error) => panic!("collecting the ABI child's output failed: {error}"),
        };
        assert!(
            status.success(),
            "the ABI child failed with {status}:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // The child's process-lifetime publication held the session lock; after it exits, the fixture must reopen.
        match Overlay::open(&base, &overlay_dir) {
            Ok(overlay) => drop(overlay),
            Err(error) => panic!("the child's session must be released by process exit: {error}"),
        }
    }

    /// The ABI child: it publishes the one global hook state, then calls the exported wrapper addresses directly.
    ///
    /// Without [`ABI_BASE_ENV`] this is an ordinary passing test, so the normal suite runs it and returns immediately.
    #[test]
    fn abi_child() {
        let Some(base) = std::env::var_os(ABI_BASE_ENV) else {
            return;
        };
        let base = PathBuf::from(base);
        let overlay_dir = match std::env::var_os(ABI_OVERLAY_ENV) {
            Some(value) => PathBuf::from(value),
            None => panic!("the ABI child needs {ABI_OVERLAY_ENV}"),
        };
        let overlay = match Overlay::open(&base, &overlay_dir) {
            Ok(overlay) => overlay,
            Err(error) => panic!("the ABI child cannot open its fixture: {error}"),
        };
        assert!(
            install(FileHooks::new(Mode::Overlay {
                overlay,
                root: base.clone()
            })),
            "the first publication must be accepted"
        );

        let tree_root = match base.parent() {
            Some(parent) => parent.to_path_buf(),
            None => panic!("the fixture base has no parent"),
        };
        let second_base = tree_root.join("second-base");
        let second_overlay = tree_root.join("second-overlay");
        if let Err(error) = fs::create_dir_all(&second_base) {
            panic!("creating the second fixture base failed: {error}");
        }
        if let Err(error) = fs::create_dir_all(&second_overlay) {
            panic!("creating the second fixture overlay failed: {error}");
        }
        let second = match Overlay::open(&second_base, &second_overlay) {
            Ok(overlay) => overlay,
            Err(error) => panic!("the ABI child cannot open its second fixture: {error}"),
        };
        assert!(
            !install(FileHooks::new(Mode::Overlay {
                overlay: second,
                root: second_base.clone(),
            })),
            "a second publication must be refused"
        );

        for dll in [
            "kernelbase",
            "KERNELBASE",
            "kernelbase.dll",
            "KernelBase.DLL",
        ] {
            for (name, address) in [
                ("CreateFileW", create_file_w as *const ()),
                ("ReadFile", read_file_w as *const ()),
                ("WriteFile", write_file_w as *const ()),
                ("CloseHandle", close_handle_w as *const ()),
                ("DeleteFileW", delete_file_w as *const ()),
                ("GetLastError", get_last_error_w as *const ()),
            ] {
                match lookup(dll, ImportKey::Name(name)) {
                    Some(RuleSource {
                        kind: RuleKind::Hle,
                        rule: Rule::Hle(actual),
                    }) => assert_eq!(actual, address, "{dll}!{name}"),
                    other => panic!("{dll}!{name} must resolve to one hle rule, got {other:?}"),
                }
            }
        }
        assert_eq!(
            lookup("kernel32", ImportKey::Name("CreateFileW")),
            None,
            "the same name under another DLL stays unbound"
        );
        assert_eq!(lookup("kernelbase", ImportKey::Name("CreateFileA")), None);
        assert_eq!(
            lookup("kernelbase", ImportKey::Name("createfilew")),
            None,
            "names are compared exactly"
        );
        assert_eq!(lookup("kernelbase", ImportKey::Ordinal(1)), None);

        // SAFETY: every address comes from `lookup` above, which returns the address of a wrapper with this exact
        // `extern "system"` signature.
        let create: CreateFileWFn =
            unsafe { std::mem::transmute(exported_address("KERNELBASE.dll", "CreateFileW")) };
        // SAFETY: as above.
        let read: ReadFileFn =
            unsafe { std::mem::transmute(exported_address("kernelbase", "ReadFile")) };
        // SAFETY: as above.
        let write: WriteFileFn =
            unsafe { std::mem::transmute(exported_address("kernelbase", "WriteFile")) };
        // SAFETY: as above.
        let close: CloseHandleFn =
            unsafe { std::mem::transmute(exported_address("kernelbase", "CloseHandle")) };
        // SAFETY: as above.
        let delete: DeleteFileWFn =
            unsafe { std::mem::transmute(exported_address("kernelbase", "DeleteFileW")) };
        // SAFETY: as above.
        let get_last_error: GetLastErrorFn =
            unsafe { std::mem::transmute(exported_address("kernelbase", "GetLastError")) };

        let bad = wide(r"..\escape.dat");
        // SAFETY: the name is NUL-terminated and the optional arguments are null.
        let handle = unsafe {
            create(
                bad.as_ptr(),
                GENERIC_READ.0,
                FILE_SHARE_READ.0,
                ptr::null(),
                OPEN_EXISTING.0,
                0,
                null_handle(),
            )
        };
        assert!(
            handle.is_invalid(),
            "the exported CreateFileW rejects a parent path"
        );
        let error = unsafe { get_last_error() };
        assert_eq!(
            error, ERROR_PATH_NOT_FOUND.0,
            "the exported GetLastError reads the error the CreateFileW hook set"
        );

        let read_path = wide("read.dat");
        // SAFETY: the name is NUL-terminated and the optional arguments are null.
        let handle = unsafe {
            create(
                read_path.as_ptr(),
                GENERIC_READ.0,
                FILE_SHARE_READ.0,
                ptr::null(),
                OPEN_EXISTING.0,
                0,
                null_handle(),
            )
        };
        assert!(!handle.is_invalid(), "the exported read tuple opens");
        let mut buffer = [0u8; 4];
        let mut count = 0u32;
        // SAFETY: the buffer and count are live for the call.
        let ok = unsafe { read(handle, buffer.as_mut_ptr(), 4, &mut count, ptr::null_mut()) };
        assert_eq!((ok, count), (1, 4));
        assert_eq!(&buffer, b"ABCD");
        let mut overlapped = [0u64; 4];
        let mut count = 9u32;
        // SAFETY: the buffer and count are live; the overlapped storage is only inspected for nullness.
        let ok = unsafe {
            read(
                handle,
                buffer.as_mut_ptr(),
                1,
                &mut count,
                overlapped.as_mut_ptr().cast(),
            )
        };
        assert_eq!((ok, count), (0, 0));
        assert_eq!(unsafe { get_last_error() }, ERROR_NOT_SUPPORTED.0);
        assert_eq!(unsafe { close(handle) }, 1);

        let retire = wide("retire.dat");
        // SAFETY: the name is NUL-terminated.
        assert_eq!(unsafe { delete(retire.as_ptr()) }, 1);
        // SAFETY: the name is NUL-terminated and the optional arguments are null.
        let missing = unsafe {
            create(
                retire.as_ptr(),
                GENERIC_READ.0,
                FILE_SHARE_READ.0,
                ptr::null(),
                OPEN_EXISTING.0,
                0,
                null_handle(),
            )
        };
        assert!(missing.is_invalid());
        assert_eq!(unsafe { get_last_error() }, ERROR_FILE_NOT_FOUND.0);

        let mut buffer = [0u8; 1];
        let mut count = 0u32;
        // SAFETY: the buffer and count are live for the refused call.
        let ok = unsafe {
            write(
                HANDLE(ptr::dangling_mut::<c_void>()),
                buffer.as_mut_ptr(),
                1,
                &mut count,
                ptr::null_mut(),
            )
        };
        assert_eq!(ok, 0, "the exported WriteFile rejects a foreign handle");
        assert_eq!(unsafe { get_last_error() }, ERROR_INVALID_HANDLE.0);
    }

    /// Pins the file-contract roster in both directions: the kernelbase names keep their hooks, every path hook
    /// resolves under its own contract spelling, and kernelbase or the other file level never answers one.
    #[test]
    fn path_hook_rows_resolve_only_under_their_own_contracts() {
        const CONTRACT: &str = "api-ms-win-core-file-l1-1-0";

        for name in ["CreateFileW", "ReadFile", "WriteFile", "DeleteFileW"] {
            let kernelbase = lookup("kernelbase", ImportKey::Name(name));
            assert!(
                matches!(
                    kernelbase,
                    Some(RuleSource {
                        kind: RuleKind::Hle,
                        ..
                    })
                ),
                "kernelbase!{name} must resolve to one hle rule, got {kernelbase:?}"
            );
            for spelling in [
                CONTRACT,
                "API-MS-WIN-CORE-FILE-L1-1-0",
                "api-ms-win-core-file-l1-1-0.dll",
                "API-MS-WIN-CORE-FILE-L1-1-0.DLL",
            ] {
                assert_eq!(
                    lookup(spelling, ImportKey::Name(name)),
                    kernelbase,
                    "{spelling}!{name} must resolve to the same hook as under kernelbase"
                );
            }
        }

        for name in [
            "CreateDirectoryW",
            "RemoveDirectoryW",
            "GetFileAttributesW",
            "GetFileAttributesA",
            "GetFileAttributesExW",
            "SetFileAttributesW",
            "GetDiskFreeSpaceExW",
        ] {
            assert!(
                matches!(
                    lookup(CONTRACT, ImportKey::Name(name)),
                    Some(RuleSource {
                        kind: RuleKind::Hle,
                        ..
                    })
                ),
                "{CONTRACT}!{name} must resolve to its path hook"
            );
        }

        for name in [
            "CreateDirectoryW",
            "GetFileAttributesW",
            "SetFileAttributesW",
            "GetDiskFreeSpaceExW",
            "MoveFileExW",
            "FindFirstFileW",
            "FindNextFileW",
            "FindClose",
        ] {
            assert_eq!(
                lookup("kernelbase", ImportKey::Name(name)),
                None,
                "kernelbase!{name} must not resolve; its contract owns the row"
            );
        }

        for (name, address) in [
            ("FindFirstFileW", find_first_file_w as *const ()),
            ("FindNextFileW", find_next_file_w as *const ()),
            ("FindClose", find_close_w as *const ()),
        ] {
            let resolved = lookup(CONTRACT, ImportKey::Name(name));
            assert!(
                matches!(
                    resolved,
                    Some(RuleSource {
                        kind: RuleKind::Hle,
                        rule: Rule::Hle(actual),
                    }) if actual == address
                ),
                "{CONTRACT}!{name} must resolve to its find hook, got {resolved:?}"
            );
            for spelling in [
                "API-MS-WIN-CORE-FILE-L1-1-0",
                "api-ms-win-core-file-l1-1-0.dll",
                "API-MS-WIN-CORE-FILE-L1-1-0.DLL",
            ] {
                assert_eq!(
                    lookup(spelling, ImportKey::Name(name)),
                    resolved,
                    "{spelling}!{name} must resolve to the find hook"
                );
            }
        }
        assert_eq!(
            lookup(CONTRACT, ImportKey::Name("MoveFileExW")),
            None,
            "{CONTRACT}!MoveFileExW belongs to the file-l2 contract"
        );

        const FILE_L2_CONTRACT: &str = "api-ms-win-core-file-l2-1-0";
        let move_file_hook = lookup(FILE_L2_CONTRACT, ImportKey::Name("MoveFileExW"));
        assert!(
            matches!(
                move_file_hook,
                Some(RuleSource {
                    kind: RuleKind::Hle,
                    ..
                })
            ),
            "the file-l2 contract's MoveFileExW is a hook, got {move_file_hook:?}"
        );
        for spelling in [
            "API-MS-WIN-CORE-FILE-L2-1-0",
            "api-ms-win-core-file-l2-1-0.dll",
            "API-MS-WIN-CORE-FILE-L2-1-0.DLL",
        ] {
            assert_eq!(
                lookup(spelling, ImportKey::Name("MoveFileExW")),
                move_file_hook,
                "{spelling}!MoveFileExW must resolve to the move hook"
            );
        }
        assert_eq!(
            lookup(FILE_L2_CONTRACT, ImportKey::Name("CreateDirectoryW")),
            None,
            "the file-l2 contract answers MoveFileExW only"
        );

        for (dll, key) in [
            (CONTRACT, ImportKey::Name("CloseHandle")),
            (CONTRACT, ImportKey::Name("GetLastError")),
            (CONTRACT, ImportKey::Name("CreateFileA")),
            (CONTRACT, ImportKey::Name("GetFileType")),
            (
                "api-ms-win-core-file-l1-2-0",
                ImportKey::Name("CreateFile2"),
            ),
            (CONTRACT, ImportKey::Ordinal(1)),
            ("kernel32", ImportKey::Name("CloseHandle")),
        ] {
            assert_eq!(
                lookup(dll, key),
                None,
                "{dll}!{key:?} is outside the file and handle contracts"
            );
        }

        const HANDLE_CONTRACT: &str = "api-ms-win-core-handle-l1-1-0";
        let close_hook = close_handle_w as *const ();
        let handle_close = lookup(HANDLE_CONTRACT, ImportKey::Name("CloseHandle"));
        assert!(
            matches!(
                handle_close,
                Some(RuleSource {
                    kind: RuleKind::Hle,
                    rule: Rule::Hle(address),
                }) if address == close_hook
            ),
            "the handle contract's CloseHandle is the file close hook, got {handle_close:?}"
        );
        for spelling in [
            "API-MS-WIN-CORE-HANDLE-L1-1-0",
            "api-ms-win-core-handle-l1-1-0.dll",
            "API-MS-WIN-CORE-HANDLE-L1-1-0.DLL",
        ] {
            assert_eq!(
                lookup(spelling, ImportKey::Name("CloseHandle")),
                handle_close,
                "{spelling}!CloseHandle must resolve to the close hook"
            );
        }
        for name in [
            "CreateFileW",
            "ReadFile",
            "WriteFile",
            "DeleteFileW",
            "GetLastError",
        ] {
            assert_eq!(
                lookup(HANDLE_CONTRACT, ImportKey::Name(name)),
                None,
                "the handle contract answers CloseHandle only, not {name}"
            );
        }
        assert_eq!(
            lookup(HANDLE_CONTRACT, ImportKey::Ordinal(3)),
            None,
            "an ordinal from the handle contract stays unbound"
        );
    }

    fn exported_address(dll: &str, name: &str) -> *const () {
        match lookup(dll, ImportKey::Name(name)) {
            Some(RuleSource {
                kind: RuleKind::Hle,
                rule: Rule::Hle(address),
            }) => address,
            other => panic!("{dll}!{name} must resolve to one hle rule, got {other:?}"),
        }
    }

    type CreateFileWFn =
        unsafe extern "system" fn(*const u16, u32, u32, *const c_void, u32, u32, HANDLE) -> HANDLE;
    type ReadFileFn = unsafe extern "system" fn(HANDLE, *mut u8, u32, *mut u32, *mut c_void) -> i32;
    type WriteFileFn =
        unsafe extern "system" fn(HANDLE, *const u8, u32, *mut u32, *mut c_void) -> i32;
    type CloseHandleFn = unsafe extern "system" fn(HANDLE) -> i32;
    type DeleteFileWFn = unsafe extern "system" fn(*const u16) -> i32;
    type GetLastErrorFn = unsafe extern "system" fn() -> u32;

    /// Waits for the child with a fixed bound; a hung child is killed and reaped instead of blocking the runner.
    fn wait_bounded(child: &mut Child) -> ExitStatus {
        let deadline = Instant::now() + CHILD_BOUND;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let status = match child.wait() {
                        Ok(status) => status,
                        Err(error) => panic!("reaping the killed ABI child failed: {error}"),
                    };
                    panic!("the ABI child exceeded {CHILD_BOUND:?} and was killed with {status}");
                }
                Ok(None) => thread::sleep(CHILD_POLL),
                Err(error) => panic!("waiting for the ABI child failed: {error}"),
            }
        }
    }
}
