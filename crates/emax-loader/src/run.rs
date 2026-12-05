//! Booting a title: two-phase read → reserve → validate → commit → bind → install TLS → protect → validate callbacks
//! and entry → publish callbacks → process-attach callbacks → entry.
//!
//! `boot` never returns on success: it calls the title's entry point as `extern "system" fn() -> u32` and ends the
//! process with the winning terminal status. When the entry returns first, the host emits [`Event::Exited`], sends the
//! title's own `DLL_PROCESS_DETACH` notification and ends through `ExitProcess`, which is what a PE loader does for an
//! executable. When an attached trap or stub panic claims the terminal word first, the entry-return path's diagnostics
//! and detach are suppressed and the host terminates with the winner's status instead — `TerminateProcess` runs no DLL
//! detach, which is the only safe end inside a TLS callback's loader lock. Every failure before the entry is a
//! [`LoaderError`], which the caller maps to a reserved code.
//!
//! The file is opened once with write and delete sharing denied. A bounded 64 KiB prefix is parsed and validated first;
//! the image's range is reserved under the selected [`BasePolicy`]; only then is the whole file read with a fallible,
//! bounded allocation. The full headers and section table must still equal the validated prefix before the reservation
//! is committed. Dropping any stage before the mapping is finalized releases its range.
//!
//! Two addresses the title's headers name are *not* range-checked by `emax-pe` — the entry point and the TLS callbacks
//! — and both are called by this module. Each is required to lie inside the mapped image and on a page whose actual
//! protection is executable before anything is called: a malformed directory is a [`LoaderError::Parse`], never a jump
//! into memory this process does not own or cannot execute.

use std::convert::Infallible;
use std::ffi::c_void;
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use emax_pe::{DirectoryIndex, MAX_IMAGE_BYTES, MAX_PREFIX_BYTES, PeError, PeImage, PePrefix};

use windows::Win32::System::Memory::{
    MEMORY_BASIC_INFORMATION, PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, VirtualQuery,
};
use windows::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};
use windows::Win32::System::Threading::ExitProcess;

use crate::LoaderError;
use crate::bind::{bind_imports_with_overlay, bind_imports_with_telemetry};
use crate::events::{
    Event, EventSink, FrozenManifest, ManifestFrame, RefusalReason, Telemetry, WIRE_VERSION,
    WireError, flush_stdout, terminate_without_detach,
};
use crate::exit::TerminalKind;
use crate::file_hooks::{FileHooks, Mode};
use crate::map::{BasePolicy, MappedImage, ReservedImage, protection_length};
use crate::overlay::{Overlay, OverlayError};
use crate::tls::{TlsCallback, install, set_title_callbacks};

/// `IMAGE_SCN_MEM_EXECUTE` (`winnt.h`): the section can be executed.
const MEM_EXECUTE: u32 = 0x2000_0000;
/// `FILE_SHARE_READ`: other readers are allowed, write and delete sharing are denied for the boot handle.
const FILE_SHARE_READ: u32 = 1;

/// What one launch needs: the supplied image, the run's own scratch directory and where the image may be placed.
#[derive(Debug, Clone, Copy)]
pub struct BootOptions<'a> {
    /// The title image to prepare and execute.
    pub image: &'a Path,
    /// A directory this process may write; the TLS carrier is written here under a fixed name. It must belong to this
    /// run alone.
    pub scratch: &'a Path,
    /// Where the image may be placed.
    pub base_policy: BasePolicy,
}

/// The destination of the v2 startup manifest: the host's dedicated pipe.
///
/// The host writes the manifest while it prepares the title, so a frame is one bounded write under the sink's own
/// lock. [`Self::frame`] refuses a frame the launcher would reject — over the per-frame cap, or past the stream's
/// cumulative wire budget — so the sender never publishes evidence the decoder must discard. A failed write is the
/// launcher's protocol-damage evidence, not a title failure, so a closed sink reports [`ManifestSinkError::Closed`]
/// rather than a title error.
pub trait ManifestSink: Send + Sync {
    /// Writes one frame and its newline, accounting for the stream's cumulative wire budget before a byte is written.
    fn frame(&self, frame: &ManifestFrame) -> Result<(), ManifestSinkError>;

    /// Completes and closes the manifest. It is called after the terminal frame and before any title code, so the
    /// parent never waits for the title to finish before it can decode the startup manifest.
    fn finish(&self);
}

/// Why a manifest frame was not published. The host stops the manifest at the first one and never runs the title behind
/// evidence the launcher would reject. A [`Self::WireOverflow`] gets one bounded refusal frame when it still fits;
/// [`Self::Encode`] and [`Self::Closed`] leave the rows that fit and the missing-terminal protocol damage instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestSinkError {
    /// The frame itself is not encodable under the wire caps; nothing was written.
    Encode(WireError),
    /// Publishing the frame would put the stream over its wire budget, newlines included; nothing was written.
    WireOverflow { sent: u64, limit: u64, frame: u64 },
    /// The manifest was already finished, or its reader went away; nothing was written.
    Closed,
}

impl fmt::Display for ManifestSinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encode(error) => write!(f, "the frame cannot be encoded: {error}"),
            Self::WireOverflow { sent, limit, frame } => write!(
                f,
                "the manifest has written {sent} of {limit} bytes and the {frame}-byte frame would cross the limit"
            ),
            Self::Closed => f.write_str("the manifest is closed"),
        }
    }
}

impl std::error::Error for ManifestSinkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Encode(error) => Some(error),
            Self::WireOverflow { .. } | Self::Closed => None,
        }
    }
}

/// One manifest stream's cumulative wire budget, measured the way the launcher's decoder measures it: every encoded
/// frame plus the newline the writer appends. [`crate::events::MAX_WIRE_BYTES`] is the production limit.
#[derive(Debug, Clone, Copy)]
pub struct WireBudget {
    limit: u64,
    sent: u64,
}

impl WireBudget {
    /// A budget of `limit` encoded bytes, newlines included.
    pub const fn new(limit: u64) -> Self {
        Self { limit, sent: 0 }
    }

    /// The bytes charged so far.
    pub const fn sent(&self) -> u64 {
        self.sent
    }

    /// The limit this budget was built with.
    pub const fn limit(&self) -> u64 {
        self.limit
    }

    /// Charges one frame's encoded length, adding the newline the writer appends. A frame that would take the stream
    /// past the limit is refused and leaves the charge unchanged. A sink charges before it writes, so a failed write
    /// can leave the charge ahead of the bytes the receiver got; the sink is then closed and no later frame follows
    /// the excess.
    pub fn charge(&mut self, encoded_len: usize) -> Result<(), ManifestSinkError> {
        let frame = u64::try_from(encoded_len)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let next = self.sent.saturating_add(frame);
        if next > self.limit {
            return Err(ManifestSinkError::WireOverflow {
                sent: self.sent,
                limit: self.limit,
                frame,
            });
        }
        self.sent = next;
        Ok(())
    }
}

/// The optional IPC channels one boot writes through. Detached is the legacy stdout host.
#[derive(Clone, Copy, Default)]
pub struct BootChannels {
    telemetry: Telemetry,
    manifest: Option<&'static dyn ManifestSink>,
}

impl BootChannels {
    /// The legacy host: stdout events only, no counters and no manifest.
    pub const fn detached() -> Self {
        Self {
            telemetry: Telemetry::detached(),
            manifest: None,
        }
    }

    /// The fixed runtime bank and the dedicated manifest pipe. Both belong to the launcher's process-lifetime objects,
    /// so the sink is `'static`.
    pub fn attach(telemetry: Telemetry, manifest: &'static dyn ManifestSink) -> Self {
        Self {
            telemetry,
            manifest: Some(manifest),
        }
    }

    /// The counter bank every thunk and terminal path uses.
    pub fn telemetry(&self) -> Telemetry {
        self.telemetry
    }

    /// The startup manifest destination, when this boot has one.
    pub fn manifest(&self) -> Option<&'static dyn ManifestSink> {
        self.manifest
    }
}

/// The directory entries compared between the prefix and the full parse, in the same order every time.
const DIRECTORY_INDICES: [DirectoryIndex; 11] = [
    DirectoryIndex::Export,
    DirectoryIndex::Import,
    DirectoryIndex::Resource,
    DirectoryIndex::Exception,
    DirectoryIndex::Security,
    DirectoryIndex::BaseReloc,
    DirectoryIndex::Debug,
    DirectoryIndex::Tls,
    DirectoryIndex::LoadConfig,
    DirectoryIndex::Iat,
    DirectoryIndex::DelayImport,
];

/// One boot per child: the first attempt owns the address space and callback publication for the process's life, so a
/// second is refused before it can prepare or execute anything.
static BOOT_ATTEMPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set by [`Protected::validate`] after both the entry and every TLS callback pass their executable-protection check.
/// The test-only marker makes the negative cases observable: no failed or invalid preparation may set it.
#[cfg(test)]
static CALLBACKS_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn mark_callbacks_ready() {
    #[cfg(test)]
    CALLBACKS_READY.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Prepares the supplied image and transfers control to its native entry point.
///
/// This is [`boot_with_channels`] with no host IPC: the legacy stdout host.
///
/// # Safety
///
/// `boot` transfers control to the supplied image's native entry point in this process. The caller must be the
/// dedicated, disposable host launched for exactly this one title, and `options.image` must be a supplied, trusted,
/// ABI-compatible x64 image. Header and RVA validation establishes structural properties only; the selected title code
/// runs with this process's Windows privileges. Nothing may call `boot` twice in the same process.
pub unsafe fn boot(
    options: BootOptions<'_>,
    sink: &'static dyn EventSink,
) -> Result<Infallible, LoaderError> {
    // SAFETY: this call adds only the process-lifetime IPC channels; the caller contract is the one documented here.
    unsafe { boot_with_channels_and_overlay(options, sink, BootChannels::detached(), None) }
}

/// Prepares the supplied image and transfers control to it, writing the v2 startup manifest and the runtime snapshot
/// through `channels`.
///
/// The session frame is written before the image is opened; the terminal `Mapped` frame and every `Bound` row are
/// written and the manifest is closed after the last protection and callback check, before any title callback or
/// entry can run. A preparation failure that has a bounded refusal reason writes one `Refused` frame in place of
/// `Mapped`, so the launcher can report a readiness refusal instead of an ambiguous exit. A failure without one
/// leaves the session frame alone and closes the manifest: the launcher reports the missing terminal frame.
///
/// # Safety
///
/// As [`boot`]: the caller must be the dedicated, disposable host launched for exactly this one supplied, trusted,
/// ABI-compatible title, and nothing may boot twice in one process.
pub unsafe fn boot_with_channels(
    options: BootOptions<'_>,
    sink: &'static dyn EventSink,
    channels: BootChannels,
) -> Result<Infallible, LoaderError> {
    // SAFETY: as above; this entry point adds no caller obligation beyond the one `boot` documents.
    unsafe { boot_with_channels_and_overlay(options, sink, channels, None) }
}

/// [`boot_with_channels`] with an optional copy-on-write overlay mounted over the image's parent directory.
///
/// In every boot the file hooks are published before any import is bound. With `overlay_root` set, the overlay is
/// mounted once after the image is parsed and validated and the six supported `kernelbase` imports resolve to the
/// hooks for this boot. A mount or publication failure returns [`LoaderError::Overlay`] and writes the bounded
/// [`RefusalReason::OverlayUnavailable`] refusal in place of `Mapped`, so no title code runs against an unavailable
/// view. Without an overlay, the hooks are installed over the image's parent directory and every read is served
/// natively while every write is refused, so a run without `--overlay` can still start the title.
///
/// # Safety
///
/// As [`boot`]: the caller must be the dedicated, disposable host launched for exactly this one supplied, trusted,
/// ABI-compatible title, and nothing may boot twice in one process. When `overlay_root` is set, the directory must be
/// the operator's private overlay root: this process claims it exclusively for the life of the title.
pub unsafe fn boot_with_channels_and_overlay(
    options: BootOptions<'_>,
    sink: &'static dyn EventSink,
    channels: BootChannels,
    overlay_root: Option<&Path>,
) -> Result<Infallible, LoaderError> {
    if BOOT_ATTEMPTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Err(LoaderError::AlreadyBooted);
    }
    if let Some(manifest) = channels.manifest() {
        // A session frame that cannot be published (an already full or closed stream) leaves no manifest at all; every
        // later frame would be refused too, so preparation proceeds and the launcher reports the missing evidence.
        let _ = manifest.frame(&ManifestFrame::Session {
            version: WIRE_VERSION,
        });
    }
    let mut reader = match FileReader::open(options.image) {
        Ok(reader) => reader,
        Err(error) => {
            refuse_manifest(channels.manifest(), &error);
            return Err(error);
        }
    };
    let image_path = options.image;
    let runnable = match prepare_with_reader(options, &mut reader, sink, channels, overlay_root) {
        Ok(runnable) => runnable,
        Err(error) => {
            refuse_manifest(channels.manifest(), &error);
            return Err(error);
        }
    };
    // The title shares this process, so Windows' own module answers describe the host. Publish the title's identity for
    // the HLE entry points that must answer for it, before any title callback or entry can run. `BOOT_ATTEMPTED` makes
    // this the process's only publication.
    let published = emax_hle::title::publish(emax_hle::title::TitleModule::new(
        emax_hle::title::TitleVa::new(runnable.image.base().get()),
        runnable.image.size() as u64,
        image_path,
    ));
    debug_assert!(
        published,
        "BOOT_ATTEMPTED admits one boot, so the identity is published once"
    );
    // `Runnable` is only built after preparation validated, bound, protected and checked the image; its `run` never
    // returns.
    runnable.run(sink, channels)
}

/// Writes the one bounded refusal frame a preparation failure maps to, then closes the manifest.
fn refuse_manifest(manifest: Option<&'static dyn ManifestSink>, error: &LoaderError) {
    let Some(manifest) = manifest else {
        return;
    };
    if let Some(reason) = refusal_reason(error) {
        // A refusal that cannot be written (a sink whose reader already went away) leaves the missing terminal frame as
        // the evidence the launcher reports instead.
        let _ = manifest.frame(&ManifestFrame::Refused { reason });
    }
    manifest.finish();
}

/// The bounded refusal token a preparation error maps to, or `None` when it is a structural failure the manifest has
/// no vocabulary for (a file that is not a PE, an unreadable path).
fn refusal_reason(error: &LoaderError) -> Option<crate::events::RefusalReason> {
    use crate::events::RefusalReason;
    match error {
        LoaderError::PreferredBaseUnavailable { .. } => {
            Some(RefusalReason::PreferredBaseUnavailable)
        }
        LoaderError::UnsupportedRelocation { .. } => Some(RefusalReason::RelocationUnavailable),
        LoaderError::FileTooLarge { .. } => Some(RefusalReason::ImageOverCap),
        LoaderError::Carrier(crate::CarrierError::TlsBlockTooLarge { .. }) => {
            Some(RefusalReason::TlsBlockOverCap)
        }
        LoaderError::Carrier(_) => None,
        LoaderError::LoadConfig(_) => Some(RefusalReason::UnsupportedLoadConfig),
        LoaderError::Parse(PeError::UnsupportedMachine(_)) => Some(RefusalReason::UnsupportedImage),
        LoaderError::ImageChanged => Some(RefusalReason::PrefixChanged),
        LoaderError::Allocate { .. }
        | LoaderError::Reserve { .. }
        | LoaderError::Protect { .. }
        | LoaderError::MetadataProtect { .. }
        | LoaderError::UnwindChanged { .. }
        | LoaderError::UnwindRegister { .. } => Some(RefusalReason::MappingFailed),
        LoaderError::Bind(_) => Some(RefusalReason::BindingFailed),
        LoaderError::Overlay(_) => Some(RefusalReason::OverlayUnavailable),
        LoaderError::Read { .. } | LoaderError::Parse(_) | LoaderError::AlreadyBooted => None,
    }
}

/// The second read's fault, so the bounded reader can report an over-cap file without an input-sized allocation.
#[derive(Debug)]
enum ReadError {
    Io(std::io::Error),
    OverCap,
    Allocate { size: u64 },
}

impl From<std::io::Error> for ReadError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// The two reads preparation makes from its one file handle. The trait is the test seam at which the reservation's
/// existence is observable; production has exactly one implementation, [`FileReader`].
trait ImageReader {
    /// The length the handle reported when it was opened. A hint only: every read is bounded independently.
    fn file_len(&self) -> std::io::Result<u64>;

    /// Reads at most `limit` bytes from the start of the file.
    fn read_prefix(&mut self, limit: usize) -> Result<Vec<u8>, ReadError>;

    /// Reads the whole file from the start, up to `limit` bytes. A file with more is [`ReadError::OverCap`].
    fn read_full(&mut self, limit: u64) -> Result<Vec<u8>, ReadError>;
}

/// The one boot handle: read-only, deny-write and deny-delete sharing, with its length taken at open.
struct FileReader {
    file: std::fs::File,
    len: u64,
}

impl FileReader {
    fn open(path: &Path) -> Result<Self, LoaderError> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .map_err(|source| LoaderError::Read {
                path: path.to_path_buf(),
                source,
            })?;
        let len = file
            .metadata()
            .map_err(|source| LoaderError::Read {
                path: path.to_path_buf(),
                source,
            })?
            .len();
        Ok(Self { file, len })
    }
}

impl ImageReader for FileReader {
    fn file_len(&self) -> std::io::Result<u64> {
        Ok(self.len)
    }

    fn read_prefix(&mut self, limit: usize) -> Result<Vec<u8>, ReadError> {
        self.file.seek(SeekFrom::Start(0))?;
        read_bounded(&mut self.file, limit as u64, false)
    }

    fn read_full(&mut self, limit: u64) -> Result<Vec<u8>, ReadError> {
        self.file.seek(SeekFrom::Start(0))?;
        read_bounded(&mut self.file, limit, true)
    }
}

/// Reads at most `limit` bytes with a fallible reservation per chunk. With `reject_over_cap`, one extra byte is probed
/// after the limit, so a file that grew past the cap is refused rather than silently truncated.
fn read_bounded(
    reader: &mut impl Read,
    limit: u64,
    reject_over_cap: bool,
) -> Result<Vec<u8>, ReadError> {
    let mut out = Vec::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut remaining = limit;
    loop {
        let want = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        if want == 0 {
            if !reject_over_cap {
                return Ok(out);
            }
            let mut extra = [0u8; 1];
            return match reader.read(&mut extra)? {
                0 => Ok(out),
                _ => Err(ReadError::OverCap),
            };
        }
        let read = reader.read(&mut buffer[..want])?;
        if read == 0 {
            return Ok(out);
        }
        // `try_reserve` grows amortised: exact growth would reallocate (and copy the whole prefix) for every chunk.
        out.try_reserve(read)
            .map_err(|_| ReadError::Allocate { size: read as u64 })?;
        out.extend_from_slice(&buffer[..read]);
        remaining -= read as u64;
    }
}

fn read_error(path: &Path, error: ReadError) -> LoaderError {
    match error {
        ReadError::Io(source) => LoaderError::Read {
            path: path.to_path_buf(),
            source,
        },
        ReadError::OverCap => LoaderError::FileTooLarge {
            size: MAX_IMAGE_BYTES.saturating_add(1),
            limit: MAX_IMAGE_BYTES,
        },
        ReadError::Allocate { size } => LoaderError::Allocate { size },
    }
}

/// The ordered setup chain. Each stage consumes the previous one, so a caller cannot bind after protection, protect
/// before binding, or reach the mapping without the reservation that produced it.
///
/// A failure after binding releases only the mapping. The thunk page has no owner and a loaded TLS carrier is never
/// freed: both are process-lifetime, cannot be reclaimed safely under a failing preparation, and the host exits on the
/// returned error.
#[derive(Debug)]
struct Writable {
    image: MappedImage,
}

#[derive(Debug)]
struct Bound {
    image: MappedImage,
    imports: crate::bind::BoundImports,
}

#[derive(Debug)]
struct Installed {
    image: MappedImage,
    imports: crate::bind::BoundImports,
}

#[derive(Debug)]
struct Runnable {
    image: MappedImage,
    entry: u64,
    callbacks: Vec<u64>,
    imports: crate::bind::BoundImports,
    /// The registration stays alive for the process's life; `run` never returns and never drops it.
    _unwind: Option<crate::unwind::UnwindRegistration>,
}

impl Writable {
    fn bind(
        self,
        pe: &PeImage<'_>,
        sink: &'static dyn EventSink,
        telemetry: Telemetry,
        overlay_hooks: bool,
    ) -> Result<Bound, LoaderError> {
        let bound = if overlay_hooks {
            bind_imports_with_overlay(pe, &self.image, sink, telemetry)
        } else {
            bind_imports_with_telemetry(pe, &self.image, sink, telemetry)
        };
        match bound {
            // The thunk page is never freed and the process ends with the title, so only the manifest is kept. A later
            // failure releases only the mapping; the page is process-lifetime and the host exits on the error.
            Ok(imports) => Ok(Bound {
                image: self.image,
                imports,
            }),
            Err(error) => {
                self.image.release();
                Err(LoaderError::Bind(error))
            }
        }
    }
}

impl Bound {
    fn install_tls(self, pe: &PeImage<'_>, scratch: &Path) -> Result<Installed, LoaderError> {
        match install(pe, &self.image, scratch) {
            // A loaded carrier module is never freed: a failure here releases only the mapping, and the host exits
            // on the returned error before the stale carrier could be observed again.
            Ok(_carrier) => Ok(Installed {
                image: self.image,
                imports: self.imports,
            }),
            Err(error) => {
                self.image.release();
                Err(error)
            }
        }
    }
}

impl Installed {
    fn protect(self, pe: &PeImage<'_>) -> Result<Protected, LoaderError> {
        if let Err(error) = self.image.protect_sections(pe) {
            self.image.release();
            return Err(error);
        }
        // Registration is the last step before callbacks can be observed: every fixup is done and the pages are
        // protected. A failure here releases only the mapping; no callback has been published.
        match crate::unwind::register(pe, &self.image) {
            Ok(unwind) => Ok(Protected {
                image: self.image,
                imports: self.imports,
                unwind,
            }),
            Err(error) => {
                self.image.release();
                Err(error)
            }
        }
    }
}

#[derive(Debug)]
struct Protected {
    image: MappedImage,
    imports: crate::bind::BoundImports,
    unwind: Option<crate::unwind::UnwindRegistration>,
}

impl Protected {
    fn validate(self, pe: &PeImage<'_>) -> Result<Runnable, LoaderError> {
        let Protected {
            image,
            imports,
            unwind,
        } = self;
        let callbacks = match rebased_callbacks(pe, &image) {
            Ok(callbacks) => callbacks,
            Err(error) => {
                drop(unwind);
                image.release();
                return Err(error);
            }
        };
        let entry = match entry_address(pe, &image) {
            Ok(entry) => entry,
            Err(error) => {
                drop(unwind);
                image.release();
                return Err(error);
            }
        };
        mark_callbacks_ready();
        Ok(Runnable {
            image,
            entry,
            callbacks,
            imports,
            _unwind: unwind,
        })
    }
}

/// Publishes the frozen `Bound` rows and the terminal `Mapped` frame, in that order.
///
/// The session frame and the close stay the caller's steps: a refusal can only be written into what the terminal
/// frame leaves unused.
fn publish_startup(
    manifest: &'static dyn ManifestSink,
    imports: &FrozenManifest,
    preferred_base: u64,
    actual_base: u64,
) -> Result<(), ManifestSinkError> {
    for frame in imports.frames() {
        manifest.frame(&frame)?;
    }
    manifest.frame(&ManifestFrame::Mapped {
        preferred_base,
        actual_base,
        relocated: preferred_base != actual_base,
        import_count: imports.import_count(),
    })
}

/// [`publish_startup`] with the one bounded refusal that still fits when the stream's wire budget runs out: the launch
/// then reports a typed refusal instead of an unexplained exit. When even that frame does not fit, it is dropped and
/// the decoder's missing-terminal fault is the fallback evidence; either way the rows that fit stay published.
fn publish_manifest(
    manifest: &'static dyn ManifestSink,
    imports: &FrozenManifest,
    preferred_base: u64,
    actual_base: u64,
) -> Result<(), ManifestSinkError> {
    match publish_startup(manifest, imports, preferred_base, actual_base) {
        Ok(()) => Ok(()),
        Err(error) => {
            if let ManifestSinkError::WireOverflow { .. } = error {
                let _ = manifest.frame(&ManifestFrame::Refused {
                    reason: RefusalReason::ManifestOverBudget,
                });
            }
            Err(error)
        }
    }
}

impl Runnable {
    fn run(self, sink: &'static dyn EventSink, channels: BootChannels) -> ! {
        // The startup manifest is finished and closed before the title's callbacks or entry can run: a title thread
        // never shares a pipe with the parent's decoder.
        if let Some(manifest) = channels.manifest() {
            let published = publish_manifest(
                manifest,
                self.imports.manifest(),
                self.image.preferred_base().get(),
                self.image.base().get(),
            );
            manifest.finish();
            if published.is_err() {
                // The launcher could not receive the whole startup manifest. A title must not run behind evidence the
                // launcher would reject: the rows that fit are written, `publish_manifest` has tried the one refusal
                // frame that still fits (dropped when even that one does not), and the host ends with the
                // loader-failure status so the report says what was known.
                flush_stdout();
                // SAFETY: ExitProcess takes any code and does not return; this is the host's own startup thread, and
                // no title code has run yet.
                unsafe { ExitProcess(crate::ExitCode::LoaderFailed as u32) }
            }
        }

        sink.emit(&Event::Mapped {
            preferred_base: self.image.preferred_base().get(),
            actual_base: self.image.base().get(),
            relocated: self.image.relocated(),
        });

        // Every address here was validated against the mapping's actual executable protection; publication is the
        // first time any title thread can observe them, and the `OnceLock` makes it happen once per process.
        set_title_callbacks(self.image.base().get(), self.callbacks.clone());
        call_process_attach(&self.image, &self.callbacks);

        let code = call_entry(self.entry);
        let telemetry = channels.telemetry();
        // One first-writer claim: an entry return that races a trap or a stub panic keeps the winner's status, which
        // is the status this process must end with.
        let status = telemetry.publish_terminal(TerminalKind::EntryReturn, code);
        if fatal_claim_won(telemetry) {
            // A trap or a stub panic claimed the word while the entry was returning: the run's outcome is that fatal
            // path's, so this path publishes no exited line and runs no detach. Both paths end with the winner's
            // status; whichever reaches its termination first ends the process.
            terminate_without_detach(status);
        }
        sink.emit(&Event::Exited { code });
        // A real executable's own TLS callbacks receive `DLL_PROCESS_DETACH` when its process exits after the entry
        // point returned; the title is not one of Windows' modules, so this is that notification.
        call_process_detach(&self.image, &self.callbacks);
        // `ExitProcess` does not drain a buffered writer; the ordering is explicit even though `StdoutSink` flushes.
        flush_stdout();
        // SAFETY: ExitProcess accepts any code and does not return. The title has returned from its entry point, which
        // is what an EXE's loader does for a title whose main thread returned; a thread the title left running is ended
        // with the process, as Windows would.
        unsafe { ExitProcess(status) }
    }
}

/// True when an attached trap or stub panic claimed the terminal word, so an entry return that lost the claim must
/// not publish its own diagnostics or run the title's detach callbacks.
///
/// A detached host has no terminal word: its entry return is the only path and keeps the legacy behavior.
fn fatal_claim_won(telemetry: Telemetry) -> bool {
    telemetry.is_attached()
        && matches!(
            telemetry.claimed_kind(),
            Some(TerminalKind::UnresolvedImport | TerminalKind::StubPanic)
        )
}

/// Reads and validates the image from the private two-phase seam, then runs the whole setup chain.
fn prepare_with_reader(
    options: BootOptions<'_>,
    reader: &mut dyn ImageReader,
    sink: &'static dyn EventSink,
    channels: BootChannels,
    overlay_root: Option<&Path>,
) -> Result<Runnable, LoaderError> {
    let path = options.image;
    let file_len = reader.file_len().map_err(|source| LoaderError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    if file_len > MAX_IMAGE_BYTES {
        return Err(LoaderError::FileTooLarge {
            size: file_len,
            limit: MAX_IMAGE_BYTES,
        });
    }

    // Phase 1: the fixed-size prefix, parsed and validated before anything is reserved or read at the file's size.
    let prefix_bytes = reader
        .read_prefix(MAX_PREFIX_BYTES)
        .map_err(|error| read_error(path, error))?;
    let prefix = PePrefix::parse(&prefix_bytes).map_err(LoaderError::Parse)?;
    let prefix_layout = prefix.layout().map_err(LoaderError::Parse)?;

    // Reserve under the policy before the input-sized read. Nothing allocated after this can take the range.
    let reserved = ReservedImage::reserve(&prefix_layout, options.base_policy)?;

    // Phase 2: the full file. Its allocation is fallible and bounded; a file that grew past the cap is refused.
    let bytes = reader
        .read_full(MAX_IMAGE_BYTES)
        .map_err(|error| read_error(path, error))?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(LoaderError::FileTooLarge {
            size: bytes.len() as u64,
            limit: MAX_IMAGE_BYTES,
        });
    }
    let pe = PeImage::parse(&bytes).map_err(LoaderError::Parse)?;

    // Equivalence with the prefix is checked before the reservation is committed.
    if prefix.headers() != pe.headers() || prefix.sections() != pe.sections() {
        return Err(LoaderError::ImageChanged);
    }
    for index in DIRECTORY_INDICES {
        if prefix.data_directory(index) != pe.data_directory(index) {
            return Err(LoaderError::ImageChanged);
        }
    }
    if pe.layout().map_err(LoaderError::Parse)? != prefix_layout {
        return Err(LoaderError::ImageChanged);
    }
    // A structurally valid but unsupported load config must stop preparation before the reservation is committed and
    // before any title code, callback or entry can run.
    if let Some(load_config) = pe.load_config().map_err(LoaderError::Parse)? {
        load_config
            .boot_support(&pe)
            .map_err(LoaderError::LoadConfig)?;
    }

    // The hooks are published before any import is bound: a mount failure returns here, with the reservation still
    // uncommitted, so no title callback or entry can observe a half-mounted view.
    //
    // A parentless descriptor (`C:\`) names no title directory, and a relative image (`game.exe`) names only an empty
    // parent — an empty root would resolve every read against the process's working directory. Both are refused like
    // any other backing that cannot be a title root, in both boot modes and before anything is installed.
    let base = match path.parent() {
        Some(base) if !base.as_os_str().is_empty() => base,
        _ => {
            return Err(LoaderError::Overlay(OverlayError::UnsupportedBacking {
                path: path.to_path_buf(),
                fault: crate::overlay::BackingFault::NotDirectory,
            }));
        }
    };
    let overlay_hooks = match overlay_root {
        Some(overlay_root) => {
            let hooks = mount_overlay(base, overlay_root)?;
            install_hooks(hooks, overlay_root)?;
            true
        }
        None => {
            // Without an overlay, the image's parent directory is the read-only root the translated paths are opened
            // under.
            let hooks = FileHooks::new(Mode::ReadOnly {
                root: base.to_path_buf(),
            });
            if !crate::file_hooks::install(hooks) {
                // This process publishes one hook table. A real second boot is refused before preparation; the
                // private preparation seam can run more than once in a test process, and each later run keeps the
                // first read-only table.
                tracing::debug!("the file hooks are already published");
            }
            false
        }
    };

    // The hooks are the process's one file table at this point. Publish the same entry points to `emax-hle` before
    // binding, so the CRT's `fopen`/`_Fiopen` and the module queries below open through this boot's overlay or
    // read-only policy. The slot is set-once; a repeated preparation keeps the first table.
    let _ = emax_hle::title::publish_file_api(crate::file_hooks::api(overlay_hooks));

    let writable = Writable {
        image: reserved.commit(&pe)?,
    };
    let bound = writable.bind(&pe, sink, channels.telemetry(), overlay_hooks)?;
    let installed = bound.install_tls(&pe, options.scratch)?;
    let protected = installed.protect(&pe)?;
    protected.validate(&pe)
}

/// Mounts one boot's overlay over `base` and returns the hook state it owns.
///
/// This is the exact mount [`boot_with_channels_and_overlay`] takes, kept as a narrow seam so the refusal cases can be
/// tested without a second process-global boot: every failure is `LoaderError::Overlay` with the core's typed detail.
/// `base` is the title directory as the descriptor spelled it, which is the prefix the title builds its own absolute
/// paths from; the mounted overlay supplies the same directory's verified long spelling as the second root.
fn mount_overlay(
    base: &Path,
    overlay_root: &Path,
) -> Result<crate::file_hooks::FileHooks, LoaderError> {
    let overlay = Overlay::open(base, overlay_root).map_err(LoaderError::Overlay)?;
    Ok(crate::file_hooks::FileHooks::new(Mode::Overlay {
        overlay,
        root: base.to_path_buf(),
    }))
}

/// Publishes the mounted hook state for the process's life.
///
/// The first publication wins; a process that already published one cannot own a second overlay session, so this is a
/// boot failure. `install` drops the refused state, releasing its session lock, before the error is returned.
fn install_hooks(
    hooks: crate::file_hooks::FileHooks,
    overlay_root: &Path,
) -> Result<(), LoaderError> {
    if crate::file_hooks::install(hooks) {
        return Ok(());
    }
    Err(LoaderError::Overlay(OverlayError::Busy {
        path: overlay_root.to_path_buf(),
    }))
}

/// The title's TLS callbacks, rebased for where the image was actually mapped, each required to name title code.
///
/// `emax-pe` rejects a callback below the image base but does not range-check it against `SizeOfImage`, so this is
/// where a callback outside the image becomes an error rather than a call into unmapped memory.
fn rebased_callbacks(pe: &PeImage<'_>, image: &MappedImage) -> Result<Vec<u64>, LoaderError> {
    let Some(tls) = pe.tls().map_err(LoaderError::Parse)? else {
        return Ok(Vec::new());
    };
    let mut callbacks = Vec::with_capacity(tls.callbacks.len());
    for &callback in &tls.callbacks {
        // `emax-pe` guarantees the callback is at or above the preferred base, and both that base and a user mapping
        // end far below the end of the address space, so the offset is a small in-image RVA.
        let offset = callback.get().wrapping_sub(image.preferred_base().get());
        let address = image.base().get().wrapping_add(offset);
        if !is_executable(pe, offset) || !mapped_executable(address) {
            return Err(LoaderError::Parse(PeError::Malformed {
                what: "TLS callback address",
                offset: callback.get() as usize,
            }));
        }
        callbacks.push(address);
    }
    Ok(callbacks)
}

/// Calls each of the title's `DLL_PROCESS_ATTACH` callbacks once, before the entry point.
///
/// Windows only runs a module's process-attach callbacks for modules its own loader loads; the title is mapped by the
/// staged preparation, so this is the call Windows would otherwise make. Thread attach and detach are forwarded from
/// the host's own TLS callback ([`crate::tls::forward_tls_callback`]), which Windows calls for every thread; process
/// detach is [`call_process_detach`], sent only when the entry point returned.
fn call_process_attach(image: &MappedImage, callbacks: &[u64]) {
    for &callback in callbacks {
        let Some(callback) = callback_address(callback) else {
            continue;
        };
        // SAFETY: `callback` is one of the addresses the title's own TLS directory holds, which `rebased_callbacks`
        // checked names an executable section, rebased for this mapping. It is called with exactly what Windows would
        // pass it: the title's base as the module handle, the loader's reason, and a null reserved value.
        unsafe {
            callback(
                image.base().get() as usize as *mut c_void,
                DLL_PROCESS_ATTACH,
                std::ptr::null_mut(),
            )
        };
    }
}

/// Calls each of the title's `DLL_PROCESS_DETACH` callbacks once, when the entry point returned and the process is
/// ending normally.
///
/// A real executable's own TLS callbacks receive `DLL_PROCESS_DETACH` when its process exits after the entry point
/// returns; the title is not one of Windows' modules, so this is that notification. A fatal trap, a stub panic or a
/// terminal word a fatal path won never reaches this: the host terminates with [`terminate_without_detach`], which
/// runs no detach at all.
fn call_process_detach(image: &MappedImage, callbacks: &[u64]) {
    for &callback in callbacks {
        let Some(callback) = callback_address(callback) else {
            continue;
        };
        // SAFETY: as `call_process_attach`: `callback` is one of the title's TLS directory entries, checked as title
        // code inside an executable section and rebased for this mapping. It is called with exactly what Windows would
        // pass it: the title's base as the module handle, the loader's reason, and a null reserved value.
        unsafe {
            callback(
                image.base().get() as usize as *mut c_void,
                DLL_PROCESS_DETACH,
                std::ptr::null_mut(),
            )
        };
    }
}

/// An already-rebased callback address as a function pointer, or `None` for a null entry.
fn callback_address(address: u64) -> Option<TlsCallback> {
    if address == 0 {
        return None;
    }
    // SAFETY: the caller only uses the result to call an address the title's TLS directory listed and `rebased_callbacks`
    // validated as title code inside an executable section; turning it into an `extern "system"` pointer is what that
    // entry is for.
    Some(unsafe { std::mem::transmute::<u64, TlsCallback>(address) })
}

/// The title's entry point as an address in this process, required to lie in an executable section.
fn entry_address(pe: &PeImage<'_>, image: &MappedImage) -> Result<u64, LoaderError> {
    let entry = pe.headers().entry_rva.0;
    let address = image.base().get() + u64::from(entry);
    if !is_executable(pe, u64::from(entry)) || !mapped_executable(address) {
        // `emax-pe` leaves the entry RVA unvalidated; an entry outside the image (or in data) has no code to call, and
        // jumping there would fault in this process instead of reporting which field was wrong.
        return Err(LoaderError::Parse(PeError::Malformed {
            what: "entry point",
            offset: entry as usize,
        }));
    }
    Ok(address)
}

/// True when the page at `address` is committed with an executable protection. This is the mapping's actual
/// protection, after `protect_sections`, not the section header's claim.
fn mapped_executable(address: u64) -> bool {
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `info` is a valid out slot of the size passed; VirtualQuery only reads address-space metadata, so any
    // user-mode address may be queried.
    let written = unsafe {
        VirtualQuery(
            Some(address as usize as *const _),
            &mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if written == 0 {
        return false;
    }
    const EXECUTE: u32 =
        PAGE_EXECUTE.0 | PAGE_EXECUTE_READ.0 | PAGE_EXECUTE_READWRITE.0 | PAGE_EXECUTE_WRITECOPY.0;
    info.Protect.0 & EXECUTE != 0
}

/// True when the RVA `rva` lies inside a section the image marks executable, over the same span the staged protection
/// step protects: `VirtualSize`, or `SizeOfRawData` when the virtual size is zero. That is `map::protection_length`,
/// which both share, so the checked span can never exceed the protected one; a section's raw padding beyond
/// `VirtualSize` is not mapped code.
fn is_executable(pe: &PeImage<'_>, rva: u64) -> bool {
    pe.sections().iter().any(|section| {
        let start = u64::from(section.virtual_address.0);
        let span = protection_length(section.virtual_size, section.raw_size);
        rva >= start && rva < start + u64::from(span) && section.characteristics & MEM_EXECUTE != 0
    })
}

/// Calls the title's entry point as an executable's entry (`extern "system" fn() -> u32`) and returns its code.
fn call_entry(address: u64) -> u32 {
    // SAFETY: `address` is the title's entry, which `entry_address` placed inside a section `map` copied and
    // `protect_sections` made executable. An executable's entry is `extern "system" fn() -> u32` (the console and the
    // Windows x64 ABI agree on a no-CRT image's entry), which is the shape the A1 test title declares.
    let entry: extern "system" fn() -> u32 = unsafe { std::mem::transmute(address) };
    entry()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Mutex, PoisonError};

    use emax_hle::imports::{ImportKey, lookup};
    use emax_pe::{MAX_IMAGE_BYTES, MAX_TLS_BLOCK_BYTES, Rva};

    use windows::Win32::System::Memory::{
        MEM_FREE, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS,
        VIRTUAL_ALLOCATION_TYPE, VirtualAlloc, VirtualFree, VirtualQuery,
    };

    use crate::events::test_support::RecordingSink;
    use crate::events::{
        BindRule, ImportId, MAX_FRAME_BYTES, MAX_WIRE_BYTES, ManifestBuilder, RefusalReason,
    };
    use crate::exit::{RuntimeCounters, SNAPSHOT_WORDS};
    use crate::map::BasePolicy;
    use crate::map::map;
    use crate::overlay::{BackingFault, Overlay, OverlayError};

    const OPTIONAL: usize = 0x58;
    const OPTIONAL_LEN: u16 = 0xF0;
    const SECTION_TABLE: usize = OPTIONAL + OPTIONAL_LEN as usize;
    /// File offset of the fixture's only section, whose RVA is 0x1000.
    const TEXT: usize = 0x400;
    /// File offset of the two-section fixture's `.data`, whose RVA is 0x2000.
    const DATA: usize = 0x800;

    /// One `.text` section at RVA 0x1000 with `characteristics`, `SizeOfImage` 0x2000 and entry `entry_rva`; its bytes
    /// start at file offset `TEXT` and run to the end of the file, and no data directory is set except the one
    /// relocation block below.
    ///
    /// The base relocation directory holds one block with one `DIR64` entry at RVA 0x1008, so the image can be forced
    /// somewhere other than its preferred base.
    fn text_image(characteristics: u32, entry_rva: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x800];
        put(&mut bytes, 0, b"MZ");
        put(&mut bytes, 0x3C, &0x40u32.to_le_bytes());
        put(&mut bytes, 0x40, b"PE\0\0");
        put(&mut bytes, 0x44, &0x8664u16.to_le_bytes());
        put(&mut bytes, 0x46, &1u16.to_le_bytes());
        put(&mut bytes, 0x54, &OPTIONAL_LEN.to_le_bytes());
        put(&mut bytes, 0x56, &0x0022u16.to_le_bytes());
        put(&mut bytes, OPTIONAL, &0x020Bu16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 16, &entry_rva.to_le_bytes());
        put(&mut bytes, OPTIONAL + 24, &0x1_4000_0000u64.to_le_bytes());
        put(&mut bytes, OPTIONAL + 32, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 36, &0x200u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 56, &0x2000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 60, &0x400u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 68, &2u16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 108, &16u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE, b".text\0\0\0");
        put(&mut bytes, SECTION_TABLE + 8, &0x400u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 12, &0x1000u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 16, &0x400u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 20, &(TEXT as u32).to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 36,
            &characteristics.to_le_bytes(),
        );
        // One base relocation block at RVA 0x1300 with one DIR64 entry at RVA 0x1008, so `map` can move the image.
        put(&mut bytes, OPTIONAL + 112 + 8 * 5, &0x1300u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 8 * 5 + 4, &12u32.to_le_bytes());
        put(&mut bytes, TEXT + 0x300, &0x1000u32.to_le_bytes());
        put(&mut bytes, TEXT + 0x304, &12u32.to_le_bytes());
        put(&mut bytes, TEXT + 0x308, &0xA008u16.to_le_bytes());
        bytes
    }

    /// The image bytes `boot` would read, so the pieces under test can parse the same file.
    fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    }

    /// A plain x64 image whose load config declares a CF table one byte into `.text`'s remaining span with 28 entries:
    /// their four-byte extent needs one byte more than the section holds, which the shared classification refuses
    /// before any title code.
    fn short_cfg_table_image() -> Vec<u8> {
        let mut bytes = text_image(0x6000_0020, 0x1000);
        // A load config directory (slot 10) at RVA 0x1200 with Size 0x94 and coherent zero-flag guard metadata.
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 10,
            &0x1200u32.to_le_bytes(),
        );
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 10 + 4,
            &0x94u32.to_le_bytes(),
        );
        put(&mut bytes, TEXT + 0x200, &0x94u32.to_le_bytes());
        put(
            &mut bytes,
            TEXT + 0x200 + 0x70,
            &0x1_4000_1000u64.to_le_bytes(),
        );
        put(
            &mut bytes,
            TEXT + 0x200 + 0x78,
            &0x1_4000_1008u64.to_le_bytes(),
        );
        put(
            &mut bytes,
            TEXT + 0x200 + 0x80,
            &0x1_4000_1391u64.to_le_bytes(),
        );
        put(&mut bytes, TEXT + 0x200 + 0x88, &28u64.to_le_bytes());
        put(&mut bytes, TEXT + 0x200 + 0x90, &0u32.to_le_bytes());
        bytes
    }

    /// A plain x64 image whose size-valid load config declares CFG instrumentation, which this slice refuses before
    /// any title code.
    fn guarded_image() -> Vec<u8> {
        let mut bytes = text_image(0x6000_0020, 0x1000);
        // A load config directory (slot 10) inside `.text` at RVA 0x1200: Size 0x94 with CFG instrumented.
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 10,
            &0x1200u32.to_le_bytes(),
        );
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 10 + 4,
            &0x94u32.to_le_bytes(),
        );
        put(&mut bytes, TEXT + 0x200, &0x94u32.to_le_bytes());
        put(&mut bytes, TEXT + 0x200 + 0x90, &0x100u32.to_le_bytes());
        bytes
    }

    /// A plain x64 image whose load config declares CFG metadata but stops below `GuardFlags`: the guard shape is
    /// uninterpretable, which the shared classification refuses before any title code.
    fn guard_fields_without_flags_image() -> Vec<u8> {
        let mut bytes = text_image(0x6000_0020, 0x1000);
        // A load config directory (slot 10) at RVA 0x1200 with Size 0x90: the CFG group is present, `GuardFlags`
        // is past the declared size.
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 10,
            &0x1200u32.to_le_bytes(),
        );
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 10 + 4,
            &0x90u32.to_le_bytes(),
        );
        put(&mut bytes, TEXT + 0x200, &0x90u32.to_le_bytes());
        put(
            &mut bytes,
            TEXT + 0x200 + 0x70,
            &0x1_4000_1340u64.to_le_bytes(),
        );
        put(
            &mut bytes,
            TEXT + 0x200 + 0x78,
            &0x1_4000_1348u64.to_le_bytes(),
        );
        put(
            &mut bytes,
            TEXT + 0x200 + 0x80,
            &0x1_4000_1350u64.to_le_bytes(),
        );
        put(&mut bytes, TEXT + 0x200 + 0x88, &4u64.to_le_bytes());
        bytes
    }

    /// Points the TLS data directory (10th) at a 40-byte directory at RVA 0x1140 inside `.text`, whose callbacks list
    /// is at RVA 0x1200 holding `callback` and a null terminator.
    fn with_tls_callbacks(bytes: &mut [u8], callback: u64) {
        put(bytes, OPTIONAL + 112 + 8 * 9, &0x1140u32.to_le_bytes());
        put(bytes, OPTIONAL + 112 + 8 * 9 + 4, &40u32.to_le_bytes());
        // Start/End of the (empty) template, then the index slot, then the callback list.
        put(bytes, TEXT + 0x140, &0u64.to_le_bytes());
        put(bytes, TEXT + 0x148, &0u64.to_le_bytes());
        put(bytes, TEXT + 0x150, &0x1_4000_1180u64.to_le_bytes());
        put(bytes, TEXT + 0x158, &0x1_4000_1200u64.to_le_bytes());
        put(bytes, TEXT + 0x200, &callback.to_le_bytes());
        put(bytes, TEXT + 0x208, &0u64.to_le_bytes());
    }

    /// A two-section image for the boot-order test: `.text` (read-execute) at RVA 0x1000 holds a 16-byte TLS template at
    /// RVA 0x1100, its index slot at 0x1120, the directory at 0x1140 and one callback at 0x1020; `entry_rva` is the
    /// caller's: the malformed-entry test points it at `.data` (read-write) at RVA 0x2000, on a page of its own (a
    /// shared page would be re-protected by the later `VirtualProtect`), and the trap-in-attach fixture at `.text`. One
    /// `DIR64` entry at RVA 0x1100 (the template's first pointer) lets `map` move the image. The callback's bytes are
    /// the caller's to fill in.
    fn image_with_a_callback(entry_rva: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; DATA + 0x200];
        put(&mut bytes, 0, b"MZ");
        put(&mut bytes, 0x3C, &0x40u32.to_le_bytes());
        put(&mut bytes, 0x40, b"PE\0\0");
        put(&mut bytes, 0x44, &0x8664u16.to_le_bytes());
        put(&mut bytes, 0x46, &2u16.to_le_bytes());
        put(&mut bytes, 0x54, &OPTIONAL_LEN.to_le_bytes());
        put(&mut bytes, 0x56, &0x0022u16.to_le_bytes());
        put(&mut bytes, OPTIONAL, &0x020Bu16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 16, &entry_rva.to_le_bytes());
        put(&mut bytes, OPTIONAL + 24, &0x1_4000_0000u64.to_le_bytes());
        put(&mut bytes, OPTIONAL + 32, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 36, &0x200u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 56, &0x3000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 60, &0x400u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 68, &2u16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 108, &16u32.to_le_bytes());
        // `.text`, read-execute.
        put(&mut bytes, SECTION_TABLE, b".text\0\0\0");
        put(&mut bytes, SECTION_TABLE + 8, &0x400u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 12, &0x1000u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 16, &0x400u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 20, &(TEXT as u32).to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 36,
            &0x6000_0020u32.to_le_bytes(),
        );
        // `.data`, read-write: the entry point lands here, outside every executable section.
        put(&mut bytes, SECTION_TABLE + 40, b".data\0\0\0");
        put(&mut bytes, SECTION_TABLE + 40 + 8, &0x200u32.to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 40 + 12,
            &0x2000u32.to_le_bytes(),
        );
        put(&mut bytes, SECTION_TABLE + 40 + 16, &0x200u32.to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 40 + 20,
            &(DATA as u32).to_le_bytes(),
        );
        put(
            &mut bytes,
            SECTION_TABLE + 40 + 36,
            &0xC000_0040u32.to_le_bytes(),
        );
        // One `DIR64` relocation at RVA 0x1100, the template's first pointer.
        put(&mut bytes, OPTIONAL + 112 + 8 * 5, &0x1300u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 8 * 5 + 4, &12u32.to_le_bytes());
        put(&mut bytes, TEXT + 0x300, &0x1000u32.to_le_bytes());
        put(&mut bytes, TEXT + 0x304, &12u32.to_le_bytes());
        put(&mut bytes, TEXT + 0x308, &0xA100u16.to_le_bytes());
        // The TLS directory: template 0x1100..0x1110 (its first pointer relocates), index 0x1120, one callback at
        // 0x1020 and a null terminator.
        put(&mut bytes, OPTIONAL + 112 + 8 * 9, &0x1140u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 8 * 9 + 4, &40u32.to_le_bytes());
        put(&mut bytes, TEXT + 0x100, &0x1_4000_1000u64.to_le_bytes());
        put(&mut bytes, TEXT + 0x108, b"emax-tls");
        put(&mut bytes, TEXT + 0x140, &0x1_4000_1100u64.to_le_bytes());
        put(&mut bytes, TEXT + 0x148, &0x1_4000_1110u64.to_le_bytes());
        put(&mut bytes, TEXT + 0x150, &0x1_4000_1120u64.to_le_bytes());
        put(&mut bytes, TEXT + 0x158, &0x1_4000_1170u64.to_le_bytes());
        put(&mut bytes, TEXT + 0x160, &8u32.to_le_bytes());
        put(&mut bytes, TEXT + 0x170, &0x1_4000_1020u64.to_le_bytes());
        put(&mut bytes, TEXT + 0x178, &0u64.to_le_bytes());
        bytes
    }

    /// `image_with_a_callback` with one import the rule table has no row for, and a callback that jumps through the
    /// import's address-table slot. Binding writes a trap thunk's address into that slot, so calling the callback
    /// enters the thunk. Everything this adds is file-backed in `.text`'s free tail: the import descriptor at RVA
    /// 0x1340, its lookup table at 0x1380, the DLL name at 0x13A0, the address table at 0x13C0 and the hint/name entry
    /// at 0x13E0; the entry (`xor eax, eax; ret`) sits at RVA 0x1040, which the trap must end the process before.
    fn image_whose_callback_traps(dll: &str, import: &str) -> Vec<u8> {
        const ADDRESS_SLOT: u32 = 0x13C0;
        const DESCRIPTOR: usize = TEXT + 0x340;
        const LOOKUP: usize = TEXT + 0x380;
        const DLL_NAME: usize = TEXT + 0x3A0;
        const ADDRESS_TABLE: usize = TEXT + 0x3C0;
        const HINT_NAME: usize = TEXT + 0x3E0;

        assert!(
            dll.len() < 0x20 && import.len() < 0x1E,
            "the fixture's names must fit between their tables"
        );
        let mut bytes = image_with_a_callback(0x1040);
        // The callback, `jmp qword ptr [rip + address slot]`: a RIP-relative target moves with the image, so it needs
        // no relocation entry and reaches the slot wherever `boot` maps the image.
        let displacement = ADDRESS_SLOT - (0x1020 + 6);
        put(&mut bytes, TEXT + 0x20, &[0xFF, 0x25]);
        put(&mut bytes, TEXT + 0x22, &displacement.to_le_bytes());
        // The entry point, in `.text` so validation passes: `xor eax, eax; ret`. The trap must run before it.
        put(&mut bytes, TEXT + 0x40, &[0x31, 0xC0, 0xC3]);
        // Data directory 1 names the import table: one descriptor here and its all-zero terminator after it.
        put(&mut bytes, OPTIONAL + 112 + 8, &0x1340u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 8 + 4, &40u32.to_le_bytes());
        // The descriptor: its lookup table, its DLL name and its address table.
        put(&mut bytes, DESCRIPTOR, &0x1380u32.to_le_bytes());
        put(&mut bytes, DESCRIPTOR + 12, &0x13A0u32.to_le_bytes());
        put(&mut bytes, DESCRIPTOR + 16, &ADDRESS_SLOT.to_le_bytes());
        // One hint/name thunk in the lookup table and the same RVA as the address table's placeholder, each terminated.
        put(&mut bytes, LOOKUP, &0x13E0u64.to_le_bytes());
        put(&mut bytes, LOOKUP + 8, &0u64.to_le_bytes());
        put(&mut bytes, ADDRESS_TABLE, &0x13E0u64.to_le_bytes());
        put(&mut bytes, ADDRESS_TABLE + 8, &0u64.to_le_bytes());
        // The names: the DLL at its descriptor's RVA, and a zero hint followed by the imported symbol.
        put(&mut bytes, DLL_NAME, dll.as_bytes());
        bytes[DLL_NAME + dll.len()] = 0;
        put(&mut bytes, HINT_NAME + 2, import.as_bytes());
        bytes[HINT_NAME + 2 + import.len()] = 0;
        bytes
    }

    /// Writes `mov rax, counter; lock inc qword ptr [rax]; ret` at file offset `at`, so the callback the fixture's TLS
    /// directory names records its call instead of returning silently. A title callback is called inside the mapped
    /// image, where a Rust function cannot be placed; the counter is a process address, not an image RVA, so no
    /// relocation entry names it.
    fn write_recording_callback(bytes: &mut [u8], at: usize, counter: *const AtomicU64) {
        let mut code = [0u8; 15];
        code[..2].copy_from_slice(&[0x48, 0xB8]);
        code[2..10].copy_from_slice(&(counter as usize as u64).to_le_bytes());
        code[10..14].copy_from_slice(&[0xF0, 0x48, 0xFF, 0x00]);
        code[14] = 0xC3;
        bytes[at..at + code.len()].copy_from_slice(&code);
    }

    /// A scratch directory this test owns, emptied first so an earlier run's carrier cannot be loaded in its place.
    fn scratch(tag: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("emax-loader-run-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn an_entry_outside_an_executable_section_is_a_typed_error() {
        for (characteristics, entry) in [
            // Read-only data: there is no code there.
            (0x4000_0040u32, 0x1000u32),
            // Past the section's span.
            (0x6000_0020, 0x2000),
            // The headers: not a section at all.
            (0x6000_0020, 0x100),
        ] {
            let bytes = text_image(characteristics, entry);
            let pe = PeImage::parse(&bytes).expect("the fixture parses");
            let image = map(&pe, true).expect("the fixture maps elsewhere");

            let error = entry_address(&pe, &image)
                .expect_err("an entry outside executable code cannot be called");

            assert!(
                matches!(
                    error,
                    LoaderError::Parse(PeError::Malformed {
                        what: "entry point",
                        ..
                    })
                ),
                "{characteristics:#010x}, entry {entry:#x}: {error:?}"
            );
        }
    }

    #[test]
    fn an_entry_inside_an_executable_section_is_the_mapped_address() {
        let bytes = text_image(0x6000_0020, 0x1010);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        image
            .protect_sections(&pe)
            .expect("the section protections are applied");

        let entry = entry_address(&pe, &image).expect("the entry is in executable code");

        assert_eq!(entry, image.base().get() + 0x1010);
    }

    #[test]
    fn a_tls_callback_outside_the_image_is_a_parse_error_not_a_call() {
        // The TLS directory's `AddressOfCallBacks` is the tenth data directory; `emax-pe` checks a callback is at or
        // above the image base and that the list ends inside its section, but not that the address maps code.
        let mut bytes = text_image(0x6000_0020, 0x1000);
        with_tls_callbacks(&mut bytes, 0x1_4000_9000);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        assert_eq!(
            pe.tls()
                .expect("the directory parses")
                .map(|tls| tls.callbacks),
            Some(vec![emax_pe::TitleVa::new(0x1_4000_9000)]),
            "the fixture's directory names a callback past the image"
        );
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let error = rebased_callbacks(&pe, &image)
            .expect_err("a callback outside the image cannot be called");

        assert!(
            matches!(
                error,
                LoaderError::Parse(PeError::Malformed {
                    what: "TLS callback address",
                    ..
                })
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_relocated_callback_is_rebased_by_the_load_delta() {
        let mut bytes = text_image(0x6000_0020, 0x1000);
        with_tls_callbacks(&mut bytes, 0x1_4000_1020);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        assert_eq!(
            pe.tls()
                .expect("the directory parses")
                .expect("the fixture has a directory")
                .callbacks,
            vec![emax_pe::TitleVa::new(0x1_4000_1020)],
            "the fixture's directory names one callback in `.text`"
        );
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        assert!(
            image.relocated(),
            "the fixture must move for the rebase to show"
        );
        image
            .protect_sections(&pe)
            .expect("the section protections are applied");

        let callbacks = rebased_callbacks(&pe, &image).expect("the callback is title code");

        assert_eq!(
            callbacks,
            vec![image.base().get() + 0x1020],
            "the callback moved with the image"
        );
    }

    /// A manifest sink that keeps every frame the loader wrote and whether it was finished. The host's pipe sink is
    /// the production implementation; this is the same contract without I/O.
    #[derive(Default)]
    struct RecordingManifest {
        frames: Mutex<Vec<ManifestFrame>>,
        finished: AtomicBool,
    }

    impl RecordingManifest {
        fn frames(&self) -> Vec<ManifestFrame> {
            self.frames
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }

        fn finished(&self) -> bool {
            self.finished.load(Ordering::SeqCst)
        }
    }

    impl ManifestSink for RecordingManifest {
        fn frame(&self, frame: &ManifestFrame) -> Result<(), ManifestSinkError> {
            self.frames
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(frame.clone());
            Ok(())
        }

        fn finish(&self) {
            self.finished.store(true, Ordering::SeqCst);
        }
    }

    /// A sink that refuses every row and terminal frame after `rows` rows, the way a full wire budget does, and still
    /// accepts the one bounded `Refused` frame the host tries in its place.
    #[derive(Default)]
    struct RefusingManifest {
        frames: Mutex<Vec<ManifestFrame>>,
        rows: usize,
        finished: AtomicBool,
    }

    impl RefusingManifest {
        fn frames(&self) -> Vec<ManifestFrame> {
            self.frames
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }

        fn finished(&self) -> bool {
            self.finished.load(Ordering::SeqCst)
        }
    }

    impl ManifestSink for RefusingManifest {
        fn frame(&self, frame: &ManifestFrame) -> Result<(), ManifestSinkError> {
            let mut frames = self.frames.lock().unwrap_or_else(PoisonError::into_inner);
            let published = frames
                .iter()
                .filter(|frame| matches!(frame, ManifestFrame::Bound { .. }))
                .count();
            if published >= self.rows && !matches!(frame, ManifestFrame::Refused { .. }) {
                return Err(ManifestSinkError::WireOverflow {
                    sent: 0,
                    limit: 0,
                    frame: 0,
                });
            }
            frames.push(frame.clone());
            Ok(())
        }

        fn finish(&self) {
            self.finished.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn the_wire_budget_refuses_the_frame_that_would_cross_the_cap() {
        let mut budget = WireBudget::new(MAX_WIRE_BYTES);
        let frame = MAX_FRAME_BYTES;
        let charged = frame as u64 + 1;
        let fitting = MAX_WIRE_BYTES / charged;
        for _ in 0..fitting {
            budget.charge(frame).expect("the frame fits");
        }
        assert_eq!(budget.sent(), fitting * charged);
        assert_eq!(budget.limit(), MAX_WIRE_BYTES);

        let refused = budget
            .charge(frame)
            .expect_err("the next frame would cross the cap");
        assert!(
            matches!(
                refused,
                ManifestSinkError::WireOverflow { sent, limit, frame: len }
                    if sent == fitting * charged && limit == MAX_WIRE_BYTES && len == charged
            ),
            "{refused:?}"
        );
        assert_eq!(
            budget.sent(),
            fitting * charged,
            "a refused frame is not charged"
        );

        let room = MAX_WIRE_BYTES - budget.sent();
        assert!(room < charged, "the refusal really was one frame too big");
        let room = usize::try_from(room).expect("the remaining room is one frame");
        budget
            .charge(room - 1)
            .expect("a frame exactly filling the remaining room fits");
        assert_eq!(budget.sent(), MAX_WIRE_BYTES);
        assert!(
            matches!(
                budget.charge(0),
                Err(ManifestSinkError::WireOverflow { .. })
            ),
            "not even an empty frame fits once the cap is reached"
        );
    }

    #[test]
    fn an_over_budget_manifest_ends_with_one_typed_refusal() {
        let mut builder = ManifestBuilder::new();
        for (dll, import) in [("a.dll", "First"), ("a.dll", "Second"), ("b.dll", "Third")] {
            builder.push(dll.to_owned(), import.to_owned(), BindRule::Stub);
        }
        let imports = builder.freeze();
        let sink: &'static RefusingManifest = Box::leak(Box::new(RefusingManifest {
            rows: 1,
            ..RefusingManifest::default()
        }));

        let error = publish_manifest(sink, &imports, 0x1_4000_0000, 0x1_4000_0000)
            .expect_err("the second row does not fit");

        assert!(
            matches!(error, ManifestSinkError::WireOverflow { .. }),
            "{error:?}"
        );
        assert_eq!(
            sink.frames(),
            [
                ManifestFrame::Bound {
                    id: ImportId::new(0),
                    dll: "a.dll".to_owned(),
                    import: "First".to_owned(),
                    rule: BindRule::Stub,
                },
                ManifestFrame::Refused {
                    reason: RefusalReason::ManifestOverBudget,
                },
            ],
            "the rows that fit stay, and one bounded refusal takes the terminal slot"
        );
        assert!(
            !sink.finished(),
            "closing the manifest stays the caller's step, so the refusal can still be written"
        );
    }

    #[test]
    fn an_unsupported_machine_is_a_bounded_refusal_reason() {
        assert_eq!(
            refusal_reason(&LoaderError::Parse(PeError::UnsupportedMachine(0x14c))),
            Some(RefusalReason::UnsupportedImage)
        );
        assert_eq!(
            refusal_reason(&LoaderError::Parse(PeError::BadDosMagic)),
            None,
            "a file that is not a PE has no readiness refusal token"
        );
        assert_eq!(
            refusal_reason(&LoaderError::ImageChanged),
            Some(RefusalReason::PrefixChanged)
        );
    }

    #[test]
    fn boot_writes_the_session_frame_before_a_missing_image_fails() {
        let manifest: &'static RecordingManifest =
            Box::leak(Box::new(RecordingManifest::default()));
        let sink: &'static RecordingSink = Box::leak(Box::new(RecordingSink::new()));
        let missing = std::env::temp_dir().join("emax-manifest-session-only.exe");
        let scratch = std::env::temp_dir();

        // SAFETY: the image is missing, so the call fails while opening it and never reaches native code.
        let error = unsafe {
            boot_with_channels(
                BootOptions {
                    image: &missing,
                    scratch: &scratch,
                    base_policy: BasePolicy::AllowRelocate,
                },
                sink,
                BootChannels::attach(Telemetry::detached(), manifest),
            )
        }
        .expect_err("a missing image cannot be read");

        assert!(matches!(error, LoaderError::Read { .. }), "{error:?}");
        assert_eq!(
            manifest.frames(),
            [ManifestFrame::Session {
                version: WIRE_VERSION
            }],
            "the session frame is the one thing a pre-image failure publishes"
        );
        assert!(manifest.finished(), "the manifest is closed on failure");
        assert!(sink.events().is_empty(), "nothing was reported");
    }

    #[test]
    fn boot_refuses_an_unsupported_image_with_one_terminal_frame() {
        let manifest: &'static RecordingManifest =
            Box::leak(Box::new(RecordingManifest::default()));
        let sink: &'static RecordingSink = Box::leak(Box::new(RecordingSink::new()));
        let image =
            std::env::temp_dir().join(format!("emax-manifest-guarded-{}.exe", std::process::id()));
        std::fs::write(&image, guarded_image()).expect("the guarded fixture is written");
        let scratch = std::env::temp_dir();

        // SAFETY: the guarded fixture is refused at load-config readiness before any callback or entry, so no title
        // code runs.
        let error = unsafe {
            boot_with_channels(
                BootOptions {
                    image: &image,
                    scratch: &scratch,
                    base_policy: BasePolicy::AllowRelocate,
                },
                sink,
                BootChannels::attach(Telemetry::detached(), manifest),
            )
        }
        .expect_err("a guarded image is refused");
        let _ = std::fs::remove_file(&image);

        assert!(
            matches!(
                error,
                LoaderError::LoadConfig(emax_pe::UnsupportedLoadConfig::GuardFlags {
                    flags: 0x100
                })
            ),
            "{error:?}"
        );
        assert_eq!(
            manifest.frames(),
            [
                ManifestFrame::Session {
                    version: WIRE_VERSION
                },
                ManifestFrame::Refused {
                    reason: RefusalReason::UnsupportedLoadConfig
                },
            ],
            "a readiness refusal is one typed terminal frame in place of Mapped"
        );
        assert!(
            manifest.finished(),
            "the manifest is closed before the host exits"
        );
        assert!(
            sink.events().is_empty(),
            "failed readiness must not publish an event"
        );
    }

    /// A temporary tree this test owns: removed when dropped, created under the temp directory.
    struct BootTree(std::path::PathBuf);

    impl BootTree {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "emax-loader-overlay-boot-{}-{tag}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("the fixture tree is created");
            Self(root)
        }

        fn dir(&self, name: &str) -> std::path::PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(&path).expect("a fixture directory is created");
            path
        }

        fn file(&self, name: &str, bytes: &[u8]) -> std::path::PathBuf {
            let path = self.0.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("a fixture parent is created");
            }
            std::fs::write(&path, bytes).expect("a fixture file is written");
            path
        }
    }

    impl Drop for BootTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Every path under `root` with a file's bytes, so a failed boot can be shown to have written nothing.
    fn tree_snapshot(root: &Path) -> Vec<(String, Option<Vec<u8>>)> {
        fn walk(root: &Path, directory: &Path, out: &mut Vec<(String, Option<Vec<u8>>)>) {
            for entry in std::fs::read_dir(directory)
                .expect("the fixture tree is readable")
                .flatten()
            {
                let path = entry.path();
                let relative = path
                    .strip_prefix(root)
                    .expect("every entry is under the fixture root")
                    .to_string_lossy()
                    .into_owned();
                if path.is_dir() {
                    out.push((relative, None));
                    walk(root, &path, out);
                } else {
                    out.push((relative, std::fs::read(&path).ok()));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort_by(|left, right| left.0.cmp(&right.0));
        out
    }

    /// A directory junction from `link` to `target`, when this account may create one.
    fn try_junction(target: &Path, link: &Path) -> bool {
        std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn overlay_boot_refuses_unavailable_root() {
        let tree = BootTree::new("refusal");
        let base = tree.dir("base");
        let image = tree.file("base/basic.exe", &text_image(0x6000_0020, 0x1000));
        let overlay = tree.dir("overlay");

        // Overlap: an overlay inside the base, and a base inside the overlay, are both refused by the mount helper
        // the boot itself uses.
        let inside = tree.dir("base/inside");
        for (mount_base, root) in [(&base, &inside), (&inside, &base)] {
            let Err(error) = mount_overlay(mount_base, root) else {
                panic!("overlapping roots cannot be mounted");
            };
            assert!(
                matches!(
                    error,
                    LoaderError::Overlay(OverlayError::RootOverlap { .. })
                ),
                "{error:?}"
            );
        }

        // A path whose traversed component is a reparse point is refused before any state is created. Junction
        // creation is a fixture privilege, so a machine that cannot create one skips only this case.
        let real = tree.dir("real-overlay");
        tree.dir("real-overlay/inner");
        let junction = tree.0.join("junction");
        if try_junction(&real, &junction) {
            let Err(error) = mount_overlay(&base, &junction.join("inner")) else {
                panic!("a traversed reparse component is refused");
            };
            assert!(
                matches!(
                    error,
                    LoaderError::Overlay(OverlayError::UnsupportedBacking {
                        fault: BackingFault::ReparsePoint,
                        ..
                    })
                ),
                "{error:?}"
            );
        }

        // An already locked root: one live session holds the overlay, and the one boot this process may attempt must
        // refuse without publishing anything.
        let held = Overlay::open(&base, &overlay).expect("the test holds the overlay session");
        let base_before = tree_snapshot(&base);
        let overlay_before = tree_snapshot(&overlay);
        let manifest: &'static RecordingManifest =
            Box::leak(Box::new(RecordingManifest::default()));
        let sink: &'static RecordingSink = Box::leak(Box::new(RecordingSink::new()));
        let scratch = tree.dir("scratch");

        // SAFETY: the overlay root is locked by this test, so the boot fails at the mount after parsing the image and
        // before binding, TLS, protection, callbacks or the entry point; no title code can run.
        let error = unsafe {
            boot_with_channels_and_overlay(
                BootOptions {
                    image: &image,
                    scratch: &scratch,
                    base_policy: BasePolicy::AllowRelocate,
                },
                sink,
                BootChannels::attach(Telemetry::detached(), manifest),
                Some(&overlay),
            )
        }
        .expect_err("a locked overlay root cannot be mounted");

        assert!(
            matches!(error, LoaderError::Overlay(OverlayError::Busy { .. })),
            "{error:?}"
        );
        assert_eq!(
            refusal_reason(&error),
            Some(RefusalReason::OverlayUnavailable),
            "a mount refusal is the bounded readiness token"
        );
        assert_eq!(
            manifest.frames(),
            [
                ManifestFrame::Session {
                    version: WIRE_VERSION
                },
                ManifestFrame::Refused {
                    reason: RefusalReason::OverlayUnavailable
                },
            ],
            "the complete refusal replaces the terminal Mapped frame"
        );
        assert!(manifest.finished(), "the manifest is closed on the refusal");
        assert!(
            sink.events().is_empty(),
            "no bound, mapped or trap event may be published: {:?}",
            sink.events()
        );
        assert_eq!(tree_snapshot(&base), base_before, "the base is unchanged");
        assert_eq!(
            tree_snapshot(&overlay),
            overlay_before,
            "the rejected overlay is unchanged"
        );

        // No session was published: if the failed boot had installed hooks, the process-lifetime state would still
        // hold the root's session lock and this reopen would be Busy.
        drop(held);
        let reopened =
            Overlay::open(&base, &overlay).expect("a failed boot publishes no file-hook session");
        drop(reopened);
    }

    #[test]
    fn boot_reports_a_missing_image_as_a_typed_error() {
        let sink: &'static RecordingSink = Box::leak(Box::new(RecordingSink::new()));
        let missing = std::env::temp_dir().join("emax-run-no-such-image.exe");

        let scratch = std::env::temp_dir();
        // SAFETY: the test names a missing file, so `boot` fails while opening it and never reaches native code.
        let error = unsafe {
            boot(
                BootOptions {
                    image: &missing,
                    scratch: &scratch,
                    base_policy: BasePolicy::ForceRelocate,
                },
                sink,
            )
        }
        .expect_err("a missing image cannot be read");

        assert!(matches!(error, LoaderError::Read { .. }), "{error:?}");
        assert!(sink.events().is_empty(), "nothing was reported");
    }

    #[test]
    fn a_second_boot_attempt_is_rejected() {
        let missing = std::env::temp_dir().join("emax-no-second-boot.exe");
        let scratch = std::env::temp_dir();
        let options = || BootOptions {
            image: &missing,
            scratch: &scratch,
            base_policy: BasePolicy::AllowRelocate,
        };
        // SAFETY: the image is missing, so both calls fail before native code; this test only exercises the
        // once-per-child guard.
        let first = unsafe { boot(options(), &crate::events::StdoutSink) };
        assert!(matches!(first, Err(LoaderError::Read { .. })), "{first:?}");
        // SAFETY: as above; the second call is refused before it opens anything.
        let second = unsafe { boot(options(), &crate::events::StdoutSink) };
        assert!(
            matches!(second, Err(LoaderError::AlreadyBooted)),
            "{second:?}"
        );
    }

    #[test]
    fn an_invalid_entry_is_rejected_before_a_tls_callback_runs() {
        // A valid callback and an entry point in `.data`: before the entry is validated the callback is not called and
        // nothing is announced as mapped. A callback that ran would record its call in `CALLS`.
        static CALLS: AtomicU64 = AtomicU64::new(0);
        let mut bytes = image_with_a_callback(0x2000);
        write_recording_callback(&mut bytes, TEXT + 0x20, std::ptr::addr_of!(CALLS));
        let dir = scratch("callback-order");
        std::fs::create_dir_all(&dir).expect("the scratch directory is created");
        let image = dir.join("callback.exe");
        std::fs::write(&image, &bytes).expect("the fixture is written");
        let sink: &'static RecordingSink = Box::leak(Box::new(RecordingSink::new()));

        // SAFETY: the fixture's entry is in `.data`, so `boot` rejects it before any title code runs. The test is not
        // the production host, but it exercises exactly the preparation failure that must precede native execution.
        let error = unsafe {
            boot(
                BootOptions {
                    image: &image,
                    scratch: &dir,
                    base_policy: BasePolicy::ForceRelocate,
                },
                sink,
            )
        }
        .expect_err("an entry in .data cannot be called");

        assert!(
            matches!(
                error,
                LoaderError::Parse(PeError::Malformed {
                    what: "entry point",
                    ..
                })
            ),
            "{error:?}"
        );
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            0,
            "the TLS callback ran before the entry point was validated"
        );
        assert!(
            sink.events().is_empty(),
            "nothing of the title is announced for an image that never runs: {:?}",
            sink.events()
        );
    }

    /// The trap-in-attach child's full libtest name. `--exact` matches the module path, not the bare function, so the
    /// name is spelled once here and used by both the parent and the selection.
    const TRAP_IN_ATTACH_CHILD: &str =
        "run::tests::trap_in_a_process_attach_callback_child_process";

    /// The fixture's import: `emax_hle::imports::lookup` has no row for the pair, so binding gives the address-table
    /// slot a trap thunk — the only way the callback can reach the trap path.
    const TRAP_DLL: &str = "emax_unknown.dll";
    const TRAP_IMPORT: &str = "NoSuchImport";

    /// Runs this test binary again with one ignored child test, capturing both streams.
    fn run_child(name: &str) -> std::process::Output {
        let exe = std::env::current_exe().expect("the test binary has a path");
        std::process::Command::new(exe)
            .args(["--exact", name, "--ignored", "--nocapture"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("the child starts")
    }

    /// One field of an event line as [`Event::to_json_line`] writes it: `"<name>":"<value>"`. A line without the field
    /// (the harness's own output) is `None`. The event schema is this crate's own and fixed, so the quoted pair is
    /// enough: no JSON parser, and no assertion on a substring that is not the field.
    fn event_field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
        let marker = format!("\"{name}\":\"");
        let rest = line.split_once(marker.as_str())?.1;
        rest.split('"').next()
    }

    /// The `event` tag of every event line of the child's stdout, in the order the child wrote them.
    fn event_tags(stdout: &str) -> Vec<&str> {
        stdout
            .lines()
            .filter_map(|line| event_field(line, "event"))
            .collect()
    }

    /// The child: boots [`image_whose_callback_traps`] through the real [`boot`], whose TLS process-attach callback
    /// reaches the trap import. It cannot return.
    #[test]
    #[ignore = "child of a_trap_in_a_process_attach_callback_is_mapped_and_trapped: it ends the process"]
    fn trap_in_a_process_attach_callback_child_process() {
        let dir = scratch("trap-in-attach");
        std::fs::create_dir_all(&dir).expect("the child's scratch directory is created");
        let image = dir.join("trap-in-attach.exe");
        std::fs::write(&image, image_whose_callback_traps(TRAP_DLL, TRAP_IMPORT))
            .expect("the child's fixture is written");

        // SAFETY: this ignored child is the disposable test harness for exactly one synthetic supplied image. Its TLS
        // process-attach callback deliberately reaches an unresolved import, so `boot` ends this process instead of
        // returning.
        let result = unsafe {
            boot(
                BootOptions {
                    image: &image,
                    scratch: &dir,
                    base_policy: BasePolicy::ForceRelocate,
                },
                &crate::events::StdoutSink,
            )
        };

        eprintln!("boot returned instead of the callback's trap ending the process: {result:?}");
        std::process::exit(1);
    }

    #[test]
    fn a_trap_in_a_process_attach_callback_is_mapped_and_trapped() {
        // A fixture guard: if the rule table ever gains this import, binding writes a real address and the callback
        // runs a stub instead of trapping.
        assert!(
            lookup(TRAP_DLL, ImportKey::Name(TRAP_IMPORT)).is_none(),
            "the fixture's import must have no rule, so binding gives it a trap thunk"
        );

        let output = run_child(TRAP_IN_ATTACH_CHILD);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tags = event_tags(&stdout);

        assert_eq!(
            output.status.code().map(|code| code as u32),
            Some(0xE0A0_0002),
            "the callback's trap exits with the unresolved-import code; events {tags:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            !tags.contains(&"exited"),
            "the trap ends the process before the entry point, so no exited line may follow it; events {tags:?}\nstderr:\n{stderr}"
        );
        assert_eq!(
            tags,
            ["bound", "mapped", "trap"],
            "the process-attach callback must run after every bound line and the mapped line; events actually seen: {tags:?}\nstderr:\n{stderr}"
        );
        let trap = stdout
            .lines()
            .find(|line| event_field(line, "event") == Some("trap"))
            .unwrap_or_else(|| {
                panic!("no trap line in the child's output:\nstdout:\n{stdout}\nstderr:\n{stderr}")
            });
        for (field, expected) in [
            ("dll", TRAP_DLL),
            ("import", TRAP_IMPORT),
            ("reason", "unresolved_import"),
        ] {
            assert_eq!(
                event_field(trap, field),
                Some(expected),
                "the trap line names {field}; line: {trap}\nstderr:\n{stderr}"
            );
        }
    }

    #[test]
    fn is_executable_stops_at_the_protected_span_not_the_raw_padding() {
        // A section's raw data is padded to `FileAlignment`, so `SizeOfRawData` can exceed `VirtualSize` — the test
        // title's `.text` is 0x11F virtual against 0x200 raw. The loader maps `VirtualSize` bytes and
        // `protect_sections` protects the same span, so an RVA in the padding is not code.
        let mut bytes = text_image(0x6000_0020, 0x1000);
        put(&mut bytes, SECTION_TABLE + 8, &0x300u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 16, &0x400u32.to_le_bytes());
        let pe = PeImage::parse(&bytes).expect("the fixture parses");

        assert!(
            is_executable(&pe, Rva(0x12FF).0.into()),
            "the last byte of the virtual span is callable"
        );
        assert!(
            !is_executable(&pe, Rva(0x1300).0.into()),
            "the first byte of the raw padding is not part of the section"
        );
    }

    #[test]
    fn is_executable_follows_the_sections_own_protection() {
        let bytes = text_image(0x6000_0020, 0x1000);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");

        assert!(is_executable(&pe, Rva(0x1000).0.into()));
        assert!(is_executable(&pe, Rva(0x13FF).0.into()));
        assert!(!is_executable(&pe, Rva(0x1400).0.into()));
        assert!(!is_executable(&pe, Rva(0x0).0.into()));

        // The same span with a read-only section: nothing in it is callable.
        let bytes = text_image(0x4000_0040, 0x1000);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        assert!(!is_executable(&pe, Rva(0x1000).0.into()));
    }

    // --- the two-phase preparation seam and the staged owner ------------------------------------------------

    /// The test-controlled reader behind the private seam. `read_full` is the second read: by then the reservation
    /// exists, so `on_full` observes the exact point the seam promises.
    struct FakeReader {
        prefix: Vec<u8>,
        full: Vec<u8>,
        len: u64,
        prefix_reads: usize,
        full_reads: usize,
        read_error: Option<&'static str>,
        over_cap: bool,
        on_full: Option<Box<dyn FnMut()>>,
    }

    impl FakeReader {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                prefix: bytes.clone(),
                len: bytes.len() as u64,
                full: bytes,
                prefix_reads: 0,
                full_reads: 0,
                read_error: None,
                over_cap: false,
                on_full: None,
            }
        }
    }

    impl ImageReader for FakeReader {
        fn file_len(&self) -> std::io::Result<u64> {
            Ok(self.len)
        }

        fn read_prefix(&mut self, limit: usize) -> Result<Vec<u8>, ReadError> {
            self.prefix_reads += 1;
            let len = self.prefix.len().min(limit);
            Ok(self.prefix[..len].to_vec())
        }

        fn read_full(&mut self, limit: u64) -> Result<Vec<u8>, ReadError> {
            self.full_reads += 1;
            if let Some(hook) = self.on_full.as_mut() {
                hook();
            }
            if let Some(message) = self.read_error {
                return Err(ReadError::Io(std::io::Error::other(message)));
            }
            if self.over_cap || self.full.len() as u64 > limit {
                return Err(ReadError::OverCap);
            }
            Ok(self.full.clone())
        }
    }

    fn prepare_with_fake(
        reader: &mut FakeReader,
        base_policy: BasePolicy,
        scratch: &std::path::Path,
    ) -> Result<Runnable, LoaderError> {
        // An absolute descriptor, because a relative image has no usable title directory and preparation refuses it
        // before the stages these tests exercise.
        let image = std::env::temp_dir().join("emax-preparation-test.exe");
        prepare_with_reader(
            BootOptions {
                image: &image,
                scratch,
                base_policy,
            },
            reader,
            &crate::events::StdoutSink,
            BootChannels::detached(),
            None,
        )
    }

    fn text_image_at(base: u64, characteristics: u32, entry_rva: u32) -> Vec<u8> {
        let mut bytes = text_image(characteristics, entry_rva);
        put(&mut bytes, OPTIONAL + 24, &base.to_le_bytes());
        bytes
    }

    fn state_at(address: u64) -> VIRTUAL_ALLOCATION_TYPE {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `info` is a valid out slot of the size passed; VirtualQuery only reads address-space metadata.
        let written = unsafe {
            VirtualQuery(
                Some(address as usize as *const _),
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_ne!(written, 0, "VirtualQuery failed");
        info.State
    }

    fn spare_range(size: usize) -> *mut std::ffi::c_void {
        // SAFETY: a null base lets Windows choose; the caller releases the reservation.
        let spare = unsafe { VirtualAlloc(None, size, MEM_RESERVE, PAGE_NOACCESS) };
        assert!(!spare.is_null(), "the test needs a free range");
        spare
    }

    fn release(reservation: *mut std::ffi::c_void) {
        // SAFETY: `reservation` is a base this test reserved and has not released; MEM_RELEASE takes size 0.
        let _ = unsafe { VirtualFree(reservation, 0, MEM_RELEASE) };
    }

    #[test]
    fn the_boot_handle_denies_write_and_delete_sharing() {
        let dir = scratch("boot-sharing");
        std::fs::create_dir_all(&dir).expect("the scratch directory is created");
        let path = dir.join("image.exe");
        std::fs::write(&path, [0u8; 1]).expect("the fixture is written");

        let _reader = FileReader::open(&path).expect("the boot handle opens");

        assert!(
            std::fs::OpenOptions::new().write(true).open(&path).is_err(),
            "the boot handle denies write sharing"
        );
        assert!(
            std::fs::remove_file(&path).is_err(),
            "the boot handle denies delete sharing"
        );
    }

    #[test]
    fn read_bounded_stops_at_the_limit_and_probes_past_it() {
        // A file at the limit is accepted, including the exact-limit case.
        let mut at_limit = std::io::Cursor::new(vec![0xABu8; 32]);
        assert_eq!(
            read_bounded(&mut at_limit, 32, true).expect("a file at the limit is read"),
            vec![0xAB; 32]
        );

        // One byte past the limit is the over-cap signal the real second read depends on.
        let mut over = std::io::Cursor::new(vec![0xABu8; 33]);
        assert!(matches!(
            read_bounded(&mut over, 32, true),
            Err(ReadError::OverCap)
        ));

        // The prefix read never probes: it truncates at its own bound.
        let mut prefix_over = std::io::Cursor::new(vec![0xABu8; 33]);
        assert_eq!(
            read_bounded(&mut prefix_over, 32, false)
                .expect("the prefix read is bounded")
                .len(),
            32
        );
    }

    #[test]
    fn read_bounded_follows_short_reads_to_the_limit() {
        struct ShortReader<'a> {
            data: &'a [u8],
            position: usize,
            chunk: usize,
            zero_first: bool,
        }

        impl std::io::Read for ShortReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.zero_first {
                    self.zero_first = false;
                    return Ok(0);
                }
                let remaining = &self.data[self.position..];
                let len = remaining.len().min(self.chunk).min(buf.len());
                buf[..len].copy_from_slice(&remaining[..len]);
                self.position += len;
                Ok(len)
            }
        }

        let data = [1u8, 2, 3, 4, 5];
        let mut short = ShortReader {
            data: &data,
            position: 0,
            chunk: 1,
            zero_first: false,
        };
        let out =
            read_bounded(&mut short, data.len() as u64, true).expect("short reads accumulate");
        assert_eq!(out.as_slice(), &data);
        assert_eq!(short.position, data.len());

        // `Read` defines zero as end of input: the reader's later bytes are not consumed.
        let mut stopped = ShortReader {
            data: &data,
            position: 0,
            chunk: 4,
            zero_first: true,
        };
        let out =
            read_bounded(&mut stopped, data.len() as u64, true).expect("a zero is end of input");
        assert!(out.is_empty());
        assert_eq!(stopped.position, 0);
    }

    #[test]
    fn reserve_precedes_second_read() {
        let spare = spare_range(0x2000);
        let base = spare as usize as u64;
        let bytes = text_image_at(base, 0x6000_0020, 0x1000);
        let observed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&observed);
        let mut reader = FakeReader::new(bytes);
        reader.on_full = Some(Box::new(move || {
            assert_eq!(
                state_at(base),
                MEM_RESERVE,
                "the preferred range is reserved at the second-read seam"
            );
            flag.store(true, Ordering::SeqCst);
        }));
        // Released only now, with the fixture and reader built: no test allocation can take the range first.
        release(spare);

        let runnable = prepare_with_fake(
            &mut reader,
            BasePolicy::RequirePreferred,
            &std::env::temp_dir(),
        )
        .expect("the image prepares at its preferred base");

        assert!(observed.load(Ordering::SeqCst), "the second read ran");
        assert_eq!(runnable.image.base().get(), base);
        assert_eq!(reader.full_reads, 1);
    }

    #[test]
    fn second_read_failure_releases_reservation() {
        let spare = spare_range(0x2000);
        let base = spare as usize as u64;
        let bytes = text_image_at(base, 0x6000_0020, 0x1000);
        let mut reader = FakeReader::new(bytes);
        reader.read_error = Some("the second read failed");
        let observed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&observed);
        reader.on_full = Some(Box::new(move || {
            assert_eq!(state_at(base), MEM_RESERVE);
            flag.store(true, Ordering::SeqCst);
        }));
        // Released after the fixture and reader exist, immediately before the preparation reserves it.
        release(spare);

        let error = prepare_with_fake(
            &mut reader,
            BasePolicy::RequirePreferred,
            &std::env::temp_dir(),
        )
        .expect_err("a failed second read is an error");

        assert!(matches!(error, LoaderError::Read { .. }), "{error:?}");
        assert!(observed.load(Ordering::SeqCst), "the second read ran");
        assert_eq!(
            state_at(base),
            MEM_FREE,
            "the failed preparation released the reservation"
        );
    }

    #[test]
    fn changed_prefix_is_rejected_before_commit() {
        let spare = spare_range(0x2000);
        let base = spare as usize as u64;
        let bytes = text_image_at(base, 0x6000_0020, 0x1000);
        let mut changed = bytes.clone();
        put(&mut changed, OPTIONAL + 56, &0x4000u32.to_le_bytes());
        let mut reader = FakeReader::new(bytes);
        reader.full = changed;
        // Released after the fixture and reader exist, immediately before the preparation reserves it.
        release(spare);

        let error = prepare_with_fake(
            &mut reader,
            BasePolicy::RequirePreferred,
            &std::env::temp_dir(),
        )
        .expect_err("a changed header is rejected");

        assert!(matches!(error, LoaderError::ImageChanged), "{error:?}");
        assert_eq!(
            state_at(base),
            MEM_FREE,
            "the mismatch released the reservation before commit"
        );
    }

    #[test]
    fn oversize_read_is_bounded() {
        let spare = spare_range(0x2000);
        let base = spare as usize as u64;
        let bytes = text_image_at(base, 0x6000_0020, 0x1000);
        let mut over_len = FakeReader::new(bytes.clone());
        over_len.len = MAX_IMAGE_BYTES + 1;
        // The reported length is only a hint: a file that grows past the cap is still refused by the bounded read.
        let mut growth = FakeReader::new(bytes);
        growth.over_cap = true;
        // Released after both fixtures and readers exist, immediately before the preparation reserves it.
        release(spare);

        let error = prepare_with_fake(
            &mut over_len,
            BasePolicy::RequirePreferred,
            &std::env::temp_dir(),
        )
        .expect_err("an over-cap file is refused");
        assert!(
            matches!(error, LoaderError::FileTooLarge { limit, .. } if limit == MAX_IMAGE_BYTES),
            "{error:?}"
        );
        assert_eq!(
            (over_len.prefix_reads, over_len.full_reads),
            (0, 0),
            "the reported length is checked before any read"
        );

        let error = prepare_with_fake(
            &mut growth,
            BasePolicy::RequirePreferred,
            &std::env::temp_dir(),
        )
        .expect_err("a file that outgrew the cap is refused");
        assert!(
            matches!(error, LoaderError::FileTooLarge { limit, .. } if limit == MAX_IMAGE_BYTES),
            "{error:?}"
        );
        assert_eq!(state_at(base), MEM_FREE);
    }

    #[test]
    fn preferred_collision_respects_base_policy() {
        let taken = spare_range(0x2000);
        let base = taken as usize as u64;
        let bytes = text_image_at(base, 0x6000_0020, 0x1000);

        let mut reader = FakeReader::new(bytes.clone());
        let error = prepare_with_fake(
            &mut reader,
            BasePolicy::RequirePreferred,
            &std::env::temp_dir(),
        )
        .expect_err("the required base is taken");
        assert!(
            matches!(error, LoaderError::PreferredBaseUnavailable { base: refused } if refused == base),
            "{error:?}"
        );

        let mut reader = FakeReader::new(bytes);
        let runnable = prepare_with_fake(
            &mut reader,
            BasePolicy::AllowRelocate,
            &std::env::temp_dir(),
        )
        .expect("a relocatable image moves when allowed");
        assert!(runnable.image.relocated());
        assert_ne!(runnable.image.base().get(), base);
        release(taken);

        let free = spare_range(0x2000);
        let free_base = free as usize as u64;
        let mut reader = FakeReader::new(text_image_at(free_base, 0x6000_0020, 0x1000));
        // Released after the fixture and reader exist, immediately before the preparation reserves it.
        release(free);
        let runnable = prepare_with_fake(
            &mut reader,
            BasePolicy::ForceRelocate,
            &std::env::temp_dir(),
        )
        .expect("forced relocation maps elsewhere");
        assert!(runnable.image.relocated());
        assert_ne!(runnable.image.base().get(), free_base);
        assert_eq!(
            state_at(free_base),
            MEM_FREE,
            "the preferred range held during the choice was released"
        );
    }

    #[test]
    fn read_only_boot_refuses_a_parentless_image() {
        // `C:\` has no parent, so there is no title directory to resolve translated reads under. An empty root would
        // silently resolve every relative title path against the process's working directory, so the boot refuses
        // with the same typed backing error an overlay mount uses for a non-directory.
        let spare = spare_range(0x2000);
        let base = spare as usize as u64;
        let bytes = text_image_at(base, 0x6000_0020, 0x1000);
        let mut reader = FakeReader::new(bytes);
        release(spare);
        let sink: &'static RecordingSink = Box::leak(Box::new(RecordingSink::new()));

        let error = prepare_with_reader(
            BootOptions {
                image: std::path::Path::new(r"C:\"),
                scratch: &std::env::temp_dir(),
                base_policy: BasePolicy::AllowRelocate,
            },
            &mut reader,
            sink,
            BootChannels::detached(),
            None,
        )
        .expect_err("a parentless image names no title directory");

        assert!(
            matches!(
                error,
                LoaderError::Overlay(OverlayError::UnsupportedBacking {
                    fault: BackingFault::NotDirectory,
                    ..
                })
            ),
            "{error:?}"
        );
        assert_eq!(
            state_at(base),
            MEM_FREE,
            "the refusal released the image reservation"
        );
        assert!(sink.events().is_empty(), "nothing was reported");
    }

    #[test]
    fn read_only_boot_refuses_a_relative_image() {
        // A relative image (`game.exe`) has `Some("")` as its parent, which installs no usable root: every relative
        // title path would resolve against the process's working directory. The refusal is the same typed backing
        // error a parentless image takes, and nothing is published.
        let spare = spare_range(0x2000);
        let base = spare as usize as u64;
        let bytes = text_image_at(base, 0x6000_0020, 0x1000);
        let mut reader = FakeReader::new(bytes);
        release(spare);
        let sink: &'static RecordingSink = Box::leak(Box::new(RecordingSink::new()));
        let published_before = crate::file_hooks::installed();

        let error = prepare_with_reader(
            BootOptions {
                image: std::path::Path::new("emax-relative-probe.exe"),
                scratch: &std::env::temp_dir(),
                base_policy: BasePolicy::AllowRelocate,
            },
            &mut reader,
            sink,
            BootChannels::detached(),
            None,
        )
        .expect_err("a relative image names no usable title directory");

        assert!(
            matches!(
                error,
                LoaderError::Overlay(OverlayError::UnsupportedBacking {
                    fault: BackingFault::NotDirectory,
                    ..
                })
            ),
            "{error:?}"
        );
        assert_eq!(
            crate::file_hooks::installed(),
            published_before,
            "the refusal publishes no hook table"
        );
        assert_eq!(
            state_at(base),
            MEM_FREE,
            "the refusal released the image reservation"
        );
        assert!(sink.events().is_empty(), "nothing was reported");
    }

    #[test]
    fn guarded_image_is_refused_before_callbacks_are_ready() {
        CALLBACKS_READY.store(false, Ordering::SeqCst);
        let bytes = guarded_image();
        let sink: &'static RecordingSink = Box::leak(Box::new(RecordingSink::new()));
        let scratch = std::env::temp_dir();

        let error = prepare_with_reader(
            BootOptions {
                image: std::path::Path::new("emax-guarded-test.exe"),
                scratch: &scratch,
                base_policy: BasePolicy::AllowRelocate,
            },
            &mut FakeReader::new(bytes),
            sink,
            BootChannels::detached(),
            None,
        )
        .expect_err("a guarded image is refused");

        assert!(
            matches!(
                error,
                LoaderError::LoadConfig(emax_pe::UnsupportedLoadConfig::GuardFlags {
                    flags: 0x100
                })
            ),
            "{error:?}"
        );
        assert!(
            !CALLBACKS_READY.load(Ordering::SeqCst),
            "failed readiness must not mark callbacks ready"
        );
        assert!(
            sink.events().is_empty(),
            "failed readiness must not publish any event"
        );
    }

    #[test]
    fn guard_fields_without_flags_are_refused_before_callbacks_are_ready() {
        CALLBACKS_READY.store(false, Ordering::SeqCst);
        let bytes = guard_fields_without_flags_image();
        let sink: &'static RecordingSink = Box::leak(Box::new(RecordingSink::new()));
        let scratch = std::env::temp_dir();

        let error = prepare_with_reader(
            BootOptions {
                image: std::path::Path::new("emax-inactive-guard-test.exe"),
                scratch: &scratch,
                base_policy: BasePolicy::AllowRelocate,
            },
            &mut FakeReader::new(bytes),
            sink,
            BootChannels::detached(),
            None,
        )
        .expect_err("guard metadata without its flags is refused");

        assert!(
            matches!(
                error,
                LoaderError::LoadConfig(emax_pe::UnsupportedLoadConfig::GuardTable {
                    what: "GuardFlags"
                })
            ),
            "{error:?}"
        );
        assert!(
            !CALLBACKS_READY.load(Ordering::SeqCst),
            "failed readiness must not mark callbacks ready"
        );
        assert!(
            sink.events().is_empty(),
            "failed readiness must not publish any event"
        );
    }

    #[test]
    fn short_cf_table_extent_is_refused_before_callbacks_are_ready() {
        CALLBACKS_READY.store(false, Ordering::SeqCst);
        let bytes = short_cfg_table_image();
        let sink: &'static RecordingSink = Box::leak(Box::new(RecordingSink::new()));
        let scratch = std::env::temp_dir();

        let error = prepare_with_reader(
            BootOptions {
                image: std::path::Path::new("emax-short-cf-table-test.exe"),
                scratch: &scratch,
                base_policy: BasePolicy::AllowRelocate,
            },
            &mut FakeReader::new(bytes),
            sink,
            BootChannels::detached(),
            None,
        )
        .expect_err("a CF table extent past its section is refused");

        assert!(
            matches!(
                error,
                LoaderError::LoadConfig(emax_pe::UnsupportedLoadConfig::GuardTable {
                    what: "GuardCFFunctionCount"
                })
            ),
            "{error:?}"
        );
        assert!(
            !CALLBACKS_READY.load(Ordering::SeqCst),
            "failed readiness must not mark callbacks ready"
        );
        assert!(
            sink.events().is_empty(),
            "failed readiness must not publish any event"
        );
    }

    #[test]
    fn carrier_rejects_tls_block_over_one_mib() {
        let scratch = scratch("tls-over-cap");
        let mut bytes = image_with_a_callback(0x1000);
        // The TLS directory's zero fill: template (16) + this is over the 1 MiB block cap.
        put(&mut bytes, TEXT + 0x160, &MAX_TLS_BLOCK_BYTES.to_le_bytes());

        let error = prepare_with_fake(
            &mut FakeReader::new(bytes),
            BasePolicy::AllowRelocate,
            &scratch,
        )
        .expect_err("a TLS block over 1 MiB is refused");

        assert!(
            matches!(
                error,
                LoaderError::Carrier(crate::CarrierError::TlsBlockTooLarge { .. })
            ),
            "{error:?}"
        );
        assert!(
            !scratch.join(crate::tls::CARRIER_FILE_NAME).exists(),
            "nothing is written for an over-cap TLS block"
        );
    }

    #[test]
    fn an_invalid_entry_or_callback_never_marks_callbacks_ready() {
        CALLBACKS_READY.store(false, Ordering::SeqCst);

        let error = prepare_with_fake(
            &mut FakeReader::new(image_with_a_callback(0x2000)),
            BasePolicy::AllowRelocate,
            &scratch("callback-ready-entry"),
        )
        .expect_err("an entry in .data is refused");
        assert!(
            matches!(
                error,
                LoaderError::Parse(PeError::Malformed {
                    what: "entry point",
                    ..
                })
            ),
            "{error:?}"
        );
        assert!(!CALLBACKS_READY.load(Ordering::SeqCst));

        let mut bytes = text_image(0x6000_0020, 0x1000);
        with_tls_callbacks(&mut bytes, 0x1_4000_9000);
        let error = prepare_with_fake(
            &mut FakeReader::new(bytes),
            BasePolicy::AllowRelocate,
            &scratch("callback-ready-callback"),
        )
        .expect_err("a callback outside the image is refused");
        assert!(
            matches!(
                error,
                LoaderError::Parse(PeError::Malformed {
                    what: "TLS callback address",
                    ..
                })
            ),
            "{error:?}"
        );
        assert!(!CALLBACKS_READY.load(Ordering::SeqCst));

        // The marker is not permanently false: a valid image reaches it.
        let _runnable = prepare_with_fake(
            &mut FakeReader::new(image_with_a_callback(0x1000)),
            BasePolicy::AllowRelocate,
            &scratch("callback-ready-valid"),
        )
        .expect("the valid fixture prepares");
        assert!(CALLBACKS_READY.load(Ordering::SeqCst));
    }

    fn bank() -> RuntimeCounters<'static> {
        let words: &'static [AtomicU64] = Box::leak(
            (0..SNAPSHOT_WORDS)
                .map(|_| AtomicU64::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        RuntimeCounters::new(words).expect("the fixed mapping")
    }

    #[test]
    fn an_attached_fatal_claim_suppresses_the_entry_returns_diagnostics() {
        let telemetry = Telemetry::attach(bank());
        assert!(!fatal_claim_won(telemetry), "nothing has claimed the word");

        assert_eq!(
            telemetry.publish_terminal(TerminalKind::EntryReturn, 0x45),
            0x45
        );
        assert!(
            !fatal_claim_won(telemetry),
            "the entry return is not a fatal winner"
        );

        let telemetry = Telemetry::attach(bank());
        assert_eq!(
            telemetry.publish_terminal(TerminalKind::UnresolvedImport, 3),
            crate::ExitCode::UnresolvedImport as u32
        );
        assert!(fatal_claim_won(telemetry), "a trap winner owns the run");
        assert_eq!(
            telemetry.publish_terminal(TerminalKind::EntryReturn, 0x45),
            crate::ExitCode::UnresolvedImport as u32,
            "the entry return that lost keeps the trap's status, which is the status this process must end with"
        );

        let telemetry = Telemetry::attach(bank());
        telemetry.publish_terminal(TerminalKind::StubPanic, 9);
        assert!(fatal_claim_won(telemetry), "a stub panic is fatal too");

        assert!(
            !fatal_claim_won(Telemetry::detached()),
            "the detached host has no terminal word, so its entry return keeps the legacy behavior"
        );
    }
}
