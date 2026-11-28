//! Booting a title: parse → map → bind → install TLS → protect → validate callbacks and entry → process-attach
//! callbacks → entry.
//!
//! `boot` never returns on success: it calls the title's entry point as `extern "system" fn() -> u32`, emits
//! [`Event::Exited`] with the code, and ends the process with it through `ExitProcess`, which is what a PE loader does
//! for an executable. Every failure before the entry is a [`LoaderError`], which the caller maps to a reserved code.
//!
//! `boot` runs in the host process and reads the image itself: the launcher never maps the title, so this is the one
//! place the loader touches the file system in A1.
//!
//! Two addresses the title's headers name are *not* range-checked by `emax-pe` — the entry point and the TLS callbacks
//! — and both are called by this module. Each is required to land inside the mapped image (the callbacks inside an
//! executable section) before anything is called: a malformed directory is a [`LoaderError::Parse`], never a jump into
//! memory this process does not own.

use std::convert::Infallible;
use std::ffi::c_void;
use std::path::Path;

use emax_pe::{PeError, PeImage};

use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::Win32::System::Threading::ExitProcess;

use crate::LoaderError;
use crate::bind::bind_imports;
use crate::events::{Event, EventSink, flush_stdout};
use crate::map::{MappedImage, map, protection_length};
use crate::tls::{TlsCallback, install, set_title_callbacks};

/// `IMAGE_SCN_MEM_EXECUTE` (`winnt.h`): the section can be executed.
const MEM_EXECUTE: u32 = 0x2000_0000;

/// Maps `image` into this process, binds its imports, gives it static TLS, protects its sections, validates its TLS
/// callbacks and entry point, then runs its TLS process-attach callbacks, calls its entry point, and ends this process
/// with the code the title returned.
///
/// `scratch` must be a directory this process may write; [`install`] writes the TLS carrier there. It must belong to
/// this run alone: the carrier's file name is fixed.
///
/// `force_relocate` maps the image somewhere other than its preferred base (the test title's `--relocate`).
///
/// # Preferred-base reservation ordering (A1 limitation)
///
/// The spec asks for the preferred range to be reserved before any allocation that could land there. A1 does not meet
/// that: this function reads the whole file into a `Vec` and parses it before [`map`] reserves the range, so an
/// allocation made by the read or the parse could already have taken it. That is safe for A1 because the test title's
/// preferred base (`0x1_4000_0000`) is a placeholder, moving it is a tested path (`--relocate`), and the host image
/// itself is linked at `0x7_0000_0000`, far from the title's range; a moved title still binds and runs. It is not safe
/// for A5's real title, whose preferred base must be honoured: A5 must reserve before the read — open the file, read a
/// bounded header buffer (a stack array; the host's own image at `0x7_0000_0000` cannot collide with it), take
/// `ImageBase` and `SizeOfImage` from it, `VirtualAlloc(MEM_RESERVE)` the range, then read and parse the rest. Until
/// A5 does that, [`map`]'s own guarantee holds only from the moment `map` is entered.
///
/// # Errors
/// Every step is a [`LoaderError`] with its own variant. Every check — the callbacks' and the entry's addresses
/// included — passes before any title code runs, and `Mapped` is emitted only for an image that will run, so a failure
/// leaves an unmapped or half-bound image unexecuted.
pub fn boot(
    image: &Path,
    scratch: &Path,
    force_relocate: bool,
    sink: &'static dyn EventSink,
) -> Result<Infallible, LoaderError> {
    let bytes = std::fs::read(image).map_err(|source| LoaderError::Read {
        path: image.to_path_buf(),
        source,
    })?;
    let pe = PeImage::parse(&bytes).map_err(LoaderError::Parse)?;
    let mapped = map(&pe, force_relocate)?;
    // The thunk page is never freed and the process ends with the title, so it is not kept: every address table slot
    // already points into it, and the page outlives this binding regardless of the handle.
    let _thunks = bind_imports(&pe, &mapped, sink).map_err(LoaderError::Bind)?;
    install(&pe, &mapped, scratch)?;
    mapped.protect_sections(&pe)?;

    // Both malformed-address checks run before anything of the title does, and `Mapped` is emitted only for an image
    // that will run: a trap inside a process-attach callback is then a title outcome the launcher folds into a report,
    // while a malformed entry is a loader failure that must not execute title code at all.
    let callbacks = rebased_callbacks(&pe, &mapped)?;
    let entry = entry_address(&pe, &mapped)?;

    sink.emit(&Event::Mapped {
        preferred_base: mapped.preferred_base.get(),
        actual_base: mapped.base.get(),
        relocated: mapped.relocated,
    });

    set_title_callbacks(mapped.base.get(), callbacks.clone());
    call_process_attach(&mapped, &callbacks);

    let code = call_entry(entry);
    sink.emit(&Event::Exited { code });
    // `ExitProcess` does not drain a buffered writer; the ordering is explicit even though `StdoutSink` flushes.
    flush_stdout();
    // SAFETY: ExitProcess accepts any code and does not return. The title has returned from its entry point, which is
    // what an EXE's loader does for a title whose main thread returned; a thread the title left running is ended with
    // the process, as Windows would.
    unsafe { ExitProcess(code) }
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
        let offset = callback.get().wrapping_sub(image.preferred_base.get());
        if !is_executable(pe, offset) {
            return Err(LoaderError::Parse(PeError::Malformed {
                what: "TLS callback address",
                offset: callback.get() as usize,
            }));
        }
        callbacks.push(image.base.get().wrapping_add(offset));
    }
    Ok(callbacks)
}

/// Calls each of the title's `DLL_PROCESS_ATTACH` callbacks once, before the entry point.
///
/// Windows only runs a module's process-attach callbacks for modules its own loader loads; the title is mapped by
/// [`map`], so this is the call Windows would otherwise make. Thread attach and detach are forwarded from the host's
/// own TLS callback ([`crate::tls::forward_tls_callback`]), which Windows calls for every thread.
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
                image.base.get() as usize as *mut c_void,
                DLL_PROCESS_ATTACH,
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
    if !is_executable(pe, u64::from(entry)) {
        // `emax-pe` leaves the entry RVA unvalidated; an entry outside the image (or in data) has no code to call, and
        // jumping there would fault in this process instead of reporting which field was wrong.
        return Err(LoaderError::Parse(PeError::Malformed {
            what: "entry point",
            offset: entry as usize,
        }));
    }
    Ok(image.base.get() + u64::from(entry))
}

/// True when the RVA `rva` lies inside a section the image marks executable, over the same span
/// [`MappedImage::protect_sections`] gives that protection: `VirtualSize`, or `SizeOfRawData` when the virtual size is
/// zero. That is `map`'s `protection_length`, which both share, so the checked span can never exceed the protected
/// one; a section's raw padding beyond `VirtualSize` is not mapped code.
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

    use std::sync::atomic::{AtomicU64, Ordering};

    use emax_hle::imports::{ImportKey, lookup};
    use emax_pe::Rva;

    use crate::events::test_support::RecordingSink;
    use crate::map::map;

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

        let entry = entry_address(&pe, &image).expect("the entry is in executable code");

        assert_eq!(entry, image.base.get() + 0x1010);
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
            image.relocated,
            "the fixture must move for the rebase to show"
        );

        let callbacks = rebased_callbacks(&pe, &image).expect("the callback is title code");

        assert_eq!(
            callbacks,
            vec![image.base.get() + 0x1020],
            "the callback moved with the image"
        );
    }

    #[test]
    fn boot_reports_a_missing_image_as_a_typed_error() {
        let sink: &'static RecordingSink = Box::leak(Box::new(RecordingSink::new()));
        let missing = std::env::temp_dir().join("emax-run-no-such-image.exe");

        let error = boot(&missing, &std::env::temp_dir(), true, sink)
            .expect_err("a missing image cannot be read");

        assert!(matches!(error, LoaderError::Read { .. }), "{error:?}");
        assert!(sink.events().is_empty(), "nothing was reported");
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

        let error = boot(&image, &dir, true, sink).expect_err("an entry in .data cannot be called");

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

        let result = boot(&image, &dir, true, &crate::events::StdoutSink);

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
}
