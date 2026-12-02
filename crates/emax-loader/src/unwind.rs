//! Registering the validated x64 unwind metadata with Windows and keeping its backing read-only and alive.
//!
//! The table and every unwind record were validated from file bytes by `emax-pe`. After the last fixup, this module
//! verifies the mapped bytes still match those validated bytes, removes write access from their pages, and registers
//! the mapped table with [`RtlAddFunctionTable`]. The returned guard unregisters on drop, which only happens on a
//! recoverable failure before execution starts.

use std::ffi::c_void;

use emax_pe::{PeError, PeImage, RuntimeFunctionTable};
use windows::Win32::Foundation::GetLastError;
use windows::Win32::System::Diagnostics::Debug::{
    IMAGE_RUNTIME_FUNCTION_ENTRY, RtlAddFunctionTable, RtlDeleteFunctionTable,
};
use windows::Win32::System::Memory::{
    MEMORY_BASIC_INFORMATION, PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_PROTECTION_FLAGS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
    VirtualProtect, VirtualQuery,
};

use crate::LoaderError;
use crate::map::MappedImage;

/// One registered dynamic function table. Dropping it unregisters the table; its mapped backing must still be alive.
#[derive(Debug)]
pub(crate) struct UnwindRegistration {
    table: *const IMAGE_RUNTIME_FUNCTION_ENTRY,
}

impl Drop for UnwindRegistration {
    fn drop(&mut self) {
        // SAFETY: `self.table` is the pointer `RtlAddFunctionTable` accepted. The mapping that backs it outlives this
        // guard: a stage drops the guard before releasing a failed mapping, and a successful run keeps the guard until
        // the process ends.
        let _ = unsafe { RtlDeleteFunctionTable(self.table) };
    }
}

/// Verifies and registers the image's validated unwind metadata, or returns `None` when it has no functions.
///
/// The call must happen after every fixup and after the final section protections, and before any title callback or
/// entry. On success the mapped table and unwind pages are read-only and the guard keeps them registered.
pub(crate) fn register(
    pe: &PeImage<'_>,
    image: &MappedImage,
) -> Result<Option<UnwindRegistration>, LoaderError> {
    let Some(table) = pe.exception_table().map_err(LoaderError::Parse)? else {
        return Ok(None);
    };
    if table.entries.is_empty() {
        return Ok(None);
    }
    verify_mapped(image, &table)?;
    protect_metadata(image, &table)?;
    let address = image.base().get() + u64::from(table.rva.0);
    if !address.is_multiple_of(4) {
        return Err(LoaderError::Parse(PeError::Malformed {
            what: "exception table alignment",
            offset: table.rva.0 as usize,
        }));
    }
    // SAFETY: `verify_mapped` proved the mapped table exactly matches the validated file bytes and the mapping spans
    // `entries.len() * 12` bytes at `address`; four-byte alignment was checked just above, and the mapping is never
    // released while the registration is alive (the guard is dropped before any release).
    let entries = unsafe {
        std::slice::from_raw_parts(
            address as *const IMAGE_RUNTIME_FUNCTION_ENTRY,
            table.entries.len(),
        )
    };
    // SAFETY: `entries` is a live, read-only slice of the mapped image. `RtlAddFunctionTable` keeps the pointer for
    // the table's lifetime; the guard unregisters before the mapping can be released, and a successful run keeps the
    // mapping to process end.
    let added = unsafe { RtlAddFunctionTable(entries, image.base().get()) };
    if !added {
        return Err(LoaderError::UnwindRegister { code: last_error() });
    }
    Ok(Some(UnwindRegistration {
        table: entries.as_ptr(),
    }))
}

/// Every mapped span must still equal the metadata the parser validated before preparation.
fn verify_mapped(image: &MappedImage, table: &RuntimeFunctionTable) -> Result<(), LoaderError> {
    for (rva, expected) in table.metadata_spans().map_err(LoaderError::Parse)? {
        let start = u64::from(rva.0);
        let length = expected.len() as u64;
        if start
            .checked_add(length)
            .is_none_or(|end| end > image.size() as u64)
        {
            return Err(LoaderError::UnwindChanged { rva: rva.0 });
        }
        // SAFETY: the checked span lies inside the committed mapping, which is never released while this runs.
        let actual = unsafe {
            std::slice::from_raw_parts(
                (image.base().get() + start) as usize as *const u8,
                expected.len(),
            )
        };
        if actual != expected {
            return Err(LoaderError::UnwindChanged { rva: rva.0 });
        }
    }
    Ok(())
}

/// Removes write access from every page that backs the metadata, preserving execute where it already exists.
fn protect_metadata(image: &MappedImage, table: &RuntimeFunctionTable) -> Result<(), LoaderError> {
    const PAGE_SIZE: u64 = 0x1000;
    const WRITE: u32 =
        PAGE_READWRITE.0 | PAGE_EXECUTE_READWRITE.0 | PAGE_WRITECOPY.0 | PAGE_EXECUTE_WRITECOPY.0;
    const EXECUTE: u32 =
        PAGE_EXECUTE.0 | PAGE_EXECUTE_READ.0 | PAGE_EXECUTE_READWRITE.0 | PAGE_EXECUTE_WRITECOPY.0;
    for (rva, bytes) in table.metadata_spans().map_err(LoaderError::Parse)? {
        let start = u64::from(rva.0);
        let end = start
            .checked_add(bytes.len() as u64)
            .ok_or(LoaderError::UnwindChanged { rva: rva.0 })?;
        if end > image.size() as u64 {
            return Err(LoaderError::UnwindChanged { rva: rva.0 });
        }
        let base = image.base().get();
        // Work in absolute addresses: VirtualQuery reports region bases and sizes in them.
        let mut cursor = base + (start & !(PAGE_SIZE - 1));
        let span_end = base + ((end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1));
        while cursor < span_end {
            let mut info = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: `info` is a valid out slot of the size passed; VirtualQuery only reads address-space metadata.
            let written = unsafe {
                VirtualQuery(
                    Some(cursor as usize as *const _),
                    &mut info,
                    size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if written == 0 {
                return Err(LoaderError::MetadataProtect {
                    rva: rva.0,
                    code: last_error(),
                });
            }
            // VirtualQuery covers the queried page, so `next` is always past `cursor`; the guard keeps the loop
            // bounded if a hostile query result ever says otherwise.
            let region_end =
                (info.BaseAddress as usize as u64).saturating_add(info.RegionSize as u64);
            let next = region_end.min(span_end);
            if next <= cursor {
                return Err(LoaderError::MetadataProtect {
                    rva: rva.0,
                    code: 0,
                });
            }
            let current = info.Protect.0;
            if current & WRITE != 0 {
                let desired = if current & EXECUTE != 0 {
                    PAGE_EXECUTE_READ
                } else {
                    PAGE_READONLY
                };
                let length = usize::try_from(next - cursor)
                    .map_err(|_| LoaderError::UnwindChanged { rva: rva.0 })?;
                let mut previous = PAGE_PROTECTION_FLAGS(0);
                // SAFETY: `[cursor, next)` is the writable region's intersection with the metadata span, which lies
                // inside the committed mapping; `desired` is one of the documented protection combinations and
                // `previous` is a valid out slot. Only write access is removed.
                let result = unsafe {
                    VirtualProtect(
                        cursor as usize as *const c_void,
                        length,
                        desired,
                        &mut previous,
                    )
                };
                if result.is_err() {
                    return Err(LoaderError::MetadataProtect {
                        rva: rva.0,
                        code: last_error(),
                    });
                }
            }
            cursor = next;
        }
    }
    Ok(())
}

fn last_error() -> i32 {
    // SAFETY: GetLastError only reads the calling thread's last-error value.
    unsafe { GetLastError() }.0 as i32
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::sync::Arc;

    use super::{protect_metadata, register};
    use crate::LoaderError;
    use crate::map::map;
    use emax_pe::{PeImage, RuntimeFunction, RuntimeFunctionTable, Rva, UnwindInfo};
    use windows::Win32::System::Diagnostics::Debug::{
        CONTEXT, CONTEXT_CONTROL_AMD64, RtlLookupFunctionEntry, RtlVirtualUnwind, UNW_FLAG_NHANDLER,
    };
    use windows::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ,
        PAGE_EXECUTE_READWRITE, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
        VIRTUAL_ALLOCATION_TYPE, VirtualAlloc, VirtualFree, VirtualQuery,
    };

    const OPTIONAL: usize = 0x58;
    const OPTIONAL_LEN: u16 = 0xF0;
    const SECTION_TABLE: usize = OPTIONAL + OPTIONAL_LEN as usize;
    const TEXT_RAW: usize = 0x400;
    const RDATA_RAW: usize = 0x600;

    fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    }

    /// A two-section image: `.text` holds `sub rsp, 32; ret` at RVA 0x1000 and `.rdata` holds a version 1 unwind
    /// record at 0x2000 plus a one-entry exception table at 0x2010. `rdata_characteristics` lets a test keep the
    /// metadata writable; `relocation_rva` adds a DIR64 entry that a relocation fixup applies to that RVA.
    fn unwind_image(
        image_base: u64,
        rdata_characteristics: u32,
        relocation_rva: Option<u32>,
    ) -> Vec<u8> {
        unwind_image_with_rows(
            image_base,
            rdata_characteristics,
            relocation_rva,
            &[(0x1000, 0x1010)],
        )
    }

    /// The same image, with one table row per `rows` entry, all naming the one unwind record at 0x2000.
    fn unwind_image_with_rows(
        image_base: u64,
        rdata_characteristics: u32,
        relocation_rva: Option<u32>,
        rows: &[(u32, u32)],
    ) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x800];
        put(&mut bytes, 0, b"MZ");
        put(&mut bytes, 0x3C, &0x40u32.to_le_bytes());
        put(&mut bytes, 0x40, b"PE\0\0");
        put(&mut bytes, 0x44, &0x8664u16.to_le_bytes());
        put(&mut bytes, 0x46, &2u16.to_le_bytes());
        put(&mut bytes, 0x54, &OPTIONAL_LEN.to_le_bytes());
        put(&mut bytes, 0x56, &0x0022u16.to_le_bytes());
        put(&mut bytes, OPTIONAL, &0x020Bu16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 24, &image_base.to_le_bytes());
        put(&mut bytes, OPTIONAL + 32, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 36, &0x200u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 56, &0x3000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 60, &0x400u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 68, &2u16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 108, &16u32.to_le_bytes());
        // Exception directory: one 12-byte entry per row at 0x2010.
        put(&mut bytes, OPTIONAL + 112 + 8 * 3, &0x2010u32.to_le_bytes());
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 3 + 4,
            &(12 * rows.len() as u32).to_le_bytes(),
        );
        if let Some(target) = relocation_rva {
            // Base relocation directory: one block at 0x2030 with one DIR64 entry at `target`.
            put(&mut bytes, OPTIONAL + 112 + 8 * 5, &0x2030u32.to_le_bytes());
            put(&mut bytes, OPTIONAL + 112 + 8 * 5 + 4, &12u32.to_le_bytes());
            put(
                &mut bytes,
                RDATA_RAW + 0x30,
                &(target & !0xFFF).to_le_bytes(),
            );
            put(&mut bytes, RDATA_RAW + 0x34, &12u32.to_le_bytes());
            let kind = 0xA000u16 | (target & 0x0FFF) as u16;
            put(&mut bytes, RDATA_RAW + 0x38, &kind.to_le_bytes());
        }
        // `.text`: `sub rsp, 32; ret` at RVA 0x1000, executable.
        put(&mut bytes, SECTION_TABLE, b".text\0\0\0");
        put(&mut bytes, SECTION_TABLE + 8, &0x200u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 12, &0x1000u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 16, &0x200u32.to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 20,
            &(TEXT_RAW as u32).to_le_bytes(),
        );
        put(
            &mut bytes,
            SECTION_TABLE + 36,
            &0x6000_0020u32.to_le_bytes(),
        );
        // `.rdata`: the unwind info at 0x2000 and the exception table at 0x2010.
        put(&mut bytes, SECTION_TABLE + 40, b".rdata\0\0");
        put(&mut bytes, SECTION_TABLE + 48, &0x200u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 52, &0x2000u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 56, &0x200u32.to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 60,
            &(RDATA_RAW as u32).to_le_bytes(),
        );
        put(
            &mut bytes,
            SECTION_TABLE + 76,
            &rdata_characteristics.to_le_bytes(),
        );
        bytes[TEXT_RAW..TEXT_RAW + 5].copy_from_slice(&[0x48, 0x83, 0xEC, 0x20, 0xC3]);
        // Version 1, no flags, prolog 4, one code: UWOP_ALLOC_SMALL with op info 3 (32 bytes).
        bytes[RDATA_RAW..RDATA_RAW + 8]
            .copy_from_slice(&[0x01, 0x04, 0x01, 0x00, 0x04, 0x32, 0x00, 0x00]);
        for (index, &(begin, end)) in rows.iter().enumerate() {
            let at = RDATA_RAW + 0x10 + 12 * index;
            put(&mut bytes, at, &begin.to_le_bytes());
            put(&mut bytes, at + 4, &end.to_le_bytes());
            put(&mut bytes, at + 8, &0x2000u32.to_le_bytes());
        }
        bytes
    }

    fn spare_range(size: usize) -> *mut c_void {
        // SAFETY: a null base lets Windows choose; the caller releases the reservation.
        let spare = unsafe { VirtualAlloc(None, size, MEM_RESERVE, PAGE_NOACCESS) };
        assert!(!spare.is_null(), "the test needs a free range");
        spare
    }

    fn release(reservation: *mut c_void) {
        // SAFETY: `reservation` is a base this test reserved and has not released; MEM_RELEASE takes size 0.
        let _ = unsafe { VirtualFree(reservation, 0, MEM_RELEASE) };
    }

    fn state_at(address: u64) -> VIRTUAL_ALLOCATION_TYPE {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `info` is a valid out slot; VirtualQuery only reads address-space metadata.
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

    fn protection_at(address: u64) -> windows::Win32::System::Memory::PAGE_PROTECTION_FLAGS {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `info` is a valid out slot; VirtualQuery only reads address-space metadata.
        let written = unsafe {
            VirtualQuery(
                Some(address as usize as *const _),
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_ne!(written, 0, "VirtualQuery failed");
        info.Protect
    }

    #[test]
    fn unwind_registration_recovers_the_caller_with_equal_offsets_at_both_bases() {
        let spare = spare_range(0x3000);
        let preferred = spare as usize as u64;
        // Relocate a harmless `.rdata` slot (0x2020) so the image can be forced elsewhere without touching metadata.
        let mut bytes = unwind_image(preferred, 0x4000_0040, Some(0x2020));
        // push rbx; nop (eight times); pop rbx; ret
        put(
            &mut bytes,
            TEXT_RAW,
            &[
                0x53, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x5B, 0xC3,
            ],
        );
        // Describe the push as a save to [rsp] followed by unwinding an 8-byte allocation.
        // Both operations become active at prolog offset 1, immediately after the push.
        put(
            &mut bytes,
            RDATA_RAW,
            &[
                0x01, 0x01, 0x03, 0x00, 0x01, 0x34, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00,
            ],
        );
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        assert!(
            pe.exception_table().expect("the metadata parses").is_some(),
            "the fixture has an exception table"
        );
        // Released after the fixture and parser allocations, immediately before the first map takes it.
        release(spare);

        for force_relocate in [false, true] {
            let image = map(&pe, force_relocate).expect("the fixture maps");
            image
                .protect_sections(&pe)
                .expect("the section protections are applied");
            let control = image.base().get() + 0x1008;
            let mut image_base = 0u64;
            // SAFETY: the lookup only reads the process's function-table registry for a user-mode address.
            let before = unsafe { RtlLookupFunctionEntry(control, &mut image_base, None) };
            assert!(
                before.is_null(),
                "the mapped image must not be registered before `register`"
            );

            let registration = register(&pe, &image)
                .expect("the metadata registers")
                .expect("the fixture has a table");

            // SAFETY: as above; the entry is now in the OS's dynamic function-table registry.
            let entry = unsafe { RtlLookupFunctionEntry(control, &mut image_base, None) };
            assert!(!entry.is_null(), "the OS resolves the registered entry");
            assert_eq!(image_base, image.base().get());
            // SAFETY: the non-null entry points into the mapped table, whose bytes were verified and made read-only.
            assert_eq!(unsafe { (*entry).BeginAddress }, 0x1000);

            let mut stack = [0u64; 8];
            stack[4] = 0xCAFE_BABE;
            stack[5] = 0xDEAD_BEEF;
            let frame_base = stack.as_ptr() as u64 + 5 * 8;
            let mut context = CONTEXT {
                ContextFlags: CONTEXT_CONTROL_AMD64,
                Rip: control,
                Rsp: frame_base - 8,
                ..Default::default()
            };
            let mut handler_data: *mut c_void = std::ptr::null_mut();
            let mut establisher = 0u64;
            // SAFETY: `entry` was returned for `control`, the context's RIP/RSP describe a frame inside the
            // synthetic function, and the stack holds saved RBX and the return PC at the encoded offsets.
            let routine = unsafe {
                RtlVirtualUnwind(
                    UNW_FLAG_NHANDLER,
                    image.base().get(),
                    control,
                    entry,
                    &mut context,
                    &mut handler_data,
                    &mut establisher,
                    None,
                )
            };
            assert!(routine.is_none(), "the fixture has no language handler");
            assert_eq!(context.Rip, 0xDEAD_BEEF, "the return PC is restored");
            assert_eq!(context.Rsp, frame_base + 8, "the stack pointer is restored");
            assert_eq!(context.Rbx, 0xCAFE_BABE, "the saved register is restored");

            drop(registration);

            assert_eq!(
                state_at(image.base().get() + 0x1000),
                MEM_COMMIT,
                "unregistering does not release the mapping"
            );
        }
    }

    #[test]
    fn rows_sharing_one_unwind_record_both_register_and_unwind() {
        let spare = spare_range(0x3000);
        let preferred = spare as usize as u64;
        let bytes = unwind_image_with_rows(
            preferred,
            0xC000_0040,
            None,
            &[(0x1000, 0x1010), (0x1020, 0x1030)],
        );
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let table = pe
            .exception_table()
            .expect("the shared metadata parses")
            .expect("the fixture has a table");
        assert_eq!(table.entries.len(), 2);
        assert_eq!(
            table.entries[0].unwind_rva, table.entries[1].unwind_rva,
            "both rows name the one validated record"
        );
        // Released after the fixture and parser allocations, immediately before the map.
        release(spare);
        let image = map(&pe, false).expect("the fixture maps");
        image
            .protect_sections(&pe)
            .expect("the section protections are applied");

        let registration = register(&pe, &image)
            .expect("the shared metadata registers")
            .expect("the fixture has a table");

        let mut image_base = 0u64;
        for (control, begin) in [(0x1008u64, 0x1000u32), (0x1028, 0x1020)] {
            // SAFETY: the lookup only reads the process's function-table registry for a user-mode address.
            let entry = unsafe {
                RtlLookupFunctionEntry(image.base().get() + control, &mut image_base, None)
            };
            assert!(
                !entry.is_null(),
                "the OS resolves the row around {control:#x}"
            );
            assert_eq!(image_base, image.base().get());
            // SAFETY: the non-null entry points into the mapped table, whose bytes were verified and made read-only.
            assert_eq!(unsafe { (*entry).BeginAddress }, begin);
        }

        let control = image.base().get() + 0x1028;
        // SAFETY: as above; the entry is now in the OS's dynamic function-table registry.
        let entry = unsafe { RtlLookupFunctionEntry(control, &mut image_base, None) };
        assert!(!entry.is_null(), "the second row's entry resolves");
        let mut stack = [0u64; 8];
        stack[4] = 0xDEAD_BEEF;
        let frame_base = stack.as_ptr() as u64 + 4 * 8;
        let mut context = CONTEXT {
            ContextFlags: CONTEXT_CONTROL_AMD64,
            Rip: control,
            Rsp: frame_base - 32,
            ..Default::default()
        };
        let mut handler_data: *mut c_void = std::ptr::null_mut();
        let mut establisher = 0u64;
        // SAFETY: `entry` was returned for `control`, the context's RIP/RSP describe a frame inside the synthetic
        // function, and the stack word at `frame_base` holds the expected return PC.
        let routine = unsafe {
            RtlVirtualUnwind(
                UNW_FLAG_NHANDLER,
                image.base().get(),
                control,
                entry,
                &mut context,
                &mut handler_data,
                &mut establisher,
                None,
            )
        };
        assert!(routine.is_none(), "the fixture has no language handler");
        assert_eq!(
            context.Rip, 0xDEAD_BEEF,
            "the second row unwinds through the shared record"
        );
        assert_eq!(context.Rsp, frame_base + 8);

        drop(registration);
    }

    #[test]
    fn register_rejects_metadata_changed_by_a_fixup() {
        let spare = spare_range(0x3000);
        let preferred = spare as usize as u64;
        let bytes = unwind_image(preferred, 0xC000_0040, Some(0x2000));
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        assert!(
            pe.exception_table().expect("the metadata parses").is_some(),
            "the fixture has an exception table"
        );
        // Released after the fixture and parser allocations, immediately before the map.
        release(spare);
        // Force a move so the DIR64 entry at the unwind info changes its bytes.
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        image
            .protect_sections(&pe)
            .expect("the section protections are applied");

        let error = register(&pe, &image).expect_err("the fixup changed the validated metadata");

        assert!(
            matches!(error, LoaderError::UnwindChanged { rva: 0x2000 }),
            "{error:?}"
        );
    }

    #[test]
    fn registration_makes_the_metadata_pages_read_only() {
        let spare = spare_range(0x3000);
        let preferred = spare as usize as u64;
        let bytes = unwind_image(preferred, 0xC000_0040, None);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        // Released after the fixture and parser allocations, immediately before the map.
        release(spare);
        let image = map(&pe, false).expect("the fixture maps");
        image
            .protect_sections(&pe)
            .expect("the section protections are applied");
        assert_eq!(
            protection_at(image.base().get() + 0x2000),
            PAGE_READWRITE,
            "the fixture keeps its metadata writable before registration"
        );

        let registration = register(&pe, &image)
            .expect("the metadata registers")
            .expect("the fixture has a table");

        assert_eq!(
            protection_at(image.base().get() + 0x2000),
            PAGE_READONLY,
            "the table and unwind page are read-only through registration"
        );
        drop(registration);
    }

    /// A table whose metadata spans are chosen by the test, so the protection helper can be exercised directly.
    fn synthetic_metadata_table(
        table_rva: u32,
        table_len: usize,
        unwind_rva: u32,
        unwind_len: usize,
    ) -> RuntimeFunctionTable {
        RuntimeFunctionTable {
            rva: Rva(table_rva),
            table_bytes: vec![0; table_len],
            entries: vec![RuntimeFunction {
                begin: Rva(0x1000),
                end: Rva(0x1010),
                unwind_rva: Some(Rva(unwind_rva)),
                unwind: Some(Arc::new(UnwindInfo {
                    rva: Rva(unwind_rva),
                    version: 1,
                    flags: 0,
                    size_of_prolog: 0,
                    count_of_codes: 0,
                    frame_register: 0,
                    frame_offset: 0,
                    handler: None,
                    chain: Vec::new(),
                    raw: vec![0; unwind_len],
                })),
            }],
        }
    }

    #[test]
    fn protect_metadata_covers_a_later_page_after_an_earlier_read_only_span() {
        let spare = spare_range(0x4000);
        let preferred = spare as usize as u64;
        let mut bytes = unwind_image(preferred, 0xC000_0040, None);
        put(&mut bytes, OPTIONAL + 56, &0x4000u32.to_le_bytes());
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        // Released after the fixture and parser allocations, immediately before the map.
        release(spare);
        let image = map(&pe, false).expect("the fixture maps");
        let base = image.base().get();
        assert_eq!(protection_at(base + 0x2000), PAGE_READWRITE);
        assert_eq!(protection_at(base + 0x3000), PAGE_READWRITE);

        // The table span makes page 0x2000 read-only; the unwind span starts there and reaches page 0x3000.
        let table = synthetic_metadata_table(0x2000, 1, 0x2FF0, 0x14);

        protect_metadata(&image, &table).expect("the metadata is protected");

        assert_eq!(
            protection_at(base + 0x2000),
            PAGE_READONLY,
            "the earlier span made its page read-only"
        );
        assert_eq!(
            protection_at(base + 0x3000),
            PAGE_READONLY,
            "the later span's second page must be protected too"
        );
    }

    #[test]
    fn protect_metadata_keeps_an_executable_page_executable() {
        let spare = spare_range(0x3000);
        let preferred = spare as usize as u64;
        let mut bytes = unwind_image(preferred, 0xC000_0040, None);
        // `.text` is writable and executable here, so the helper sees a page that needs both changes.
        put(
            &mut bytes,
            SECTION_TABLE + 36,
            &0xE000_0020u32.to_le_bytes(),
        );
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        // Released after the fixture and parser allocations, immediately before the map.
        release(spare);
        let image = map(&pe, false).expect("the fixture maps");
        image
            .protect_sections(&pe)
            .expect("the section protections are applied");
        let base = image.base().get();
        assert_eq!(protection_at(base + 0x1000), PAGE_EXECUTE_READWRITE);

        let table = synthetic_metadata_table(0x1000, 1, 0x1000, 1);

        protect_metadata(&image, &table).expect("the metadata is protected");

        assert_eq!(
            protection_at(base + 0x1000),
            PAGE_EXECUTE_READ,
            "write access is removed without losing execute"
        );
    }
}
