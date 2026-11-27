//! Binding an image's imports: one rule lookup per import, one thunk for each stub or trap, one event per decision.
//!
//! Two passes: the first lists the import and delay-import tables, resolves every rule and checks every address-table
//! slot, so a bad table is reported before anything is written; the second builds the thunk page, writes every slot and
//! only then emits the `bound` events. A failed bind therefore leaves the image untouched and the event stream empty.
//!
//! A by-name import's slot receives the rule's address verbatim. An unknown import and a stub receive the address of a
//! thunk ([`crate::thunks`]) that reports the call; a system DLL that is absent (or lacks the symbol) receives a stub
//! thunk returning `E_FAIL` and is reported as `passthrough_unavailable`, never as an error — a runner without
//! XAudio2.9 still boots the title.

use emax_hle::imports::{E_FAIL, ImportKey, Rule, lookup};
use emax_pe::{ImportEntry, ImportModule, PeImage};

use windows::Win32::Foundation::{ERROR_INVALID_NAME, GetLastError};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::core::{PCSTR, PCWSTR};

use crate::BindError;
use crate::events::{Event, EventSink};
use crate::map::MappedImage;
use crate::thunks::{Action, ThunkInput, ThunkPage, build_page};

/// The rule names of the plan's event schema, in the one place that spells them.
const RULE_HLE: &str = "hle";
const RULE_SYSTEM_DLL: &str = "system_dll";
const RULE_STUB: &str = "stub";
const RULE_PASSTHROUGH_UNAVAILABLE: &str = "passthrough_unavailable";
const RULE_TRAP: &str = "trap";

/// Resolves every import of `pe`, writes each address table slot in `image`, reports each decision to `sink`, and
/// returns the page the stub and trap thunks live in.
///
/// `image` must come from [`crate::map::map`] for `pe` and must still be writable: call
/// [`MappedImage::protect_sections`] afterwards, never before.
pub fn bind_imports(
    pe: &PeImage<'_>,
    image: &MappedImage,
    sink: &'static dyn EventSink,
) -> Result<ThunkPage, BindError> {
    bind_imports_with(pe, image, sink, lookup)
}

/// [`bind_imports`] with the rule lookup injected, so a test can bind a rule the shipped table does not hold.
fn bind_imports_with(
    pe: &PeImage<'_>,
    image: &MappedImage,
    sink: &'static dyn EventSink,
    lookup: impl Fn(&str, ImportKey<'_>) -> Option<emax_hle::imports::RuleSource>,
) -> Result<ThunkPage, BindError> {
    let planned = plan(pe, image, lookup)?;
    let thunks: Vec<ThunkInput> = planned
        .iter()
        .filter_map(|import| match import.resolution {
            Resolution::Stub { ret } => Some(ThunkInput {
                dll: import.dll.clone(),
                import: import.import.clone(),
                action: Action::Stub { ret },
                sink,
            }),
            Resolution::Trap => Some(ThunkInput {
                dll: import.dll.clone(),
                import: import.import.clone(),
                action: Action::Trap,
                sink,
            }),
            Resolution::Address(_) => None,
        })
        .collect();
    let page = build_page(thunks)?;

    let mut next_thunk = 0;
    for import in &planned {
        let address = match import.resolution {
            Resolution::Address(address) => address,
            // The thunks were collected in the same order as `planned`, one per stub or trap import.
            Resolution::Stub { .. } | Resolution::Trap => {
                let address = page.thunk_address(next_thunk) as usize as u64;
                next_thunk += 1;
                address
            }
        };
        // SAFETY: `plan` checked that this slot lies inside the mapping (below `SizeOfImage` and past the headers),
        // which `map` committed read-write for the whole image; the write is unaligned because a slot is not required
        // to be 8-byte aligned, only to be inside the image.
        unsafe { write_slot(image, import.slot_rva, address) };
    }

    for import in &planned {
        sink.emit(&Event::Bound {
            dll: import.dll.clone(),
            import: import.import.clone(),
            rule: import.rule,
        });
    }
    Ok(page)
}

/// One import and what binding does with it.
struct Planned {
    dll: String,
    import: String,
    rule: &'static str,
    resolution: Resolution,
    slot_rva: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolution {
    /// The address to write into the slot.
    Address(u64),
    /// A thunk that reports the call and returns `ret`.
    Stub { ret: u64 },
    /// A thunk that reports the call and exits with [`crate::ExitCode::UnresolvedImport`].
    Trap,
}

/// Lists every import, resolves its rule and checks its slot. Nothing is written.
fn plan(
    pe: &PeImage<'_>,
    image: &MappedImage,
    lookup: impl Fn(&str, ImportKey<'_>) -> Option<emax_hle::imports::RuleSource>,
) -> Result<Vec<Planned>, BindError> {
    let imports = pe.imports().map_err(BindError::ImportTable)?;
    let delays = pe.delay_imports().map_err(BindError::ImportTable)?;
    let headers = u64::from(pe.headers().size_of_headers);
    let size = image.size as u64;

    let mut planned = Vec::new();
    for module in imports.iter().chain(delays.iter()) {
        check_slots(module, headers, size)?;
        for (index, entry) in module.entries.iter().enumerate() {
            let (import, key) = key_of(entry);
            let (resolution, rule) = match lookup(&module.dll, key) {
                None => (Resolution::Trap, RULE_TRAP),
                Some(source) => match source.rule {
                    Rule::Hle(address) => (Resolution::Address(address as usize as u64), RULE_HLE),
                    Rule::Stub { ret } => (Resolution::Stub { ret }, RULE_STUB),
                    Rule::SystemDll { dll, symbol } => match system_export(dll, symbol)? {
                        Some(address) => (Resolution::Address(address), RULE_SYSTEM_DLL),
                        None => (
                            Resolution::Stub { ret: E_FAIL },
                            RULE_PASSTHROUGH_UNAVAILABLE,
                        ),
                    },
                },
            };
            planned.push(Planned {
                dll: module.dll.clone(),
                import,
                rule,
                resolution,
                slot_rva: u64::from(module.iat_rva.0) + 8 * index as u64,
            });
        }
    }
    Ok(planned)
}

/// Rejects an address table that binding could not write: one at RVA 0 (a delay descriptor with `rvaIAT == 0` reports
/// the table at the DOS header, which no range check can catch) or one whose entries leave the mapped image.
fn check_slots(module: &ImportModule, headers: u64, size: u64) -> Result<(), BindError> {
    let start = u64::from(module.iat_rva.0);
    let end = start + 8 * module.entries.len() as u64;
    // The modelled invariant is "the table is writable section data": the headers are never an address table, so a
    // table that starts inside them is rejected even when the range itself is inside the image.
    if start < headers || end > size {
        return Err(BindError::IatOutOfRange {
            rva: module.iat_rva.0,
        });
    }
    Ok(())
}

/// The import's name as the events spell it (`"#<ordinal>"` for an ordinal) and the key the rule table matches.
fn key_of(entry: &ImportEntry) -> (String, ImportKey<'_>) {
    match entry {
        ImportEntry::ByName { name, .. } => (name.clone(), ImportKey::Name(name)),
        ImportEntry::ByOrdinal(ordinal) => (format!("#{ordinal}"), ImportKey::Ordinal(*ordinal)),
    }
}

/// Writes `address` into the address table slot at `rva` of the mapped image.
///
/// # Safety
/// `rva` must lie inside `image`, past its headers, and `image`'s pages must still be writable.
unsafe fn write_slot(image: &MappedImage, rva: u64, address: u64) {
    let slot = (image.base + rva) as *mut u64;
    // SAFETY: the caller guarantees the slot is inside the committed mapping; `write_unaligned` accepts a slot the
    // image does not align to 8 bytes.
    unsafe { slot.write_unaligned(address) };
}

/// The address of `symbol` in `dll`, loaded by full path from System32, or `None` when the DLL or the symbol is
/// missing — which the binder turns into a stub, not an error. `Err` is reserved for failing to name System32 at all.
fn system_export(dll: &str, symbol: &str) -> Result<Option<u64>, BindError> {
    if !is_bare_file_name(dll) {
        return Ok(None);
    }
    let path = system32_path(dll)?;
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated wide string that outlives the call; the path is absolute, and the flag keeps
    // the search to System32. A null return is the "unavailable" case.
    let module =
        unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) };
    let Ok(module) = module else {
        return Ok(None);
    };
    let mut name = symbol.as_bytes().to_vec();
    name.push(0);
    // SAFETY: `module` is a live module handle that is never freed, and `name` is a NUL-terminated byte string that
    // outlives the call.
    let address = unsafe { GetProcAddress(module, PCSTR(name.as_ptr())) };
    Ok(address.map(|address| address as usize as u64))
}

/// `C:\Windows\System32\<dll>`, from `GetSystemDirectoryW`.
fn system32_path(dll: &str) -> Result<String, BindError> {
    let failed = || BindError::SystemDll {
        dll: dll.to_owned(),
        code: ERROR_INVALID_NAME.0 as i32,
    };
    let mut buffer = vec![0u16; MAX_PATH];
    let mut length = {
        // SAFETY: `buffer` is writable for its whole length, which is what the slice conveys. A zero return is the
        // failure case and is reported below.
        unsafe { GetSystemDirectoryW(Some(&mut buffer[..])) }
    };
    if length == 0 {
        return Err(BindError::SystemDll {
            dll: dll.to_owned(),
            code: last_error(),
        });
    }
    if length as usize >= buffer.len() {
        buffer.resize(length as usize + 1, 0);
        // SAFETY: as above, with the buffer grown to the length the first call asked for.
        length = unsafe { GetSystemDirectoryW(Some(&mut buffer[..])) };
        if length == 0 || length as usize >= buffer.len() {
            return Err(failed());
        }
    }
    let directory = String::from_utf16_lossy(&buffer[..length as usize]);
    Ok(format!("{directory}\\{dll}"))
}

/// A file name with no directory part, so it can only name a file directly inside System32.
fn is_bare_file_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['\\', '/', ':']) && name != ".." && name != "."
}

/// A PE's longest ordinary path; `GetSystemDirectoryW` returns the required size when given less.
const MAX_PATH: usize = 260;

/// The Win32 error code of the last failed call on this thread.
fn last_error() -> i32 {
    // SAFETY: GetLastError only reads the calling thread's last-error value.
    unsafe { GetLastError() }.0 as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

    use emax_hle::imports::{RuleKind, RuleSource};
    use emax_pe::PeError;

    use crate::events::test_support::RecordingSink;
    use crate::map::map;

    fn sink() -> &'static RecordingSink {
        Box::leak(Box::new(RecordingSink::new()))
    }

    #[test]
    fn a_delay_descriptor_without_an_iat_is_rejected_at_rva_zero() {
        let sink = sink();
        let bytes = delay_import_image(0);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        assert_eq!(
            pe.delay_imports().expect("delay imports parse")[0]
                .iat_rva
                .0,
            0,
            "the fixture is the descriptor Task 1's review carried forward"
        );
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let error = bind_imports(&pe, &image, sink)
            .expect_err("an address table at RVA 0 cannot be written");

        assert!(
            matches!(error, BindError::IatOutOfRange { rva: 0 }),
            "{error:?}"
        );
        assert!(sink.events().is_empty(), "nothing was bound");
        // The DOS header is unchanged: nothing was written over it.
        // SAFETY: `image.base` is the start of the mapped image, never released; the first two bytes are the DOS magic.
        let magic = unsafe { std::slice::from_raw_parts(image.base as usize as *const u8, 2) };
        assert_eq!(magic, b"MZ");
    }

    #[test]
    fn an_iat_slot_outside_the_image_is_rejected() {
        let sink = sink();
        // The descriptor and its lookup table are valid; only the address table lies past SizeOfImage.
        let bytes = import_image("kernelx.dll", "VirtualAlloc", 0x9000);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let error =
            bind_imports(&pe, &image, sink).expect_err("a slot past the image cannot be written");

        assert!(
            matches!(error, BindError::IatOutOfRange { rva: 0x9000 }),
            "{error:?}"
        );
        assert!(sink.events().is_empty(), "nothing was bound");
    }

    #[test]
    fn a_missing_passthrough_dll_becomes_a_reported_stub() {
        let sink = sink();
        let bytes = import_image("xaudio2_9.dll", "XAudio2Create", 0x2050);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        // The rule points at a DLL no machine has; injecting the lookup keeps the shipped table out of it (a host
        // with XAudio2.9 installed would load the real one).
        let rule = |_: &str, _: ImportKey<'_>| {
            Some(RuleSource {
                kind: RuleKind::SystemDll,
                rule: Rule::SystemDll {
                    dll: "emax-no-such.dll",
                    symbol: "XAudio2Create",
                },
            })
        };

        let page =
            bind_imports_with(&pe, &image, sink, rule).expect("a missing DLL is not an error");

        assert_eq!(
            sink.events(),
            [Event::Bound {
                dll: "xaudio2_9.dll".to_owned(),
                import: "XAudio2Create".to_owned(),
                rule: "passthrough_unavailable",
            }]
        );
        // The slot holds the stub thunk; calling it as the title would returns E_FAIL and reports the call.
        // SAFETY: `0x2050` is a checked slot inside the mapping, and binding has just written a thunk address there.
        let thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(read_slot(&image, 0x2050)) };
        assert_eq!(thunk(), E_FAIL);
        assert_eq!(
            sink.events().last(),
            Some(&Event::StubCalled {
                dll: "xaudio2_9.dll".to_owned(),
                import: "XAudio2Create".to_owned(),
            })
        );
        assert_eq!(page.thunk_count(), 1, "the stub lives in a real thunk page");
    }

    #[test]
    fn a_missing_symbol_in_a_present_dll_is_unavailable() {
        // kernel32.dll is always loadable by full System32 path; the symbol never exists.
        let export = system_export("kernel32.dll", "EmaxNoSuchSymbol")
            .expect("a present DLL with a missing symbol is not an error");

        assert_eq!(export, None);
    }

    #[test]
    fn a_present_system_dll_binds_its_real_export() {
        let sink = sink();
        let bytes = import_image("kernel32.dll", "GetCurrentProcessId", 0x2050);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        let rule = |_: &str, _: ImportKey<'_>| {
            Some(RuleSource {
                kind: RuleKind::SystemDll,
                rule: Rule::SystemDll {
                    dll: "kernel32.dll",
                    symbol: "GetCurrentProcessId",
                },
            })
        };

        let page = bind_imports_with(&pe, &image, sink, rule).expect("a present DLL binds");

        assert_eq!(
            sink.events(),
            [Event::Bound {
                dll: "kernel32.dll".to_owned(),
                import: "GetCurrentProcessId".to_owned(),
                rule: "system_dll",
            }]
        );
        assert_eq!(page.thunk_count(), 0, "a real export needs no thunk");
        // SAFETY: binding wrote the address of kernel32's own `GetCurrentProcessId` (a forwarder Windows resolved) into
        // the slot; its x64 signature takes no arguments and returns the process id, and the module stays loaded.
        let export: extern "system" fn() -> u32 =
            unsafe { std::mem::transmute(read_slot(&image, 0x2050)) };
        assert_eq!(export(), std::process::id());
    }

    #[test]
    fn an_unavailable_passthrough_stub_returns_e_fail() {
        // The stub's return value is not just "whatever the rule said": the ledger asks for the constant's value.
        assert_eq!(E_FAIL, 0x8000_4005);
    }

    #[test]
    fn a_name_that_could_leave_system32_is_never_loaded() {
        for name in [
            "..",
            ".",
            "",
            r"..\emax-no-such.dll",
            "C:\\x.dll",
            "a/b.dll",
        ] {
            assert_eq!(
                system_export(name, "XAudio2Create").expect("a bad name is not an error"),
                None,
                "{name:?}"
            );
        }
    }

    #[test]
    fn lookups_run_once_per_import_in_table_order() {
        let sink = sink();
        let bytes = import_image("kernelx.dll", "VirtualAlloc", 0x2050);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        let calls = AtomicUsize::new(0);

        bind_imports_with(&pe, &image, sink, |dll, key| {
            calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(dll, "kernelx.dll");
            assert_eq!(key, ImportKey::Name("VirtualAlloc"));
            Some(RuleSource {
                kind: RuleKind::Hle,
                rule: Rule::Hle(0x1234 as *const ()),
            })
        })
        .expect("the import binds");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // SAFETY: `0x2050` is inside the mapping and binding has just written an HLE address there.
        assert_eq!(unsafe { read_slot(&image, 0x2050) }, 0x1234);
    }

    #[test]
    fn a_broken_import_table_is_a_typed_error() {
        let sink = sink();
        // The import directory points at an RVA that maps nothing.
        let mut bytes = import_image("kernelx.dll", "VirtualAlloc", 0x2050);
        put(&mut bytes, OPTIONAL + 112 + 8, &0x9000u32.to_le_bytes());
        let pe = PeImage::parse(&bytes).expect("the headers parse");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let error = bind_imports(&pe, &image, sink).expect_err("the table cannot be listed");

        assert!(
            matches!(
                error,
                BindError::ImportTable(PeError::RvaOutOfBounds { rva: 0x9000 })
            ),
            "{error:?}"
        );
        assert!(sink.events().is_empty());
    }

    /// `test_title` is in the *path* only, as the plan requires, so `--run-ignored only -E 'test(/test_title/)'`
    /// selects it; the function name stays the brief's.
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
        fn binding_writes_hle_addresses_into_the_iat() {
            let sink = sink();
            let bytes = test_title_bytes();
            let pe = PeImage::parse(&bytes).expect("the test title parses");
            let image = map(&pe, true).expect("the test title maps elsewhere");

            let page = bind_imports(&pe, &image, sink).expect("the test title binds");

            let module = pe
                .imports()
                .expect("imports parse")
                .into_iter()
                .find(|module| module.dll.eq_ignore_ascii_case("kernelx.dll"))
                .expect("the test title imports kernelx");
            let index = module
                .entries
                .iter()
                .position(|entry| {
                    matches!(entry, ImportEntry::ByName { name, .. } if name == "VirtualAlloc")
                })
                .expect("the test title imports kernelx!VirtualAlloc");
            let slot = u64::from(module.iat_rva.0) + 8 * index as u64;

            // SAFETY: `slot` is inside the mapped image and binding has just written it.
            assert_eq!(
                unsafe { read_slot(&image, slot) },
                emax_hle::kernelx::VirtualAlloc as *const () as usize as u64,
                "the IAT slot holds the HLE forward itself"
            );
            assert!(page.thunk_count() > 0, "the title's stubs need thunks");
            assert!(
                sink.events().iter().any(|event| matches!(
                    event,
                    Event::Bound { import, rule: "hle", .. } if import == "VirtualAlloc"
                )),
                "every binding is reported"
            );
        }
    }

    /// A value read back from a slot binding has written.
    ///
    /// # Safety
    /// `rva` must name an 8-byte slot inside the mapped image.
    unsafe fn read_slot(image: &MappedImage, rva: u64) -> u64 {
        // SAFETY: the caller guarantees the slot is inside the mapping; the read is unaligned because the image does
        // not promise the alignment.
        unsafe { std::ptr::read_unaligned((image.base + rva) as *const u64) }
    }

    // --- hand-built PE32+ fixtures -------------------------------------------------------------------------------
    //
    // Layout shared by both fixtures, chosen so every table is file-backed and inside its own section:
    //   headers     file 0x000..0x400 (SizeOfHeaders 0x400)
    //   .text       RVA 0x1000, file 0x400..0x410
    //   .idata      RVA 0x2000, file 0x500..0x900, SizeOfImage 0x3000
    //   .idata: descriptors at +0x000, lookup table at +0x040, address table at +0x050, DLL name at +0x060,
    //           hint/name at +0x080, one DIR64 block at +0x100 (entry at RVA 0x2050, so `map` can move the image).

    const OPTIONAL: usize = 0x58;
    const OPTIONAL_LEN: u16 = 0xF0;
    const SECTION_TABLE: usize = OPTIONAL + OPTIONAL_LEN as usize;
    /// File offset of `.idata`, whose RVA is 0x2000.
    const IDATA: usize = 0x500;

    /// `skeletal_image` with a normal import directory: `dll!name` is imported, its address table at `iat_rva`.
    fn import_image(dll: &str, name: &str, iat_rva: u32) -> Vec<u8> {
        let mut bytes = skeletal_image();
        put(&mut bytes, OPTIONAL + 112 + 8, &0x2000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 12, &40u32.to_le_bytes());
        put(&mut bytes, IDATA, &0x2040u32.to_le_bytes());
        put(&mut bytes, IDATA + 12, &0x2060u32.to_le_bytes());
        put(&mut bytes, IDATA + 16, &iat_rva.to_le_bytes());
        fill_names(&mut bytes, dll, name);
        bytes
    }

    /// `skeletal_image` with a delay-load descriptor whose address table is `iat_rva` (0 in the carried finding).
    fn delay_import_image(iat_rva: u32) -> Vec<u8> {
        let mut bytes = skeletal_image();
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 13,
            &0x2000u32.to_le_bytes(),
        );
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 13 + 4,
            &64u32.to_le_bytes(),
        );
        put(&mut bytes, IDATA, &1u32.to_le_bytes());
        put(&mut bytes, IDATA + 4, &0x2060u32.to_le_bytes());
        put(&mut bytes, IDATA + 12, &iat_rva.to_le_bytes());
        put(&mut bytes, IDATA + 16, &0x2040u32.to_le_bytes());
        fill_names(&mut bytes, "kernelx.dll", "VirtualAlloc");
        bytes
    }

    /// One lookup-table thunk (and a placeholder address table), the DLL name and one hint/name entry.
    fn fill_names(bytes: &mut [u8], dll: &str, name: &str) {
        put(bytes, IDATA + 0x40, &0x2080u64.to_le_bytes());
        put(bytes, IDATA + 0x50, &0x2080u64.to_le_bytes());
        put(bytes, IDATA + 0x60, dll.as_bytes());
        bytes[IDATA + 0x60 + dll.len()] = 0;
        put(bytes, IDATA + 0x82, name.as_bytes());
        bytes[IDATA + 0x82 + name.len()] = 0;
    }

    /// Headers, two sections and one DIR64 relocation at RVA 0x2050, with an all-zero `.idata`.
    fn skeletal_image() -> Vec<u8> {
        let mut bytes = vec![0u8; 0x900];
        put(&mut bytes, 0, b"MZ");
        put(&mut bytes, 0x3C, &0x40u32.to_le_bytes());
        put(&mut bytes, 0x40, b"PE\0\0");
        put(&mut bytes, 0x44, &0x8664u16.to_le_bytes());
        put(&mut bytes, 0x46, &2u16.to_le_bytes());
        put(&mut bytes, 0x54, &OPTIONAL_LEN.to_le_bytes());
        put(&mut bytes, 0x56, &0x0022u16.to_le_bytes());
        put(&mut bytes, OPTIONAL, &0x020Bu16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 24, &0x1_4000_0000u64.to_le_bytes());
        put(&mut bytes, OPTIONAL + 32, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 36, &0x200u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 56, &0x3000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 60, &0x400u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 68, &2u16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 108, &16u32.to_le_bytes());
        // Base relocation directory: one block of one DIR64 entry at RVA 0x2050.
        put(&mut bytes, OPTIONAL + 112 + 8 * 5, &0x2100u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 8 * 5 + 4, &12u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x100, &0x2000u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x104, &12u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x108, &0xA050u16.to_le_bytes());
        // Sections.
        put(&mut bytes, SECTION_TABLE, b".text\0\0\0");
        put(&mut bytes, SECTION_TABLE + 8, &0x10u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 12, &0x1000u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 16, &0x10u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 20, &0x400u32.to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 36,
            &0x6000_0020u32.to_le_bytes(),
        );
        put(&mut bytes, SECTION_TABLE + 40, b".idata\0\0");
        put(&mut bytes, SECTION_TABLE + 48, &0x400u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 52, &0x2000u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 56, &0x400u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 60, &0x500u32.to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 76,
            &0x4000_0040u32.to_le_bytes(),
        );
        bytes
    }

    fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    }
}
