//! Synchronous KERNELBASE file hooks over the copy-on-write overlay or a read-only title tree.
//!
//! The six `kernelbase` imports (`CreateFileW`, `ReadFile`, `WriteFile`, `CloseHandle`, `DeleteFileW` and
//! `GetLastError`), four `api-ms-win-core-file-l1-1-0` file-contract names (`CreateFileW`, `ReadFile`, `WriteFile`
//! and `DeleteFileW`) and the `api-ms-win-core-handle-l1-1-0` handle contract's `CloseHandle` are bound to the
//! wrappers here in every boot. Under an overlay, a successful open keeps the
//! core's [`OverlayFile`] in a process-local registry keyed by the real synchronous Win32 handle value, so the title's
//! own handle is both the registry key and the handle the native I/O calls use. Without an overlay, reads are opened
//! natively under the title directory and every create, write and delete is refused with `ERROR_ACCESS_DENIED` before
//! the filesystem sees it. Reads and writes go through the native synchronous ABI on that handle; a close waits for
//! admitted I/O, then releases the native handle before the lease and session reference the core holds. A handle the
//! registry does not own is a caller-owned native handle and closes through the native `CloseHandle`, so routing the
//! handle contract here never closes a hook-issued handle behind the registry's back.
//!
//! The registry lock covers membership only. Each entry owns a lock that serializes I/O and close for that handle, so
//! an operation captures the entry under the registry lock and then checks its liveness under the entry lock. A closed
//! entry stays closed even if Windows later reuses its numeric handle value for a new entry.

use std::collections::HashMap;
use std::ffi::{OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use emax_hle::imports::{ImportKey, Rule, RuleKind, RuleSource};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_FILENAME_EXCED_RANGE, ERROR_GEN_FAILURE, ERROR_INVALID_HANDLE, ERROR_INVALID_NAME,
    ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
    GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    SetLastError, WIN32_ERROR,
};
use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows::Win32::Storage::FileSystem::{
    CREATE_NEW, DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED,
    FILE_SHARE_READ, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, OPEN_EXISTING,
    WRITE_DAC, WRITE_OWNER,
};
use windows::Win32::System::SystemServices::MAXIMUM_ALLOWED;

use crate::overlay::{
    Overlay, OverlayError, OverlayFile, OverlayPath, PathFault, WriteAccess, WriteDisposition,
};

/// The one hook table a dedicated host publishes for the life of the process.
static INSTALLED: OnceLock<FileHooks> = OnceLock::new();

/// How one boot serves the title's file calls.
pub(crate) enum Mode {
    /// Copy-on-write through a mounted overlay, over the overlay's base installation.
    Overlay(Overlay),
    /// Native reads under `root`, with every write refused before it reaches the installation.
    ReadOnly { root: PathBuf },
}

impl Mode {
    /// The title directory every title path is translated against.
    fn title_dir(&self) -> &Path {
        match self {
            Self::Overlay(overlay) => overlay.base(),
            Self::ReadOnly { root } => root,
        }
    }
}

/// The process-local ownership of every title handle the hooks handed out.
pub(crate) struct FileHooks {
    mode: Mode,
    registry: Mutex<HashMap<HandleKey, Arc<Entry>>>,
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
}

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
            #[cfg(test)]
            stall: Mutex::new(None),
        }
    }

    /// The title directory every title path is translated against.
    fn title_dir(&self) -> &Path {
        self.mode.title_dir()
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
        let path = match translate(raw, self.title_dir()) {
            Ok(path) => path,
            Err(refusal) => return fail_handle(refusal.win32()),
        };
        match &self.mode {
            Mode::Overlay(overlay) => {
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
    /// runs and its result and last error are returned unchanged.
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
        let path = match translate(raw, self.title_dir()) {
            Ok(path) => path,
            Err(refusal) => return fail_bool(refusal.win32()),
        };
        match &self.mode {
            Mode::Overlay(overlay) => match overlay.delete_file(&path) {
                Ok(()) => 1,
                Err(error) => {
                    let code = win32_code(&error);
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

/// Resolves the six `kernelbase` imports, four file-contract names and the handle contract's `CloseHandle` to their
/// hook addresses in every boot mode.
///
/// DLL names follow the binder's ASCII case-insensitive, optional-`.dll` convention. The file contract is
/// `api-ms-win-core-file-l1-1-0`, whose four names are `CreateFileW`, `ReadFile`, `WriteFile` and `DeleteFileW`; the
/// handle contract is `api-ms-win-core-handle-l1-1-0`, whose only answered name is `CloseHandle`. `GetLastError` stays
/// `kernelbase`-only, and no other name under the handle contract resolves. Names are compared exactly and ordinals
/// never match. Every other DLL, spelling or symbol is `None`, so the caller keeps its existing lookup and
/// unresolved-import behaviour.
pub(crate) fn lookup(dll: &str, key: ImportKey<'_>) -> Option<RuleSource> {
    let kernelbase = is_kernelbase(dll);
    let file_contract = names_dll(dll, "api-ms-win-core-file-l1-1-0");
    let handle_contract = names_dll(dll, "api-ms-win-core-handle-l1-1-0");
    if !kernelbase && !file_contract && !handle_contract {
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
        ImportKey::Name(_) | ImportKey::Ordinal(_) => return None,
    };
    Some(RuleSource {
        kind: RuleKind::Hle,
        rule: Rule::Hle(address),
    })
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

/// Maps one title path to the title-relative overlay path it names.
///
/// A path under the title's own absolute directory, or under a [`CONSOLE_DRIVES`] mount, is stripped to its
/// remainder; an already relative path is passed through. Every other root is refused with
/// [`ERROR_PATH_NOT_FOUND`](PathRefusal::win32), except a remainder the core's path validator rejects, whose own
/// code is passed through. A refusal is counted and emits one event, and no path text enters either.
pub(crate) fn translate(raw: &[u16], title_dir: &Path) -> Result<OverlayPath, PathRefusal> {
    let result = translate_inner(raw, title_dir);
    if let Err(refusal) = &result {
        record_refusal(*refusal);
    }
    result
}

fn translate_inner(raw: &[u16], title_dir: &Path) -> Result<OverlayPath, PathRefusal> {
    if let Some(remainder) = strip_title_dir(raw, title_dir) {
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

/// Maps one typed core failure to the subset's Win32 error.
fn win32_code(error: &OverlayError) -> u32 {
    match error {
        OverlayError::InvalidPath {
            fault: PathFault::TooLong,
            ..
        } => ERROR_FILENAME_EXCED_RANGE.0,
        OverlayError::InvalidPath { .. } | OverlayError::UnsupportedName { .. } => {
            ERROR_INVALID_NAME.0
        }
        OverlayError::NotFound { .. } => ERROR_FILE_NOT_FOUND.0,
        OverlayError::AlreadyExists { .. } => ERROR_FILE_EXISTS.0,
        OverlayError::Busy { .. } => ERROR_SHARING_VIOLATION.0,
        OverlayError::NotADirectory { .. } | OverlayError::NotAFile { .. } => {
            ERROR_INVALID_PARAMETER.0
        }
        OverlayError::Unsupported { .. } => ERROR_NOT_SUPPORTED.0,
        // Every I/O failure carries a Win32 code, with `ERROR_GEN_FAILURE` as the documented fallback.
        OverlayError::Io { code, .. } => u32::try_from(*code).unwrap_or(ERROR_GEN_FAILURE.0),
        OverlayError::ShortNameAlias { .. }
        | OverlayError::RootOverlap { .. }
        | OverlayError::UnsupportedBacking { .. }
        | OverlayError::BaseMismatch { .. }
        | OverlayError::UnsupportedFormat { .. }
        | OverlayError::ReparseEntry { .. }
        | OverlayError::MultiLink { .. }
        | OverlayError::StagingEntry { .. } => ERROR_ACCESS_DENIED.0,
    }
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
    use std::ffi::c_void;
    use std::fs::{self, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, IntoRawHandle};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use emax_pe::ImportEntry;
    use windows::Win32::Foundation::{GetHandleInformation, GetLastError as native_get_last_error};
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OVERLAPPED, OPEN_ALWAYS,
        TRUNCATE_EXISTING,
    };

    use crate::bind::classify_default_import;
    use crate::events::BindRule;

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
        FileHooks::new(Mode::Overlay(overlay))
    }

    fn read_only_hooks(root: &Path) -> FileHooks {
        FileHooks::new(Mode::ReadOnly {
            root: root.to_path_buf(),
        })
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
            5,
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
            refusals_before + 5,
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

    #[test]
    fn overlapped_open_is_refused() {
        let tree = TempTree::new("file-hooks-overlapped");
        tree.file("base/a.bin", b"base");
        let overlay_hooks = hooks_for(&tree);
        let read_only = read_only_hooks(&tree.dir("base"));
        let before = tree.manifest("");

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
    fn census_classifies_file_rows_as_hooks() {
        let by_name = |name: &str| ImportEntry::ByName {
            hint: 0,
            name: name.to_owned(),
        };
        for name in ["CreateFileW", "ReadFile", "WriteFile", "DeleteFileW"] {
            assert_eq!(
                classify_default_import("api-ms-win-core-file-l1-1-0", &by_name(name))
                    .expect("the census classifies the file contract"),
                BindRule::Hle,
                "the census must see the file hook for {name}"
            );
        }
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
            OPEN_ALWAYS.0,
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
        let hooks = FileHooks::new(Mode::Overlay(overlay));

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
    fn close_handle_closes_a_foreign_native_handle() {
        let tree = TempTree::new("file-hooks-foreign-close");
        let foreign_path = tree.file("base/foreign.bin", b"foreign");
        let hooks = read_only_hooks(&tree.dir("base"));
        let foreign = match std::fs::File::open(&foreign_path) {
            Ok(file) => file,
            Err(error) => panic!("opening the foreign fixture failed: {error}"),
        };
        let raw = HANDLE(foreign.into_raw_handle());

        assert_eq!(
            hooks.close_handle(raw),
            1,
            "a handle the registry never issued closes natively"
        );
        let mut flags = 0u32;
        // SAFETY: GetHandleInformation inspects the caller's handle value and writes one DWORD to `flags`.
        assert!(
            unsafe { GetHandleInformation(raw, &mut flags) }.is_err(),
            "the native close actually closed the handle"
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
            install(FileHooks::new(Mode::Overlay(overlay))),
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
            !install(FileHooks::new(Mode::Overlay(second))),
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

    #[test]
    fn core_contract_file_names_resolve_to_the_same_hooks() {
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

        for (dll, key) in [
            (CONTRACT, ImportKey::Name("CloseHandle")),
            (CONTRACT, ImportKey::Name("GetLastError")),
            (CONTRACT, ImportKey::Name("CreateFileA")),
            (CONTRACT, ImportKey::Name("FindFirstFileW")),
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

    struct TempTree {
        root: PathBuf,
    }

    impl TempTree {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0);
            let name = format!(
                "emax-file-hooks-{label}-{}-{nanos}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let root = std::env::temp_dir().join(name);
            if let Err(error) = fs::create_dir_all(&root) {
                panic!("creating the fixture tree failed: {error}");
            }
            Self { root }
        }

        fn join(&self, relative: &str) -> PathBuf {
            self.root.join(relative)
        }

        fn dir(&self, relative: &str) -> PathBuf {
            let path = self.join(relative);
            if let Err(error) = fs::create_dir_all(&path) {
                panic!("creating {} failed: {error}", path.display());
            }
            path
        }

        fn file(&self, relative: &str, bytes: &[u8]) -> PathBuf {
            let path = self.join(relative);
            if let Some(parent) = path.parent()
                && let Err(error) = fs::create_dir_all(parent)
            {
                panic!("creating {} failed: {error}", parent.display());
            }
            if let Err(error) = fs::write(&path, bytes) {
                panic!("writing {} failed: {error}", path.display());
            }
            path
        }

        fn read(&self, relative: &str) -> Vec<u8> {
            let path = self.join(relative);
            match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => panic!("reading {} failed: {error}", path.display()),
            }
        }

        fn manifest(&self, relative: &str) -> Vec<(String, Option<Vec<u8>>)> {
            manifest(&self.join(relative))
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            remove_tree(&self.root);
        }
    }

    fn remove_tree(path: &Path) {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return;
        };
        let reparse = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
        if metadata.is_dir() && !reparse {
            if let Ok(children) = fs::read_dir(path) {
                for child in children.flatten() {
                    remove_tree(&child.path());
                }
            }
            let _ = fs::remove_dir(path);
        } else if metadata.is_dir() {
            let _ = fs::remove_dir(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }

    fn manifest(root: &Path) -> Vec<(String, Option<Vec<u8>>)> {
        let mut entries = Vec::new();
        collect(root, root, &mut entries);
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries
    }

    fn collect(root: &Path, directory: &Path, entries: &mut Vec<(String, Option<Vec<u8>>)>) {
        let Ok(children) = fs::read_dir(directory) else {
            return;
        };
        for child in children.flatten() {
            let path = child.path();
            let attributes = fs::symlink_metadata(&path)
                .map(|metadata| metadata.file_attributes())
                .unwrap_or(0);
            let relative = path.strip_prefix(root).unwrap_or(path.as_path());
            let name = relative.to_string_lossy().replace('/', "\\");
            if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                entries.push((name, None));
            } else if path.is_dir() {
                entries.push((name, None));
                collect(root, &path, entries);
            } else {
                entries.push((name, fs::read(&path).ok()));
            }
        }
    }
}
