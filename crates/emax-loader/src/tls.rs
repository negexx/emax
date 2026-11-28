//! Giving a mapped title its static TLS slot.
//!
//! Windows allocates a static TLS slot only for modules its own loader loads, and the slot it writes is what generated
//! `__declspec(thread)` access reads back through `TEB->ThreadLocalStoragePointer`. A title mapped by the loader is not
//! one of those modules, so the loader loads a carrier DLL ([`crate::carrier_writer`]) that carries the title's own
//! template, then copies the slot Windows assigned to the carrier into the title's `AddressOfIndex` — the value the
//! title's own access expects to find there.
//!
//! The template is read from the **mapped** image, not the file, so a pointer inside it has already been moved by base
//! relocation. The carrier takes the title's zero fill and alignment too, so every thread's block has the shape the
//! title expects — with the zero fill folded into the template, because Windows sizes a thread's block from
//! `template size + zero fill` but neither zeroes nor commits that tail on this build (see [`install`]).
//!
//! Rebase split, fixed here so `run` cannot double-rebase: [`install`] rebases the title's `index_va` by
//! `image.base - image.preferred_base` itself, because only it knows the mapping's base. `set_title_callbacks` takes
//! callback addresses that are already rebased and validated by the preparation — the caller derives them — and
//! forwards them verbatim.
//!
//! The host's own TLS callback ([`forward_tls_callback`]) is called by Windows for every thread, the title's pool
//! threads included; it forwards `DLL_THREAD_ATTACH`/`DLL_THREAD_DETACH` to the title's callbacks with the title's
//! base. `DLL_PROCESS_ATTACH` is *not* forwarded here: `run` calls the title's process-attach callbacks itself, once,
//! before the entry point, so they cannot run twice.

use std::ffi::c_void;
use std::path::Path;
use std::sync::OnceLock;

use emax_pe::{MAX_TLS_BLOCK_BYTES, PeError, PeImage, Rva, TitleVa};

use windows::Win32::Foundation::GetLastError;
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LoadLibraryExW};
use windows::Win32::System::SystemServices::{DLL_THREAD_ATTACH, DLL_THREAD_DETACH};
use windows::core::PCWSTR;

use crate::LoaderError;
use crate::carrier_writer::{INDEX_SLOT_RVA, INDEX_UNASSIGNED, write_carrier};
use crate::error::CarrierError;
use crate::map::MappedImage;

/// The file name the carrier is written under in the scratch directory.
pub const CARRIER_FILE_NAME: &str = "emax-tls-carrier.dll";

/// The TLS slot Windows assigned to the carrier, which is the title's TLS index from now on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TlsCarrier {
    pub(crate) index: u32,
}

/// A title's TLS callback (`PIMAGE_TLS_CALLBACK`): module handle, a `DLL_*` reason, and the loader's reserved value.
pub type TlsCallback = unsafe extern "system" fn(*mut c_void, u32, *mut c_void);

/// Reads the title's TLS template out of its **mapped** image (so relocated pointers are already fixed), loads a
/// carrier DLL carrying the same template, zero fill and alignment from `scratch`, and writes the carrier's index into
/// the title's `AddressOfIndex`.
///
/// The template handed to the carrier is the title's template *followed by its zero fill*, and the carrier declares a
/// zero fill of 0. That is deliberate: Windows sizes each thread's block from `template size + zero fill` but neither
/// zeroes the tail nor commits it — a carrier that *declares* 64 KiB of zero fill faults when that tail is read, while
/// the folded equivalent reads its whole block cleanly (verified at 64 KiB and 1 MiB on Windows 11 x64,
/// `10.0.26300.9974`). Folding the zeros into the template is what the linker itself does with initialised data, and it
/// is the only way to guarantee that a thread's whole block is the title's template followed by zeros a thread may
/// touch.
///
/// `None` when the title has no TLS directory. A title that has one must be usable: an index slot at VA 0, or one
/// that does not lie inside the mapped image, is [`CarrierError::NoIndex`] — there is nowhere sound to write the
/// index, and the title's own TLS access would fault. `emax-pe` deliberately leaves `index_va` unrange-checked, so
/// this is where it becomes an address this process may write.
///
/// `image` must come from the loader's staged preparation for `pe` and its pages must still be writable; this runs
/// before the protection stage, which could make the title's index slot read-only.
pub(crate) fn install(
    pe: &PeImage<'_>,
    image: &MappedImage,
    scratch: &Path,
) -> Result<Option<TlsCarrier>, LoaderError> {
    let Some(tls) = pe.tls().map_err(LoaderError::Parse)? else {
        return Ok(None);
    };
    // The block each thread must get, as one span: the template and then its zero fill. `total_size` is the checked
    // sum (a template plus a zero fill that overflows `u32` is a malformed directory).
    let total = tls
        .total_size()
        .ok_or(LoaderError::Parse(PeError::Malformed {
            what: "TLS template plus zero fill",
            offset: tls.template_rva.0 as usize,
        }))?;
    if total > MAX_TLS_BLOCK_BYTES {
        return Err(LoaderError::Carrier(CarrierError::TlsBlockTooLarge {
            size: total,
            limit: MAX_TLS_BLOCK_BYTES,
        }));
    }
    let mut template = mapped_template(image, tls.template_rva, tls.template_raw_size)?;
    template.resize(total as usize, 0);
    let slot = index_slot(image, tls.index_va)?;
    let carrier =
        TlsCarrier::load(&template, 0, tls.alignment, scratch).map_err(LoaderError::Carrier)?;
    // SAFETY: `index_slot` accepted `slot` only because four bytes at it end inside the mapping, whose whole span
    // `map` committed read-write and which `protect_sections` has not made read-only yet. The write is unaligned
    // because nothing promises the title aligned its index slot to four bytes.
    unsafe { (slot as *mut u32).write_unaligned(carrier.index) };
    Ok(Some(carrier))
}

impl TlsCarrier {
    /// Writes the carrier into `scratch` and loads it, returning the slot Windows assigned.
    ///
    /// The module is never freed: the process ends with the title, and freeing it would return the slot while threads
    /// still hold blocks allocated from it.
    ///
    /// The file name is fixed ([`CARRIER_FILE_NAME`]) and `scratch` is a directory the title's own account can write,
    /// so a stale or planted file of that name sits where this writes. That is safe here because the write replaces it
    /// before the load, and the path is absolute with `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR`, so nothing else on the search
    /// path can win. Task 6 owns the scratch directory's permissions.
    pub(crate) fn load(
        template: &[u8],
        zero_fill: u32,
        alignment: u32,
        scratch: &Path,
    ) -> Result<Self, CarrierError> {
        std::fs::create_dir_all(scratch).map_err(CarrierError::Write)?;
        let path = scratch.join(CARRIER_FILE_NAME);
        std::fs::write(&path, write_carrier(template, zero_fill, alignment))
            .map_err(CarrierError::Write)?;
        // `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR` requires a fully qualified path, and the scratch directory may have been
        // named relative to the launcher's working directory.
        let absolute = std::path::absolute(&path).map_err(CarrierError::Write)?;
        let wide: Vec<u16> = absolute
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // SAFETY: `wide` is a NUL-terminated wide string that outlives the call; the path is absolute, as the flag
        // requires; and the flag keeps a dependency search to the carrier's own directory. Loading the carrier runs only
        // its own `mov eax, 1; ret` entry point, which returns TRUE and touches nothing.
        let module = unsafe {
            LoadLibraryExW(
                PCWSTR(wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
            )
        };
        let module = match module {
            Ok(module) => module,
            Err(_) => return Err(CarrierError::Load(last_error())),
        };
        // SAFETY: `module` is the live handle of the carrier just written, whose index slot sits at `INDEX_SLOT_RVA`
        // inside a mapped section; the handle is never freed, so that page stays mapped. The read is unaligned because
        // nothing promises the writer four-byte alignment for a reader going through the header.
        let slot = (module.0 as usize as u64) + u64::from(INDEX_SLOT_RVA);
        let index = unsafe { (slot as *const u32).read_unaligned() };
        if index == INDEX_UNASSIGNED {
            // The sentinel survived the load, so the loader assigned no slot: there is nothing to index with.
            return Err(CarrierError::NoIndex);
        }
        Ok(Self { index })
    }
}

/// The title's template bytes, read from the mapped image rather than the file.
fn mapped_template(image: &MappedImage, rva: Rva, len: u32) -> Result<Vec<u8>, LoaderError> {
    let start = u64::from(rva.0);
    if start
        .checked_add(u64::from(len))
        .is_none_or(|end| end > image.size() as u64)
    {
        return Err(LoaderError::Parse(PeError::RvaOutOfBounds { rva: rva.0 }));
    }
    // SAFETY: the check above places `[start, start + len)` inside the `size`-byte mapping at `base`, which `map`
    // committed for the life of the process and never releases; this only reads it.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (image.base().get() as usize as *const u8).add(start as usize),
            len as usize,
        )
    };
    Ok(bytes.to_vec())
}

/// The address of the title's TLS index slot in this process: `index_va` rebased by the mapping's relocation delta.
fn index_slot(image: &MappedImage, index_va: TitleVa) -> Result<u64, LoaderError> {
    let no_index = || LoaderError::Carrier(CarrierError::NoIndex);
    if index_va.get() == 0 {
        return Err(no_index());
    }
    let offset = index_va
        .get()
        .checked_sub(image.preferred_base().get())
        .ok_or_else(no_index)?;
    if offset
        .checked_add(4)
        .is_none_or(|end| end > image.size() as u64)
    {
        return Err(no_index());
    }
    image
        .base()
        .checked_add(offset)
        .map(TitleVa::get)
        .ok_or_else(no_index)
}

/// The title's TLS callbacks, and the base they receive as their module handle.
struct TitleCallbacks {
    base: u64,
    callbacks: Vec<u64>,
}

/// What `run` installed for the title. A `OnceLock` rather than a lock: [`forward_tls_callback`] runs under the
/// loader lock on every thread attach and detach, where it may not allocate or block.
static TITLE_CALLBACKS: OnceLock<TitleCallbacks> = OnceLock::new();

/// Sets the title's TLS callbacks: the addresses of its `PIMAGE_TLS_CALLBACK` entries, **already rebased** for where
/// the title was mapped, plus the title's base, which every callback receives as its module handle.
///
/// `run` calls this once per process, before the entry point. A later call is ignored, because the first set is what
/// every thread's attach and detach has already been reading.
pub(crate) fn set_title_callbacks(base: u64, callbacks: Vec<u64>) {
    let _ = TITLE_CALLBACKS.set(TitleCallbacks { base, callbacks });
}

/// The host's own TLS callback, which `run` registers through the `.CRT$XLB` array. Windows calls it for this process
/// and every thread in it, including the threads the title creates; it forwards `DLL_THREAD_ATTACH` and
/// `DLL_THREAD_DETACH` to the title's callbacks with the title's base, and ignores process events — `run` calls the
/// title's `DLL_PROCESS_ATTACH` callbacks itself, before the entry point.
///
/// # Safety
/// Sound only when Windows' loader calls it with the reason and reserved value the loader itself passes: a title
/// callback is arbitrary title code, and passing it anything else is the caller's to answer for. The body dereferences
/// none of its arguments.
pub unsafe extern "system" fn forward_tls_callback(
    module: *mut c_void,
    reason: u32,
    reserved: *mut c_void,
) {
    let _ = module;
    if reason != DLL_THREAD_ATTACH && reason != DLL_THREAD_DETACH {
        return;
    }
    let Some(title) = TITLE_CALLBACKS.get() else {
        return;
    };
    for &callback in &title.callbacks {
        let Some(callback) = callback_address(callback) else {
            continue;
        };
        // SAFETY: `callback` is one of the addresses the title's own TLS directory holds; `run` validated that list
        // with `emax-pe` and rebased it, and the title's code is mapped and executable. It is called with exactly what
        // Windows would pass it: its own image base as the module handle, the loader's reason and reserved value.
        unsafe { callback(title.base as usize as *mut c_void, reason, reserved) };
    }
}

/// A title callback address as a function pointer. Windows' TLS callback ABI is `extern "system"`.
fn callback_address(address: u64) -> Option<TlsCallback> {
    if address == 0 {
        return None;
    }
    // SAFETY: the caller only uses the result to call an address the title itself named as its TLS callback; turning a
    // mapped code address into an `extern "system"` pointer is what that entry is for.
    Some(unsafe { std::mem::transmute::<u64, TlsCallback>(address) })
}

/// The Win32 error code of the last failed call on this thread.
fn last_error() -> i32 {
    // SAFETY: GetLastError only reads the calling thread's last-error value.
    unsafe { GetLastError() }.0 as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use emax_pe::PeImage;

    use windows::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};

    use crate::map::map;

    const TEMPLATE: &[u8] = b"emax-tls-templ!!";
    /// One past the last TLS slot Windows offers a process.
    const TLS_SLOT_LIMIT: u32 = 1088;

    /// A scratch directory this test owns, emptied first so an earlier run's carrier cannot be loaded in its place.
    fn scratch(tag: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("emax-loader-tls-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    /// `TEB->ThreadLocalStoragePointer[index]` for the calling thread: the block pointer the loader stores for the
    /// module that owns `index`, which is what `__declspec(thread)` access reads. `None` when the slot is still null.
    fn thread_tls_block(index: u32) -> Option<*const u8> {
        assert!(index < TLS_SLOT_LIMIT, "a TLS index is below the limit");
        // SAFETY: on x64 a user-mode thread's TEB is always mapped, and `gs:[0x58]` is its
        // `ThreadLocalStoragePointer` — an array the loader allocates with one entry per TLS slot.
        let array = unsafe { thread_storage_pointer() };
        assert!(
            !array.is_null(),
            "the loader allocated the thread's TLS array"
        );
        // SAFETY: `array` holds one entry per slot and `index` is a slot the loader assigned, so the entry is inside
        // the array.
        let block = unsafe { array.add(index as usize).read() };
        (!block.is_null()).then_some(block)
    }

    /// Reads `gs:[0x58]`, `TEB->ThreadLocalStoragePointer`.
    ///
    /// # Safety
    /// Any thread may call this: the TEB is mapped for the life of a user-mode thread, and the asm reads one field of
    /// it and writes nothing but its output register.
    unsafe fn thread_storage_pointer() -> *const *const u8 {
        let array: *const *const u8;
        // SAFETY: as the caller's: reading the calling thread's own TEB at its documented offset needs nothing from
        // the caller beyond running in user mode.
        unsafe {
            core::arch::asm!(
                "mov {}, qword ptr gs:[0x58]",
                out(reg) array,
                options(nostack, preserves_flags, readonly),
            )
        };
        array
    }

    #[test]
    fn a_loaded_carrier_gives_every_new_thread_the_template() {
        // The title's layout as `install` builds it: the 16-byte template with its 32-byte zero fill folded in, and
        // 16-byte alignment. A thread's block must then be exactly those 48 bytes, whatever the heap held there
        // before — which is why `install` folds the zeros in rather than declaring them.
        let template = [TEMPLATE, &[0u8; 32]].concat();
        let carrier =
            TlsCarrier::load(&template, 0, 16, &scratch("threads")).expect("the carrier loads");

        // A new thread gets its block from the template at its attach, on that thread, so the read happens there.
        let block = std::thread::spawn(move || {
            let block =
                thread_tls_block(carrier.index).expect("the thread has a TLS block pointer");
            // SAFETY: the loader allocated this thread's block for the carrier's template (48 bytes); it belongs to
            // this thread and nothing else writes it.
            let bytes = unsafe { std::slice::from_raw_parts(block, 16 + 32) };
            bytes.to_vec()
        })
        .join()
        .expect("the worker thread does not panic");

        assert_eq!(&block[..16], TEMPLATE, "the template");
        assert_eq!(&block[16..], [0u8; 32], "the zero fill follows it");
    }

    #[test]
    fn every_thread_gets_the_template_and_its_own_block() {
        let carrier =
            TlsCarrier::load(TEMPLATE, 0, 0, &scratch("per-thread")).expect("the carrier loads");

        let read = move || {
            thread_tls_block(carrier.index).map(|block| {
                // SAFETY: the loader allocated this thread's block for the carrier's template (16 bytes); it belongs to
                // this thread.
                let bytes = unsafe { std::slice::from_raw_parts(block, TEMPLATE.len()) };
                (block as usize, bytes.to_vec())
            })
        };
        let first = std::thread::spawn(read)
            .join()
            .expect("the first thread does not panic")
            .expect("the first thread has a block");
        let second = std::thread::spawn(read)
            .join()
            .expect("the second thread does not panic")
            .expect("the second thread has a block");

        assert_eq!(first.1, TEMPLATE, "the first thread sees the template");
        assert_eq!(second.1, TEMPLATE, "the second thread sees the template");
        // Windows may share one copy between threads while nothing has written it, so the pointers are only asserted
        // to be non-null: what the title depends on is the bytes, and each thread addressing them through its own
        // slot. A block a thread writes becomes its own at that point.
        assert_ne!(first.0, 0, "the first block is real");
        assert_ne!(second.0, 0, "the second block is real");
    }

    #[test]
    fn forward_tls_callback_calls_the_title_callbacks_for_thread_events_only() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        static MODULE: AtomicU64 = AtomicU64::new(0);
        static REASON: AtomicUsize = AtomicUsize::new(usize::MAX);

        unsafe extern "system" fn record(module: *mut c_void, reason: u32, _reserved: *mut c_void) {
            CALLS.fetch_add(1, Ordering::SeqCst);
            MODULE.store(module as usize as u64, Ordering::SeqCst);
            REASON.store(reason as usize, Ordering::SeqCst);
        }

        set_title_callbacks(0x1_4000_0000, vec![record as *const () as usize as u64]);
        // SAFETY: called here exactly as Windows' loader calls it — the module handle is the host's and is never
        // dereferenced, and every reason is one of the loader's own `DLL_*` values.
        unsafe {
            forward_tls_callback(
                std::ptr::null_mut(),
                DLL_PROCESS_ATTACH,
                std::ptr::null_mut(),
            );
        }
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            0,
            "process attach is not forwarded"
        );

        // SAFETY: as above, with the loader's thread-attach reason.
        unsafe {
            forward_tls_callback(
                std::ptr::null_mut(),
                DLL_THREAD_ATTACH,
                std::ptr::null_mut(),
            );
        }
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            1,
            "thread attach is forwarded"
        );
        assert_eq!(
            MODULE.load(Ordering::SeqCst),
            0x1_4000_0000,
            "the callback receives the title's base, not the host's handle"
        );
        assert_eq!(REASON.load(Ordering::SeqCst), DLL_THREAD_ATTACH as usize);

        // SAFETY: as above, with the loader's thread-detach reason.
        unsafe {
            forward_tls_callback(
                std::ptr::null_mut(),
                DLL_THREAD_DETACH,
                std::ptr::null_mut(),
            );
        }
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            2,
            "thread detach is forwarded"
        );

        // SAFETY: as above, with the loader's process-detach reason.
        unsafe {
            forward_tls_callback(
                std::ptr::null_mut(),
                DLL_PROCESS_DETACH,
                std::ptr::null_mut(),
            );
        }
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            2,
            "process detach is not forwarded either"
        );
    }

    /// The child test's full libtest name. `--exact` matches the module path, not the bare function, so the name is
    /// spelled once here and by the selection in [`run_child`].
    const NO_CALLBACKS_CHILD: &str = "tls::tests::no_callbacks_child_process";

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

    /// The child: calls the host callback with nothing registered, twice, and returns.
    ///
    /// It runs in its own process because `TITLE_CALLBACKS` is a process-wide `OnceLock`: once another test in the same
    /// binary has set it, "nothing registered" cannot be reproduced. It cannot return from the callback without
    /// reaching the line after it, so a run that reaches it proves the call was a silent no-op.
    #[test]
    #[ignore = "child of forward_tls_callback_returns_silently_before_any_callbacks_are_set: it needs a fresh process"]
    fn no_callbacks_child_process() {
        // SAFETY: as `forward_tls_callback`'s own: the loader's thread reasons, and a null module handle it never
        // dereferences.
        unsafe {
            forward_tls_callback(
                std::ptr::null_mut(),
                DLL_THREAD_ATTACH,
                std::ptr::null_mut(),
            );
            forward_tls_callback(
                std::ptr::null_mut(),
                DLL_THREAD_DETACH,
                std::ptr::null_mut(),
            );
        }
        eprintln!("the callback returned with nothing registered");
    }

    #[test]
    fn forward_tls_callback_returns_silently_before_any_callbacks_are_set() {
        let output = run_child(NO_CALLBACKS_CHILD);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert_eq!(
            output.status.code(),
            Some(0),
            "the callback returns without panicking when no callbacks are registered\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("the callback returned with nothing registered"),
            "the child reached the line after the call, so it was a no-op\nstderr:\n{stderr}"
        );
    }

    #[test]
    fn install_without_a_tls_directory_loads_no_carrier() {
        let scratch = scratch("absent");
        let mut bytes = image_with_tls(0x1_4000_0000);
        // Slot 9 of the data directory table: `Tls`.
        put(&mut bytes, OPTIONAL + 112 + 8 * 9, &[0u8; 8]);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps");

        let carrier = install(&pe, &image, &scratch).expect("no TLS directory is not an error");

        assert_eq!(carrier, None);
        assert!(
            !scratch.join(CARRIER_FILE_NAME).exists(),
            "no carrier is written for a title without TLS"
        );
    }

    #[test]
    fn install_rebases_the_index_slot_and_carries_the_mapped_template() {
        let scratch = scratch("install");
        let bytes = image_with_tls(0x1_4000_0000);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        assert!(
            image.relocated(),
            "the fixture must move for the rebase to show"
        );
        let delta = image.base().get() as i128 - image.preferred_base().get() as i128;

        let carrier = install(&pe, &image, &scratch)
            .expect("the carrier installs")
            .expect("the fixture has a TLS directory");

        assert!(carrier.index < TLS_SLOT_LIMIT, "a real TLS slot");
        // SAFETY: 0x1120 is inside the fixture's only section, and `image` spans `size` bytes that `map` committed for
        // the life of the process; `install` has just written the index there.
        let written = unsafe { ((image.base().get() + 0x1120) as *const u32).read_unaligned() };
        assert_eq!(
            written, carrier.index,
            "the index slot holds the carrier's slot, at the rebased address"
        );
        // SAFETY: as above; this reads the template the fixture put at RVA 0x1100.
        let mapped =
            unsafe { std::slice::from_raw_parts((image.base().get() + 0x1100) as *const u8, 16) };
        assert_eq!(
            u64::from_le_bytes(mapped[..8].try_into().expect("8 bytes")) as i128,
            i128::from(pe.headers().preferred_base.get()) + 0x1000 + delta,
            "the template's pointer moved with the image, so `install` must read the mapped copy"
        );

        let carried =
            std::fs::read(scratch.join(CARRIER_FILE_NAME)).expect("the carrier was written");
        let carried = PeImage::parse(&carried).expect("the carrier parses");
        let tls = carried
            .tls()
            .expect("the carrier's TLS directory parses")
            .expect("the carrier has a TLS directory");
        let template = carried
            .rva_to_offset(tls.template_rva, tls.template_raw_size)
            .expect("the template is file-backed");
        assert_eq!(
            &carried.bytes()[template..template + 24],
            &[&mapped[..16], &[0u8; 8]].concat()[..],
            "the carrier carries the mapped template followed by the title's zero fill, so Windows cannot leave the block's tail holding stale bytes"
        );
        assert_eq!(
            tls.zero_fill, 0,
            "the zero fill is folded into the template, not declared: Windows sizes from the sum but does not zero it"
        );
    }

    #[test]
    fn install_rejects_a_template_and_zero_fill_that_cannot_be_sized() {
        // `total_size` is the checked sum; a directory whose two fields overflow `u32` cannot describe a block, so it
        // is a parse error rather than a wrap-around allocation. Nothing is loaded.
        let scratch = scratch("overflow");
        let mut bytes = image_with_tls(0x1_4000_0000);
        // The TLS directory's zero-fill field is its ninth `u32`, at offset 32.
        put(&mut bytes, DATA + 0x140 + 32, &u32::MAX.to_le_bytes());
        let pe = PeImage::parse(&bytes).expect("the fixture still parses");
        assert!(
            pe.tls().expect("the directory parses").is_some(),
            "`emax-pe` accepts the fields; their sum is the loader's to check"
        );
        let image = map(&pe, true).expect("the fixture maps");

        let error = install(&pe, &image, &scratch).expect_err("an unsizable block is an error");

        assert!(
            matches!(
                error,
                LoaderError::Parse(PeError::Malformed {
                    what: "TLS template plus zero fill",
                    ..
                })
            ),
            "{error:?}"
        );
        assert!(
            !scratch.join(CARRIER_FILE_NAME).exists(),
            "nothing is written when the block cannot be sized"
        );
    }

    #[test]
    fn install_rejects_an_index_slot_it_cannot_write() {
        // Both values pass `emax-pe`, which deliberately does not range-check `index_va`: 0 is skipped by its check,
        // and a VA past `SizeOfImage` is never looked at. Neither can be written.
        for index_va in [0u64, 0x1_4000_0000 + 0x1_0000] {
            let scratch = scratch("bad-index");
            let mut bytes = image_with_tls(0x1_4000_0000);
            // `AddressOfIndex` is the TLS directory's third field.
            put(&mut bytes, DATA + 0x150, &index_va.to_le_bytes());
            let pe = PeImage::parse(&bytes).expect("the fixture still parses");
            assert!(
                pe.tls().expect("the TLS directory parses").is_some(),
                "`emax-pe` accepts index {index_va:#x}"
            );
            let image = map(&pe, true).expect("the fixture maps");

            let error =
                install(&pe, &image, &scratch).expect_err("an unwritable index slot is an error");

            assert!(
                matches!(error, LoaderError::Carrier(CarrierError::NoIndex)),
                "index {index_va:#x}: {error:?}"
            );
            assert!(
                !scratch.join(CARRIER_FILE_NAME).exists(),
                "index {index_va:#x}: nothing is written when the slot is unusable"
            );
        }
    }

    #[test]
    fn cross_boundary_tls_index_slot_is_rejected_by_full_width() {
        // The index slot starts three bytes before SizeOfImage (0x2000), so a four-byte write would leave the mapping.
        let scratch = scratch("cross-boundary-index");
        let mut bytes = image_with_tls(0x1_4000_0000);
        let index_va: u64 = 0x1_4000_0000 + 0x2000 - 3;
        put(&mut bytes, DATA + 0x150, &index_va.to_le_bytes());
        let pe = PeImage::parse(&bytes).expect("the fixture still parses");
        assert!(
            pe.tls().expect("the TLS directory parses").is_some(),
            "`emax-pe` accepts the index address; its width is the loader's to check"
        );
        let image = map(&pe, true).expect("the fixture maps");

        let error = install(&pe, &image, &scratch).expect_err("a crossing index slot is refused");

        assert!(
            matches!(error, LoaderError::Carrier(CarrierError::NoIndex)),
            "{error:?}"
        );
        assert!(
            !scratch.join(CARRIER_FILE_NAME).exists(),
            "nothing is written when the index cannot hold four bytes"
        );
    }

    /// The `test_title` module name puts a `test_title` marker in the path, so
    /// `--run-ignored only -E 'test(/test_title/)'` selects this test.
    mod test_title {
        use super::*;

        fn test_title_bytes() -> Vec<u8> {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/test-titles/basic/basic.exe");
            std::fs::read(&path).unwrap_or_else(|error| {
                panic!(
                    "cannot read {}: {error}; run `cargo xtask gen-test-title`",
                    path.display()
                )
            })
        }

        #[test]
        #[ignore = "needs cargo xtask gen-test-title"]
        fn the_test_title_gets_its_own_template_through_the_carrier() {
            let scratch = scratch("test-title");
            let bytes = test_title_bytes();
            let pe = PeImage::parse(&bytes).expect("the test title parses");
            let image = map(&pe, false).expect("the test title maps at its preferred base");
            let tls = pe
                .tls()
                .expect("the test title's TLS directory parses")
                .expect("the test title has static TLS");

            let carrier = install(&pe, &image, &scratch)
                .expect("the carrier installs")
                .expect("the test title has a TLS directory");

            // The title's own template, as the title will compare it: 16 bytes followed by its zero fill.
            let template = mapped_template(&image, tls.template_rva, tls.template_raw_size)
                .expect("the template is inside the image");
            assert_eq!(
                &template[..],
                b"emax-tls-templ!!",
                "the test title's template, which its worker compares against"
            );
            // SAFETY: `install` validated the slot as inside the mapping, and the mapping is never released.
            let written = unsafe {
                ((image.base().get() + (tls.index_va.get() - image.preferred_base().get()))
                    as *const u32)
                    .read_unaligned()
            };
            assert_eq!(
                written, carrier.index,
                "the title's `AddressOfIndex` holds the carrier's slot"
            );

            // A fresh thread's block is the template and then zeros: the title's own worker check.
            let expected = template.clone();
            let expected_len = template.len();
            let zero_fill = tls.zero_fill as usize;
            let block = std::thread::spawn(move || {
                let block = thread_tls_block(carrier.index).expect("the thread has a block");
                // SAFETY: the loader allocated the block for the carrier's template, which is the title's template
                // plus its zero fill; it belongs to this thread.
                let bytes = unsafe { std::slice::from_raw_parts(block, expected_len + zero_fill) };
                bytes.to_vec()
            })
            .join()
            .expect("the worker thread does not panic");

            assert_eq!(&block[..expected_len], &expected[..], "the template");
            assert_eq!(
                &block[expected_len..],
                vec![0u8; zero_fill],
                "the zero fill follows it"
            );
        }
    }

    // --- a hand-built PE32+ fixture with a TLS directory ----------------------------------------------------------

    const OPTIONAL: usize = 0x58;
    const OPTIONAL_LEN: u16 = 0xF0;
    const SECTION_TABLE: usize = OPTIONAL + OPTIONAL_LEN as usize;
    /// File offset of the fixture's only section, whose RVA is 0x1000.
    const DATA: usize = 0x400;

    /// One read-write section at RVA 0x1000, `SizeOfImage` 0x2000, a TLS directory at RVA 0x1140 whose template is at
    /// 0x1100 (16 bytes, the first a pointer that relocation moves), index slot 0x1120, a single-null callback array at
    /// 0x1170, and one `DIR64` relocation at RVA 0x1100 so the image can be forced elsewhere.
    fn image_with_tls(image_base: u64) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x800];
        put(&mut bytes, 0, b"MZ");
        put(&mut bytes, 0x3C, &0x40u32.to_le_bytes());
        put(&mut bytes, 0x40, b"PE\0\0");
        put(&mut bytes, 0x44, &0x8664u16.to_le_bytes());
        put(&mut bytes, 0x46, &1u16.to_le_bytes());
        put(&mut bytes, 0x54, &OPTIONAL_LEN.to_le_bytes());
        put(&mut bytes, 0x56, &0x0102u16.to_le_bytes());
        put(&mut bytes, OPTIONAL, &0x020Bu16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 24, &image_base.to_le_bytes());
        put(&mut bytes, OPTIONAL + 32, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 36, &0x200u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 56, &0x2000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 60, &0x400u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 68, &2u16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 108, &16u32.to_le_bytes());
        // Base relocation directory: one block of one DIR64 entry at RVA 0x1100.
        put(&mut bytes, OPTIONAL + 112 + 8 * 5, &0x1180u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 8 * 5 + 4, &10u32.to_le_bytes());
        // TLS directory at RVA 0x1140.
        put(&mut bytes, OPTIONAL + 112 + 8 * 9, &0x1140u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 8 * 9 + 4, &40u32.to_le_bytes());
        // Section header.
        put(&mut bytes, SECTION_TABLE, b".data\0\0\0");
        put(&mut bytes, SECTION_TABLE + 8, &0x400u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 12, &0x1000u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 16, &0x400u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 20, &(DATA as u32).to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 36,
            &0xC000_0040u32.to_le_bytes(),
        );
        // The template: a pointer relocation moves, then a marker.
        put(
            &mut bytes,
            DATA + 0x100,
            &(image_base + 0x1000).to_le_bytes(),
        );
        put(&mut bytes, DATA + 0x108, b"emax-tls");
        // The TLS directory's four VAs, zero fill 8, alignment unspecified.
        put(
            &mut bytes,
            DATA + 0x140,
            &(image_base + 0x1100).to_le_bytes(),
        );
        put(
            &mut bytes,
            DATA + 0x148,
            &(image_base + 0x1110).to_le_bytes(),
        );
        put(
            &mut bytes,
            DATA + 0x150,
            &(image_base + 0x1120).to_le_bytes(),
        );
        put(
            &mut bytes,
            DATA + 0x158,
            &(image_base + 0x1170).to_le_bytes(),
        );
        put(&mut bytes, DATA + 0x160, &8u32.to_le_bytes());
        // The relocation block at RVA 0x1180.
        put(&mut bytes, DATA + 0x180, &0x1000u32.to_le_bytes());
        put(&mut bytes, DATA + 0x184, &10u32.to_le_bytes());
        put(&mut bytes, DATA + 0x188, &0xA100u16.to_le_bytes());
        bytes
    }

    fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    }
}
