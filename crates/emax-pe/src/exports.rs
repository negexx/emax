//! The export directory: DLL name, ordinal base, function count and exported names.
//!
//! Deliberately stricter than the Windows loader:
//! - more than 65,536 functions or names, or more than 16 MiB of name bytes per call, is `TooManyEntries`;
//! - the function, name and ordinal tables must all lie inside file-backed section bytes;
//! - a name ordinal at or above the function count, a name RVA of 0 (or any RVA inside the headers), and a name with
//!   no NUL within 4,096 bytes are `Malformed`.

use crate::error::PeError;
use crate::headers::{DirectoryIndex, Rva};
use crate::image::PeImage;
use crate::read::{NameBudget, u16_at, u32_at};

const EXPORT_DIRECTORY_LEN: u32 = 40;
const MAX_FUNCTIONS: u32 = 65_536;
const MAX_NAMES: u32 = 65_536;

/// What a DLL exports. Addresses are not resolved, and forwarders are not modelled yet: a function-table entry that
/// points back into the export directory is a forwarder string, but it is only counted in `functions`, not decoded.
/// Forwarder decoding is a phase 1 item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exports {
    pub dll_name: String,
    pub ordinal_base: u32,
    pub functions: u32,
    pub names: Vec<String>,
}

impl PeImage<'_> {
    /// Lists the export directory. The function address table must lie inside the image. Names are returned in
    /// name-table order, whether or not their function is a forwarder.
    pub fn exports(&self) -> Result<Option<Exports>, PeError> {
        let Some(directory) = self.data_directory(DirectoryIndex::Export) else {
            return Ok(None);
        };
        let header = self.bytes_at_rva(directory.rva, EXPORT_DIRECTORY_LEN, "export directory")?;
        let name = u32_at(header, 12, "export DLL name RVA")?;
        let ordinal_base = u32_at(header, 16, "export ordinal base")?;
        let functions = u32_at(header, 20, "export function count")?;
        let names = u32_at(header, 24, "export name count")?;
        let functions_rva = u32_at(header, 28, "export function table RVA")?;
        let names_rva = u32_at(header, 32, "export name table RVA")?;
        let ordinals_rva = u32_at(header, 36, "export ordinal table RVA")?;
        if functions > MAX_FUNCTIONS {
            return Err(PeError::TooManyEntries {
                what: "exported functions",
                limit: MAX_FUNCTIONS as usize,
            });
        }
        if names > MAX_NAMES {
            return Err(PeError::TooManyEntries {
                what: "export names",
                limit: MAX_NAMES as usize,
            });
        }
        self.bytes_at_rva(Rva(functions_rva), functions * 4, "export function table")?;
        let name_table = self.bytes_at_rva(Rva(names_rva), names * 4, "export name table")?;
        let (ordinals_at, ordinal_table) =
            self.range_at_rva(Rva(ordinals_rva), names * 2, "export ordinal table")?;

        let mut budget = NameBudget::new();
        let dll_name = if name == 0 {
            String::new()
        } else {
            self.name_at(Rva(name), "export DLL name", &mut budget)?
        };
        let mut listed = Vec::with_capacity(names as usize);
        for (index, (name_rva, ordinal)) in name_table
            .as_chunks::<4>()
            .0
            .iter()
            .zip(ordinal_table.as_chunks::<2>().0)
            .enumerate()
        {
            if u32::from(u16_at(ordinal, 0, "export name ordinal")?) >= functions {
                return Err(PeError::Malformed {
                    what: "export name ordinal",
                    offset: ordinals_at + 2 * index,
                });
            }
            let name_rva = u32_at(name_rva, 0, "export name RVA")?;
            listed.push(self.name_at(Rva(name_rva), "export name", &mut budget)?);
        }
        Ok(Some(Exports {
            dll_name,
            ordinal_base,
            functions,
            names: listed,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::Exports;
    use crate::test_builder::{
        EXPORT_ALPHA, EXPORT_BETA, EXPORT_DIR, EXPORT_DLL, EXPORT_FUNCS, EXPORT_NAMES, EXPORT_ORDS,
        PeBuilder, data_rva, full_directory_fixture, image_with_data, patch, put_bytes, put_u16,
        put_u32,
    };
    use crate::{DirectoryIndex, PeError, PeImage};

    /// The full fixture with `bytes` written at `offset` inside its data section.
    fn fixture_with(offset: usize, bytes: &[u8]) -> Vec<u8> {
        let mut file = full_directory_fixture();
        let raw = PeImage::parse(&file).expect("fixture parses").sections()[1].raw_offset as usize;
        patch(&mut file, raw + offset, bytes);
        file
    }

    #[test]
    fn exports_names_and_counts() {
        let bytes = full_directory_fixture();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.exports().expect("exports parse"),
            Some(Exports {
                dll_name: "exp.dll".to_owned(),
                ordinal_base: 1,
                functions: 2,
                names: vec!["Alpha".to_owned(), "Beta".to_owned()],
            })
        );
    }

    #[test]
    fn export_function_table_outside_the_image_is_err() {
        let bytes = fixture_with(EXPORT_DIR + 20, &0x4000u32.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.exports(),
            Err(PeError::RvaOutOfBounds { .. })
        ));
    }

    #[test]
    fn export_name_without_nul_is_malformed() {
        // Point the first name at the last bytes of the section, which hold no NUL.
        let last = 0x3A0 - 3;
        let mut bytes = fixture_with(last, b"abc");
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        patch(
            &mut bytes,
            raw + crate::test_builder::EXPORT_NAMES,
            &crate::test_builder::data_rva(last).to_le_bytes(),
        );
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.exports(),
            Err(PeError::Malformed {
                what: "export name",
                ..
            })
        ));
    }

    #[test]
    fn export_name_ordinal_past_function_count_is_malformed() {
        let bytes = fixture_with(EXPORT_ORDS, &2u16.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.exports(),
            Err(PeError::Malformed {
                what: "export name ordinal",
                ..
            })
        ));
    }

    #[test]
    fn export_name_count_over_cap_is_err() {
        let bytes = fixture_with(EXPORT_DIR + 24, &65_537u32.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.exports().err(),
            Some(PeError::TooManyEntries {
                what: "export names",
                limit: 65_536,
            })
        );
    }

    #[test]
    fn export_function_count_over_cap_is_err() {
        let bytes = fixture_with(EXPORT_DIR + 20, &65_537u32.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.exports().err(),
            Some(PeError::TooManyEntries {
                what: "exported functions",
                limit: 65_536,
            })
        );
    }

    #[test]
    fn export_names_keep_table_order() {
        let mut bytes = fixture_with(EXPORT_ALPHA, b"Zed\0");
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        patch(&mut bytes, raw + EXPORT_BETA, b"Aaa\0");
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let exports = image.exports().expect("exports parse").expect("present");
        assert_eq!(exports.names, ["Zed", "Aaa"]);
    }

    #[test]
    fn export_name_rva_zero_is_malformed() {
        let bytes = fixture_with(EXPORT_NAMES, &0u32.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.exports(),
            Err(PeError::Malformed {
                what: "export name",
                ..
            })
        ));
    }

    #[test]
    fn forwarder_exports_still_list_their_names() {
        // Function 0 points back into the export directory, which marks it as a forwarder string. Forwarders are
        // not modelled yet; the name list is unaffected.
        let bytes = fixture_with(EXPORT_FUNCS, &data_rva(EXPORT_DLL).to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let exports = image.exports().expect("exports parse").expect("present");
        assert_eq!(exports.functions, 2);
        assert_eq!(exports.names, ["Alpha", "Beta"]);
    }

    #[test]
    fn export_function_cap_is_inclusive() {
        let functions = 65_536u32;
        let mut data = vec![0u8; 40 + functions as usize * 4];
        put_u32(&mut data, 20, functions);
        put_u32(&mut data, 28, data_rva(40));
        let bytes = image_with_data(&data, &[(DirectoryIndex::Export, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");
        assert_eq!(
            image.exports().expect("exactly the cap is accepted"),
            Some(Exports {
                dll_name: String::new(),
                ordinal_base: 0,
                functions,
                names: Vec::new(),
            })
        );

        put_u32(&mut data, 20, functions + 1);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Export, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");
        assert_eq!(
            image.exports().err(),
            Some(PeError::TooManyEntries {
                what: "exported functions",
                limit: 65_536,
            })
        );
    }

    #[test]
    fn export_tables_are_sized_by_their_element_width() {
        // Two four-byte function entries with only seven bytes left: the
        // function-table read must use `functions * 4`, not a smaller range.
        let mut data = vec![0u8; 47];
        put_u32(&mut data, 20, 2);
        put_u32(&mut data, 28, data_rva(40));
        let bytes = image_with_data(&data, &[(DirectoryIndex::Export, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");
        assert!(matches!(
            image.exports(),
            Err(PeError::RvaOutOfBounds { .. })
        ));

        // One name with exactly two bytes of ordinal table at the end of its
        // section: the read must use `names * 2`, and the name must still be
        // decoded. The name string lives in a second section so no byte after
        // the ordinal table can mask the over-read.
        let mut data = vec![0u8; 50];
        put_u32(&mut data, 20, 1);
        put_u32(&mut data, 24, 1);
        put_u32(&mut data, 28, data_rva(40));
        put_u32(&mut data, 32, data_rva(44));
        put_u32(&mut data, 36, data_rva(48));
        put_u32(&mut data, 44, 0x3000);
        put_u16(&mut data, 48, 0);
        let bytes = PeBuilder::new()
            .section(".rdata", crate::test_builder::DATA_RVA, &data, 50)
            .section(".rodata", 0x3000, b"X\0", 2)
            .directory(
                DirectoryIndex::Export as usize,
                crate::test_builder::DATA_RVA,
                40,
            )
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");
        assert_eq!(
            image.exports().expect("one name fits the ordinal table"),
            Some(Exports {
                dll_name: String::new(),
                ordinal_base: 0,
                functions: 1,
                names: vec!["X".to_owned()],
            })
        );
    }

    #[test]
    fn export_name_ordinal_error_names_the_exact_entry() {
        let bytes = fixture_with(EXPORT_ORDS + 2, &2u16.to_le_bytes());
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.exports().err(),
            Some(PeError::Malformed {
                what: "export name ordinal",
                offset: raw + EXPORT_ORDS + 2,
            })
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn export_names_aliasing_one_long_name_hit_the_name_byte_budget() {
        let names = 65_536usize;
        let functions_at = 0x40;
        let names_at = functions_at + 4;
        let ordinals_at = names_at + 4 * names;
        let name_at = ordinals_at + 2 * names;
        let mut data = vec![0u8; name_at + 4001];
        put_u32(&mut data, 16, 1);
        put_u32(&mut data, 20, 1);
        put_u32(&mut data, 24, names as u32);
        put_u32(&mut data, 28, data_rva(functions_at));
        put_u32(&mut data, 32, data_rva(names_at));
        put_u32(&mut data, 36, data_rva(ordinals_at));
        for index in 0..names {
            put_u32(&mut data, names_at + 4 * index, data_rva(name_at));
        }
        put_bytes(&mut data, name_at, &[b'a'; 4000]);
        let bytes = image_with_data(&data, &[(DirectoryIndex::Export, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.exports().err(),
            Some(PeError::TooManyEntries {
                what: "name bytes (total)",
                limit: 16 << 20,
            })
        );
    }
}
