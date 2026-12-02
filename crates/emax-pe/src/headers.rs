//! DOS, NT, file and PE32+ optional headers, and the data directory table.
//! Offsets follow the Microsoft PE format specification.

use emax_core::TitleVa;

use crate::error::PeError;
use crate::read::{offset_add, slice_at, u16_at, u32_at, u64_at};

/// An address relative to the image base (the PE "RVA").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rva(pub u32);

/// Header fields as stored in the file. Parsing does not validate the sizing and alignment fields against each other;
/// `PeImage::layout` does, so a loader must not trust them before that check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Headers {
    pub machine: u16,
    pub characteristics: u16,
    /// The image's preferred base, `ImageBase`.
    pub preferred_base: TitleVa,
    pub entry_rva: Rva,
    pub subsystem: u16,
    pub dll_characteristics: u16,
    pub size_of_image: u32,
    pub size_of_headers: u32,
    pub section_alignment: u32,
    pub file_alignment: u32,
    pub size_of_stack_reserve: u64,
    pub size_of_stack_commit: u64,
    pub size_of_heap_reserve: u64,
    pub size_of_heap_commit: u64,
    pub timestamp: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataDirectory {
    pub rva: Rva,
    pub size: u32,
}

/// Index into the optional header's data directory table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryIndex {
    Export = 0,
    Import = 1,
    Resource = 2,
    Exception = 3,
    /// The entry's address is a file offset, not an RVA.
    Security = 4,
    BaseReloc = 5,
    Debug = 6,
    Tls = 9,
    LoadConfig = 10,
    Iat = 12,
    DelayImport = 13,
}

pub(crate) const MAX_SECTIONS: usize = 96;
pub(crate) const MAX_DIRECTORIES: u32 = 16;

pub(crate) struct ParsedHeaders {
    pub headers: Headers,
    pub directories: Vec<DataDirectory>,
    /// File offset of the PE32+ optional header, for errors that name one of its fields.
    pub optional_at: usize,
    pub section_table: usize,
    pub section_count: usize,
}

const DOS_MAGIC: u16 = 0x5A4D;
const DOS_HEADER_LEN: usize = 0x40;
/// Offset of `e_lfanew`, the file offset of the NT headers.
const E_LFANEW: usize = 0x3C;
const NT_SIGNATURE: u32 = 0x0000_4550;
/// Offset of the file header from the NT signature.
const FILE_HEADER_AT: usize = 4;
const FILE_HEADER_LEN: usize = 20;
/// Offset of `SizeOfOptionalHeader` from the start of the file header.
const SIZE_OF_OPTIONAL_HEADER_AT: usize = 16;
/// Offset of the optional header from the NT signature: the signature plus the file header.
const OPTIONAL_HEADER_AT: usize = 24;
const MACHINE_AMD64: u16 = 0x8664;
const PE32_PLUS_MAGIC: u16 = 0x020B;
/// Size of the PE32+ optional header before its data directory table.
const OPTIONAL_FIXED_LEN: usize = 112;
const DIRECTORY_LEN: usize = 8;

pub(crate) fn parse(bytes: &[u8]) -> Result<ParsedHeaders, PeError> {
    let dos = slice_at(bytes, 0, DOS_HEADER_LEN, "DOS header")?;
    if u16_at(dos, 0, "DOS magic")? != DOS_MAGIC {
        return Err(PeError::BadDosMagic);
    }
    let nt = u32_at(dos, E_LFANEW, "e_lfanew")? as usize;
    if u32_at(bytes, nt, "NT signature")? != NT_SIGNATURE {
        return Err(PeError::BadNtSignature);
    }

    let file_header_at = offset_add(nt, FILE_HEADER_AT, "file header")?;
    let file_header = slice_at(bytes, file_header_at, FILE_HEADER_LEN, "file header")?;
    let machine = u16_at(file_header, 0, "machine")?;
    if machine != MACHINE_AMD64 {
        return Err(PeError::UnsupportedMachine(machine));
    }
    let section_count = u16_at(file_header, 2, "section count")?;
    if usize::from(section_count) > MAX_SECTIONS {
        return Err(PeError::TooManySections(section_count));
    }
    let timestamp = u32_at(file_header, 4, "timestamp")?;
    let optional_size_at = offset_add(
        file_header_at,
        SIZE_OF_OPTIONAL_HEADER_AT,
        "optional header size",
    )?;
    let optional_len = usize::from(u16_at(
        file_header,
        SIZE_OF_OPTIONAL_HEADER_AT,
        "optional header size",
    )?);
    let characteristics = u16_at(file_header, 18, "characteristics")?;

    let optional_at = offset_add(nt, OPTIONAL_HEADER_AT, "optional header")?;
    let magic = u16_at(bytes, optional_at, "optional header magic")?;
    if magic != PE32_PLUS_MAGIC {
        return Err(PeError::NotPe32Plus(magic));
    }
    if optional_len < OPTIONAL_FIXED_LEN {
        return Err(PeError::Malformed {
            what: "optional header size",
            offset: optional_size_at,
        });
    }
    let optional = slice_at(bytes, optional_at, optional_len, "optional header")?;

    let preferred_base = TitleVa::new(u64_at(optional, 24, "image base")?);
    let entry_rva = Rva(u32_at(optional, 16, "entry point")?);
    let section_alignment = u32_at(optional, 32, "section alignment")?;
    let file_alignment = u32_at(optional, 36, "file alignment")?;
    let size_of_image = u32_at(optional, 56, "size of image")?;
    let size_of_headers = u32_at(optional, 60, "size of headers")?;
    let subsystem = u16_at(optional, 68, "subsystem")?;
    let dll_characteristics = u16_at(optional, 70, "DLL characteristics")?;
    let size_of_stack_reserve = u64_at(optional, 72, "stack reserve")?;
    let size_of_stack_commit = u64_at(optional, 80, "stack commit")?;
    let size_of_heap_reserve = u64_at(optional, 88, "heap reserve")?;
    let size_of_heap_commit = u64_at(optional, 96, "heap commit")?;

    // A trimmed optional header keeps only the directories it has room for. The rest are absent, not an error.
    let room = optional_len.saturating_sub(OPTIONAL_FIXED_LEN) / DIRECTORY_LEN;
    let declared = u32_at(optional, 108, "number of data directories")?;
    let count = declared.min(MAX_DIRECTORIES) as usize;
    let directories = optional
        .get(OPTIONAL_FIXED_LEN..)
        .unwrap_or_default()
        .as_chunks::<DIRECTORY_LEN>()
        .0
        .iter()
        .take(count.min(room))
        .map(|entry| {
            Ok(DataDirectory {
                rva: Rva(u32_at(entry, 0, "data directory RVA")?),
                size: u32_at(entry, 4, "data directory size")?,
            })
        })
        .collect::<Result<Vec<_>, PeError>>()?;

    let section_table = offset_add(optional_at, optional_len, "section table")?;

    Ok(ParsedHeaders {
        headers: Headers {
            machine,
            characteristics,
            preferred_base,
            entry_rva,
            subsystem,
            dll_characteristics,
            size_of_image,
            size_of_headers,
            section_alignment,
            file_alignment,
            size_of_stack_reserve,
            size_of_stack_commit,
            size_of_heap_reserve,
            size_of_heap_commit,
            timestamp,
        },
        directories,
        optional_at,
        section_table,
        section_count: usize::from(section_count),
    })
}
