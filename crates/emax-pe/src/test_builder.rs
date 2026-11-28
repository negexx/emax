//! In-memory PE32+ fixtures for parser tests. Nothing here touches the disk.

use crate::headers::DirectoryIndex;

/// File offset of the NT signature. The DOS header is 64 bytes and `e_lfanew` points right after it.
pub(crate) const NT_OFFSET: usize = 0x40;
/// Optional header length the builder writes by default: the 112-byte PE32+ fixed part plus 16 data directories.
pub(crate) const OPTIONAL_LEN: usize = 240;
/// File offset of the first section header in the default layout.
pub(crate) const SECTION_TABLE_OFFSET: usize = NT_OFFSET + 24 + OPTIONAL_LEN;
/// File offset of `SizeOfHeaders` in the default layout.
pub(crate) const SIZE_OF_HEADERS_AT: usize = NT_OFFSET + 24 + 60;
/// File offset of `SizeOfImage` in the default layout.
pub(crate) const SIZE_OF_IMAGE_AT: usize = NT_OFFSET + 24 + 56;
/// File offsets of the PE32+ optional header's stack and heap sizing fields in the default layout.
pub(crate) const STACK_RESERVE_AT: usize = NT_OFFSET + 24 + 72;
pub(crate) const STACK_COMMIT_AT: usize = NT_OFFSET + 24 + 80;
pub(crate) const HEAP_RESERVE_AT: usize = NT_OFFSET + 24 + 88;
pub(crate) const HEAP_COMMIT_AT: usize = NT_OFFSET + 24 + 96;

const FILE_ALIGNMENT: usize = 0x200;
const SECTION_ALIGNMENT: u32 = 0x1000;
const SECTION_HEADER_LEN: usize = 40;
const OPTIONAL_FIXED_LEN: usize = 112;
/// IMAGE_FILE_EXECUTABLE_IMAGE | IMAGE_FILE_LARGE_ADDRESS_AWARE.
const FILE_CHARACTERISTICS: u16 = 0x0022;
/// IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE | IMAGE_DLLCHARACTERISTICS_NX_COMPAT.
const DLL_CHARACTERISTICS: u16 = 0x0140;
/// IMAGE_SUBSYSTEM_WINDOWS_CUI.
const SUBSYSTEM_CONSOLE: u16 = 3;
/// IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ.
const SECTION_FLAGS: u32 = 0x4000_0040;

/// Overwrites `file` at `at` with `data`. Fixtures are built well inside their own bounds, so a bad offset is a test bug.
pub(crate) fn patch(file: &mut [u8], at: usize, data: &[u8]) {
    file[at..at + data.len()].copy_from_slice(data);
}

/// Writes `data` at `at`, zero-filling the vector first when the write runs past its end.
pub(crate) fn put_bytes(file: &mut Vec<u8>, at: usize, data: &[u8]) {
    let end = at + data.len();
    if file.len() < end {
        file.resize(end, 0);
    }
    file[at..end].copy_from_slice(data);
}

pub(crate) fn put_u16(file: &mut Vec<u8>, at: usize, value: u16) {
    put_bytes(file, at, &value.to_le_bytes());
}

pub(crate) fn put_u32(file: &mut Vec<u8>, at: usize, value: u32) {
    put_bytes(file, at, &value.to_le_bytes());
}

pub(crate) fn put_u64(file: &mut Vec<u8>, at: usize, value: u64) {
    put_bytes(file, at, &value.to_le_bytes());
}

/// Writes `text` at `at`, followed by a NUL terminator.
pub(crate) fn put_cstr(file: &mut Vec<u8>, at: usize, text: &str) {
    put_bytes(file, at, text.as_bytes());
    put_bytes(file, at + text.len(), &[0]);
}

/// A header field: `len` bytes at file offset `at`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FieldSpan {
    pub(crate) at: usize,
    pub(crate) len: usize,
}

/// Every fixed header field the parser reads in the default layout, plus all 16 data directory entries and the
/// fields of `section_count` section headers. Task 3 appends its own payload fields here.
pub(crate) fn header_field_spans(section_count: usize) -> Vec<FieldSpan> {
    let file_header = NT_OFFSET + 4;
    let optional = NT_OFFSET + 24;
    let mut spans = vec![
        span(0, 2),
        span(0x3C, 4),
        span(NT_OFFSET, 4),
        span(file_header, 2),
        span(file_header + 2, 2),
        span(file_header + 4, 4),
        span(file_header + 8, 4),
        span(file_header + 12, 4),
        span(file_header + 16, 2),
        span(file_header + 18, 2),
        span(optional, 2),
        span(optional + 16, 4),
        span(optional + 24, 8),
        span(optional + 32, 4),
        span(optional + 36, 4),
        span(optional + 56, 4),
        span(optional + 60, 4),
        span(optional + 68, 2),
        span(optional + 70, 2),
        span(optional + 72, 8),
        span(optional + 80, 8),
        span(optional + 88, 8),
        span(optional + 96, 8),
        span(optional + 108, 4),
    ];
    for index in 0..16 {
        let entry = optional + OPTIONAL_FIXED_LEN + 8 * index;
        spans.push(span(entry, 4));
        spans.push(span(entry + 4, 4));
    }
    for index in 0..section_count {
        let header = SECTION_TABLE_OFFSET + SECTION_HEADER_LEN * index;
        spans.extend([
            span(header, 8),
            span(header + 8, 4),
            span(header + 12, 4),
            span(header + 16, 4),
            span(header + 20, 4),
            span(header + 24, 4),
            span(header + 28, 4),
            span(header + 32, 2),
            span(header + 34, 2),
            span(header + 36, 4),
        ]);
    }
    spans
}

fn span(at: usize, len: usize) -> FieldSpan {
    FieldSpan { at, len }
}

#[derive(Debug, Clone)]
struct SectionSpec {
    name: String,
    rva: u32,
    raw: Vec<u8>,
    virtual_size: u32,
    characteristics: u32,
    raw_size: Option<u32>,
}

/// Assembles a PE32+ image: DOS header, NT headers, optional header with data directories, section table and raw data.
///
/// Section raw data starts on 0x200 boundaries. `SizeOfRawData` is the exact byte length given to `section`
/// unless `section_raw_size` declares another value.
#[derive(Debug, Clone)]
pub(crate) struct PeBuilder {
    machine: u16,
    optional_magic: u16,
    optional_len: usize,
    image_base: u64,
    entry_rva: u32,
    declared_directories: u32,
    directories: [(u32, u32); 16],
    sections: Vec<SectionSpec>,
}

impl PeBuilder {
    pub(crate) fn new() -> Self {
        Self {
            machine: 0x8664,
            optional_magic: 0x020B,
            optional_len: OPTIONAL_LEN,
            image_base: 0x1_4000_0000,
            entry_rva: 0x1000,
            declared_directories: 16,
            directories: [(0, 0); 16],
            sections: Vec::new(),
        }
    }

    pub(crate) fn machine(mut self, machine: u16) -> Self {
        self.machine = machine;
        self
    }

    pub(crate) fn optional_magic(mut self, magic: u16) -> Self {
        self.optional_magic = magic;
        self
    }

    /// Sets `SizeOfOptionalHeader`, and places the section table right after the optional header it describes.
    pub(crate) fn optional_len(mut self, len: usize) -> Self {
        self.optional_len = len;
        self
    }

    pub(crate) fn image_base(mut self, image_base: u64) -> Self {
        self.image_base = image_base;
        self
    }

    pub(crate) fn entry_rva(mut self, rva: u32) -> Self {
        self.entry_rva = rva;
        self
    }

    /// Sets `NumberOfRvaAndSizes`, which can differ from the 16 slots the builder always writes.
    pub(crate) fn declared_directories(mut self, count: u32) -> Self {
        self.declared_directories = count;
        self
    }

    /// Sets data directory `index` (any slot below 16, not only the named `DirectoryIndex` values).
    pub(crate) fn directory(mut self, index: usize, rva: u32, size: u32) -> Self {
        assert!(
            index < self.directories.len(),
            "directory index {index} is out of range"
        );
        self.directories[index] = (rva, size);
        self
    }

    /// Appends a section. `raw` is the file content; `virtual_size` may be larger, as for `.bss`-style tails.
    pub(crate) fn section(mut self, name: &str, rva: u32, raw: &[u8], virtual_size: u32) -> Self {
        assert!(name.len() <= 8, "section names are at most 8 bytes");
        self.sections.push(SectionSpec {
            name: name.to_owned(),
            rva,
            raw: raw.to_vec(),
            virtual_size,
            characteristics: SECTION_FLAGS,
            raw_size: None,
        });
        self
    }

    /// Sets the characteristics of the most recently added section.
    pub(crate) fn section_characteristics(mut self, flags: u32) -> Self {
        self.last_section().characteristics = flags;
        self
    }

    /// Declares `SizeOfRawData` for the most recently added section, independently of its raw bytes.
    pub(crate) fn section_raw_size(mut self, size: u32) -> Self {
        self.last_section().raw_size = Some(size);
        self
    }

    fn last_section(&mut self) -> &mut SectionSpec {
        let Some(section) = self.sections.last_mut() else {
            panic!("configure a section after adding it");
        };
        section
    }

    pub(crate) fn build(&self) -> Vec<u8> {
        let optional_len = self.optional_len;
        let table = NT_OFFSET + 24 + optional_len;
        let size_of_headers = align_up(
            table + SECTION_HEADER_LEN * self.sections.len(),
            FILE_ALIGNMENT,
        );
        let mut file = vec![0u8; size_of_headers];

        let mut raw_pointers = Vec::with_capacity(self.sections.len());
        for section in &self.sections {
            if section.raw.is_empty() {
                raw_pointers.push(0);
                continue;
            }
            file.resize(align_up(file.len(), FILE_ALIGNMENT), 0);
            raw_pointers.push(file.len());
            file.extend_from_slice(&section.raw);
        }

        let image_end = self
            .sections
            .iter()
            .fold(SECTION_ALIGNMENT, |end, section| {
                end.max(section.rva + section.virtual_size.max(section.raw.len() as u32))
            });
        let size_of_image = image_end.div_ceil(SECTION_ALIGNMENT) * SECTION_ALIGNMENT;

        put_bytes(&mut file, 0, b"MZ");
        put_u32(&mut file, 0x3C, NT_OFFSET as u32);
        put_bytes(&mut file, NT_OFFSET, b"PE\0\0");

        let file_header = NT_OFFSET + 4;
        put_u16(&mut file, file_header, self.machine);
        put_u16(&mut file, file_header + 2, self.sections.len() as u16);
        put_u16(&mut file, file_header + 16, optional_len as u16);
        put_u16(&mut file, file_header + 18, FILE_CHARACTERISTICS);

        let optional = NT_OFFSET + 24;
        put_u16(&mut file, optional, self.optional_magic);
        put_u32(&mut file, optional + 16, self.entry_rva);
        put_u64(&mut file, optional + 24, self.image_base);
        put_u32(&mut file, optional + 32, SECTION_ALIGNMENT);
        put_u32(&mut file, optional + 36, FILE_ALIGNMENT as u32);
        put_u32(&mut file, optional + 56, size_of_image);
        put_u32(&mut file, optional + 60, size_of_headers as u32);
        put_u16(&mut file, optional + 68, SUBSYSTEM_CONSOLE);
        put_u16(&mut file, optional + 70, DLL_CHARACTERISTICS);
        put_u32(&mut file, optional + 108, self.declared_directories);
        // A trimmed optional header has no room for the later slots, which would overwrite the section table.
        let slots = optional_len.saturating_sub(OPTIONAL_FIXED_LEN) / 8;
        for (index, (rva, size)) in self.directories.iter().enumerate().take(slots) {
            let at = optional + OPTIONAL_FIXED_LEN + 8 * index;
            put_u32(&mut file, at, *rva);
            put_u32(&mut file, at + 4, *size);
        }

        for (index, (section, raw_pointer)) in self.sections.iter().zip(raw_pointers).enumerate() {
            let at = table + SECTION_HEADER_LEN * index;
            // An 8-byte name fills the field, so its NUL lands on VirtualSize's first byte, which is written next.
            put_cstr(&mut file, at, &section.name);
            put_u32(&mut file, at + 8, section.virtual_size);
            put_u32(&mut file, at + 12, section.rva);
            let raw_size = section.raw_size.unwrap_or(section.raw.len() as u32);
            put_u32(&mut file, at + 16, raw_size);
            put_u32(&mut file, at + 20, raw_pointer as u32);
            put_u32(&mut file, at + 36, section.characteristics);
        }
        file
    }
}

fn align_up(value: usize, align: usize) -> usize {
    value.div_ceil(align) * align
}

/// RVA of the data section that `image_with_data` and `full_directory_fixture` place their payload in.
pub(crate) const DATA_RVA: u32 = 0x2000;
/// Image base the builder writes by default.
pub(crate) const IMAGE_BASE: u64 = 0x1_4000_0000;

/// A two-section image: `.text` at 0x1000, then `.rdata` at `DATA_RVA` holding `data`. Each directory is
/// `(index, offset inside data, size)`.
pub(crate) fn image_with_data(data: &[u8], directories: &[(DirectoryIndex, u32, u32)]) -> Vec<u8> {
    let mut builder = PeBuilder::new()
        .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
        .section(".rdata", DATA_RVA, data, data.len() as u32);
    for &(index, offset, size) in directories {
        builder = builder.directory(index as usize, DATA_RVA + offset, size);
    }
    builder.build()
}

/// RVA of byte `offset` inside the data section.
pub(crate) fn data_rva(offset: usize) -> u32 {
    DATA_RVA + offset as u32
}

/// Absolute VA of byte `offset` inside the data section.
pub(crate) fn data_va(offset: usize) -> u64 {
    IMAGE_BASE + u64::from(data_rva(offset))
}

// Layout of the data section in `full_directory_fixture`. Every offset is section-relative.
pub(crate) const IMPORT_DIR: usize = 0x000;
pub(crate) const KERNELX_ILT: usize = 0x040;
pub(crate) const KERNELX_IAT: usize = 0x060;
pub(crate) const SYNTH_ILT: usize = 0x080;
pub(crate) const SYNTH_IAT: usize = 0x0A0;
pub(crate) const HINT_ALLOC: usize = 0x0C0;
pub(crate) const HINT_THREAD: usize = 0x0E0;
pub(crate) const NAME_KERNELX: usize = 0x100;
pub(crate) const NAME_SYNTH: usize = 0x120;
pub(crate) const DELAY_DIR: usize = 0x140;
pub(crate) const DELAY_NAME: usize = 0x1A0;
pub(crate) const DELAY_HMOD: usize = 0x1C0;
pub(crate) const DELAY_IAT: usize = 0x1D0;
pub(crate) const DELAY_INT: usize = 0x1E0;
pub(crate) const DELAY_HINT: usize = 0x200;
pub(crate) const EXPORT_DIR: usize = 0x220;
pub(crate) const EXPORT_FUNCS: usize = 0x260;
pub(crate) const EXPORT_NAMES: usize = 0x270;
pub(crate) const EXPORT_ORDS: usize = 0x280;
pub(crate) const EXPORT_DLL: usize = 0x290;
pub(crate) const EXPORT_ALPHA: usize = 0x2A0;
pub(crate) const EXPORT_BETA: usize = 0x2A8;
pub(crate) const TLS_DIR: usize = 0x2C0;
pub(crate) const TLS_TEMPLATE: usize = 0x300;
pub(crate) const TLS_INDEX: usize = 0x320;
pub(crate) const TLS_CALLBACKS: usize = 0x330;
pub(crate) const RELOC_DIR: usize = 0x360;
pub(crate) const RELOC_LEN: u32 = 28;
pub(crate) const EXCEPTION_DIR: usize = 0x380;
pub(crate) const EXCEPTION_LEN: u32 = 24;
const FULL_DATA_LEN: usize = 0x3A0;
const ORDINAL_FLAG: u64 = 1 << 63;

/// An image with every directory populated: two import modules (two named entries, then ordinals 1 and 7), one delay
/// import with one entry, two named exports, a TLS directory with a 16-byte template and two callbacks, two
/// relocation blocks (three DIR64 entries) and two runtime functions.
pub(crate) fn full_directory_fixture() -> Vec<u8> {
    let mut data = vec![0u8; FULL_DATA_LEN];
    let rva = data_rva;

    for (slot, (ilt, name, iat)) in [
        (KERNELX_ILT, NAME_KERNELX, KERNELX_IAT),
        (SYNTH_ILT, NAME_SYNTH, SYNTH_IAT),
    ]
    .into_iter()
    .enumerate()
    {
        let at = IMPORT_DIR + 20 * slot;
        put_u32(&mut data, at, rva(ilt));
        put_u32(&mut data, at + 12, rva(name));
        put_u32(&mut data, at + 16, rva(iat));
    }
    put_cstr(&mut data, NAME_KERNELX, "kernelx.dll");
    put_cstr(&mut data, NAME_SYNTH, "emax_synthetic_ordinals.dll");
    for table in [KERNELX_ILT, KERNELX_IAT] {
        put_u64(&mut data, table, u64::from(rva(HINT_ALLOC)));
        put_u64(&mut data, table + 8, u64::from(rva(HINT_THREAD)));
    }
    for table in [SYNTH_ILT, SYNTH_IAT] {
        put_u64(&mut data, table, ORDINAL_FLAG | 1);
        put_u64(&mut data, table + 8, ORDINAL_FLAG | 7);
    }
    put_u16(&mut data, HINT_ALLOC, 1);
    put_cstr(&mut data, HINT_ALLOC + 2, "VirtualAlloc");
    put_u16(&mut data, HINT_THREAD, 2);
    put_cstr(&mut data, HINT_THREAD + 2, "CreateThread");

    put_u32(&mut data, DELAY_DIR, 1);
    put_u32(&mut data, DELAY_DIR + 4, rva(DELAY_NAME));
    put_u32(&mut data, DELAY_DIR + 8, rva(DELAY_HMOD));
    put_u32(&mut data, DELAY_DIR + 12, rva(DELAY_IAT));
    put_u32(&mut data, DELAY_DIR + 16, rva(DELAY_INT));
    put_cstr(&mut data, DELAY_NAME, "xaudio2_9.dll");
    put_u64(&mut data, DELAY_INT, u64::from(rva(DELAY_HINT)));
    put_u64(&mut data, DELAY_IAT, u64::from(rva(DELAY_HINT)));
    put_u16(&mut data, DELAY_HINT, 3);
    put_cstr(&mut data, DELAY_HINT + 2, "XAudio2Create");

    put_u32(&mut data, EXPORT_DIR + 12, rva(EXPORT_DLL));
    put_u32(&mut data, EXPORT_DIR + 16, 1);
    put_u32(&mut data, EXPORT_DIR + 20, 2);
    put_u32(&mut data, EXPORT_DIR + 24, 2);
    put_u32(&mut data, EXPORT_DIR + 28, rva(EXPORT_FUNCS));
    put_u32(&mut data, EXPORT_DIR + 32, rva(EXPORT_NAMES));
    put_u32(&mut data, EXPORT_DIR + 36, rva(EXPORT_ORDS));
    put_u32(&mut data, EXPORT_FUNCS, 0x1000);
    put_u32(&mut data, EXPORT_FUNCS + 4, 0x1008);
    put_u32(&mut data, EXPORT_NAMES, rva(EXPORT_ALPHA));
    put_u32(&mut data, EXPORT_NAMES + 4, rva(EXPORT_BETA));
    put_u16(&mut data, EXPORT_ORDS, 0);
    put_u16(&mut data, EXPORT_ORDS + 2, 1);
    put_cstr(&mut data, EXPORT_DLL, "exp.dll");
    put_cstr(&mut data, EXPORT_ALPHA, "Alpha");
    put_cstr(&mut data, EXPORT_BETA, "Beta");

    put_u64(&mut data, TLS_DIR, data_va(TLS_TEMPLATE));
    put_u64(&mut data, TLS_DIR + 8, data_va(TLS_TEMPLATE + 16));
    put_u64(&mut data, TLS_DIR + 16, data_va(TLS_INDEX));
    put_u64(&mut data, TLS_DIR + 24, data_va(TLS_CALLBACKS));
    put_u32(&mut data, TLS_DIR + 32, 8);
    put_bytes(&mut data, TLS_TEMPLATE, &[0xAB; 16]);
    put_u64(&mut data, TLS_CALLBACKS, IMAGE_BASE + 0x1000);
    put_u64(&mut data, TLS_CALLBACKS + 8, IMAGE_BASE + 0x1008);

    // Block 1: page 0x1000, three DIR64 entries and one padding entry. Block 2: page 0x2000, one DIR64 and padding.
    put_u32(&mut data, RELOC_DIR, 0x1000);
    put_u32(&mut data, RELOC_DIR + 4, 16);
    for (index, entry) in [0xA010u16, 0xA018, 0xA020, 0].into_iter().enumerate() {
        put_u16(&mut data, RELOC_DIR + 8 + 2 * index, entry);
    }
    put_u32(&mut data, RELOC_DIR + 16, 0x2000);
    put_u32(&mut data, RELOC_DIR + 20, 12);
    put_u16(&mut data, RELOC_DIR + 24, 0xA008);
    put_u16(&mut data, RELOC_DIR + 26, 0);

    let functions = [(0x1000u32, 0x1010u32, 0x2200u32), (0x1010, 0x1020, 0x2210)];
    for (index, (begin, end, unwind)) in functions.into_iter().enumerate() {
        put_u32(&mut data, EXCEPTION_DIR + 12 * index, begin);
        put_u32(&mut data, EXCEPTION_DIR + 12 * index + 4, end);
        put_u32(&mut data, EXCEPTION_DIR + 12 * index + 8, unwind);
    }

    image_with_data(
        &data,
        &[
            (DirectoryIndex::Export, EXPORT_DIR as u32, 0x90),
            (DirectoryIndex::Import, IMPORT_DIR as u32, 60),
            (
                DirectoryIndex::Exception,
                EXCEPTION_DIR as u32,
                EXCEPTION_LEN,
            ),
            (DirectoryIndex::BaseReloc, RELOC_DIR as u32, RELOC_LEN),
            (DirectoryIndex::Tls, TLS_DIR as u32, 40),
            (DirectoryIndex::DelayImport, DELAY_DIR as u32, 64),
        ],
    )
}

/// Every field of the directory structures in `full_directory_fixture`, as offsets inside the data section. Add the
/// data section's raw file offset to get file offsets.
pub(crate) fn directory_field_spans() -> Vec<FieldSpan> {
    let mut spans = Vec::new();
    let mut add = |base: usize, offsets: &[usize], len: usize| {
        spans.extend(offsets.iter().map(|&offset| span(base + offset, len)));
    };
    for slot in 0..2 {
        add(IMPORT_DIR + 20 * slot, &[0, 4, 8, 12, 16], 4);
    }
    for table in [
        KERNELX_ILT,
        KERNELX_IAT,
        SYNTH_ILT,
        SYNTH_IAT,
        DELAY_INT,
        DELAY_IAT,
    ] {
        add(table, &[0, 8], 8);
    }
    for hint in [HINT_ALLOC, HINT_THREAD, DELAY_HINT] {
        add(hint, &[0], 2);
    }
    add(DELAY_DIR, &[0, 4, 8, 12, 16, 20, 24, 28], 4);
    add(EXPORT_DIR, &[0, 4, 12, 16, 20, 24, 28, 32, 36], 4);
    add(EXPORT_DIR, &[8, 10], 2);
    add(EXPORT_FUNCS, &[0, 4], 4);
    add(EXPORT_NAMES, &[0, 4], 4);
    add(EXPORT_ORDS, &[0, 2], 2);
    add(TLS_DIR, &[0, 8, 16, 24], 8);
    add(TLS_DIR, &[32, 36], 4);
    add(TLS_CALLBACKS, &[0, 8, 16], 8);
    add(RELOC_DIR, &[0, 4, 16, 20], 4);
    add(RELOC_DIR, &[8, 10, 12, 14, 24, 26], 2);
    for function in 0..2 {
        add(EXCEPTION_DIR + 12 * function, &[0, 4, 8], 4);
    }
    spans
}
