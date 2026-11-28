//! Writing the TLS carrier: a small PE32+ DLL whose only job is to make Windows allocate a static TLS slot.
//!
//! Windows gives a static TLS slot only to a module it loads itself. A title mapped by hand therefore has nowhere to
//! put its `ThreadLocalStoragePointer` block, so the loader loads this carrier instead: it carries the title's own
//! template bytes, with the same zero fill and the same alignment, and Windows allocates a block per thread from them.
//!
//! The carrier is a DLL that imports nothing and does nothing. It has one executable page and three data sections:
//!
//! - `.text`, read-execute: `mov eax, 1; ret`, named as `AddressOfEntryPoint`. Windows *calls* it, and an entry point
//!   returning 0 fails the load with `ERROR_DLL_INIT_FAILED` (1114) — reproduced — but the entry point does **not**
//!   gate the TLS slot or the index write: patching `AddressOfEntryPoint` to 0 in this image still gets a slot and a
//!   block holding the template, on the loading thread and on a fresh one. The routine is therefore optional for TLS;
//!   it stays because a DLL that Windows can initialise is the ordinary shape and the hook is free;
//! - `.rdata`, read-only: `IMAGE_TLS_DIRECTORY64`, a single null callback pointer, the relocation block, and an
//!   **empty import directory** (one all-zero descriptor);
//! - `.data`, read-write: the TLS index slot. It *must* be writable: marking it read-only makes `LoadLibraryExW` fail
//!   outright with `ERROR_NOACCESS` (998), which is how the loader reports that it has nowhere to store the assigned
//!   slot. Every DLL the linker produces keeps its `_tls_index` in the writable `.data` section for the same reason;
//! - `.tls`, read-only: the template.
//!
//! The empty import directory is the one part that is genuinely required for the slot. Measured on Windows 11 x64
//! (`10.0.26300.9974`): an image whose import directory is absent (RVA 0) gets **no TLS slot at all** — Windows
//! leaves the index slot untouched and the next module loads into the slot that image would have taken — while the
//! same image with a valid import-directory RVA and a single all-zero descriptor is assigned a slot and has its index
//! written. The descriptor imports nothing; it only tells the loader the module has an import table to walk.
//!
//! ## Why the zero fill is folded into the template
//!
//! `SizeOfZeroFill` is written faithfully, but [`crate::tls::install`] passes 0 and folds the zeros into the template
//! instead. This build sizes each thread's block from `template size + zero fill` but does not zero the tail, and does
//! not even commit it: a carrier declaring a 64 KiB zero fill faults when that tail is read, while the folded
//! equivalent (the same zeros inside the template) reads its whole block cleanly — verified at 64 KiB and 1 MiB. The
//! writer still encodes whatever a caller gives it, so the parse-back test can hold it to the field's real meaning.
//!
//! The directory's four address fields are VAs at the carrier's own `ImageBase`, and the image is marked
//! `DYNAMIC_BASE`, so Windows is free to load it somewhere else — relocation is the normal case for a DLL, not an
//! edge case. The four fields therefore carry `DIR64` base relocations; without them a relocated load would leave the
//! directory pointing at whatever lives at the preferred base. Nothing else in the image is an absolute address, so a
//! four-entry block is the whole relocation directory. `AddressOfCallBacks` points at a null pointer, which is 0 at
//! every base and so needs no relocation of its own.
//!
//! The index slot starts at [`INDEX_UNASSIGNED`] and Windows overwrites it while loading the module; a slot that still
//! holds the sentinel after the load is what [`crate::tls::install`] reports as [`crate::CarrierError::NoIndex`].
//!
//! A `/NOENTRY`-linked DLL loses its TLS index, but not because of `AddressOfEntryPoint`: a linker-built DLL with
//! `DllMain` patched to entry 0 still gets its `_tls_index` written (reproduced). The `/NOENTRY` difference is some
//! other property of that link and was not isolated here, so this writer claims nothing about it.

/// `IMAGE_FILE_EXECUTABLE_IMAGE | IMAGE_FILE_LARGE_ADDRESS_AWARE | IMAGE_FILE_DLL`.
const FILE_CHARACTERISTICS: u16 = 0x0002 | 0x0020 | 0x2000;
/// `IMAGE_SUBSYSTEM_WINDOWS_CUI`: a DLL never runs a subsystem, but a real one is what a loader expects to see.
const SUBSYSTEM_WINDOWS_CUI: u16 = 3;
/// `IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE`: let Windows move the carrier rather than refuse to load it.
const DLLCHARACTERISTICS_DYNAMIC_BASE: u16 = 0x0040;
/// `IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ`: the carrier's entry point.
const SECTION_CODE: u32 = 0x6000_0020;
/// `IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ`: read-only data.
const SECTION_READ_ONLY_DATA: u32 = 0x4000_0040;
/// `IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE`: writable data.
const SECTION_WRITABLE_DATA: u32 = 0xC000_0040;
/// The page an image's sections are aligned to on x64; `SectionAlignment` must be at least this.
const SECTION_ALIGNMENT: u32 = 0x1000;
/// The file alignment a PE32+ image uses; `SizeOfHeaders` and every `PointerToRawData` are multiples of it.
const FILE_ALIGNMENT: u32 = 0x200;
const SIZE_OF_HEADERS: u32 = 0x200;

/// `.text`: `mov eax, 1; ret` — the entry point Windows calls. Not required for the TLS slot; see [`write_entry_point`].
const TEXT_RVA: u32 = 0x1000;
const TEXT_RAW_OFFSET: u32 = SIZE_OF_HEADERS;
const TEXT_LEN: u32 = FILE_ALIGNMENT;

/// `.rdata`: the TLS directory, the callback array and the relocation block.
const RDATA_RVA: u32 = 0x2000;
const RDATA_RAW_OFFSET: u32 = TEXT_RAW_OFFSET + TEXT_LEN;
const RDATA_LEN: u32 = FILE_ALIGNMENT;
const TLS_DIRECTORY_OFFSET: u32 = 0x000;
const CALLBACKS_OFFSET: u32 = 0x040;
/// An all-zero `IMAGE_IMPORT_DESCRIPTOR`: the import table the loader needs to see before it assigns a TLS slot.
const IMPORTS_OFFSET: u32 = 0x060;
const RELOCS_OFFSET: u32 = 0x080;

/// `.data`: the TLS index slot. Read-only here makes the load fail with `ERROR_NOACCESS` (998), so it must be writable.
const DATA_RVA: u32 = 0x3000;
const DATA_RAW_OFFSET: u32 = RDATA_RAW_OFFSET + RDATA_LEN;
const DATA_LEN: u32 = FILE_ALIGNMENT;

/// `.tls`: the template.
const TLS_RVA: u32 = 0x4000;
const TLS_RAW_OFFSET: u32 = DATA_RAW_OFFSET + DATA_LEN;

/// RVA of the carrier's TLS index slot: what Windows writes the assigned index into, and what
/// [`crate::tls::install`] reads it back from.
pub(crate) const INDEX_SLOT_RVA: u32 = DATA_RVA;

/// The value in an index slot Windows has not assigned. A real index is 0 or greater, so 0 cannot mark "no slot"; the
/// sentinel can only survive in the slot if the load assigned nothing.
pub(crate) const INDEX_UNASSIGNED: u32 = u32::MAX;

const TLS_DIRECTORY_LEN: u32 = 40;
/// `IMAGE_IMPORT_DESCRIPTOR` is five `u32`s; one all-zero descriptor is the terminator, so the table imports nothing.
const IMPORTS_LEN: u32 = 20;
/// A block of four `DIR64` entries: the directory's four VAs, at offsets 0, 8, 16 and 24 of page [`RDATA_RVA`].
const RELOCS_LEN: u32 = 8 + 2 * 4;
/// `IMAGE_REL_BASED_DIR64`.
const KIND_DIR64: u16 = 10;
/// The directory's address fields: `StartOfRawData`, `EndOfRawData`, `AddressOfIndex`, `AddressOfCallBacks`.
const DIRECTORY_VAS: [u32; 4] = [0, 8, 16, 24];
/// Bit 20 of a TLS `Characteristics` field: where its four-bit alignment lives.
const ALIGNMENT_SHIFT: u32 = 20;

const SECTION_COUNT: u16 = 4;
const OPTIONAL_LEN: u16 = 0xF0;
const SECTION_HEADER_LEN: usize = 40;
const OPTIONAL_AT: usize = 0x58;
const FILE_HEADER_AT: usize = 0x44;
const SECTION_TABLE_AT: usize = OPTIONAL_AT + OPTIONAL_LEN as usize;
const DIRECTORY_TABLE_AT: usize = OPTIONAL_AT + 112;
/// The directories declared: 16, so the `BaseReloc` and `Tls` slots written below are both present.
const DIRECTORY_COUNT: u32 = 16;
const IMPORT: usize = 1;
const BASE_RELOC: usize = 5;
const TLS: usize = 9;

/// The carrier's own preferred base; Windows may move it, and the `DIR64` block moves the directory with it.
const IMAGE_BASE: u64 = 0x1_8000_0000;
/// The most alignment a TLS `Characteristics` field can name: `1 << (15 - 1)`.
const MAX_TLS_ALIGNMENT: u32 = 0x4000;

/// Writes a data-only PE32+ DLL carrying `template` as its TLS template, with `zero_fill` bytes of zero fill after it
/// and `alignment`-byte alignment for each thread's block.
///
/// The bytes parse back through `emax-pe` with the same template, zero fill and alignment (rounded up to the nearest
/// power of two, since the field can only name powers of two, and clamped to the largest it can name).
pub fn write_carrier(template: &[u8], zero_fill: u32, alignment: u32) -> Vec<u8> {
    // An empty template keeps a real (empty) section, and the directory names no template at all — start and end 0 —
    // which is how `emax-pe` reads an empty template.
    let template_raw = align_up(template.len().max(1), FILE_ALIGNMENT as usize);
    let size_of_image = TLS_RVA as usize + align_up(template_raw, SECTION_ALIGNMENT as usize);

    let mut file = vec![0u8; TLS_RAW_OFFSET as usize + template_raw];
    write_headers(&mut file, size_of_image, template_raw);
    write_entry_point(&mut file);
    write_imports(&mut file);
    write_directory(&mut file, template, zero_fill, alignment);
    write_relocations(&mut file);
    write_sections(&mut file, template_raw);
    let template_at = TLS_RAW_OFFSET as usize;
    file[template_at..template_at + template.len()].copy_from_slice(template);
    file
}

/// An empty import table: one all-zero `IMAGE_IMPORT_DESCRIPTOR`, which is also its terminator.
///
/// This table imports nothing and is still required. Windows assigns a module's TLS slot only while walking an import
/// table, so an image with no import directory (`RVA 0`) is loaded without a slot at all and its `AddressOfIndex` is
/// never written. Measured on Windows 11 x64 (`10.0.26300.9974`): the same image without this descriptor leaves the
/// index slot at its sentinel and the next loaded module takes the slot it would have had.
fn write_imports(file: &mut [u8]) {
    // The descriptor is five zero words, which the fresh buffer already holds.
    let at = in_section(RDATA_RVA + IMPORTS_OFFSET, RDATA_RVA, RDATA_RAW_OFFSET);
    debug_assert_eq!(
        file[at..at + IMPORTS_LEN as usize],
        [0u8; IMPORTS_LEN as usize]
    );
}

/// The entry point Windows calls once while loading the carrier: `mov eax, 1; ret`, the smallest successful `DllMain`.
///
/// Windows does call it, and an entry point that returns 0 fails the load with `ERROR_DLL_INIT_FAILED` (1114) —
/// reproduced on Windows 11 x64 (`10.0.26300.9974`). The entry point does **not**, however, gate the TLS slot: patching
/// `AddressOfEntryPoint` to 0 in this same image still gets a slot, its index written, and a block holding the template
/// on both the loading thread and a fresh one. It is kept because a DLL Windows can initialise is the ordinary shape,
/// and the hook is six bytes. `/NOENTRY`-linked DLLs do lose their index, but a linker-built DLL with `DllMain` patched
/// to entry 0 keeps it — so `/NOENTRY` breaks the index for some other reason, not isolated here.
fn write_entry_point(file: &mut [u8]) {
    // `mov eax, 1` returns TRUE, the only result that lets a DLL load; `ret` returns to the loader.
    let at = TEXT_RAW_OFFSET as usize;
    file[at..at + 2].copy_from_slice(&[0xB8, 0x01]);
    file[at + 2..at + 6].copy_from_slice(&[0x00, 0x00, 0x00, 0xC3]);
}

/// Where an RVA at or past `section` sits in the file: the sections are packed in order, each exactly its own raw
/// page, so `rva - section_rva + section_raw_offset`.
fn in_section(rva: u32, section_rva: u32, section_raw_offset: u32) -> usize {
    (section_raw_offset + (rva - section_rva)) as usize
}

/// The DOS, file and optional headers, plus the `BaseReloc` and `Tls` data directory entries.
fn write_headers(file: &mut [u8], size_of_image: usize, template_raw: usize) {
    put(file, 0, b"MZ");
    put_u32(file, 0x3C, 0x40);
    put(file, 0x40, b"PE\0\0");

    put_u16(file, FILE_HEADER_AT, 0x8664);
    put_u16(file, FILE_HEADER_AT + 2, SECTION_COUNT);
    put_u16(file, FILE_HEADER_AT + 16, OPTIONAL_LEN);
    put_u16(file, FILE_HEADER_AT + 18, FILE_CHARACTERISTICS);

    put_u16(file, OPTIONAL_AT, 0x020B);
    // `SizeOfCode` counts the executable sections only: `.text`. `SizeOfInitializedData` below counts the rest.
    // Windows does not validate either field, but a value that contradicts the section flags is the kind of thing a
    // later reader would have to re-derive.
    put_u32(file, OPTIONAL_AT + 4, TEXT_LEN);
    put_u32(
        file,
        OPTIONAL_AT + 8,
        RDATA_LEN + DATA_LEN + field(template_raw),
    );
    put_u32(file, OPTIONAL_AT + 16, TEXT_RVA);
    put_u64(file, OPTIONAL_AT + 24, IMAGE_BASE);
    put_u32(file, OPTIONAL_AT + 32, SECTION_ALIGNMENT);
    put_u32(file, OPTIONAL_AT + 36, FILE_ALIGNMENT);
    put_u16(file, OPTIONAL_AT + 40, 6);
    put_u16(file, OPTIONAL_AT + 48, 6);
    put_u32(file, OPTIONAL_AT + 56, field(size_of_image));
    put_u32(file, OPTIONAL_AT + 60, SIZE_OF_HEADERS);
    put_u16(file, OPTIONAL_AT + 68, SUBSYSTEM_WINDOWS_CUI);
    put_u16(file, OPTIONAL_AT + 70, DLLCHARACTERISTICS_DYNAMIC_BASE);
    put_u64(file, OPTIONAL_AT + 72, 0x10_0000);
    put_u64(file, OPTIONAL_AT + 80, 0x1000);
    put_u64(file, OPTIONAL_AT + 88, 0x10_0000);
    put_u64(file, OPTIONAL_AT + 96, 0x1000);
    put_u32(file, OPTIONAL_AT + 108, DIRECTORY_COUNT);

    let relocs = DIRECTORY_TABLE_AT + 8 * BASE_RELOC;
    put_u32(file, relocs, RDATA_RVA + RELOCS_OFFSET);
    put_u32(file, relocs + 4, RELOCS_LEN);
    let imports = DIRECTORY_TABLE_AT + 8 * IMPORT;
    put_u32(file, imports, RDATA_RVA + IMPORTS_OFFSET);
    put_u32(file, imports + 4, IMPORTS_LEN);
    let tls = DIRECTORY_TABLE_AT + 8 * TLS;
    put_u32(file, tls, RDATA_RVA + TLS_DIRECTORY_OFFSET);
    put_u32(file, tls + 4, TLS_DIRECTORY_LEN);
}

/// `IMAGE_TLS_DIRECTORY64`, the index slot and the null callback entry.
fn write_directory(file: &mut [u8], template: &[u8], zero_fill: u32, alignment: u32) {
    let at = in_section(
        RDATA_RVA + TLS_DIRECTORY_OFFSET,
        RDATA_RVA,
        RDATA_RAW_OFFSET,
    );
    let (start, end) = if template.is_empty() {
        (0, 0)
    } else {
        let start = IMAGE_BASE + u64::from(TLS_RVA);
        (start, start + template.len() as u64)
    };
    put_u64(file, at, start);
    put_u64(file, at + 8, end);
    put_u64(file, at + 16, IMAGE_BASE + u64::from(INDEX_SLOT_RVA));
    put_u64(
        file,
        at + 24,
        IMAGE_BASE + u64::from(RDATA_RVA + CALLBACKS_OFFSET),
    );
    put_u32(file, at + 32, zero_fill);
    put_u32(
        file,
        at + 36,
        encode_alignment(alignment) << ALIGNMENT_SHIFT,
    );
    put_u32(
        file,
        in_section(INDEX_SLOT_RVA, DATA_RVA, DATA_RAW_OFFSET),
        INDEX_UNASSIGNED,
    );
    // The callback array is one null pointer, which the fresh buffer already holds.
}

/// One relocation block of four `DIR64` entries for the TLS directory's address fields.
fn write_relocations(file: &mut [u8]) {
    let at = in_section(RDATA_RVA + RELOCS_OFFSET, RDATA_RVA, RDATA_RAW_OFFSET);
    put_u32(file, at, RDATA_RVA + TLS_DIRECTORY_OFFSET);
    put_u32(file, at + 4, RELOCS_LEN);
    for (index, offset) in DIRECTORY_VAS.iter().enumerate() {
        put_u16(
            file,
            at + 8 + 2 * index,
            (KIND_DIR64 << 12) | *offset as u16,
        );
    }
}

/// The four section headers.
fn write_sections(file: &mut [u8], template_raw: usize) {
    put_section(
        file,
        SECTION_TABLE_AT,
        ".text",
        TEXT_RVA,
        TEXT_LEN,
        TEXT_RAW_OFFSET,
        TEXT_LEN,
        SECTION_CODE,
    );
    put_section(
        file,
        SECTION_TABLE_AT + SECTION_HEADER_LEN,
        ".rdata",
        RDATA_RVA,
        RDATA_LEN,
        RDATA_RAW_OFFSET,
        RDATA_LEN,
        SECTION_READ_ONLY_DATA,
    );
    put_section(
        file,
        SECTION_TABLE_AT + 2 * SECTION_HEADER_LEN,
        ".data",
        DATA_RVA,
        DATA_LEN,
        DATA_RAW_OFFSET,
        DATA_LEN,
        SECTION_WRITABLE_DATA,
    );
    put_section(
        file,
        SECTION_TABLE_AT + 3 * SECTION_HEADER_LEN,
        ".tls",
        TLS_RVA,
        field(template_raw),
        TLS_RAW_OFFSET,
        field(template_raw),
        SECTION_READ_ONLY_DATA,
    );
}

#[allow(clippy::too_many_arguments)]
fn put_section(
    file: &mut [u8],
    at: usize,
    name: &str,
    rva: u32,
    virtual_size: u32,
    raw_offset: u32,
    raw_size: u32,
    characteristics: u32,
) {
    put(file, at, name.as_bytes());
    put_u32(file, at + 8, virtual_size);
    put_u32(file, at + 12, rva);
    put_u32(file, at + 16, raw_size);
    put_u32(file, at + 20, raw_offset);
    put_u32(file, at + 36, characteristics);
}

/// The TLS `Characteristics` encoding of an alignment: 0 for "unspecified", otherwise `n` for `1 << (n - 1)` bytes.
///
/// The field can only name a power of two up to [`MAX_TLS_ALIGNMENT`], so a larger or non-power-of-two request is
/// rounded *up* (never down, which would under-align a block) and clamped to the largest the field can name.
fn encode_alignment(alignment: u32) -> u32 {
    if alignment == 0 {
        return 0;
    }
    let rounded = alignment
        .checked_next_power_of_two()
        .map_or(MAX_TLS_ALIGNMENT, |power| power.min(MAX_TLS_ALIGNMENT));
    rounded.trailing_zeros() + 1
}

/// `value` rounded up to a multiple of `alignment`, which must be a power of two.
fn align_up(value: usize, alignment: usize) -> usize {
    let mask = alignment - 1;
    value
        .checked_add(mask)
        .map_or(usize::MAX & !mask, |sum| sum & !mask)
}

/// A `u32` header field. A template larger than the 32-bit RVA space cannot be described by one, so the field
/// saturates instead of wrapping; no caller passes one, because a template always comes from inside a mapped title.
fn field(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn put(file: &mut [u8], at: usize, value: &[u8]) {
    file[at..at + value.len()].copy_from_slice(value);
}

fn put_u16(file: &mut [u8], at: usize, value: u16) {
    put(file, at, &value.to_le_bytes());
}

fn put_u32(file: &mut [u8], at: usize, value: u32) {
    put(file, at, &value.to_le_bytes());
}

fn put_u64(file: &mut [u8], at: usize, value: u64) {
    put(file, at, &value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    use emax_pe::{PeImage, Relocation, Rva};

    const TEMPLATE: &[u8] = b"emax-tls-templ!!";

    #[test]
    fn the_carrier_parses_back_with_the_same_tls_layout() {
        let bytes = write_carrier(TEMPLATE, 32, 16);

        let image = PeImage::parse(&bytes).expect("the carrier is a PE32+ image");
        assert_ne!(
            image.headers().characteristics & 0x2000,
            0,
            "the carrier must load as a DLL"
        );
        assert_eq!(
            image.headers().entry_rva,
            Rva(TEXT_RVA),
            "the carrier names its `mov eax, 1; ret` page as the entry point, so Windows can initialise it"
        );
        // `SizeOfCode` counts the executable section only. `Headers` does not expose it, so this reads it from the
        // optional header directly: offset 4 of the PE32+ optional header, which starts at `OPTIONAL_AT`.
        let size_of_code = u32::from_le_bytes(
            bytes[OPTIONAL_AT + 4..OPTIONAL_AT + 8]
                .try_into()
                .expect("4 bytes"),
        );
        assert_eq!(
            size_of_code, TEXT_LEN,
            "`SizeOfCode` counts `.text` alone, not the data sections"
        );
        assert_eq!(
            image.data_directory(emax_pe::DirectoryIndex::Import),
            Some(emax_pe::DataDirectory {
                rva: Rva(RDATA_RVA + IMPORTS_OFFSET),
                size: IMPORTS_LEN,
            }),
            "an empty import table is what makes Windows assign the TLS slot"
        );
        assert!(
            image
                .imports()
                .expect("the empty import table parses")
                .is_empty(),
            "the carrier imports nothing"
        );
        let tls = image
            .tls()
            .expect("the carrier's TLS directory parses")
            .expect("the carrier has a TLS directory");
        assert_eq!(tls.template_raw_size, 16);
        assert_eq!(tls.zero_fill, 32);
        assert_eq!(tls.alignment, 16);
        assert!(
            tls.callbacks.is_empty(),
            "the callback array must be a single null so Windows calls nothing"
        );
        assert_eq!(
            tls.index_va.get(),
            image.headers().preferred_base.get() + u64::from(INDEX_SLOT_RVA),
            "the directory names the slot at the RVA `install` reads"
        );
        let template = image
            .rva_to_offset(tls.template_rva, tls.template_raw_size)
            .expect("the template is file-backed");
        assert_eq!(&bytes[template..template + 16], TEMPLATE);
        let slot = image
            .rva_to_offset(Rva(INDEX_SLOT_RVA), 4)
            .expect("the index slot is file-backed");
        assert_eq!(
            &bytes[slot..slot + 4],
            INDEX_UNASSIGNED.to_le_bytes(),
            "an unassigned slot holds the sentinel"
        );
        let section = image
            .sections()
            .iter()
            .find(|section| section.virtual_address == Rva(INDEX_SLOT_RVA))
            .expect("the index slot starts its own section");
        assert_ne!(
            section.characteristics & 0x8000_0000,
            0,
            "the index slot's section must be writable: Windows stores the assigned slot there"
        );
        // The directory's four address fields are VAs at the carrier's base, so the image must move them with it.
        assert_eq!(
            image.relocation_entries().expect("the relocations parse"),
            DIRECTORY_VAS.map(|offset| Relocation {
                rva: Rva(RDATA_RVA + TLS_DIRECTORY_OFFSET + offset),
                kind: KIND_DIR64 as u8,
            })
        );
    }

    #[test]
    fn the_carrier_encodes_any_alignment_a_title_can_ask_for() {
        for (alignment, expected) in [
            (0u32, 0u32),
            (1, 1),
            (2, 2),
            (8, 8),
            (16, 16),
            (64, 64),
            // Not a power of two: round up, never down.
            (3, 4),
            (24, 32),
            // Past the four-bit field's range: clamp to the largest encodable alignment.
            (0x8000, 0x4000),
            (u32::MAX, 0x4000),
        ] {
            let bytes = write_carrier(TEMPLATE, 0, alignment);
            let image = PeImage::parse(&bytes).expect("the carrier parses");
            let tls = image.tls().expect("parses").expect("present");

            assert_eq!(
                tls.alignment, expected,
                "alignment {alignment:#x} is carried as {expected:#x}"
            );
        }
    }

    #[test]
    fn a_carrier_without_a_template_still_describes_the_layout() {
        let bytes = write_carrier(&[], 8, 0);

        let image = PeImage::parse(&bytes).expect("the carrier parses");
        let tls = image.tls().expect("parses").expect("present");

        assert_eq!(tls.template_raw_size, 0);
        assert_eq!(tls.zero_fill, 8);
        assert_eq!(tls.alignment, 0);
    }
}
