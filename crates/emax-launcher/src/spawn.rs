//! Windows child and IPC ownership for one title launch.
//!
//! The launcher creates every channel before it starts the host: one dedicated manifest pipe, one unnamed page-file
//! section for the fixed runtime snapshot, and one bounded pipe each for stdout and stderr. The host is started by
//! absolute path with an explicit `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, so exactly those handles cross into the child.
//! Every end the parent does not need is closed as soon as the child owns it, the readers stop on a cancellation flag
//! rather than waiting for an EOF a leaked writer could withhold, and the snapshot is mapped only after the child was
//! confirmed terminated.

use std::ffi::{OsStr, OsString, c_void};
use std::fmt;
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use emax_loader::events::{MAX_WIRE_BYTES, ManifestFrame};
use emax_loader::exit::{RuntimeCounters, RuntimeSnapshot, SNAPSHOT_BYTES, SNAPSHOT_WORDS};
use emax_loader::run::{ManifestSink, ManifestSinkError, WireBudget};

use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, INVALID_HANDLE_VALUE, WAIT_EVENT,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, FILE_MAP_READ, MapViewOfFile, PAGE_READWRITE,
    UnmapViewOfFile,
};
use windows::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};
use windows::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::protocol::{ChildStatus, ManifestDecode, TIMEOUT_EXIT_CODE};

/// The one registered launch-protocol variable: it names the private descriptor and is scrubbed before native code.
pub const BOOTSTRAP_VARIABLE: &str = crate::boot::BOOTSTRAP_VARIABLE;
/// How much of a diagnostic stream a run retains: the first 4 KiB, the same bound [`crate::run`]'s `host_message`
/// scans when it builds the one-line diagnostic for the report and the launcher's stderr.
pub const CAPTURE_LIMIT: usize = 4096;
/// After cancellation, a reader drains at most this many already-buffered bytes and then reports end of stream. It
/// bounds `finish`'s join when a leaked descendant keeps writing the inherited pipe; without it the reader would never
/// observe cancellation because bytes are always available.
const POST_CANCEL_BYTES: usize = 64 * 1024;
/// How often a reader checks its cancellation flag and the pipe. Small enough that a lost writer cannot delay
/// shutdown, large enough that four idle readers stay cheap.
const POLL_INTERVAL: Duration = Duration::from_millis(2);
/// How long the parent gives a child it terminated to be confirmed gone. `TerminateProcess` takes effect in
/// milliseconds in practice; a wait that cannot confirm termination within this grace reports an unconfirmed timeout
/// rather than blocking on an infinite wait.
const CLEANUP_GRACE: Duration = Duration::from_secs(5);

/// A handle this process owns and closes exactly once.
#[derive(Debug)]
pub struct OwnedHandle(HANDLE);

impl OwnedHandle {
    /// Takes ownership of a raw handle.
    ///
    /// # Safety
    ///
    /// `handle` must be an open handle this process owns, it must be the only value that will close it, and it must
    /// not be a pseudo-handle such as `INVALID_HANDLE_VALUE`.
    pub(crate) unsafe fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }

    /// The value the child sees for this handle. Handles inherited through a handle list keep their values.
    pub fn value(&self) -> u64 {
        self.0.0 as usize as u64
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: this value is the only owner of the handle, so it is closed exactly once here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Both ends of one anonymous pipe.
#[derive(Debug)]
pub struct AnonymousPipe {
    pub reader: OwnedHandle,
    pub writer: OwnedHandle,
}

/// Creates a pipe whose writer may cross into the child and whose reader stays here.
pub fn anonymous_pipe() -> io::Result<AnonymousPipe> {
    let attributes = inheritable();
    let mut reader = HANDLE::default();
    let mut writer = HANDLE::default();
    // SAFETY: the attributes are a valid SECURITY_ATTRIBUTES with its length set, and both slots are valid out values
    // for the two handles `CreatePipe` returns.
    unsafe { CreatePipe(&mut reader, &mut writer, Some(&attributes), 0) }.map_err(last_error)?;
    // SAFETY: `CreatePipe` just returned these two fresh handles; each is wrapped exactly once, below and here.
    let reader = unsafe { OwnedHandle::new(reader) };
    // The child must not inherit the parent's read end: only the writer is on the handle list. `CreatePipe` marks both
    // ends inheritable because the attributes apply to the pair.
    clear_inheritance(reader.raw())?;
    // SAFETY: the second fresh handle from `CreatePipe`, owned by this value alone.
    let writer = unsafe { OwnedHandle::new(writer) };
    Ok(AnonymousPipe { reader, writer })
}

/// The read end of the NUL device, marked inheritable so it can be listed as the child's stdin. The child gets an
/// empty input stream instead of the launcher's own stdin.
pub fn null_input() -> io::Result<OwnedHandle> {
    let name: Vec<u16> = "NUL\0".encode_utf16().collect();
    // SAFETY: `name` is a NUL-terminated UTF-16 literal, and every other argument is a documented default for opening
    // an existing device.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            windows::Win32::Foundation::GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(last_error)?;
    // SAFETY: `CreateFileW` just returned a fresh handle this function owns; it is wrapped exactly once.
    let handle = unsafe { OwnedHandle::new(handle) };
    set_inheritable(handle.raw())?;
    Ok(handle)
}

/// The fixed, unnamed page-file-backed section the host writes counters and the terminal word into.
#[derive(Debug)]
pub struct SnapshotSection {
    handle: OwnedHandle,
    bytes: usize,
}

impl SnapshotSection {
    /// Creates the fixed mapping at exactly [`SNAPSHOT_BYTES`], zero-filled by the kernel and inheritable.
    pub fn create() -> io::Result<Self> {
        let attributes = inheritable();
        let size = SNAPSHOT_BYTES as u64;
        // SAFETY: the attributes are valid, `INVALID_HANDLE_VALUE` selects the page file, and the two size halves are
        // the fixed mapping's length, which fits a 64-bit value.
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&attributes),
                PAGE_READWRITE,
                (size >> 32) as u32,
                size as u32,
                PCWSTR::null(),
            )
        }
        .map_err(last_error)?;
        // SAFETY: `CreateFileMappingW` just returned a fresh section handle owned here alone.
        let handle = unsafe { OwnedHandle::new(handle) };
        Ok(Self {
            handle,
            bytes: SNAPSHOT_BYTES,
        })
    }

    pub fn handle(&self) -> HANDLE {
        self.handle.raw()
    }

    pub fn value(&self) -> u64 {
        self.handle.value()
    }

    /// Clears the inherit flag the child's copy no longer needs, so a descendant the title starts does not inherit the
    /// whole counter bank.
    pub fn clear_inheritance(&self) -> io::Result<()> {
        clear_inheritance(self.handle.raw())
    }

    /// Reads the terminal word and the first `rows` counters. Only called after the child was confirmed terminated.
    pub fn snapshot(&self, rows: u32) -> Option<RuntimeSnapshot> {
        // A section of any other length is not the fixed layout, so it is refused before a view exists and there is no
        // early return after a mapping.
        if self.bytes != SNAPSHOT_BYTES {
            return None;
        }
        // SAFETY: the section is exactly SNAPSHOT_BYTES long and page-aligned, so the view starts on an 8-byte boundary
        // and the whole fixed layout is addressable.
        let view = unsafe { MapViewOfFile(self.handle.raw(), FILE_MAP_READ, 0, 0, self.bytes) };
        if view.Value.is_null() {
            return None;
        }
        // SAFETY: the view is SNAPSHOT_BYTES long, 64 KiB aligned and mapped once by this call; every word is only
        // read or updated atomically, so a slice of AtomicU64 is the right view of it.
        let words =
            unsafe { std::slice::from_raw_parts(view.Value.cast::<AtomicU64>(), SNAPSHOT_WORDS) };
        let snapshot = RuntimeCounters::new(words).and_then(|counters| counters.snapshot(rows));
        // SAFETY: the snapshot copied every value it read, so no reference into the view outlives this unmap, and
        // this view is unmapped exactly once.
        unsafe {
            let _ = UnmapViewOfFile(view);
        }
        snapshot
    }
}

/// Maps the host's inherited snapshot section for its whole process lifetime and returns the fixed words.
pub fn map_snapshot(handle: u64, bytes: u64) -> io::Result<&'static [AtomicU64]> {
    if bytes != SNAPSHOT_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the snapshot section is not the fixed layout",
        ));
    }
    let raw = usize::try_from(handle).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the snapshot handle is not a value",
        )
    })?;
    if raw == 0 || raw == usize::MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the snapshot handle is not an object",
        ));
    }
    let handle = HANDLE(raw as *mut c_void);
    // SAFETY: the descriptor's handle is the launcher's inherited section and this process is its only user; the view
    // is the fixed length and page-aligned, and it is never unmapped.
    let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, SNAPSHOT_BYTES) };
    if view.Value.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above; the words are a fixed 8-byte-aligned array of atomics living until process exit.
    let words =
        unsafe { std::slice::from_raw_parts(view.Value.cast::<AtomicU64>(), SNAPSHOT_WORDS) };
    Ok(words)
}

/// Clears the inherit flag on an inherited handle the host has taken over, so a descendant the title starts cannot
/// inherit it. The descriptor's handle value must name this process's copy.
pub fn clear_inherited(handle: u64) -> io::Result<()> {
    let raw = usize::try_from(handle)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the handle is not a value"))?;
    if raw == 0 || raw == usize::MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the handle is not an object",
        ));
    }
    clear_inheritance(HANDLE(raw as *mut c_void))
}

/// The curated environment the host is started with: sorted, minimal, and carrying exactly one bootstrap variable.
#[derive(Debug)]
pub struct Environment {
    vars: Vec<(OsString, OsString)>,
}

impl Environment {
    /// Builds the child environment. Nothing is inherited: the system root and its `System32` search path, the run's
    /// private scratch as temp, and the descriptor path.
    pub fn minimal(system_root: &OsStr, scratch: &Path, bootstrap: &Path) -> Self {
        let system32 = Path::new(system_root).join("System32");
        let mut vars = vec![
            (
                OsString::from(BOOTSTRAP_VARIABLE),
                bootstrap.as_os_str().to_os_string(),
            ),
            (OsString::from("PATH"), system32.into_os_string()),
            (OsString::from("SystemRoot"), system_root.to_os_string()),
            (OsString::from("TEMP"), scratch.as_os_str().to_os_string()),
            (OsString::from("TMP"), scratch.as_os_str().to_os_string()),
        ];
        vars.sort_by_key(|(name, _)| name.to_string_lossy().to_uppercase());
        Self { vars }
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.vars.iter().filter_map(|(name, _)| name.to_str())
    }

    /// A variable's value, matched the way Windows matches environment names.
    pub fn get(&self, name: &str) -> Option<&OsStr> {
        self.vars
            .iter()
            .find(|(candidate, _)| candidate.to_string_lossy().eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_os_str())
    }

    /// The block `CreateProcessW` takes with `CREATE_UNICODE_ENVIRONMENT`: `NAME=VALUE\0` per entry and one extra
    /// terminating NUL.
    pub fn block(&self) -> Result<Vec<u16>, EnvironmentError> {
        let mut block = Vec::new();
        for (name, value) in &self.vars {
            let Some(name) = name.to_str() else {
                return Err(EnvironmentError::NotUnicode);
            };
            if name.contains('=') || name.contains('\0') {
                return Err(EnvironmentError::MalformedName);
            }
            block.extend(name.encode_utf16());
            block.push(u16::from(b'='));
            for unit in value.encode_wide() {
                if unit == 0 {
                    return Err(EnvironmentError::EmbeddedNul);
                }
                block.push(unit);
            }
            block.push(0);
        }
        block.push(0);
        Ok(block)
    }
}

/// Why the curated environment cannot be encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvironmentError {
    /// A name is not text this block can carry.
    NotUnicode,
    /// A name holds `=` or a NUL.
    MalformedName,
    /// A value holds a NUL, which would end its entry early.
    EmbeddedNul,
}

impl fmt::Display for EnvironmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotUnicode => f.write_str("an environment name is not Unicode"),
            Self::MalformedName => f.write_str("an environment name holds '=' or NUL"),
            Self::EmbeddedNul => f.write_str("an environment value holds NUL"),
        }
    }
}

impl std::error::Error for EnvironmentError {}

/// Removes the bootstrap variable from this process before any title code can read it.
///
/// # Safety
///
/// `std::env::remove_var` is unsafe because the process environment is not thread-safe. The caller must guarantee
/// that no other thread reads or writes the environment concurrently: call it once on the host's startup thread,
/// before any thread or native title code exists.
pub unsafe fn scrub_bootstrap() {
    // SAFETY: the caller's contract above places this call before any thread that could touch the environment.
    unsafe { std::env::remove_var(BOOTSTRAP_VARIABLE) };
}

/// Builds one Win32 command line: the program and every argument, quoted by the rules the C runtime and `std` use to
/// parse it. The launcher owns this because it hands `CreateProcessW` a mutable line, and the title's own arguments
/// travel on it.
pub fn quote_command_line(program: &Path, args: &[OsString]) -> Vec<u16> {
    let mut line = Vec::new();
    append_quoted(&mut line, program.as_os_str());
    for arg in args {
        line.push(u16::from(b' '));
        append_quoted(&mut line, arg);
    }
    line.push(0);
    line
}

/// True when a value holds an embedded NUL, which no Win32 command line can carry.
fn contains_nul(value: &OsStr) -> bool {
    value.encode_wide().any(|unit| unit == 0)
}

fn append_quoted(line: &mut Vec<u16>, value: &OsStr) {
    let needs_quotes = value.is_empty()
        || value.encode_wide().any(|unit| {
            unit == u16::from(b' ') || unit == u16::from(b'\t') || unit == u16::from(b'"')
        });
    if !needs_quotes {
        line.extend(value.encode_wide());
        return;
    }
    line.push(u16::from(b'"'));
    let mut backslashes = 0;
    for unit in value.encode_wide() {
        if unit == u16::from(b'\\') {
            backslashes += 1;
        } else if unit == u16::from(b'"') {
            line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes * 2 + 1));
            line.push(u16::from(b'"'));
            backslashes = 0;
        } else {
            line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes));
            backslashes = 0;
            line.push(unit);
        }
    }
    line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes * 2));
    line.push(u16::from(b'"'));
}

/// One run's inherited handles, before the child exists.
pub struct SpawnRequest<'a> {
    /// The host executable, absolute.
    pub host: &'a Path,
    /// The canonical working directory, the run's own scratch directory.
    pub cwd: &'a Path,
    /// The title's arguments, which follow the host's `--` separator.
    pub title_args: &'a [OsString],
    pub environment: &'a Environment,
    pub stdin: OwnedHandle,
    pub stdout: AnonymousPipe,
    pub stderr: AnonymousPipe,
    pub manifest: AnonymousPipe,
    pub snapshot: SnapshotSection,
}

/// A started host: its process, its four readers and the snapshot section the parent keeps for the post-mortem read.
pub struct Child {
    process: OwnedHandle,
    stdout: Capture,
    stderr: Capture,
    manifest: ManifestCapture,
    snapshot: SnapshotSection,
}

/// Everything the child left behind, after confirmed termination.
pub struct ChildOutcome {
    pub status: ChildStatus,
    pub manifest: ManifestDecode,
    pub stdout: Captured,
    pub stderr: Captured,
    pub snapshot: Option<RuntimeSnapshot>,
}

impl Child {
    /// Waits for the child with a deadline, terminates it when the deadline expires, cancels the readers, and only
    /// then maps the snapshot. `rows` reads the manifest's own import count, so the snapshot is copied with exactly
    /// the counters the frozen manifest declared (or as many as the evidence holds when it never finished).
    pub fn wait_and_collect(
        self,
        timeout: Duration,
        rows: impl FnOnce(&ManifestDecode) -> u32,
    ) -> ChildOutcome {
        self.wait_and_collect_with(timeout, rows, &Win32Process)
    }

    /// The body of [`Child::wait_and_collect`], with the process operations behind a seam so a test can script a
    /// termination that is not confirmed and one that is.
    fn wait_and_collect_with(
        self,
        timeout: Duration,
        rows: impl FnOnce(&ManifestDecode) -> u32,
        ops: &impl ProcessOps,
    ) -> ChildOutcome {
        let Self {
            process,
            stdout,
            stderr,
            manifest,
            snapshot,
        } = self;
        let status = wait_and_terminate(&process, timeout, ops);
        let manifest = manifest.finish();
        let stdout = stdout.finish();
        let stderr = stderr.finish();
        let rows = rows(&manifest);
        let snapshot = match status {
            ChildStatus::Exited { .. } | ChildStatus::TimedOut { code: Some(_) } => {
                snapshot.snapshot(rows)
            }
            // No confirmed termination means the host may still be writing; the counter bank is not read.
            ChildStatus::TimedOut { code: None } | ChildStatus::Unobserved => None,
        };
        drop(process);
        ChildOutcome {
            status,
            manifest,
            stdout,
            stderr,
            snapshot,
        }
    }
}

/// Starts the host. Every child end is closed here, as soon as `CreateProcessW` accepted the process.
pub fn spawn(request: SpawnRequest<'_>) -> Result<Child, SpawnError> {
    let SpawnRequest {
        host,
        cwd,
        title_args,
        environment,
        stdin,
        stdout,
        stderr,
        manifest,
        snapshot,
    } = request;

    let mut arguments = Vec::with_capacity(title_args.len() + 1);
    arguments.push(OsString::from("--"));
    arguments.extend_from_slice(title_args);
    // A NUL cannot appear in a Win32 command line: the C runtime would see the argument end there and silently run a
    // different title command line. Reject it typed instead of truncating.
    if title_args.iter().any(|argument| contains_nul(argument)) {
        return Err(SpawnError::EmbeddedNul);
    }
    let mut command = quote_command_line(host, &arguments);
    let application: Vec<u16> = host.as_os_str().encode_wide().chain([0]).collect();
    let directory: Vec<u16> = cwd.as_os_str().encode_wide().chain([0]).collect();
    let mut block = environment.block()?;
    let handles = [
        stdin.raw(),
        stdout.writer.raw(),
        stderr.writer.raw(),
        manifest.writer.raw(),
        snapshot.handle(),
    ];
    // Every handle on the list must be inheritable, and only listed handles cross.
    let attribute_list = AttributeList::new(&handles)?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = stdin.raw();
    startup.StartupInfo.hStdOutput = stdout.writer.raw();
    startup.StartupInfo.hStdError = stderr.writer.raw();
    startup.lpAttributeList = attribute_list.pointer();

    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: the application name and working directory are NUL-terminated buffers alive across the call, the
    // command line is a mutable NUL-terminated buffer, the environment is the sorted block built above, the startup
    // information is a `STARTUPINFOEXW` whose `cb` covers it and whose attribute list was initialised, `bInheritHandles`
    // is true so the handle list is honoured, and `process` is a valid out value. Every handle in the list is
    // inheritable and belongs to this process.
    let created = unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            true,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            Some(block.as_mut_ptr() as *const c_void),
            PCWSTR(directory.as_ptr()),
            &startup.StartupInfo,
            &mut process,
        )
    };
    // The list must be deleted whether or not the process was created.
    drop(attribute_list);
    created.map_err(|source| SpawnError::Windows {
        what: "create the host process",
        source,
    })?;
    // The thread handle is not used: the host runs one entry thread and the launcher only waits for the process.
    // SAFETY: `hThread` is a handle this call owns and no other value holds.
    unsafe {
        let _ = CloseHandle(process.hThread);
    }
    // SAFETY: `hProcess` is the fresh process handle `CreateProcessW` returned and nothing else owns it.
    let process = unsafe { OwnedHandle::new(process.hProcess) };

    // The child owns its ends now. Closing ours is what lets a normal child's manifest reach EOF; the readers also do
    // not depend on it, so a leaked writer cannot hold shutdown either way.
    drop(stdin);
    let AnonymousPipe {
        reader: stdout_reader,
        writer: stdout_writer,
    } = stdout;
    let AnonymousPipe {
        reader: stderr_reader,
        writer: stderr_writer,
    } = stderr;
    let AnonymousPipe {
        reader: manifest_reader,
        writer: manifest_writer,
    } = manifest;
    drop(stdout_writer);
    drop(stderr_writer);
    drop(manifest_writer);
    if let Err(source) = snapshot.clear_inheritance() {
        terminate_quietly(&process);
        return Err(SpawnError::Io {
            what: "clear the snapshot's inherit flag",
            source,
        });
    }

    // A failed reader thread must not leave the host running unobserved: end it and report the typed error.
    let stdout = match Capture::start(stdout_reader) {
        Ok(capture) => capture,
        Err(source) => {
            terminate_quietly(&process);
            return Err(SpawnError::Io {
                what: "start the stdout reader",
                source,
            });
        }
    };
    let stderr = match Capture::start(stderr_reader) {
        Ok(capture) => capture,
        Err(source) => {
            terminate_quietly(&process);
            return Err(SpawnError::Io {
                what: "start the stderr reader",
                source,
            });
        }
    };
    let manifest = match ManifestCapture::start(manifest_reader) {
        Ok(capture) => capture,
        Err(source) => {
            terminate_quietly(&process);
            return Err(SpawnError::Io {
                what: "start the manifest reader",
                source,
            });
        }
    };

    Ok(Child {
        process,
        stdout,
        stderr,
        manifest,
        snapshot,
    })
}

/// Ends a host that started but whose launcher-side setup failed, and reaps it.
fn terminate_quietly(process: &OwnedHandle) {
    // SAFETY: `process` is the handle `CreateProcessW` returned and carries PROCESS_TERMINATE; the bounded wait reaps
    // the terminated process.
    unsafe {
        let _ = TerminateProcess(process.raw(), emax_loader::ExitCode::LoaderFailed as u32);
        let _ = WaitForSingleObject(process.raw(), 5000);
    }
}

/// The wait duration in the API's milliseconds. `u32::MAX` is `INFINITE`, which is not a deadline, so a timeout at or
/// above it is clamped to the largest finite wait; a zero duration still waits one millisecond.
fn wait_millis(timeout: Duration) -> u32 {
    u32::try_from(timeout.as_millis())
        .unwrap_or(u32::MAX)
        .clamp(1, u32::MAX - 1)
}

/// The process operations a timed wait needs. [`Win32Process`] is the real one; a test scripts a failed or delayed
/// termination so neither needs a process that ignores `TerminateProcess`.
trait ProcessOps {
    fn wait(&self, process: HANDLE, millis: u32) -> WAIT_EVENT;
    fn terminate(&self, process: HANDLE, code: u32);
    fn exit_code(&self, process: HANDLE) -> u32;
}

/// The real Win32 process operations.
struct Win32Process;

impl ProcessOps for Win32Process {
    fn wait(&self, process: HANDLE, millis: u32) -> WAIT_EVENT {
        // SAFETY: `process` is the handle `CreateProcessW` returned; a wait only reads its state.
        unsafe { WaitForSingleObject(process, millis) }
    }

    fn terminate(&self, process: HANDLE, code: u32) {
        // SAFETY: the handle carries PROCESS_TERMINATE, and the code is the launcher's reserved timeout status.
        let _ = unsafe { TerminateProcess(process, code) };
    }

    fn exit_code(&self, process: HANDLE) -> u32 {
        let mut code = 0u32;
        // SAFETY: `process` is a valid handle and `code` is a valid out value.
        unsafe { GetExitCodeProcess(process, &mut code) }.ok();
        code
    }
}

/// Waits with a deadline; on timeout the child is terminated and given [`CLEANUP_GRACE`] to be confirmed gone. The
/// timeout is the observation; a cleanup wait that cannot confirm termination withholds the code, so the snapshot is
/// not read.
fn wait_and_terminate(
    process: &OwnedHandle,
    timeout: Duration,
    ops: &impl ProcessOps,
) -> ChildStatus {
    let waited = ops.wait(process.raw(), wait_millis(timeout));
    if waited == WAIT_OBJECT_0 {
        return ChildStatus::Exited {
            code: ops.exit_code(process.raw()),
        };
    }
    if waited == WAIT_TIMEOUT {
        ops.terminate(process.raw(), TIMEOUT_EXIT_CODE);
        let reaped = ops.wait(process.raw(), wait_millis(CLEANUP_GRACE));
        return ChildStatus::TimedOut {
            code: if reaped == WAIT_OBJECT_0 {
                Some(ops.exit_code(process.raw()))
            } else {
                None
            },
        };
    }
    ChildStatus::Unobserved
}

/// A bounded copy of one diagnostic stream, plus how much was read in total.
#[derive(Debug, Default)]
pub struct Captured {
    bytes: Vec<u8>,
    total: u64,
}

impl Captured {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Every byte the child wrote, including the ones beyond [`CAPTURE_LIMIT`].
    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn truncated(&self) -> bool {
        self.total > self.bytes.len() as u64
    }

    fn push(&mut self, chunk: &[u8], limit: usize) {
        self.total = self.total.saturating_add(chunk.len() as u64);
        let room = limit.saturating_sub(self.bytes.len());
        if room > 0 {
            self.bytes
                .extend_from_slice(&chunk[..chunk.len().min(room)]);
        }
    }
}

/// A reader thread for stdout or stderr. Cancelling it is a flag, so a writer that outlives the child never blocks
/// the launcher.
struct Capture {
    _reader: OwnedHandle,
    cancel: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<Captured>>,
}

impl Capture {
    fn start(reader: OwnedHandle) -> io::Result<Self> {
        let raw = reader.raw().0 as usize;
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let thread = std::thread::Builder::new()
            .name("emax-capture".to_owned())
            .spawn(move || drain(raw, &flag, CAPTURE_LIMIT))?;
        Ok(Self {
            _reader: reader,
            cancel,
            thread: Some(thread),
        })
    }

    fn finish(mut self) -> Captured {
        self.cancel.store(true, Ordering::Release);
        match self.thread.take() {
            Some(thread) => thread.join().unwrap_or_default(),
            None => Captured::default(),
        }
    }

    /// Cancels and joins the reader, if it is still running. `finish` consumes the joined result; `Drop` uses this
    /// when a capture was started but the child never reached `finish` (a later reader failed to start).
    fn stop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // Join before `_reader` drops: the thread only holds the raw handle value, so closing the handle first would
        // let a detached reader use a closed or reused value.
        self.stop();
    }
}

/// The manifest reader thread: the decoder itself runs there, so the parent drains the pipe while it waits.
struct ManifestCapture {
    _reader: OwnedHandle,
    cancel: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<ManifestDecode>>,
}

impl ManifestCapture {
    fn start(reader: OwnedHandle) -> io::Result<Self> {
        let raw = reader.raw().0 as usize;
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let thread = std::thread::Builder::new()
            .name("emax-manifest".to_owned())
            .spawn(move || {
                let mut reader = PipeReader::new(raw, Arc::clone(&flag));
                let decode = crate::protocol::decode_manifest(&mut reader);
                // The decoder stops at its first fault. Keep draining the pipe afterwards: the host may still be
                // writing a larger manifest, and a full pipe would block it until the parent's deadline. The bytes
                // are discarded; the fault and the evidence before it are already in `decode`.
                drain_after_fault(&mut reader);
                decode
            })?;
        Ok(Self {
            _reader: reader,
            cancel,
            thread: Some(thread),
        })
    }

    fn finish(mut self) -> ManifestDecode {
        self.cancel.store(true, Ordering::Release);
        match self.thread.take() {
            Some(thread) => thread.join().unwrap_or_default(),
            None => ManifestDecode::default(),
        }
    }

    /// Cancels and joins the manifest decoder, if it is still running.
    fn stop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ManifestCapture {
    fn drop(&mut self) {
        // Join before `_reader` drops: the decoder only holds the raw handle value.
        self.stop();
    }
}

/// `Read` over an inherited pipe. When no bytes are available it polls. Once cancellation is requested it drains at
/// most [`POST_CANCEL_BYTES`] bytes that were already buffered and then reports end of stream, so a descendant that
/// keeps writing the inherited pipe cannot keep a `finish` join alive after the host is gone.
struct PipeReader {
    raw: usize,
    cancel: Arc<AtomicBool>,
    /// Bytes still readable after cancellation was first observed; zero once the bound is spent.
    post_cancel: usize,
}

impl PipeReader {
    fn new(raw: usize, cancel: Arc<AtomicBool>) -> Self {
        Self {
            raw,
            cancel,
            post_cancel: POST_CANCEL_BYTES,
        }
    }
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let pipe = HANDLE(self.raw as *mut c_void);
        let mut cancelled = false;
        loop {
            let mut available = 0u32;
            // SAFETY: `PeekNamedPipe` only queries the buffer state of a handle this reader owns.
            if unsafe { PeekNamedPipe(pipe, None, 0, None, Some(&mut available), None) }.is_err() {
                return Ok(0);
            }
            if !cancelled && self.cancel.load(Ordering::Acquire) {
                cancelled = true;
            }
            // Cancellation is honoured after the bytes already in the pipe: the final diagnostic line must still be
            // read, but a writer that keeps refilling the pipe must not keep this reader alive.
            if cancelled && (available == 0 || self.post_cancel == 0) {
                return Ok(0);
            }
            if available == 0 {
                std::thread::sleep(POLL_INTERVAL);
                continue;
            }
            let mut want = (available as usize).min(out.len());
            if cancelled {
                want = want.min(self.post_cancel);
            }
            let mut read = 0u32;
            // SAFETY: `out[..want]` is a valid mutable buffer and `read` a valid out value.
            match unsafe { ReadFile(pipe, Some(&mut out[..want]), Some(&mut read), None) } {
                Ok(()) if read > 0 => {
                    if cancelled {
                        self.post_cancel = self.post_cancel.saturating_sub(read as usize);
                    }
                    return Ok(read as usize);
                }
                _ => return Ok(0),
            }
        }
    }
}

/// After the decoder accepts no more frames, keep the manifest pipe empty until the writer closes or the run is
/// cancelled. The decoder's own read ends at its first fault; without this a host writing a larger manifest would
/// stall on a full pipe until the deadline.
fn drain_after_fault(reader: &mut PipeReader) {
    let mut discard = [0u8; 8192];
    loop {
        match reader.read(&mut discard) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// Drains one diagnostic pipe until it breaks, the child exits or the reader is cancelled, keeping a bounded prefix.
/// Cancellation is honoured after a bounded post-cancel drain, so bytes already in the pipe are read (the final
/// diagnostic line survives) while a writer that keeps refilling the pipe cannot extend the join forever.
fn drain(raw: usize, cancel: &AtomicBool, limit: usize) -> Captured {
    let pipe = HANDLE(raw as *mut c_void);
    let mut captured = Captured::default();
    let mut buffer = [0u8; 8192];
    let mut cancelled = false;
    let mut post_cancel = POST_CANCEL_BYTES;
    loop {
        let mut available = 0u32;
        // SAFETY: `PeekNamedPipe` only queries the buffer state of a handle this reader owns.
        if unsafe { PeekNamedPipe(pipe, None, 0, None, Some(&mut available), None) }.is_err() {
            return captured;
        }
        if !cancelled && cancel.load(Ordering::Acquire) {
            cancelled = true;
        }
        if cancelled && (available == 0 || post_cancel == 0) {
            return captured;
        }
        if available == 0 {
            std::thread::sleep(POLL_INTERVAL);
            continue;
        }
        let mut want = (available as usize).min(buffer.len());
        if cancelled {
            want = want.min(post_cancel);
        }
        let mut read = 0u32;
        // SAFETY: `buffer[..want]` is a valid mutable buffer and `read` a valid out value.
        match unsafe { ReadFile(pipe, Some(&mut buffer[..want]), Some(&mut read), None) } {
            Ok(()) if read > 0 => {
                captured.push(&buffer[..read as usize], limit);
                if cancelled {
                    post_cancel = post_cancel.saturating_sub(read as usize);
                }
            }
            _ => return captured,
        }
    }
}

/// Writes the v2 startup manifest to the inherited pipe and closes it when the startup phase ends.
pub struct PipeManifest {
    pipe: Mutex<ManifestPipe>,
}

/// The write end and the stream's running wire charge under one lock, so a frame is charged and written as one step.
struct ManifestPipe {
    file: Option<std::fs::File>,
    wire: WireBudget,
}

impl PipeManifest {
    /// Takes ownership of the manifest write handle. The launcher's descriptor names this process's inherited write end
    /// of its manifest pipe; a test may pass any writable file it alone owns.
    ///
    /// # Safety
    ///
    /// `handle` must be an open, writable handle this process owns, it must not be used by any other value, and it must
    /// be closed exactly once (when the returned value finishes or drops).
    pub unsafe fn new(handle: u64) -> io::Result<Self> {
        // SAFETY: the caller's contract above is this constructor's contract.
        let file = unsafe { manifest_file(handle) }?;
        Ok(Self::from_file(file, MAX_WIRE_BYTES))
    }

    /// A sink over `file` with the wire limit named: [`Self::new`] passes the production cap, and a test can put the
    /// boundary under a small stream.
    fn from_file(file: std::fs::File, wire_limit: u64) -> Self {
        Self {
            pipe: Mutex::new(ManifestPipe {
                file: Some(file),
                wire: WireBudget::new(wire_limit),
            }),
        }
    }
}

/// The manifest write handle as a `File`, after checking the descriptor named a real handle value.
///
/// # Safety
///
/// `handle` must be an open, writable handle this process owns, it must not be used by any other value, and it must be
/// closed exactly once by the returned `File`.
unsafe fn manifest_file(handle: u64) -> io::Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle;
    let raw = usize::try_from(handle).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the manifest handle is not a value",
        )
    })?;
    if raw == 0 || raw == usize::MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the manifest handle is not an object",
        ));
    }
    // SAFETY: the caller guarantees the handle is this process's inherited write end of the manifest pipe and that no
    // other value owns it, so this File is its only owner and closes it exactly once.
    Ok(unsafe { std::fs::File::from_raw_handle(raw as *mut c_void) })
}

impl ManifestSink for PipeManifest {
    fn frame(&self, frame: &ManifestFrame) -> Result<(), ManifestSinkError> {
        let line = frame.to_json_line().map_err(ManifestSinkError::Encode)?;
        let mut pipe = self.pipe.lock().unwrap_or_else(PoisonError::into_inner);
        let ManifestPipe { file, wire } = &mut *pipe;
        let Some(writer) = file.as_mut() else {
            return Err(ManifestSinkError::Closed);
        };
        wire.charge(line.len())?;
        let written = writer
            .write_all(line.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .and_then(|()| writer.flush());
        if written.is_err() {
            // The launcher stopped reading: the manifest is already damaged evidence, so stop writing to a closed
            // pipe instead of retrying for every row.
            *file = None;
            return Err(ManifestSinkError::Closed);
        }
        Ok(())
    }

    fn finish(&self) {
        let mut pipe = self.pipe.lock().unwrap_or_else(PoisonError::into_inner);
        pipe.file = None;
    }
}

fn inheritable() -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: BOOL(1),
    }
}

fn clear_inheritance(handle: HANDLE) -> io::Result<()> {
    // SAFETY: the mask selects the one flag and zero clears it; the handle belongs to this process.
    unsafe {
        windows::Win32::Foundation::SetHandleInformation(
            handle,
            HANDLE_FLAG_INHERIT.0,
            HANDLE_FLAGS(0),
        )
    }
    .map_err(last_error)
}

fn set_inheritable(handle: HANDLE) -> io::Result<()> {
    // SAFETY: the mask selects the one flag and the flags value sets it; the handle belongs to this process.
    unsafe {
        windows::Win32::Foundation::SetHandleInformation(
            handle,
            HANDLE_FLAG_INHERIT.0,
            HANDLE_FLAG_INHERIT,
        )
    }
    .map_err(last_error)
}

/// A Win32 failure as an `io::Error`, which is this module's one error currency below [`SpawnError`].
fn last_error(source: windows::core::Error) -> io::Error {
    io::Error::other(source.to_string())
}

/// The process-and-thread attribute list that carries the handle allowlist. It is deleted when it drops, including on
/// the error paths after it was initialised.
struct AttributeList {
    storage: Vec<usize>,
}

impl AttributeList {
    fn new(handles: &[HANDLE]) -> Result<Self, SpawnError> {
        let mut size = 0usize;
        // SAFETY: a null list with the attribute count asks only for the required buffer size.
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut size) };
        if size == 0 {
            return Err(SpawnError::AttributeList);
        }
        let words = size.div_ceil(size_of::<usize>());
        let mut storage = vec![0usize; words];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
        // SAFETY: `storage` is at least `size` bytes and aligned for a pointer, which is what the API requires.
        unsafe { InitializeProcThreadAttributeList(Some(list), 1, None, &mut size) }.map_err(
            |source| SpawnError::Windows {
                what: "initialise the handle list",
                source,
            },
        )?;
        let list = Self { storage };
        // SAFETY: the list was just initialised with one slot; the value is the array of inheritable handles, which
        // stays alive until `spawn` drops the list after `CreateProcessW`.
        unsafe {
            UpdateProcThreadAttribute(
                list.pointer(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast()),
                size_of_val(handles),
                None,
                None,
            )
        }
        .map_err(|source| SpawnError::Windows {
            what: "set the handle list",
            source,
        })?;
        Ok(list)
    }

    fn pointer(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.storage.as_ptr() as *mut c_void)
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: the storage was initialised by `InitializeProcThreadAttributeList` when this value was built, and
        // this is its one deletion.
        unsafe { DeleteProcThreadAttributeList(self.pointer()) };
    }
}

/// Why a host could not be started.
#[derive(Debug)]
pub enum SpawnError {
    /// A pipe, mapping or handle operation failed.
    Io {
        what: &'static str,
        source: io::Error,
    },
    /// A Win32 call failed.
    Windows {
        what: &'static str,
        source: windows::core::Error,
    },
    /// The curated environment cannot be encoded.
    Environment(EnvironmentError),
    /// The attribute list could not be sized.
    AttributeList,
    /// A title argument contains a NUL, which no Win32 command line can carry.
    EmbeddedNul,
}

impl From<EnvironmentError> for SpawnError {
    fn from(error: EnvironmentError) -> Self {
        Self::Environment(error)
    }
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { what, source } => write!(f, "cannot {what}: {source}"),
            Self::Windows { what, source } => write!(f, "cannot {what}: {source}"),
            Self::Environment(error) => write!(f, "cannot build the child environment: {error}"),
            Self::AttributeList => f.write_str("cannot size the child's handle list"),
            Self::EmbeddedNul => f.write_str("a title argument contains a NUL"),
        }
    }
}

impl std::error::Error for SpawnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Windows { source, .. } => Some(source),
            Self::Environment(error) => Some(error),
            Self::AttributeList | Self::EmbeddedNul => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::ffi::OsStr;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    use emax_loader::events::{
        BindRule, ImportId, MAX_DLL_BYTES, MAX_IMPORT_NAME_BYTES, MAX_IMPORT_ROWS, MAX_WIRE_BYTES,
    };

    use super::*;

    #[test]
    fn the_manifest_sink_never_publishes_past_the_wire_cap() {
        // A manifest can be inside the row cap and inside the frame cap and still encode past the decoder's 64 MiB
        // wire cap: one maximal row is about 8.25 KB, so roughly 8,100 rows fill it and the loop's 10,000 rows cannot
        // all fit. The sender must stop at the cap instead of writing a stream every receiver rejects.
        let path = std::env::temp_dir().join(format!("emax-wire-cap-{}.jsonl", std::process::id()));
        let file = std::fs::File::create(&path).expect("the test's manifest file");
        let handle = file.as_raw_handle() as usize as u64;
        // The sink takes ownership of the handle; forgetting the File leaves it the only owner.
        std::mem::forget(file);
        // SAFETY: `handle` is this test's fresh file and the forgotten File value closed nothing, so the sink's File is
        // its only owner.
        let manifest =
            unsafe { PipeManifest::new(handle) }.expect("the file opens as a manifest sink");
        let dll = "d".repeat(MAX_DLL_BYTES);
        let import = "i".repeat(MAX_IMPORT_NAME_BYTES);
        let mut accepted = 0u32;
        let mut refused = None;
        for id in 0..10_000u32 {
            match manifest.frame(&ManifestFrame::Bound {
                id: ImportId::new(id),
                dll: dll.clone(),
                import: import.clone(),
                rule: BindRule::Stub,
            }) {
                Ok(()) => accepted += 1,
                Err(error) => {
                    refused = Some(error);
                    break;
                }
            }
        }
        manifest.finish();
        let bytes = std::fs::read(&path).expect("the manifest is readable");
        let _ = std::fs::remove_file(&path);

        assert!(
            accepted < MAX_IMPORT_ROWS as u32,
            "the row cap alone allows this manifest"
        );
        assert!(
            bytes.len() as u64 <= MAX_WIRE_BYTES,
            "the sender wrote {} bytes, over the {MAX_WIRE_BYTES}-byte receiver cap",
            bytes.len()
        );
        let refused = refused.expect("the sender stops inside 10,000 maximal rows");
        assert!(
            matches!(
                refused,
                ManifestSinkError::WireOverflow { sent, frame, .. }
                    if sent + frame > MAX_WIRE_BYTES && sent == bytes.len() as u64
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn the_manifest_sink_refuses_the_frame_that_would_cross_and_keeps_the_prefix_decodable() {
        // The same accounting at a small limit, so the exact boundary can be asserted and the written prefix decoded.
        // One row is far inside every row cap; its encoded frame is what crosses the small limit.
        let path =
            std::env::temp_dir().join(format!("emax-wire-small-{}.jsonl", std::process::id()));
        let file = std::fs::File::create(&path).expect("the test's manifest file");
        let limit = 200u64;
        let manifest = PipeManifest::from_file(file, limit);

        manifest
            .frame(&ManifestFrame::Session {
                version: emax_loader::events::WIRE_VERSION,
            })
            .expect("the session fits");
        let row = ManifestFrame::Bound {
            id: ImportId::new(1),
            dll: "d.dll".to_owned(),
            import: "i".repeat(200),
            rule: BindRule::Stub,
        };
        let row_bytes = row.to_json_line().expect("the row encodes").len() as u64 + 1;
        let refused = manifest
            .frame(&row)
            .expect_err("the first row's frame is one frame too big for what is left");
        let ManifestSinkError::WireOverflow {
            sent,
            limit: refused_limit,
            frame,
        } = refused
        else {
            panic!("the row is refused for the wire budget: {refused:?}");
        };
        assert_eq!(refused_limit, limit);
        assert_eq!(frame, row_bytes, "the charge includes the newline");
        assert!(
            sent + frame > limit,
            "{sent} + {frame} must cross the {limit}-byte limit"
        );
        manifest.finish();
        let written = std::fs::read(&path).expect("the manifest is readable");
        let _ = std::fs::remove_file(&path);

        assert!(row_bytes < emax_loader::events::MAX_FRAME_BYTES as u64);
        assert_eq!(
            written.len() as u64,
            sent,
            "the refused frame was never written"
        );
        assert!(
            written.len() as u64 <= limit,
            "the written stream stays inside the limit"
        );
        let decoded = crate::protocol::decode_manifest(&written[..]);
        assert_eq!(
            decoded.fault(),
            Some(&crate::protocol::ManifestFault::MissingTerminal),
            "the prefix is well formed and simply has no terminal frame"
        );
        assert_eq!(decoded.rows().len(), 0, "the refused row was never written");
        assert_eq!(decoded.wire_bytes(), written.len() as u64);
        assert!(!decoded.is_complete());
    }

    #[test]
    fn bootstrap_is_absent_from_the_curated_environment() {
        let scratch = Path::new(r"C:\Temp\emax-run\1");
        let descriptor = scratch.join("emax-boot.json");
        let launcher_only = "EMAX_LAUNCHER_LOCAL_SECRET";
        // SAFETY: this test owns the process, and no other thread of it reads or writes the environment.
        unsafe { std::env::set_var(launcher_only, "must not cross") };

        let environment = Environment::minimal(OsStr::new(r"C:\Windows"), scratch, &descriptor);

        let names: Vec<&str> = environment.names().collect();
        assert_eq!(
            names,
            ["EMAX_BOOT", "PATH", "SystemRoot", "TEMP", "TMP"],
            "the child gets a sorted, minimal environment and nothing else"
        );
        assert_eq!(
            environment.get(BOOTSTRAP_VARIABLE),
            Some(descriptor.as_os_str()),
            "the descriptor path is the one bootstrap variable"
        );
        assert_eq!(
            environment.get("SystemRoot"),
            Some(OsStr::new(r"C:\Windows"))
        );
        assert_eq!(
            environment.get("PATH"),
            Some(OsStr::new(r"C:\Windows\System32")),
            "the system directory is the whole search path"
        );
        for name in ["TEMP", "TMP"] {
            assert_eq!(environment.get(name), Some(scratch.as_os_str()), "{name}");
        }
        assert_eq!(
            environment.get("emax_launcher_local_secret"),
            None,
            "the launcher's own variables never reach the child"
        );

        let block = environment.block().expect("the environment encodes");
        assert_eq!(
            block.iter().filter(|unit| **unit == 0).count(),
            names.len() + 1,
            "one terminator per entry plus the block's own"
        );
        assert_eq!(block.last(), Some(&0));

        // The host removes the bootstrap variable before any native code, so the descriptor path cannot leak into the
        // title through the inherited environment block.
        // SAFETY: this test owns the process, and no other thread of it reads or writes the environment.
        unsafe { std::env::set_var(BOOTSTRAP_VARIABLE, &descriptor) };
        assert_eq!(
            std::env::var_os(BOOTSTRAP_VARIABLE).as_deref(),
            Some(descriptor.as_os_str())
        );
        // SAFETY: this test owns the process, and no other thread of it reads or writes the environment.
        unsafe { scrub_bootstrap() };
        assert_eq!(std::env::var_os(BOOTSTRAP_VARIABLE), None);
    }

    #[test]
    fn the_wait_is_never_infinite() {
        assert_eq!(wait_millis(Duration::ZERO), 1);
        assert_eq!(wait_millis(Duration::from_millis(120_000)), 120_000);
        assert_eq!(
            wait_millis(Duration::from_millis(u32::MAX as u64)),
            u32::MAX - 1,
            "u32::MAX milliseconds is INFINITE, not a deadline"
        );
        assert_eq!(wait_millis(Duration::MAX), u32::MAX - 1);
    }

    /// A scripted [`ProcessOps`]: each wait returns the next event, termination is only counted, and the exit code is
    /// fixed. Termination that a real process might ignore or delay is exercised without one.
    struct ScriptedProcess {
        waits: RefCell<std::vec::IntoIter<WAIT_EVENT>>,
        waited_millis: RefCell<Vec<u32>>,
        terminate_calls: Cell<u32>,
        exit_code: u32,
    }

    impl ScriptedProcess {
        fn new(waits: impl IntoIterator<Item = WAIT_EVENT>, exit_code: u32) -> Self {
            Self {
                waits: RefCell::new(waits.into_iter().collect::<Vec<_>>().into_iter()),
                waited_millis: RefCell::new(Vec::new()),
                terminate_calls: Cell::new(0),
                exit_code,
            }
        }
    }

    impl ProcessOps for ScriptedProcess {
        fn wait(&self, _process: HANDLE, millis: u32) -> WAIT_EVENT {
            self.waited_millis.borrow_mut().push(millis);
            self.waits
                .borrow_mut()
                .next()
                .expect("every wait is scripted")
        }

        fn terminate(&self, _process: HANDLE, code: u32) {
            assert_eq!(
                code, TIMEOUT_EXIT_CODE,
                "the deadline ends the child with the reserved timeout status"
            );
            self.terminate_calls.set(self.terminate_calls.get() + 1);
        }

        fn exit_code(&self, _process: HANDLE) -> u32 {
            self.exit_code
        }
    }

    /// A child with a real snapshot section and real reader threads whose process handle is this test's own. Only a
    /// scripted seam ever touches the process, so it is never waited on, terminated or queried here.
    fn scripted_child() -> Child {
        let stdout = anonymous_pipe().expect("a stdout pipe");
        let stderr = anonymous_pipe().expect("a stderr pipe");
        let manifest = anonymous_pipe().expect("a manifest pipe");
        let AnonymousPipe {
            reader: stdout_reader,
            writer: stdout_writer,
        } = stdout;
        let AnonymousPipe {
            reader: stderr_reader,
            writer: stderr_writer,
        } = stderr;
        let AnonymousPipe {
            reader: manifest_reader,
            writer: manifest_writer,
        } = manifest;
        drop(stdout_writer);
        drop(stderr_writer);
        drop(manifest_writer);
        // SAFETY: the handle names this test process; the scripted seam never waits on or terminates it, and the child
        // value closes it exactly once.
        let process =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, std::process::id()) }
                .expect("this process opens");
        // SAFETY: `OpenProcess` just returned a fresh handle this value owns alone.
        let process = unsafe { OwnedHandle::new(process) };
        Child {
            process,
            stdout: Capture::start(stdout_reader).expect("the stdout reader starts"),
            stderr: Capture::start(stderr_reader).expect("the stderr reader starts"),
            manifest: ManifestCapture::start(manifest_reader).expect("the manifest reader starts"),
            snapshot: SnapshotSection::create().expect("a snapshot section"),
        }
    }

    #[test]
    fn an_unconfirmed_termination_withholds_the_code_and_skips_the_snapshot() {
        let ops = ScriptedProcess::new([WAIT_TIMEOUT, WAIT_TIMEOUT], TIMEOUT_EXIT_CODE);
        let child = scripted_child();

        let outcome = child.wait_and_collect_with(Duration::from_millis(10), |_| 0, &ops);

        assert_eq!(
            outcome.status,
            ChildStatus::TimedOut { code: None },
            "a cleanup wait that cannot confirm termination withholds the code"
        );
        assert_eq!(
            ops.terminate_calls.get(),
            1,
            "the deadline still ends the child"
        );
        let waited = ops.waited_millis.borrow().clone();
        assert_eq!(waited.len(), 2, "the deadline wait and one cleanup wait");
        assert_eq!(waited[0], 10);
        assert!(
            waited[1] > 0 && waited[1] < u32::MAX,
            "the cleanup wait is a finite grace, not INFINITE: {} ms",
            waited[1]
        );
        assert!(
            CLEANUP_GRACE <= Duration::from_secs(30),
            "the cleanup grace stays a bounded wait"
        );
        assert!(
            outcome.snapshot.is_none(),
            "with no confirmed termination the counter bank is never read"
        );

        // The partial report is still produced from the existing fold and report builders.
        let fold =
            crate::protocol::fold_outcome(outcome.manifest, outcome.snapshot, outcome.status);
        let report = crate::run::RunReport::from_fold(fold, "basic.exe".to_owned(), None);
        assert_eq!(report.outcome, "timed_out");
        assert!(report.timed_out);
        assert_eq!(report.exit_code, TIMEOUT_EXIT_CODE);
        assert_eq!(
            report.child_exit_code, None,
            "no code was confirmed for the timed-out child"
        );
        assert!(
            report.incomplete.is_some(),
            "a timeout is explicitly incomplete"
        );
    }

    #[test]
    fn a_cleanup_wait_that_confirms_termination_keeps_the_timeout_code() {
        let ops = ScriptedProcess::new([WAIT_TIMEOUT, WAIT_OBJECT_0], TIMEOUT_EXIT_CODE);
        let child = scripted_child();

        let outcome = child.wait_and_collect_with(Duration::from_millis(10), |_| 0, &ops);

        assert_eq!(
            outcome.status,
            ChildStatus::TimedOut {
                code: Some(TIMEOUT_EXIT_CODE)
            },
            "a reap that completes in the grace confirms the reserved status"
        );
        assert_eq!(ops.terminate_calls.get(), 1);
        assert_eq!(ops.waited_millis.borrow().len(), 2);
        assert!(
            outcome.snapshot.is_some(),
            "a confirmed termination is what makes the snapshot readable"
        );
    }

    #[test]
    fn a_title_argument_nul_is_detected() {
        assert!(contains_nul(OsStr::new("a\0b")));
        assert!(!contains_nul(OsStr::new("plain")));
        assert!(!contains_nul(OsStr::new("")));
    }

    #[test]
    fn impossible_handle_values_are_refused() {
        assert!(map_snapshot(0, SNAPSHOT_BYTES as u64).is_err());
        assert!(map_snapshot(u64::MAX, SNAPSHOT_BYTES as u64).is_err());
        assert!(map_snapshot(1, 1).is_err(), "not the fixed layout");
        assert!(clear_inherited(0).is_err());
        assert!(clear_inherited(u64::MAX).is_err());
        // SAFETY: `u64::MAX` names no handle, so no ownership is taken; the call only refuses the value.
        assert!(unsafe { PipeManifest::new(u64::MAX) }.is_err());
        // SAFETY: as above, zero names no handle and is refused.
        assert!(unsafe { PipeManifest::new(0) }.is_err());
    }

    #[test]
    fn a_dropped_capture_stops_before_its_handle_closes() {
        let pipe = anonymous_pipe().expect("a pipe");
        let reader_value = pipe.reader.raw().0 as usize as u64;
        let writer = pipe.writer;
        let capture = Capture::start(pipe.reader).expect("the stdout reader starts");

        // Give the reader work so it is mid-loop when it is dropped.
        // SAFETY: `writer` is this pipe's write end and the slice is one byte.
        unsafe {
            windows::Win32::Storage::FileSystem::WriteFile(writer.raw(), Some(b"x"), None, None)
        }
        .expect("the reader end is alive");

        drop(capture);

        let mut flags = 0u32;
        // SAFETY: `GetHandleInformation` only reads the flags of the value; a closed handle is a documented error.
        let closed = unsafe {
            windows::Win32::Foundation::GetHandleInformation(
                HANDLE(reader_value as usize as *mut c_void),
                &mut flags,
            )
        }
        .is_err();
        assert!(
            closed,
            "a capture that never reached finish joins its reader before closing the handle"
        );
        // The read end is closed, so a further write fails instead of blocking on a pipe nobody reads.
        // SAFETY: `writer` is still this pipe's write end.
        assert!(
            unsafe {
                windows::Win32::Storage::FileSystem::WriteFile(writer.raw(), Some(b"y"), None, None)
            }
            .is_err(),
            "the reader's end is closed"
        );
    }

    #[test]
    fn a_cancelled_reader_stops_while_a_writer_keeps_the_pipe_full() {
        let pipe = anonymous_pipe().expect("a pipe");
        let reader_handle = pipe.reader;
        let writer_handle = pipe.writer;
        let writer_value = writer_handle.raw().0 as usize;

        // A dedicated writer keeps the pipe non-empty. With the old check-on-empty loop this reader would keep reading
        // one byte at a time and never observe cancellation; the bounded post-cancel drain stops at its cap instead.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);
        let filler = std::thread::spawn(move || {
            let pipe = HANDLE(writer_value as *mut c_void);
            let block = [b'x'; 4096];
            while !stop_writer.load(Ordering::Acquire) {
                // SAFETY: the writer end is kept open by the main thread until this thread is joined.
                if unsafe {
                    windows::Win32::Storage::FileSystem::WriteFile(pipe, Some(&block), None, None)
                }
                .is_err()
                {
                    break;
                }
            }
        });

        let read_value = reader_handle.raw().0 as usize;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let mut available = 0u32;
            // SAFETY: `PeekNamedPipe` only queries this pipe's buffer state.
            unsafe {
                PeekNamedPipe(
                    HANDLE(read_value as *mut c_void),
                    None,
                    0,
                    None,
                    Some(&mut available),
                    None,
                )
            }
            .expect("the pipe stays open");
            if available > 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the filler never wrote"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        let mut reader = PipeReader::new(read_value, Arc::new(AtomicBool::new(true)));
        let mut one = [0u8; 1];
        let mut read_bytes = 0usize;
        let mut cancelled = false;
        loop {
            match reader.read(&mut one) {
                Ok(0) => break,
                Ok(count) => {
                    read_bytes += count;
                    if read_bytes.is_multiple_of(4096) && std::time::Instant::now() >= deadline {
                        cancelled = true;
                        break;
                    }
                }
                Err(error) => panic!("the pipe read failed: {error}"),
            }
        }
        let mut available = 0u32;
        if !cancelled {
            // SAFETY: the read end is still open here and the filler keeps it fed.
            unsafe {
                PeekNamedPipe(
                    HANDLE(read_value as *mut c_void),
                    None,
                    0,
                    None,
                    Some(&mut available),
                    None,
                )
            }
            .expect("the pipe stays open");
        }

        // Stop and close before any assertion, so a regression fails cleanly instead of leaving the filler blocked.
        stop.store(true, Ordering::Release);
        drop(reader_handle);
        filler
            .join()
            .expect("the filler ends after the read end closes");

        assert!(
            !cancelled,
            "a continuously fed pipe must not keep the reader alive after cancellation"
        );
        assert_eq!(
            read_bytes, POST_CANCEL_BYTES,
            "the post-cancel drain reads exactly its bound, not the whole pipe"
        );
        assert!(
            available > 0,
            "the reader stopped while the pipe still had data, so it honoured cancellation while fed"
        );
    }

    #[test]
    fn quoting_follows_the_windows_rules() {
        let program = Path::new(r"C:\Program Files\emax\emax-host.exe");
        let args: Vec<OsString> = [
            "--",
            "",
            "plain",
            "a b",
            r#"say "hi""#,
            r"c:\dir\\",
            r"c:\dir with space\\",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();

        let line = quote_command_line(program, &args);
        let text: String = String::from_utf16_lossy(&line[..line.len() - 1]);

        assert_eq!(
            text,
            concat!(
                r#""C:\Program Files\emax\emax-host.exe" -- "" plain "a b" "say \"hi\"" c:\dir\\ "#,
                r#""c:\dir with space\\\\""#
            )
        );
    }
}
