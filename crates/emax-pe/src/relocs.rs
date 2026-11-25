//! The base relocation directory: blocks of 16-bit `type << 12 | offset` entries.
//!
//! Deliberately stricter than the Windows loader: a block smaller than its 8-byte header, with an odd size, or running
//! past the directory's declared size is `Malformed`, and the directory must lie inside file-backed section bytes.
//! The walk is bounded by the directory size and by 2^20 blocks.

use crate::error::PeError;
use crate::headers::DirectoryIndex;
use crate::image::PeImage;
use crate::read::{u16_at, u32_at};

const BLOCK_HEADER_LEN: usize = 8;
/// One block per 4 KiB page of a 4 GiB image.
const MAX_BLOCKS: usize = 1 << 20;
const TYPE_ABSOLUTE: u16 = 0;
const TYPE_DIR64: u16 = 10;

/// Counts only: relocations are summarised, not listed. Padding entries (type 0) are not counted in `entries`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RelocSummary {
    pub blocks: u32,
    pub entries: u32,
    pub dir64: u32,
}

impl PeImage<'_> {
    /// Walks the relocation blocks inside the directory's declared size. A block that is smaller than its header,
    /// has an odd entry area, or runs past the directory is `Malformed`.
    pub fn relocations(&self) -> Result<RelocSummary, PeError> {
        let Some(directory) = self.data_directory(DirectoryIndex::BaseReloc) else {
            return Ok(RelocSummary::default());
        };
        let (base, region) =
            self.range_at_rva(directory.rva, directory.size, "relocation directory")?;
        let mut summary = RelocSummary::default();
        let mut position = 0usize;
        while position < region.len() {
            let remaining = region.get(position..).unwrap_or_default();
            let size = u32_at(remaining, 4, "relocation block size")? as usize;
            if summary.blocks as usize == MAX_BLOCKS {
                return Err(PeError::TooManyEntries {
                    what: "relocation blocks",
                    limit: MAX_BLOCKS,
                });
            }
            if size < BLOCK_HEADER_LEN || size > remaining.len() || size % 2 != 0 {
                return Err(PeError::Malformed {
                    what: "relocation block size",
                    offset: base + position,
                });
            }
            let entries = remaining.get(BLOCK_HEADER_LEN..size).unwrap_or_default();
            for entry in entries.chunks_exact(2) {
                match u16_at(entry, 0, "relocation entry")? >> 12 {
                    TYPE_ABSOLUTE => {}
                    TYPE_DIR64 => {
                        summary.entries += 1;
                        summary.dir64 += 1;
                    }
                    _ => summary.entries += 1,
                }
            }
            summary.blocks += 1;
            position += size;
        }
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::RelocSummary;
    use crate::test_builder::{full_directory_fixture, image_with_data, put_u16, put_u32};
    use crate::{DirectoryIndex, PeError, PeImage};

    fn image(data: &[u8]) -> Vec<u8> {
        image_with_data(data, &[(DirectoryIndex::BaseReloc, 0, data.len() as u32)])
    }

    #[test]
    fn relocations_count_dir64() {
        let bytes = full_directory_fixture();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.relocations().expect("relocations parse"),
            RelocSummary {
                blocks: 2,
                entries: 4,
                dir64: 4,
            }
        );
    }

    #[test]
    fn relocations_count_other_types_but_not_padding() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0x1000);
        put_u32(&mut data, 4, 8 + 2 * 4);
        for (index, entry) in [0x3010u16, 0xA018, 0x0000, 0x0000].into_iter().enumerate() {
            put_u16(&mut data, 8 + 2 * index, entry);
        }
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.relocations().expect("relocations parse"),
            RelocSummary {
                blocks: 1,
                entries: 2,
                dir64: 1,
            }
        );
    }

    #[test]
    fn reloc_block_size_smaller_than_header_is_err() {
        for size in [0u32, 4, 7] {
            let mut data = Vec::new();
            put_u32(&mut data, 0, 0x1000);
            put_u32(&mut data, 4, size);
            put_u32(&mut data, 8, 0);
            let bytes = image(&data);
            let image = PeImage::parse(&bytes).expect("fixture parses");

            assert!(
                matches!(image.relocations(), Err(PeError::Malformed { .. })),
                "size {size}"
            );
        }
    }

    #[test]
    fn reloc_block_larger_than_directory_is_err() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0x1000);
        put_u32(&mut data, 4, 0x100);
        put_u32(&mut data, 8, 0);
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.relocations(),
            Err(PeError::Malformed { .. })
        ));
    }

    #[test]
    fn reloc_block_with_odd_entry_bytes_is_err() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0x1000);
        put_u32(&mut data, 4, 11);
        put_u32(&mut data, 8, 0);
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.relocations(),
            Err(PeError::Malformed { .. })
        ));
    }

    #[test]
    fn trailing_partial_block_header_is_err() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0x1000);
        put_u32(&mut data, 4, 8);
        put_u32(&mut data, 8, 0x2000);
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.relocations(),
            Err(PeError::Truncated { .. })
        ));
    }

    #[test]
    fn reloc_directory_outside_the_image_is_err() {
        let bytes = image_with_data(&[0u8; 16], &[(DirectoryIndex::BaseReloc, 0x10_000, 16)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.relocations(),
            Err(PeError::RvaOutOfBounds { .. })
        ));
    }

    #[test]
    fn reloc_block_count_over_cap_is_err() {
        let blocks = (1usize << 20) + 1;
        let mut data = vec![0u8; 8 * blocks];
        for block in 0..blocks {
            put_u32(&mut data, 8 * block, 0x1000);
            put_u32(&mut data, 8 * block + 4, 8);
        }
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.relocations().err(),
            Some(PeError::TooManyEntries {
                what: "relocation blocks",
                limit: 1 << 20,
            })
        );
    }
}
