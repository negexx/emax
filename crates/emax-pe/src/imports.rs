//! Import and delay-load import tables: descriptors, import lookup tables and hint/name entries.
//!
//! Deliberately stricter than the Windows loader, so a hostile table is an error rather than a quirk:
//! - a thunk with reserved bits set (ordinal bits 16..=62, name-RVA bits 31..=62) is `Malformed`;
//! - a descriptor list, thunk list or name that runs to the end of its section without a terminator is an error;
//! - a name RVA inside the headers, or a name longer than 4,096 bytes, is `Malformed`;
//! - caps: 4,096 modules and 65,536 entries per module, 262,144 entries and 16 MiB of name bytes per call;
//! - a delay descriptor without the RVA attribute (the old VA form) is `Malformed`;
//! - tables are read only from file-backed bytes within a section's `VirtualSize`.

use crate::error::PeError;
use crate::headers::{DirectoryIndex, Rva};
use crate::image::PeImage;
use crate::read::{NameBudget, u16_at, u32_at, u64_at};

/// One imported DLL and the functions taken from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportModule {
    pub dll: String,
    /// RVA of the module's import address table (`FirstThunk`, or the delay descriptor's IAT): entry `i` of `entries`
    /// is the 8-byte slot at `iat_rva + 8 * i`.
    pub iat_rva: Rva,
    pub entries: Vec<ImportEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportEntry {
    ByName { hint: u16, name: String },
    ByOrdinal(u16),
}

const MAX_MODULES: usize = 4096;
const MAX_ENTRIES: usize = 65_536;
/// Entries across all modules of one call. Descriptors may alias one thunk table, so the per-module cap alone would
/// allow `MAX_MODULES * MAX_ENTRIES` entries from a small file.
const MAX_TOTAL_ENTRIES: usize = 262_144;
const IMPORT_DESCRIPTOR_LEN: usize = 20;
const DELAY_DESCRIPTOR_LEN: usize = 32;
const THUNK_LEN: usize = 8;
const ORDINAL_FLAG: u64 = 1 << 63;
/// Bits 0..=30 of a by-name thunk hold the hint/name RVA; the spec requires the rest to be zero.
const NAME_RVA_MASK: u64 = 0x7FFF_FFFF;
/// `dlattrRva`: the delay descriptor's address fields are RVAs. Without it they are VAs, which no PE32+ image uses.
const DELAY_ATTR_RVA: u32 = 1;

/// Per-call running totals that bound what aliased descriptors can make the parser allocate.
struct Totals {
    entries: usize,
    names: NameBudget,
}

impl Totals {
    fn new() -> Self {
        Self {
            entries: 0,
            names: NameBudget::new(),
        }
    }
}

impl PeImage<'_> {
    /// Lists the import table.
    ///
    /// The list ends at the first descriptor whose `Name` or `FirstThunk` is zero, as in the Windows loader. Each
    /// module's entries come from its import lookup table (`OriginalFirstThunk`) when that is non-zero, otherwise from
    /// `FirstThunk`; when both exist and disagree, the lookup table wins, because binding overwrites the address
    /// table. A descriptor list or thunk list that is not terminated inside its section is an error.
    pub fn imports(&self) -> Result<Vec<ImportModule>, PeError> {
        let Some(directory) = self.data_directory(DirectoryIndex::Import) else {
            return Ok(Vec::new());
        };
        let (base, table) = self.table_at(directory.rva)?;
        let mut totals = Totals::new();
        let mut modules = Vec::new();
        for descriptor in table.as_chunks::<IMPORT_DESCRIPTOR_LEN>().0 {
            let lookup = u32_at(descriptor, 0, "import lookup table RVA")?;
            let name = u32_at(descriptor, 12, "import DLL name RVA")?;
            let address = u32_at(descriptor, 16, "import address table RVA")?;
            if name == 0 || address == 0 {
                return Ok(modules);
            }
            if modules.len() == MAX_MODULES {
                return Err(PeError::TooManyEntries {
                    what: "import modules",
                    limit: MAX_MODULES,
                });
            }
            let thunks = if lookup != 0 { lookup } else { address };
            modules.push(ImportModule {
                dll: self.name_at(Rva(name), "import DLL name", &mut totals.names)?,
                iat_rva: Rva(address),
                entries: read_thunks(self, Rva(thunks), &mut totals)?,
            });
        }
        Err(PeError::Truncated {
            what: "import descriptors",
            offset: base + table.len(),
        })
    }

    /// Lists the delay-load import table. Only the RVA-based descriptor form is accepted; the list ends at an
    /// all-zero descriptor. Entries come from the delay import name table, and the same totals as `imports` apply.
    pub fn delay_imports(&self) -> Result<Vec<ImportModule>, PeError> {
        let Some(directory) = self.data_directory(DirectoryIndex::DelayImport) else {
            return Ok(Vec::new());
        };
        let (base, table) = self.table_at(directory.rva)?;
        let mut totals = Totals::new();
        let mut modules = Vec::new();
        for (index, descriptor) in table
            .as_chunks::<DELAY_DESCRIPTOR_LEN>()
            .0
            .iter()
            .enumerate()
        {
            let attributes = u32_at(descriptor, 0, "delay import attributes")?;
            let name = u32_at(descriptor, 4, "delay import DLL name RVA")?;
            let iat = u32_at(descriptor, 12, "delay import address table RVA")?;
            let names_table = u32_at(descriptor, 16, "delay import name table RVA")?;
            let is_terminator = descriptor.iter().all(|&byte| byte == 0);
            if is_terminator {
                return Ok(modules);
            }
            if modules.len() == MAX_MODULES {
                return Err(PeError::TooManyEntries {
                    what: "delay import modules",
                    limit: MAX_MODULES,
                });
            }
            let at = base + index * DELAY_DESCRIPTOR_LEN;
            if attributes & DELAY_ATTR_RVA == 0 {
                return Err(PeError::Malformed {
                    what: "delay import attributes",
                    offset: at,
                });
            }
            if name == 0 || names_table == 0 {
                return Err(PeError::Malformed {
                    what: "delay import descriptor",
                    offset: at,
                });
            }
            modules.push(ImportModule {
                dll: self.name_at(Rva(name), "delay import DLL name", &mut totals.names)?,
                iat_rva: Rva(iat),
                entries: read_thunks(self, Rva(names_table), &mut totals)?,
            });
        }
        Err(PeError::Truncated {
            what: "delay import descriptors",
            offset: base + table.len(),
        })
    }
}

/// Reads a zero-terminated list of 64-bit import thunks.
fn read_thunks(
    image: &PeImage<'_>,
    rva: Rva,
    totals: &mut Totals,
) -> Result<Vec<ImportEntry>, PeError> {
    let (base, table) = image.table_at(rva)?;
    let mut entries = Vec::new();
    for (index, chunk) in table.as_chunks::<THUNK_LEN>().0.iter().enumerate() {
        let at = base + index * THUNK_LEN;
        let thunk = u64_at(chunk, 0, "import thunk")?;
        if thunk == 0 {
            return Ok(entries);
        }
        if entries.len() == MAX_ENTRIES {
            return Err(PeError::TooManyEntries {
                what: "import entries",
                limit: MAX_ENTRIES,
            });
        }
        if totals.entries == MAX_TOTAL_ENTRIES {
            return Err(PeError::TooManyEntries {
                what: "import entries (total)",
                limit: MAX_TOTAL_ENTRIES,
            });
        }
        totals.entries += 1;
        entries.push(decode_thunk(image, thunk, at, &mut totals.names)?);
    }
    Err(PeError::Truncated {
        what: "import thunks",
        offset: base + table.len(),
    })
}

fn decode_thunk(
    image: &PeImage<'_>,
    thunk: u64,
    at: usize,
    names: &mut NameBudget,
) -> Result<ImportEntry, PeError> {
    if thunk & ORDINAL_FLAG != 0 {
        return match u16::try_from(thunk & !ORDINAL_FLAG) {
            Ok(ordinal) => Ok(ImportEntry::ByOrdinal(ordinal)),
            Err(_) => Err(PeError::Malformed {
                what: "import ordinal",
                offset: at,
            }),
        };
    }
    if thunk & !NAME_RVA_MASK != 0 {
        return Err(PeError::Malformed {
            what: "import name RVA",
            offset: at,
        });
    }
    let hint_rva = Rva(thunk as u32);
    let hint = u16_at(
        image.bytes_at_rva(hint_rva, 2, "import hint")?,
        0,
        "import hint",
    )?;
    let name_rva = hint_rva
        .0
        .checked_add(2)
        .ok_or(PeError::RvaOutOfBounds { rva: hint_rva.0 })?;
    let name = image.name_at(Rva(name_rva), "import name", names)?;
    Ok(ImportEntry::ByName { hint, name })
}

#[cfg(test)]
mod tests {
    use super::{ImportEntry, ImportModule};
    use crate::test_builder::{
        DATA_RVA, DELAY_DIR, DELAY_IAT, DELAY_INT, KERNELX_IAT, PeBuilder, SYNTH_IAT, data_rva,
        full_directory_fixture, image_with_data, patch, put_bytes, put_cstr, put_u16, put_u32,
        put_u64,
    };
    use crate::{DirectoryIndex, PeError, PeImage, Rva};

    const ORDINAL_FLAG: u64 = 1 << 63;

    fn by_name(hint: u16, name: &str) -> ImportEntry {
        ImportEntry::ByName {
            hint,
            name: name.to_owned(),
        }
    }

    /// One descriptor at 0, a terminator at 20, a name at 0x30 and a thunk table at 0x40.
    fn one_module(data: &mut Vec<u8>) {
        put_u32(data, 0, data_rva(0x40));
        put_u32(data, 12, data_rva(0x30));
        put_u32(data, 16, data_rva(0x40));
        put_cstr(data, 0x30, "a.dll");
    }

    #[test]
    fn imports_by_name_and_ordinal() {
        let bytes = full_directory_fixture();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.imports().expect("imports parse"),
            [
                ImportModule {
                    dll: "kernelx.dll".to_owned(),
                    iat_rva: Rva(data_rva(KERNELX_IAT)),
                    entries: vec![by_name(1, "VirtualAlloc"), by_name(2, "CreateThread")],
                },
                ImportModule {
                    dll: "emax_synthetic_ordinals.dll".to_owned(),
                    iat_rva: Rva(data_rva(SYNTH_IAT)),
                    entries: vec![ImportEntry::ByOrdinal(1), ImportEntry::ByOrdinal(7)],
                },
            ]
        );
    }

    #[test]
    fn import_modules_report_their_iat_rva() {
        // The address table starts at RVA 0x2000 and is empty (its first slot is the terminator); the descriptor's
        // FirstThunk must come back verbatim, because binding writes entry `i` at `iat_rva + 8 * i`.
        let mut data = vec![0u8; 0x48];
        put_cstr(&mut data, 0x10, "a.dll");
        put_u32(&mut data, 0x20 + 12, data_rva(0x10));
        put_u32(&mut data, 0x20 + 16, DATA_RVA);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0x20, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let modules = image.imports().expect("imports parse");

        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].iat_rva, Rva(0x2000));
    }

    #[test]
    fn import_lookup_table_falls_back_to_the_address_table() {
        let mut data = Vec::new();
        one_module(&mut data);
        put_u32(&mut data, 0, 0);
        put_u64(&mut data, 0x40, ORDINAL_FLAG | 9);
        put_u64(&mut data, 0x48, 0);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.imports().expect("imports parse"),
            [ImportModule {
                dll: "a.dll".to_owned(),
                iat_rva: Rva(data_rva(0x40)),
                entries: vec![ImportEntry::ByOrdinal(9)],
            }]
        );
    }

    #[test]
    fn import_thunk_without_terminator_is_err() {
        let mut data = Vec::new();
        one_module(&mut data);
        for index in 0..4 {
            put_u64(&mut data, 0x40 + 8 * index, ORDINAL_FLAG | 1);
        }
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.imports(),
            Err(PeError::Truncated {
                what: "import thunks",
                ..
            })
        ));
    }

    #[test]
    fn import_descriptor_past_eof_is_err() {
        // Two descriptors at the very end of the section, with no terminator after them.
        let mut data = Vec::new();
        put_cstr(&mut data, 0, "a.dll");
        put_u64(&mut data, 0x10, ORDINAL_FLAG | 1);
        put_u64(&mut data, 0x18, 0);
        for slot in 0..2 {
            put_u32(&mut data, 0x40 + 20 * slot + 12, data_rva(0));
            put_u32(&mut data, 0x40 + 20 * slot + 16, data_rva(0x10));
        }
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0x40, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");
        assert!(matches!(
            image.imports(),
            Err(PeError::Truncated {
                what: "import descriptors",
                ..
            })
        ));

        let unmapped = image_with_data(&data, &[(DirectoryIndex::Import, 0x10_000, 40)]);
        let image = PeImage::parse(&unmapped).expect("fixture parses");
        assert!(matches!(
            image.imports(),
            Err(PeError::RvaOutOfBounds { .. })
        ));
    }

    #[test]
    fn import_name_without_nul_is_malformed() {
        let mut data = Vec::new();
        one_module(&mut data);
        put_u64(&mut data, 0x40, data_rva(0x60).into());
        put_u64(&mut data, 0x48, 0);
        put_u16(&mut data, 0x60, 5);
        put_bytes(&mut data, 0x62, b"ABC");
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.imports(),
            Err(PeError::Malformed {
                what: "import name",
                ..
            })
        ));
    }

    #[test]
    fn import_name_longer_than_cap_is_malformed() {
        let mut data = Vec::new();
        one_module(&mut data);
        put_u64(&mut data, 0x40, data_rva(0x60).into());
        put_u16(&mut data, 0x60, 0);
        put_bytes(&mut data, 0x62, &[b'a'; 5000]);
        put_bytes(&mut data, 0x62 + 5000, &[0]);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.imports(),
            Err(PeError::Malformed {
                what: "import name",
                ..
            })
        ));
    }

    #[test]
    fn import_thunk_with_reserved_bits_is_malformed() {
        for thunk in [
            ORDINAL_FLAG | 0x1_0000,
            0x1_0000_0000,
            0x4000_0000_0000_0000,
        ] {
            let mut data = Vec::new();
            one_module(&mut data);
            put_u64(&mut data, 0x40, thunk);
            put_u64(&mut data, 0x48, 0);
            let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
            let image = PeImage::parse(&bytes).expect("fixture parses");

            assert!(
                matches!(image.imports(), Err(PeError::Malformed { .. })),
                "thunk {thunk:#x}"
            );
        }
    }

    /// Two descriptors: a valid one at 0 and one at 20 whose fields are `second`. A third, zeroed one ends the list.
    fn two_descriptors(second: [u32; 5]) -> Vec<u8> {
        let mut data = Vec::new();
        one_module(&mut data);
        put_u64(&mut data, 0x40, ORDINAL_FLAG | 3);
        put_u64(&mut data, 0x48, 0);
        for (index, value) in second.into_iter().enumerate() {
            put_u32(&mut data, 20 + 4 * index, value);
        }
        put_bytes(&mut data, 60, &[0; 20]);
        data
    }

    #[test]
    fn descriptor_with_zero_name_terminates_the_list() {
        // Name is 0 but the thunk fields are not: the loader stops here, so the first module is the whole list.
        let data = two_descriptors([data_rva(0x40), 0, 0, 0, data_rva(0x40)]);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 60)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let modules = image.imports().expect("imports parse");
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].dll, "a.dll");
    }

    #[test]
    fn descriptor_with_zero_first_thunk_terminates_the_list() {
        let data = two_descriptors([data_rva(0x40), 0, 0, data_rva(0x30), 0]);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 60)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let modules = image.imports().expect("imports parse");
        assert_eq!(modules.len(), 1);
    }

    #[test]
    fn import_list_ending_past_virtual_size_is_truncated() {
        // The thunk list's zero terminator exists in the file, but lies past the section's VirtualSize, so a loader
        // that maps only VirtualSize bytes never sees it.
        let mut raw = Vec::new();
        one_module(&mut raw);
        for index in 0..4 {
            put_u64(&mut raw, 0x40 + 8 * index, ORDINAL_FLAG | 1);
        }
        put_u64(&mut raw, 0x60, 0);
        put_bytes(&mut raw, 0x68, &[0; 0x98]);
        let bytes = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
            .section(".idata", DATA_RVA, &raw, 0x60)
            .directory(DirectoryIndex::Import as usize, DATA_RVA, 40)
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.imports(),
            Err(PeError::Truncated {
                what: "import thunks",
                ..
            })
        ));
    }

    #[test]
    fn thunk_table_in_another_section_than_the_descriptors() {
        let mut descriptors = Vec::new();
        put_u32(&mut descriptors, 0, 0x3000);
        put_u32(&mut descriptors, 12, 0x3100);
        put_u32(&mut descriptors, 16, 0x3000);
        put_bytes(&mut descriptors, 20, &[0; 20]);
        let mut idata = Vec::new();
        put_u64(&mut idata, 0, 0x3200);
        put_u64(&mut idata, 8, ORDINAL_FLAG | 4);
        put_cstr(&mut idata, 0x100, "far.dll");
        put_u16(&mut idata, 0x200, 7);
        put_cstr(&mut idata, 0x202, "Far");
        let bytes = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
            .section(".rdata", DATA_RVA, &descriptors, 40)
            .section(".idata", 0x3000, &idata, 0x300)
            .directory(DirectoryIndex::Import as usize, DATA_RVA, 40)
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.imports().expect("imports parse"),
            [ImportModule {
                dll: "far.dll".to_owned(),
                iat_rva: Rva(0x3000),
                entries: vec![by_name(7, "Far"), ImportEntry::ByOrdinal(4)],
            }]
        );
    }

    #[test]
    fn lookup_table_wins_over_a_disagreeing_address_table() {
        let mut bytes = full_directory_fixture();
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        patch(
            &mut bytes,
            raw + KERNELX_IAT,
            &(ORDINAL_FLAG | 99).to_le_bytes(),
        );
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let modules = image.imports().expect("imports parse");
        assert_eq!(
            modules[0].entries,
            [by_name(1, "VirtualAlloc"), by_name(2, "CreateThread")]
        );
    }

    #[test]
    fn delay_import_by_ordinal() {
        let mut bytes = full_directory_fixture();
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        patch(
            &mut bytes,
            raw + DELAY_INT,
            &(ORDINAL_FLAG | 5).to_le_bytes(),
        );
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let modules = image.delay_imports().expect("delay imports parse");
        assert_eq!(modules[0].entries, [ImportEntry::ByOrdinal(5)]);
    }

    /// `modules` descriptors that all name `a.dll` and share one thunk table of `entries` ordinals.
    fn aliased_tables(modules: usize, entries: usize) -> Vec<u8> {
        let name = 20 * (modules + 1) + 0x10;
        let table = (name + 0x10).next_multiple_of(8);
        let mut data = vec![0u8; table + 8 * (entries + 1)];
        put_cstr(&mut data, name, "a.dll");
        for slot in 0..modules {
            put_u32(&mut data, 20 * slot, data_rva(table));
            put_u32(&mut data, 20 * slot + 12, data_rva(name));
            put_u32(&mut data, 20 * slot + 16, data_rva(table));
        }
        for index in 0..entries {
            put_u64(&mut data, table + 8 * index, ORDINAL_FLAG | 1);
        }
        data
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn aliased_thunk_tables_hit_the_total_entry_cap_quickly() {
        let data = aliased_tables(4096, 65_536);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let started = std::time::Instant::now();
        let result = image.imports();

        assert_eq!(
            result.err(),
            Some(PeError::TooManyEntries {
                what: "import entries (total)",
                limit: 262_144,
            })
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn total_entries_exactly_at_the_cap_are_accepted() {
        let data = aliased_tables(4, 65_536);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let modules = image.imports().expect("exactly the total cap is accepted");
        assert_eq!(
            modules.iter().map(|m| m.entries.len()).sum::<usize>(),
            262_144
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn aliased_delay_thunk_tables_hit_the_total_entry_cap() {
        let modules = 5;
        let mut data = vec![0u8; 32 * (modules + 1) + 0x20 + 8 * 65_537];
        let name = 32 * (modules + 1);
        let table = name + 0x20;
        put_cstr(&mut data, name, "a.dll");
        for slot in 0..modules {
            put_u32(&mut data, 32 * slot, 1);
            put_u32(&mut data, 32 * slot + 4, data_rva(name));
            put_u32(&mut data, 32 * slot + 16, data_rva(table));
        }
        for index in 0..65_536 {
            put_u64(&mut data, table + 8 * index, ORDINAL_FLAG | 1);
        }
        let bytes = image_with_data(&data, &[(DirectoryIndex::DelayImport, 0, 32)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.delay_imports().err(),
            Some(PeError::TooManyEntries {
                what: "import entries (total)",
                limit: 262_144,
            })
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn imports_aliasing_one_long_name_hit_the_name_byte_budget() {
        let mut data = Vec::new();
        one_module(&mut data);
        let name_len = 4000;
        let hint_name = 0x40 + 8 * 5000 + 0x10;
        for index in 0..5000 {
            put_u64(&mut data, 0x40 + 8 * index, data_rva(hint_name).into());
        }
        put_u16(&mut data, hint_name, 0);
        put_bytes(&mut data, hint_name + 2, &vec![b'a'; name_len]);
        put_bytes(&mut data, hint_name + 2 + name_len, &[0]);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.imports().err(),
            Some(PeError::TooManyEntries {
                what: "name bytes (total)",
                limit: 16 << 20,
            })
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn module_count_over_cap_is_err() {
        let modules = 4097;
        let mut data = vec![0u8; 20 * (modules + 1) + 0x20];
        let name = 20 * (modules + 1);
        put_cstr(&mut data, name, "a.dll");
        for slot in 0..modules {
            put_u32(&mut data, 20 * slot, data_rva(name + 8));
            put_u32(&mut data, 20 * slot + 12, data_rva(name));
            put_u32(&mut data, 20 * slot + 16, data_rva(name + 8));
        }
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.imports().err(),
            Some(PeError::TooManyEntries {
                what: "import modules",
                limit: 4096,
            })
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn entry_count_over_cap_is_err() {
        let mut data = Vec::new();
        one_module(&mut data);
        for index in 0..65_537 {
            put_u64(&mut data, 0x40 + 8 * index, ORDINAL_FLAG | 1);
        }
        put_u64(&mut data, 0x40 + 8 * 65_537, 0);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.imports().err(),
            Some(PeError::TooManyEntries {
                what: "import entries",
                limit: 65_536,
            })
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn entry_count_at_cap_is_ok() {
        let mut data = Vec::new();
        one_module(&mut data);
        for index in 0..65_536 {
            put_u64(&mut data, 0x40 + 8 * index, ORDINAL_FLAG | 1);
        }
        put_u64(&mut data, 0x40 + 8 * 65_536, 0);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let modules = image.imports().expect("exactly the cap is accepted");
        assert_eq!(modules[0].entries.len(), 65_536);
    }

    #[test]
    fn delay_imports_listed() {
        let bytes = full_directory_fixture();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.delay_imports().expect("delay imports parse"),
            [ImportModule {
                dll: "xaudio2_9.dll".to_owned(),
                iat_rva: Rva(data_rva(DELAY_IAT)),
                entries: vec![by_name(3, "XAudio2Create")],
            }]
        );
    }

    #[test]
    fn delay_import_with_va_attributes_is_malformed() {
        let mut bytes = full_directory_fixture();
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        patch(&mut bytes, raw + DELAY_DIR, &0u32.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.delay_imports(),
            Err(PeError::Malformed {
                what: "delay import attributes",
                ..
            })
        ));
    }

    #[test]
    fn delay_import_descriptor_without_terminator_is_err() {
        let mut data = Vec::new();
        put_cstr(&mut data, 0, "a.dll");
        put_u64(&mut data, 0x10, 0);
        put_u32(&mut data, 0x40, 1);
        put_u32(&mut data, 0x44, data_rva(0));
        put_u32(&mut data, 0x50, data_rva(0x10));
        put_bytes(&mut data, 0x5C, &[0; 4]);
        let bytes = image_with_data(&data, &[(DirectoryIndex::DelayImport, 0x40, 32)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.delay_imports(),
            Err(PeError::Truncated {
                what: "delay import descriptors",
                ..
            })
        ));
    }

    fn data_section_offset(bytes: &[u8]) -> usize {
        PeImage::parse(bytes).expect("fixture parses").sections()[1].raw_offset as usize
    }

    /// The flag's value is bit 63, so an ordinal whose low bit is clear is only an ordinal if the whole flag is used.
    #[test]
    fn even_ordinals_decode_as_ordinals() {
        for ordinal in [2u64, 0x8000] {
            let mut data = Vec::new();
            one_module(&mut data);
            put_u64(&mut data, 0x40, ORDINAL_FLAG | ordinal);
            put_u64(&mut data, 0x48, 0);
            let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
            let image = PeImage::parse(&bytes).expect("fixture parses");

            assert_eq!(
                image.imports().expect("imports parse")[0].entries,
                [ImportEntry::ByOrdinal(ordinal as u16)]
            );
        }
    }

    /// Error offsets are the table start plus the index, not a wrapped or multiplied index.
    #[test]
    fn import_errors_name_the_exact_entry() {
        // A malformed second thunk: its offset is the thunk table plus eight bytes.
        let mut data = Vec::new();
        one_module(&mut data);
        put_u64(&mut data, 0x40, ORDINAL_FLAG | 1);
        put_u64(&mut data, 0x48, 0x8000_0000);
        put_u64(&mut data, 0x50, 0);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let raw = data_section_offset(&bytes);
        let image = PeImage::parse(&bytes).expect("fixture parses");
        assert_eq!(
            image.imports().err(),
            Some(PeError::Malformed {
                what: "import name RVA",
                offset: raw + 0x48,
            })
        );

        // A thunk list with no terminator names the table's end.
        let mut data = Vec::new();
        one_module(&mut data);
        for index in 0..4 {
            put_u64(&mut data, 0x40 + 8 * index, ORDINAL_FLAG | 1);
        }
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0, 40)]);
        let raw = data_section_offset(&bytes);
        let image = PeImage::parse(&bytes).expect("fixture parses");
        assert_eq!(
            image.imports().err(),
            Some(PeError::Truncated {
                what: "import thunks",
                offset: raw + data.len(),
            })
        );
    }

    #[test]
    fn import_descriptor_truncation_names_the_table_end() {
        let mut data = vec![0u8; 0x38];
        put_cstr(&mut data, 0, "a.dll");
        put_u64(&mut data, 8, 0);
        for slot in [0x10usize, 0x24] {
            put_u32(&mut data, slot, data_rva(8));
            put_u32(&mut data, slot + 12, data_rva(0));
            put_u32(&mut data, slot + 16, data_rva(8));
        }
        let bytes = image_with_data(&data, &[(DirectoryIndex::Import, 0x10, 40)]);
        let raw = data_section_offset(&bytes);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.imports().err(),
            Some(PeError::Truncated {
                what: "import descriptors",
                offset: raw + data.len(),
            })
        );
    }

    #[test]
    fn delay_import_errors_name_the_exact_descriptor() {
        // A malformed second descriptor: its offset is the first descriptor plus 32.
        let mut data = vec![0u8; 0x80];
        put_cstr(&mut data, 0, "a.dll");
        put_u64(&mut data, 0x10, 0);
        for slot in [0x40usize, 0x60] {
            put_u32(&mut data, slot, 1);
            put_u32(&mut data, slot + 4, data_rva(0));
            put_u32(&mut data, slot + 16, data_rva(0x10));
        }
        put_u32(&mut data, 0x60, 0);
        let bytes = image_with_data(&data, &[(DirectoryIndex::DelayImport, 0x40, 64)]);
        let raw = data_section_offset(&bytes);
        let image = PeImage::parse(&bytes).expect("fixture parses");
        assert_eq!(
            image.delay_imports().err(),
            Some(PeError::Malformed {
                what: "delay import attributes",
                offset: raw + 0x60,
            })
        );

        // A descriptor list with no terminator names the table's end.
        let mut data = Vec::new();
        put_cstr(&mut data, 0, "a.dll");
        put_u64(&mut data, 0x10, 0);
        put_u32(&mut data, 0x40, 1);
        put_u32(&mut data, 0x44, data_rva(0));
        put_u32(&mut data, 0x50, data_rva(0x10));
        put_bytes(&mut data, 0x5C, &[0; 4]);
        let bytes = image_with_data(&data, &[(DirectoryIndex::DelayImport, 0x40, 32)]);
        let raw = data_section_offset(&bytes);
        let image = PeImage::parse(&bytes).expect("fixture parses");
        assert_eq!(
            image.delay_imports().err(),
            Some(PeError::Truncated {
                what: "delay import descriptors",
                offset: raw + data.len(),
            })
        );
    }

    #[test]
    fn delay_descriptor_needs_both_a_name_and_a_name_table() {
        for (name, names_table) in [(0u32, data_rva(0x10)), (data_rva(0), 0u32)] {
            let mut data = vec![0u8; 0x60];
            put_cstr(&mut data, 0, "a.dll");
            put_u64(&mut data, 0x10, 0);
            put_u32(&mut data, 0x40, 1);
            put_u32(&mut data, 0x44, name);
            put_u32(&mut data, 0x50, names_table);
            let bytes = image_with_data(&data, &[(DirectoryIndex::DelayImport, 0x40, 32)]);
            let raw = data_section_offset(&bytes);
            let image = PeImage::parse(&bytes).expect("fixture parses");

            assert_eq!(
                image.delay_imports().err(),
                Some(PeError::Malformed {
                    what: "delay import descriptor",
                    offset: raw + 0x40,
                }),
                "name {name:#x}, names table {names_table:#x}"
            );
        }
    }
}
