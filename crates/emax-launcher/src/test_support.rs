use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A fresh directory under the OS temp dir, removed when dropped.
pub struct ScratchDir(PathBuf);

impl ScratchDir {
    pub fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "emax-launcher-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().expect("fixture has a parent"))
            .expect("create fixture dir");
        fs::write(&path, bytes).expect("write fixture");
        path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A minimal PE32+ image: one `.text` section at RVA 0x1000 and an export data
/// directory set to `export_rva`/`export_size`, so the export accessor can fail
/// while the headers and sections still parse.
pub fn pe32plus_with_export_dir(export_rva: u32, export_size: u32) -> Vec<u8> {
    const OPT: usize = 0x58;
    const SECTION: usize = OPT + 240;
    let mut bytes = vec![0u8; 0x400];
    put(&mut bytes, 0, b"MZ");
    put(&mut bytes, 0x3c, &0x40u32.to_le_bytes());
    put(&mut bytes, 0x40, b"PE\0\0");
    put(&mut bytes, 0x44, &0x8664u16.to_le_bytes());
    put(&mut bytes, 0x46, &1u16.to_le_bytes());
    put(&mut bytes, 0x54, &240u16.to_le_bytes());
    put(&mut bytes, 0x56, &0x0022u16.to_le_bytes());
    put(&mut bytes, OPT, &0x020bu16.to_le_bytes());
    put(&mut bytes, OPT + 16, &0x1000u32.to_le_bytes());
    put(&mut bytes, OPT + 20, &0x1000u32.to_le_bytes());
    put(&mut bytes, OPT + 24, &0x1_4000_0000u64.to_le_bytes());
    put(&mut bytes, OPT + 32, &0x1000u32.to_le_bytes());
    put(&mut bytes, OPT + 36, &0x200u32.to_le_bytes());
    put(&mut bytes, OPT + 56, &0x2000u32.to_le_bytes());
    put(&mut bytes, OPT + 60, &0x200u32.to_le_bytes());
    put(&mut bytes, OPT + 68, &3u16.to_le_bytes());
    put(&mut bytes, OPT + 108, &16u32.to_le_bytes());
    put(&mut bytes, OPT + 112, &export_rva.to_le_bytes());
    put(&mut bytes, OPT + 116, &export_size.to_le_bytes());
    put(&mut bytes, SECTION, b".text\0\0\0");
    put(&mut bytes, SECTION + 8, &0x200u32.to_le_bytes());
    put(&mut bytes, SECTION + 12, &0x1000u32.to_le_bytes());
    put(&mut bytes, SECTION + 16, &0x200u32.to_le_bytes());
    put(&mut bytes, SECTION + 20, &0x200u32.to_le_bytes());
    put(&mut bytes, SECTION + 36, &0x6000_0020u32.to_le_bytes());
    bytes
}

fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
    bytes[offset..offset + value.len()].copy_from_slice(value);
}

/// The preferred base every fixture here is linked for.
pub const IMAGE_BASE: u64 = 0x1_4000_0000;
/// `IMAGE_FILE_EXECUTABLE_IMAGE | IMAGE_FILE_LARGE_ADDRESS_AWARE`.
pub const FILE_CHARACTERISTICS: u16 = 0x0022;
/// `IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE | IMAGE_DLLCHARACTERISTICS_NX_COMPAT`.
pub const DLL_CHARACTERISTICS: u16 = 0x0140;
/// `IMAGE_SUBSYSTEM_WINDOWS_CUI`.
pub const SUBSYSTEM_CONSOLE: u16 = 3;
/// `IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ`.
pub const TEXT_CHARACTERISTICS: u32 = 0x6000_0020;
/// `IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ`.
pub const DATA_CHARACTERISTICS: u32 = 0x4000_0040;
/// File offset of `SizeOfImage` in the builder's default layout.
pub const SIZE_OF_IMAGE_AT: usize = NT_OFFSET + OPTIONAL_FROM_NT + 56;

const NT_OFFSET: usize = 0x40;
/// Offset of the optional header from the NT signature.
const OPTIONAL_FROM_NT: usize = 24;
const OPTIONAL_LEN: usize = 240;
const SECTION_HEADER_LEN: usize = 40;
const FILE_ALIGNMENT: usize = 0x200;
const SECTION_ALIGNMENT: u32 = 0x1000;

struct SectionSpec {
    name: &'static str,
    rva: u32,
    raw: Vec<u8>,
    virtual_size: u32,
    characteristics: u32,
}

/// A PE32+ image with named sections and data directories, for the inspect fixtures.
pub struct PeBuilder {
    nt_offset: usize,
    entry_rva: u32,
    stack: [u64; 4],
    directories: [(u32, u32); 16],
    sections: Vec<SectionSpec>,
}

impl PeBuilder {
    pub fn new() -> Self {
        Self {
            nt_offset: NT_OFFSET,
            entry_rva: 0x1000,
            stack: [0x10_0000, 0x1000, 0x10_0000, 0x1000],
            directories: [(0, 0); 16],
            sections: Vec::new(),
        }
    }

    /// Moves the NT headers to `offset`, so a fixture can put them past a reader's fixed prefix.
    pub fn nt_offset(mut self, offset: usize) -> Self {
        self.nt_offset = offset;
        self
    }

    pub fn entry_rva(mut self, rva: u32) -> Self {
        self.entry_rva = rva;
        self
    }

    /// `SizeOfStackReserve`, `SizeOfStackCommit`, `SizeOfHeapReserve` and `SizeOfHeapCommit`.
    pub fn stack_and_heap(mut self, stack: [u64; 4]) -> Self {
        self.stack = stack;
        self
    }

    pub fn directory(mut self, index: usize, rva: u32, size: u32) -> Self {
        self.directories[index] = (rva, size);
        self
    }

    pub fn section(
        mut self,
        name: &'static str,
        rva: u32,
        raw: &[u8],
        virtual_size: u32,
        characteristics: u32,
    ) -> Self {
        assert!(name.len() <= 8, "section names are at most 8 bytes");
        self.sections.push(SectionSpec {
            name,
            rva,
            raw: raw.to_vec(),
            virtual_size,
            characteristics,
        });
        self
    }

    pub fn build(&self) -> Vec<u8> {
        let optional_at = self.nt_offset + OPTIONAL_FROM_NT;
        let table = optional_at + OPTIONAL_LEN;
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

        put(&mut file, 0, b"MZ");
        put(&mut file, 0x3C, &(self.nt_offset as u32).to_le_bytes());
        put(&mut file, self.nt_offset, b"PE\0\0");

        let file_header = self.nt_offset + 4;
        put(&mut file, file_header, &0x8664u16.to_le_bytes());
        put(
            &mut file,
            file_header + 2,
            &(self.sections.len() as u16).to_le_bytes(),
        );
        put(
            &mut file,
            file_header + 16,
            &(OPTIONAL_LEN as u16).to_le_bytes(),
        );
        put(
            &mut file,
            file_header + 18,
            &FILE_CHARACTERISTICS.to_le_bytes(),
        );

        put(&mut file, optional_at, &0x020bu16.to_le_bytes());
        put(&mut file, optional_at + 16, &self.entry_rva.to_le_bytes());
        put(&mut file, optional_at + 24, &IMAGE_BASE.to_le_bytes());
        put(
            &mut file,
            optional_at + 32,
            &SECTION_ALIGNMENT.to_le_bytes(),
        );
        put(
            &mut file,
            optional_at + 36,
            &(FILE_ALIGNMENT as u32).to_le_bytes(),
        );
        put(&mut file, optional_at + 56, &size_of_image.to_le_bytes());
        put(
            &mut file,
            optional_at + 60,
            &(size_of_headers as u32).to_le_bytes(),
        );
        put(
            &mut file,
            optional_at + 68,
            &SUBSYSTEM_CONSOLE.to_le_bytes(),
        );
        put(
            &mut file,
            optional_at + 70,
            &DLL_CHARACTERISTICS.to_le_bytes(),
        );
        for (index, value) in self.stack.iter().enumerate() {
            put(
                &mut file,
                optional_at + 72 + 8 * index,
                &value.to_le_bytes(),
            );
        }
        put(&mut file, optional_at + 108, &16u32.to_le_bytes());
        for (index, (rva, size)) in self.directories.iter().enumerate() {
            let at = optional_at + 112 + 8 * index;
            put(&mut file, at, &rva.to_le_bytes());
            put(&mut file, at + 4, &size.to_le_bytes());
        }

        for (index, (section, raw_pointer)) in self.sections.iter().zip(raw_pointers).enumerate() {
            let at = table + SECTION_HEADER_LEN * index;
            let mut name = [0u8; 8];
            name[..section.name.len()].copy_from_slice(section.name.as_bytes());
            put(&mut file, at, &name);
            put(&mut file, at + 8, &section.virtual_size.to_le_bytes());
            put(&mut file, at + 12, &section.rva.to_le_bytes());
            put(
                &mut file,
                at + 16,
                &(section.raw.len() as u32).to_le_bytes(),
            );
            put(&mut file, at + 20, &(raw_pointer as u32).to_le_bytes());
            put(&mut file, at + 36, &section.characteristics.to_le_bytes());
        }
        file
    }
}

impl Default for PeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

fn align_up(value: usize, align: usize) -> usize {
    value.div_ceil(align) * align
}

fn put_u16(bytes: &mut [u8], at: usize, value: u16) {
    put(bytes, at, &value.to_le_bytes());
}

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    put(bytes, at, &value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
    put(bytes, at, &value.to_le_bytes());
}

fn put_cstr(bytes: &mut [u8], at: usize, text: &str) {
    put(bytes, at, text.as_bytes());
    put(bytes, at + text.len(), &[0]);
}

/// Overwrites `bytes[at..]` with `value`, so a fixture can be made malformed after the builder accepted it.
pub fn patch_u32(bytes: &mut [u8], at: usize, value: u32) {
    put_u32(bytes, at, value);
}

// Layout of the `.rdata` payload in the A5 fixtures. Every offset is section-relative.
pub const IMPORT_DIR: usize = 0x000;
pub const IMPORT_ILT: usize = 0x028;
pub const IMPORT_IAT: usize = 0x040;
pub const DELAY_DIR: usize = 0x058;
pub const DELAY_INT: usize = 0x098;
pub const DELAY_IAT: usize = 0x0A8;
pub const HINT_ALLOC: usize = 0x0B8;
pub const HINT_THREAD: usize = 0x0C8;
pub const DELAY_HINT: usize = 0x0E0;
pub const NAME_KERNELX: usize = 0x0F8;
pub const NAME_DELAY: usize = 0x110;
pub const TLS_DIR: usize = 0x128;
pub const TLS_TEMPLATE: usize = 0x150;
pub const TLS_INDEX: usize = 0x160;
pub const TLS_CALLBACKS: usize = 0x168;
pub const LOAD_CONFIG: usize = 0x180;
pub const SECURITY_COOKIE: usize = 0x218;
pub const EXCEPTION_DIR: usize = 0x220;
pub const UNWIND_INFO: usize = 0x230;
pub const RELOC_SLOT: usize = 0x238;
pub const RELOC_DIR: usize = 0x240;
/// Length of the `.rdata` payload; `SizeOfImage` is 0x3000 over a `.rdata` at 0x2000.
pub const DATA_LEN: usize = 0x250;
/// `SizeOfImage` the A5 fixtures report.
pub const IMAGE_SIZE: u32 = 0x3000;
/// `SizeOfHeaders` the fixtures report: the table plus two 40-byte section headers, page-aligned past it.
pub const HEADERS_SIZE: u32 = 0x200;
/// The runtime function's range, and the entry point inside it.
pub const FUNCTION_BEGIN: u32 = 0x1000;
pub const FUNCTION_END: u32 = 0x1010;
pub const ENTRY_RVA: u32 = 0x1004;
/// Stack and heap sizing the fixtures declare.
pub const STACK_HEAP: [u64; 4] = [0x20_0000, 0x10_000, 0x40_0000, 0x20_000];

/// The data-section RVA of byte `offset`.
pub fn data_rva(offset: usize) -> u32 {
    0x2000 + offset as u32
}

/// The data-section VA of byte `offset`.
pub fn data_va(offset: usize) -> u64 {
    IMAGE_BASE + u64::from(data_rva(offset))
}

/// An image with every A5 prerequisite: two import tables (normal and delay), a TLS directory with a template,
/// index and two callbacks, an ordinary metadata-only load config with a backed cookie, one runtime function whose
/// range holds the entry point, one relocation, and declared stack and heap sizing.
pub fn a5_prerequisite_image() -> Vec<u8> {
    a5_image(0x70, 0, &[0x1000, 0x1008], 12)
}

/// The same image with a guard-instrumented load config and no cookie.
pub fn guarded_a5_image() -> Vec<u8> {
    a5_image(0x94, 0x100, &[0x1000, 0x1008], 12)
}

/// The A5 prerequisite image with the approved inactive-guard profile: `GuardFlags == 0` and coherent CFG, XFG and
/// CastGuard metadata whose preferred-base VAs point into `.gdata`.
pub fn inactive_guard_image() -> Vec<u8> {
    a5_image_with_guard(
        0x140,
        0,
        &[0x1000, 0x1008],
        12,
        Some(GuardProfile {
            config_len: 0x140,
            out_of_image_check: false,
            short_cf_table: false,
            zero_table: false,
        }),
    )
}

/// The verified zero-table profile: the same backed CFG check/dispatch, XFG and CastGuard metadata with the CF table
/// field absent and the count zero.
pub fn zero_table_guard_image() -> Vec<u8> {
    a5_image_with_guard(
        0x140,
        0,
        &[0x1000, 0x1008],
        12,
        Some(GuardProfile {
            config_len: 0x140,
            out_of_image_check: false,
            short_cf_table: false,
            zero_table: true,
        }),
    )
}

/// The zero-table profile with an unbacked CFG check pointer, which the shared classification still refuses.
pub fn zero_table_unbacked_check_image() -> Vec<u8> {
    a5_image_with_guard(
        0x140,
        0,
        &[0x1000, 0x1008],
        12,
        Some(GuardProfile {
            config_len: 0x140,
            out_of_image_check: true,
            short_cf_table: false,
            zero_table: true,
        }),
    )
}

/// The same image with the CFG check pointer outside every section, which the shared classification refuses.
pub fn out_of_image_guard_check_image() -> Vec<u8> {
    a5_image_with_guard(
        0x140,
        0,
        &[0x1000, 0x1008],
        12,
        Some(GuardProfile {
            config_len: 0x140,
            out_of_image_check: true,
            short_cf_table: false,
            zero_table: false,
        }),
    )
}

/// The same image whose declared load-config size stops below `GuardFlags` while a CFG field is present: the flags
/// field is what makes the guard metadata interpretable, so the shared classification refuses the shape.
pub fn guard_fields_without_flags_image() -> Vec<u8> {
    a5_image_with_guard(
        0x90,
        0,
        &[0x1000, 0x1008],
        12,
        Some(GuardProfile {
            config_len: 0x90,
            out_of_image_check: false,
            short_cf_table: false,
            zero_table: false,
        }),
    )
}

/// The same image whose CF table starts one byte later than the accepted profile's, leaving 0x6F bytes in `.gdata`
/// while the declared 28 four-byte entries need 0x70: one byte short of the entries' extent is refused.
pub fn short_cfg_table_image() -> Vec<u8> {
    a5_image_with_guard(
        0x140,
        0,
        &[0x1000, 0x1008],
        12,
        Some(GuardProfile {
            config_len: 0x140,
            out_of_image_check: false,
            short_cf_table: true,
            zero_table: false,
        }),
    )
}

/// The inactive-guard fields the fixture writes: coherent, backed metadata, optionally with an unbacked check pointer.
struct GuardProfile {
    /// The declared load-config size; fields past it are absent.
    config_len: u32,
    out_of_image_check: bool,
    /// Shift the CF table one byte into the section and declare 28 four-byte entries, one byte past its end.
    short_cf_table: bool,
    /// Leave the CF table field and count zero: the verified zero-table profile.
    zero_table: bool,
}

/// The same image with one callback outside `SizeOfImage`: `emax-pe` accepts it, a boot refuses it.
pub fn outside_callback_image() -> Vec<u8> {
    a5_image(0x70, 0, &[0x1000, 0x9000], 12)
}

/// The same image with an exception directory whose size is not a whole number of runtime functions.
pub fn malformed_exception_image() -> Vec<u8> {
    a5_image(0x70, 0, &[0x1000, 0x1008], 25)
}

/// The prerequisite image with an unaligned `SizeOfImage`, which every shared layout check refuses.
pub fn bad_layout_image() -> Vec<u8> {
    let mut bytes = a5_prerequisite_image();
    patch_u32(&mut bytes, SIZE_OF_IMAGE_AT, IMAGE_SIZE + 0x800);
    bytes
}

/// An image whose relocation directory holds one entry more than the shared cap allows. Every entry is `ABSOLUTE`
/// padding, which still counts against the limit.
pub fn over_cap_relocation_image() -> Vec<u8> {
    let entries = emax_pe::MAX_RELOCATION_ENTRIES + 1;
    let len = 8 + 2 * entries;
    let mut data = vec![0u8; len];
    put_u32(&mut data, 0, 0x2000);
    put_u32(&mut data, 4, len as u32);
    PeBuilder::new()
        .section(
            ".text",
            FUNCTION_BEGIN,
            &[0xC3; 0x200],
            FUNCTION_END - FUNCTION_BEGIN,
            TEXT_CHARACTERISTICS,
        )
        .section(".rdata", 0x2000, &data, len as u32, DATA_CHARACTERISTICS)
        .directory(
            emax_pe::DirectoryIndex::BaseReloc as usize,
            0x2000,
            len as u32,
        )
        .build()
}

/// An otherwise minimal valid image whose NT headers and section table start exactly at the loader's fixed prefix cap,
/// so a complete parse and layout succeed while the prefix a boot reads first cannot hold the headers.
pub fn prefix_overflow_image() -> Vec<u8> {
    const TEXT_RVA: u32 = 0x11_000;
    PeBuilder::new()
        .nt_offset(emax_pe::MAX_PREFIX_BYTES)
        .entry_rva(TEXT_RVA)
        .section(
            ".text",
            TEXT_RVA,
            &[0xC3; 0x200],
            0x200,
            TEXT_CHARACTERISTICS,
        )
        .build()
}

fn a5_image(config_size: u32, guard_flags: u32, callbacks: &[u32], exception_size: u32) -> Vec<u8> {
    a5_image_with_guard(config_size, guard_flags, callbacks, exception_size, None)
}

fn a5_image_with_guard(
    config_size: u32,
    guard_flags: u32,
    callbacks: &[u32],
    exception_size: u32,
    guard: Option<GuardProfile>,
) -> Vec<u8> {
    let mut data = vec![0u8; DATA_LEN];

    // Normal imports: one descriptor whose lookup table carries the names and whose IAT carries the same thunks, then
    // the descriptor terminators.
    put_u32(&mut data, IMPORT_DIR, data_rva(IMPORT_ILT));
    put_u32(&mut data, IMPORT_DIR + 12, data_rva(NAME_KERNELX));
    put_u32(&mut data, IMPORT_DIR + 16, data_rva(IMPORT_IAT));
    put_cstr(&mut data, NAME_KERNELX, "kernelx.dll");
    for table in [IMPORT_ILT, IMPORT_IAT] {
        put_u64(&mut data, table, u64::from(data_rva(HINT_ALLOC)));
        put_u64(&mut data, table + 8, u64::from(data_rva(HINT_THREAD)));
    }
    put_u16(&mut data, HINT_ALLOC, 1);
    put_cstr(&mut data, HINT_ALLOC + 2, "VirtualAlloc");
    put_u16(&mut data, HINT_THREAD, 2);
    put_cstr(&mut data, HINT_THREAD + 2, "CreateThread");

    // Delay imports with their own IAT, so the report carries both kinds of address table.
    put_u32(&mut data, DELAY_DIR, 1);
    put_u32(&mut data, DELAY_DIR + 4, data_rva(NAME_DELAY));
    put_u32(&mut data, DELAY_DIR + 12, data_rva(DELAY_IAT));
    put_u32(&mut data, DELAY_DIR + 16, data_rva(DELAY_INT));
    put_cstr(&mut data, NAME_DELAY, "xaudio2_9.dll");
    for table in [DELAY_INT, DELAY_IAT] {
        put_u64(&mut data, table, u64::from(data_rva(DELAY_HINT)));
    }
    put_u16(&mut data, DELAY_HINT, 3);
    put_cstr(&mut data, DELAY_HINT + 2, "XAudio2Create");

    // TLS: a 16-byte template, an 8-byte zero fill, a dword index slot and the callbacks the loader would call.
    put_u64(&mut data, TLS_DIR, data_va(TLS_TEMPLATE));
    put_u64(&mut data, TLS_DIR + 8, data_va(TLS_TEMPLATE + 16));
    put_u64(&mut data, TLS_DIR + 16, data_va(TLS_INDEX));
    put_u64(&mut data, TLS_DIR + 24, data_va(TLS_CALLBACKS));
    put_u32(&mut data, TLS_DIR + 32, 8);
    put_u32(&mut data, TLS_DIR + 36, 4 << 20);
    data[TLS_TEMPLATE..TLS_TEMPLATE + 16].fill(0xAB);
    for (index, rva) in callbacks.iter().enumerate() {
        put_u64(
            &mut data,
            TLS_CALLBACKS + 8 * index,
            IMAGE_BASE + u64::from(*rva),
        );
    }

    // Load config: `Size` plus, when the declared size reaches them, the security cookie and guard flags. The
    // inactive-guard profiles put their table in `.gdata` instead, so it cannot overwrite this payload.
    if guard.is_none() {
        put_u32(&mut data, LOAD_CONFIG, config_size);
        if config_size >= 0x70 {
            put_u64(&mut data, LOAD_CONFIG + 0x58, data_va(SECURITY_COOKIE));
        }
        if config_size >= 0x94 {
            put_u32(&mut data, LOAD_CONFIG + 0x90, guard_flags);
        }
    }

    // One runtime function whose range holds the entry point; its unwind info is a version 1 header with no codes.
    put_u32(&mut data, EXCEPTION_DIR, FUNCTION_BEGIN);
    put_u32(&mut data, EXCEPTION_DIR + 4, FUNCTION_END);
    put_u32(&mut data, EXCEPTION_DIR + 8, data_rva(UNWIND_INFO));
    data[UNWIND_INFO] = 0x01;

    // One DIR64 relocation at a slot the image really holds.
    put_u64(
        &mut data,
        RELOC_SLOT,
        IMAGE_BASE + u64::from(FUNCTION_BEGIN),
    );
    put_u32(&mut data, RELOC_DIR, 0x2000);
    put_u32(&mut data, RELOC_DIR + 4, 10);
    put_u16(
        &mut data,
        RELOC_DIR + 8,
        0xA000 | (RELOC_SLOT as u16 & 0x0FFF),
    );

    let mut builder = PeBuilder::new()
        .entry_rva(ENTRY_RVA)
        .stack_and_heap(STACK_HEAP)
        .section(
            ".text",
            FUNCTION_BEGIN,
            &[0xC3; 0x200],
            FUNCTION_END - FUNCTION_BEGIN,
            TEXT_CHARACTERISTICS,
        );
    if let Some(profile) = &guard {
        builder = builder.section(
            ".gdata",
            GUARD_SECTION_RVA,
            &guard_section(profile),
            GUARD_SECTION_LEN,
            DATA_CHARACTERISTICS,
        );
    }
    builder = builder
        .section(
            ".rdata",
            0x2000,
            &data,
            DATA_LEN as u32,
            DATA_CHARACTERISTICS,
        )
        .directory(
            emax_pe::DirectoryIndex::Import as usize,
            data_rva(IMPORT_DIR),
            40,
        )
        .directory(
            emax_pe::DirectoryIndex::Exception as usize,
            data_rva(EXCEPTION_DIR),
            exception_size,
        )
        .directory(
            emax_pe::DirectoryIndex::BaseReloc as usize,
            data_rva(RELOC_DIR),
            10,
        )
        .directory(emax_pe::DirectoryIndex::Tls as usize, data_rva(TLS_DIR), 40)
        .directory(
            emax_pe::DirectoryIndex::DelayImport as usize,
            data_rva(DELAY_DIR),
            64,
        );
    builder = match guard.as_ref() {
        Some(profile) => builder.directory(
            emax_pe::DirectoryIndex::LoadConfig as usize,
            GUARD_SECTION_RVA,
            profile.config_len,
        ),
        None => builder.directory(
            emax_pe::DirectoryIndex::LoadConfig as usize,
            data_rva(LOAD_CONFIG),
            config_size,
        ),
    };
    builder.build()
}

const GUARD_SECTION_RVA: u32 = 0x3000;
const GUARD_SECTION_LEN: u32 = 0x200;

/// The `.gdata` payload: the load config at offset 0 and its guard pointer slots at 0x180, all backed.
fn guard_section(profile: &GuardProfile) -> Vec<u8> {
    const CHECK: usize = 0x180;
    const DISPATCH: usize = 0x188;
    const TABLE: usize = 0x190;
    const CAST_GUARD: usize = 0x198;
    let slot = |offset: usize| IMAGE_BASE + u64::from(GUARD_SECTION_RVA) + offset as u64;
    let mut gdata = vec![0u8; GUARD_SECTION_LEN as usize];
    put_u32(&mut gdata, 0, profile.config_len);
    put_u64(&mut gdata, 0x58, data_va(SECURITY_COOKIE));
    put_u64(
        &mut gdata,
        0x70,
        if profile.out_of_image_check {
            IMAGE_BASE + 0x9000
        } else {
            slot(CHECK)
        },
    );
    put_u64(&mut gdata, 0x78, slot(DISPATCH));
    if !profile.zero_table {
        let table = if profile.short_cf_table {
            TABLE + 1
        } else {
            TABLE
        };
        put_u64(&mut gdata, 0x80, slot(table));
        put_u64(
            &mut gdata,
            0x88,
            if profile.short_cf_table { 28 } else { 4 },
        );
    }
    if profile.config_len >= 0x94 {
        put_u32(&mut gdata, 0x90, 0);
    }
    put_u64(&mut gdata, 0x118, slot(CHECK));
    put_u64(&mut gdata, 0x120, slot(DISPATCH));
    put_u64(&mut gdata, 0x128, slot(TABLE));
    put_u64(&mut gdata, 0x130, slot(CAST_GUARD));
    gdata
}
