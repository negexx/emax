//! The TLS directory (`IMAGE_TLS_DIRECTORY64`). Its address fields are absolute VAs against the preferred image base.
//!
//! Deliberately stricter than the Windows loader:
//! - a template, index or callback VA below the image base, or a template end before its start, is `Malformed`;
//! - a non-empty template must lie inside file-backed section bytes;
//! - the callback list must end with a null entry inside its section, and holds at most 1,024 entries.
//!
//! `index_va` and the callback VAs are not range-checked against `SizeOfImage`.

use emax_core::TitleVa;

use crate::error::PeError;
use crate::headers::{DirectoryIndex, Rva};
use crate::image::PeImage;
use crate::read::{u32_at, u64_at};

const TLS_DIRECTORY_LEN: u32 = 40;
const MAX_CALLBACKS: usize = 1024;

/// The largest static TLS block a title may need: its template plus its zero fill.
pub const MAX_TLS_BLOCK_BYTES: u32 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsInfo {
    pub template_rva: Rva,
    pub template_raw_size: u32,
    pub zero_fill: u32,
    /// Per-thread block alignment in bytes, decoded from `Characteristics` bits 20..=23. 0 means unspecified;
    /// otherwise `1 << (n - 1)` for the 4-bit value `n`.
    pub alignment: u32,
    /// Absolute VA of the TLS index slot; 0 means the directory names none. Not range-checked against `SizeOfImage`.
    pub index_va: TitleVa,
    /// Absolute VAs, in the order the loader calls them. Not range-checked against `SizeOfImage`.
    pub callbacks: Vec<TitleVa>,
}

impl TlsInfo {
    /// Bytes each thread's TLS block needs: the template plus the zero-filled tail. `None` if that overflows `u32`.
    pub fn total_size(&self) -> Option<u32> {
        self.template_raw_size.checked_add(self.zero_fill)
    }
}

const ALIGNMENT_SHIFT: u32 = 20;
const ALIGNMENT_MASK: u32 = 0xF;

/// Decodes the alignment field of the TLS `Characteristics`: 0 is unspecified, `n` is `1 << (n - 1)` bytes.
fn decode_alignment(characteristics: u32) -> u32 {
    match (characteristics >> ALIGNMENT_SHIFT) & ALIGNMENT_MASK {
        0 => 0,
        n => 1 << (n - 1),
    }
}

impl PeImage<'_> {
    /// Reads the TLS directory. Every address in it is an absolute VA; one below the image base is `Malformed`. The
    /// callback list must end with a null entry inside its section.
    pub fn tls(&self) -> Result<Option<TlsInfo>, PeError> {
        let Some(directory) = self.data_directory(DirectoryIndex::Tls) else {
            return Ok(None);
        };
        let (at, raw) = self.range_at_rva(directory.rva, TLS_DIRECTORY_LEN, "TLS directory")?;
        let image_base = self.headers().preferred_base.get();
        let start = u64_at(raw, 0, "TLS template start")?;
        let end = u64_at(raw, 8, "TLS template end")?;
        let index_va = TitleVa::new(u64_at(raw, 16, "TLS index address")?);
        let callbacks_va = u64_at(raw, 24, "TLS callbacks address")?;
        let zero_fill = u32_at(raw, 32, "TLS zero fill")?;
        let alignment = decode_alignment(u32_at(raw, 36, "TLS characteristics")?);
        let to_rva = |va: u64, what: &'static str| {
            va.checked_sub(image_base)
                .and_then(|relative| u32::try_from(relative).ok())
                .map(Rva)
                .ok_or(PeError::Malformed { what, offset: at })
        };

        let (template_rva, template_raw_size) = if start == 0 && end == 0 {
            (Rva(0), 0)
        } else {
            let rva = to_rva(start, "TLS template address")?;
            let size = end
                .checked_sub(start)
                .and_then(|size| u32::try_from(size).ok())
                .ok_or(PeError::Malformed {
                    what: "TLS template range",
                    offset: at,
                })?;
            if size > 0 {
                self.range_at_rva(rva, size, "TLS template")?;
            }
            (rva, size)
        };
        if index_va.get() != 0 {
            to_rva(index_va.get(), "TLS index address")?;
        }
        let callbacks = if callbacks_va == 0 {
            Vec::new()
        } else {
            let rva = to_rva(callbacks_va, "TLS callbacks address")?;
            self.read_callbacks(rva, image_base)?
        };
        Ok(Some(TlsInfo {
            template_rva,
            template_raw_size,
            zero_fill,
            alignment,
            index_va,
            callbacks,
        }))
    }

    fn read_callbacks(&self, rva: Rva, image_base: u64) -> Result<Vec<TitleVa>, PeError> {
        let (base, table) = self.table_at(rva)?;
        let mut callbacks = Vec::new();
        for (index, chunk) in table.as_chunks::<8>().0.iter().enumerate() {
            let callback = u64_at(chunk, 0, "TLS callback")?;
            if callback == 0 {
                return Ok(callbacks);
            }
            if callbacks.len() == MAX_CALLBACKS {
                return Err(PeError::TooManyEntries {
                    what: "TLS callbacks",
                    limit: MAX_CALLBACKS,
                });
            }
            if callback < image_base {
                return Err(PeError::Malformed {
                    what: "TLS callback address",
                    offset: base + 8 * index,
                });
            }
            callbacks.push(TitleVa::new(callback));
        }
        Err(PeError::Truncated {
            what: "TLS callbacks",
            offset: base + table.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_TLS_BLOCK_BYTES, TlsInfo};
    use crate::test_builder::{
        IMAGE_BASE, TLS_CALLBACKS, TLS_DIR, TLS_TEMPLATE, data_rva, data_va,
        full_directory_fixture, patch,
    };
    use crate::{PeError, PeImage, Rva, TitleVa};

    /// The full fixture with `bytes` written at `offset` inside its data section.
    fn fixture_with(offset: usize, bytes: &[u8]) -> Vec<u8> {
        let mut file = full_directory_fixture();
        let raw = PeImage::parse(&file).expect("fixture parses").sections()[1].raw_offset as usize;
        patch(&mut file, raw + offset, bytes);
        file
    }

    #[test]
    fn max_tls_block_bytes_is_one_mebibyte() {
        assert_eq!(MAX_TLS_BLOCK_BYTES, 1 << 20);
    }

    #[test]
    fn tls_with_template_index_and_two_callbacks() {
        let bytes = full_directory_fixture();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.tls().expect("TLS parses"),
            Some(TlsInfo {
                template_rva: Rva(data_rva(TLS_TEMPLATE)),
                template_raw_size: 16,
                zero_fill: 8,
                alignment: 0,
                index_va: TitleVa::new(data_va(crate::test_builder::TLS_INDEX)),
                callbacks: vec![
                    TitleVa::new(IMAGE_BASE + 0x1000),
                    TitleVa::new(IMAGE_BASE + 0x1008),
                ],
            })
        );
    }

    #[test]
    fn tls_callback_list_without_terminator_is_err() {
        // Fill the rest of the section after the callbacks with non-zero pointers.
        let mut bytes = full_directory_fixture();
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        let mut at = TLS_CALLBACKS;
        while at + 8 <= 0x3A0 {
            patch(&mut bytes, raw + at, &(IMAGE_BASE + 0x1000).to_le_bytes());
            at += 8;
        }
        // The relocation and exception tables share the tail; the callback walk reaches the section end first.
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.tls(),
            Err(PeError::Truncated {
                what: "TLS callbacks",
                ..
            })
        ));
    }

    #[test]
    fn tls_callback_list_over_cap_is_err() {
        let mut data = vec![0u8; 0x100 + 8 * 1025];
        let callbacks = 0x100;
        for index in 0..1025 {
            patch_u64(&mut data, callbacks + 8 * index, IMAGE_BASE + 0x1000);
        }
        patch_u64(&mut data, 0x18, data_va(callbacks));
        let bytes =
            crate::test_builder::image_with_data(&data, &[(crate::DirectoryIndex::Tls, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.tls().err(),
            Some(PeError::TooManyEntries {
                what: "TLS callbacks",
                limit: 1024,
            })
        );
    }

    #[test]
    fn tls_template_below_image_base_is_malformed() {
        let bytes = fixture_with(TLS_DIR, &0x1000u64.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.tls(),
            Err(PeError::Malformed {
                what: "TLS template address",
                ..
            })
        ));
    }

    #[test]
    fn tls_callback_below_image_base_is_malformed() {
        let bytes = fixture_with(TLS_CALLBACKS, &0x1000u64.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.tls(),
            Err(PeError::Malformed {
                what: "TLS callback address",
                ..
            })
        ));
    }

    #[test]
    fn tls_index_below_image_base_is_malformed() {
        let bytes = fixture_with(TLS_DIR + 16, &0x1000u64.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.tls(),
            Err(PeError::Malformed {
                what: "TLS index address",
                ..
            })
        ));
    }

    #[test]
    fn tls_template_end_before_start_is_malformed() {
        let bytes = fixture_with(TLS_DIR + 8, &data_va(TLS_TEMPLATE - 8).to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.tls(),
            Err(PeError::Malformed {
                what: "TLS template range",
                ..
            })
        ));
    }

    #[test]
    fn tls_without_template_or_callbacks_is_empty_not_err() {
        let mut data = vec![0u8; 40];
        patch_u64(&mut data, 0x10, data_va(0x20));
        let bytes =
            crate::test_builder::image_with_data(&data, &[(crate::DirectoryIndex::Tls, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.tls().expect("TLS parses"),
            Some(TlsInfo {
                template_rva: Rva(0),
                template_raw_size: 0,
                zero_fill: 0,
                alignment: 0,
                index_va: TitleVa::new(data_va(0x20)),
                callbacks: Vec::new(),
            })
        );
    }

    #[test]
    fn tls_template_outside_the_image_is_err() {
        let start = IMAGE_BASE + 0x50_000;
        let mut bytes = fixture_with(TLS_DIR, &start.to_le_bytes());
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        patch(&mut bytes, raw + TLS_DIR + 8, &(start + 16).to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(image.tls(), Err(PeError::RvaOutOfBounds { .. })));
    }

    #[test]
    fn a_zero_size_template_is_not_range_checked() {
        // The loader maps template bytes; a zero-size template outside every section names no bytes.
        let template = IMAGE_BASE + 0x50_000;
        let mut bytes = fixture_with(TLS_DIR, &template.to_le_bytes());
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        patch(&mut bytes, raw + TLS_DIR + 8, &template.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let tls = image.tls().expect("TLS parses").expect("present");
        assert_eq!(tls.template_rva, Rva(0x50_000));
        assert_eq!(tls.template_raw_size, 0);
    }

    fn patch_u64(data: &mut [u8], at: usize, value: u64) {
        data[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn tls_callback_cap_is_inclusive() {
        let callbacks = 0x100;
        let count = 1024;
        let mut data = vec![0u8; callbacks + 8 * (count + 1)];
        for index in 0..count {
            patch_u64(&mut data, callbacks + 8 * index, IMAGE_BASE + 0x1000);
        }
        patch_u64(&mut data, 0x18, data_va(callbacks));
        let bytes =
            crate::test_builder::image_with_data(&data, &[(crate::DirectoryIndex::Tls, 0, 40)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let tls = image.tls().expect("TLS parses").expect("present");
        assert_eq!(tls.callbacks.len(), count);
    }

    #[test]
    fn tls_callback_at_image_base_is_valid() {
        let bytes = fixture_with(TLS_CALLBACKS, &IMAGE_BASE.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let tls = image.tls().expect("TLS parses").expect("present");
        assert_eq!(tls.callbacks[0], TitleVa::new(IMAGE_BASE));
    }

    #[test]
    fn one_zero_template_end_is_malformed() {
        for (offset, value, what) in [
            (TLS_DIR, 0u64, "TLS template address"),
            (TLS_DIR + 8, 0, "TLS template range"),
        ] {
            let bytes = fixture_with(offset, &value.to_le_bytes());
            let image = PeImage::parse(&bytes).expect("fixture parses");

            assert!(
                matches!(
                    image.tls(),
                    Err(PeError::Malformed { what: actual, .. }) if actual == what
                ),
                "one zero end at offset {offset:#x}"
            );
        }
    }

    #[test]
    fn tls_callback_errors_name_the_exact_entry() {
        let bytes = fixture_with(TLS_CALLBACKS + 8, &0x1000u64.to_le_bytes());
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        let image = PeImage::parse(&bytes).expect("fixture parses");
        assert_eq!(
            image.tls().err(),
            Some(PeError::Malformed {
                what: "TLS callback address",
                offset: raw + TLS_CALLBACKS + 8,
            })
        );

        let mut bytes = full_directory_fixture();
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        let mut at = TLS_CALLBACKS;
        while at + 8 <= 0x3A0 {
            patch(&mut bytes, raw + at, &(IMAGE_BASE + 0x1000).to_le_bytes());
            at += 8;
        }
        let image = PeImage::parse(&bytes).expect("fixture parses");
        assert_eq!(
            image.tls().err(),
            Some(PeError::Truncated {
                what: "TLS callbacks",
                offset: raw + 0x3A0,
            })
        );
    }

    #[test]
    fn tls_alignment_decodes_characteristics_bits_20_to_23() {
        for (characteristics, expected) in [
            (0u32, 0u32),
            (1 << 20, 1),
            (4 << 20, 8),
            (0xF << 20, 1 << 14),
            (0xFF00_0FFF | (4 << 20), 8),
        ] {
            let bytes = fixture_with(TLS_DIR + 36, &characteristics.to_le_bytes());
            let image = PeImage::parse(&bytes).expect("fixture parses");

            let tls = image.tls().expect("TLS parses").expect("present");
            assert_eq!(
                tls.alignment, expected,
                "characteristics {characteristics:#x}"
            );
        }
    }

    #[test]
    fn tls_total_size_adds_zero_fill_to_the_template() {
        let bytes = full_directory_fixture();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let tls = image.tls().expect("TLS parses").expect("present");
        assert_eq!(tls.total_size(), Some(24));
    }

    #[test]
    fn tls_total_size_is_none_on_overflow() {
        let tls = TlsInfo {
            template_rva: Rva(0),
            template_raw_size: u32::MAX,
            zero_fill: 1,
            alignment: 0,
            index_va: TitleVa::new(0),
            callbacks: Vec::new(),
        };

        assert_eq!(tls.total_size(), None);
    }
}
