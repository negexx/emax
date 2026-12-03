//! The base relocation directory: blocks of 16-bit `type << 12 | offset` entries.
//!
//! Deliberately stricter than the Windows loader: a block smaller than its 8-byte header, with an odd size, or running
//! past the directory's declared size is `Malformed`, and the directory must lie inside file-backed section bytes.
//! Every entry's page plus offset is checked — `ABSOLUTE` padding included — through one validator both views share,
//! so neither can accept a directory the other rejects. The walk is bounded by the directory size, by 2^20 blocks and
//! by [`MAX_RELOCATION_ENTRIES`] entries, padding included, and the list reserves its vector fallibly from the
//! validated count before filling it.

use std::mem::size_of;

use crate::error::PeError;
use crate::headers::{DirectoryIndex, Rva};
use crate::image::PeImage;
use crate::read::{u16_at, u32_at};

const BLOCK_HEADER_LEN: usize = 8;
/// One block per 4 KiB page of a 4 GiB image.
const MAX_BLOCKS: usize = 1 << 20;
/// Total relocation entries, `ABSOLUTE` padding included. Both the summary walk and the collection walk enforce it, so
/// neither view can accept a directory the other rejects.
pub const MAX_RELOCATION_ENTRIES: usize = 4_194_304;
const TYPE_ABSOLUTE: u16 = 0;
const TYPE_DIR64: u16 = 10;
/// An entry's low 12 bits are the offset inside its block's page; its high 4 bits are the relocation type.
const ENTRY_OFFSET_MASK: u16 = 0x0FFF;
const ENTRY_KIND_SHIFT: u16 = 12;

/// Counts only: relocations are summarised, not listed. Padding entries (type 0) are not counted in `entries`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RelocSummary {
    pub blocks: u32,
    pub entries: u32,
    pub dir64: u32,
}

/// One base relocation entry: its block's page RVA plus the entry's low 12 bits, and its high 4 bits as `kind`
/// (0 `ABSOLUTE`, 10 `DIR64`, anything else passed through for the loader to judge).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Relocation {
    pub rva: Rva,
    pub kind: u8,
}

/// One relocation block whose 8-byte header has been validated: its page RVA, the file offset of its first entry, and
/// its entries inside the directory's declared size.
struct RelocationBlock<'a> {
    page: u32,
    entries_at: usize,
    entries: &'a [u8],
}

impl RelocationBlock<'_> {
    /// The block's entries in order, each with its page-plus-offset RVA checked. An `ABSOLUTE` padding entry is
    /// checked as strictly as a typed one, so a page near the top of the RVA space plus a non-zero offset is
    /// `Malformed` in both views.
    fn checked_entries(&self) -> impl Iterator<Item = Result<Relocation, PeError>> + '_ {
        self.entries
            .as_chunks::<2>()
            .0
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let value = u16_at(entry, 0, "relocation entry")?;
                let rva = self
                    .page
                    .checked_add(u32::from(value & ENTRY_OFFSET_MASK))
                    .ok_or(PeError::Malformed {
                        what: "relocation entry RVA",
                        offset: self.entries_at + 2 * index,
                    })?;
                Ok(Relocation {
                    rva: Rva(rva),
                    kind: (value >> ENTRY_KIND_SHIFT) as u8,
                })
            })
    }
}

/// Walks the relocation directory one block at a time. Yields at most one error, then stops.
struct RelocationBlocks<'a> {
    region: &'a [u8],
    base: usize,
    position: usize,
    blocks: usize,
    entries: usize,
    failed: bool,
}

impl<'a> RelocationBlocks<'a> {
    fn new(base: usize, region: &'a [u8]) -> Self {
        Self {
            region,
            base,
            position: 0,
            blocks: 0,
            entries: 0,
            failed: false,
        }
    }

    fn next_block(&mut self) -> Result<RelocationBlock<'a>, PeError> {
        let remaining = self.region.get(self.position..).unwrap_or_default();
        let size = u32_at(remaining, 4, "relocation block size")? as usize;
        if self.blocks == MAX_BLOCKS {
            return Err(PeError::TooManyEntries {
                what: "relocation blocks",
                limit: MAX_BLOCKS,
            });
        }
        if size < BLOCK_HEADER_LEN || size > remaining.len() || !size.is_multiple_of(2) {
            return Err(PeError::Malformed {
                what: "relocation block size",
                offset: self.base + self.position,
            });
        }
        // Counted before the entries are yielded, so a block that would cross the cap is rejected before either view
        // can process any of it, padding included.
        let entries = self
            .entries
            .checked_add((size - BLOCK_HEADER_LEN) / 2)
            .filter(|&entries| entries <= MAX_RELOCATION_ENTRIES)
            .ok_or(PeError::TooManyEntries {
                what: "relocation entries",
                limit: MAX_RELOCATION_ENTRIES,
            })?;
        let block = RelocationBlock {
            page: u32_at(remaining, 0, "relocation block page RVA")?,
            entries_at: self.base + self.position + BLOCK_HEADER_LEN,
            entries: remaining.get(BLOCK_HEADER_LEN..size).unwrap_or_default(),
        };
        self.entries = entries;
        self.blocks += 1;
        self.position += size;
        Ok(block)
    }
}

impl<'a> Iterator for RelocationBlocks<'a> {
    type Item = Result<RelocationBlock<'a>, PeError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.position >= self.region.len() {
            return None;
        }
        let block = self.next_block();
        if block.is_err() {
            self.failed = true;
        }
        Some(block)
    }
}

impl PeImage<'_> {
    /// Counts the relocation blocks inside the directory's declared size. A block that is smaller than its header,
    /// has an odd entry area, or runs past the directory is `Malformed`; every entry's page plus offset is checked,
    /// padding included; and the directory's total entry count must stay within [`MAX_RELOCATION_ENTRIES`]. This is
    /// the same walk [`relocation_entries`](Self::relocation_entries) uses, so both views accept and reject the same
    /// directories.
    pub fn relocations(&self) -> Result<RelocSummary, PeError> {
        let mut summary = RelocSummary::default();
        for block in self.relocation_blocks()? {
            let block = block?;
            summary.blocks += 1;
            for entry in block.checked_entries() {
                match u16::from(entry?.kind) {
                    TYPE_ABSOLUTE => {}
                    TYPE_DIR64 => {
                        summary.entries += 1;
                        summary.dir64 += 1;
                    }
                    _ => summary.entries += 1,
                }
            }
        }
        Ok(summary)
    }

    /// Lists every relocation entry, type-0 padding included, in block order. Each entry's `rva` is its block's page
    /// RVA plus the entry's low 12 bits, and `kind` is its high 4 bits. A page plus offset that overflows the 32-bit
    /// RVA space is `Malformed`, and the total count shares [`relocations`](Self::relocations)'s cap. The count is
    /// validated before the vector is reserved, so a malformed directory costs no table-sized allocation, and a
    /// refused reservation is [`PeError::Allocate`], never an abort.
    pub fn relocation_entries(&self) -> Result<Vec<Relocation>, PeError> {
        let mut count = 0;
        for block in self.relocation_blocks()? {
            for entry in block?.checked_entries() {
                entry?;
                count += 1;
            }
        }
        let mut relocations = reserve_relocations(count)?;
        // The second pass reads the same immutable bytes as the first, so the vector never grows past its exact
        // reservation.
        for block in self.relocation_blocks()? {
            for entry in block?.checked_entries() {
                relocations.push(entry?);
            }
        }
        Ok(relocations)
    }

    fn relocation_blocks(&self) -> Result<RelocationBlocks<'_>, PeError> {
        let Some(directory) = self.data_directory(DirectoryIndex::BaseReloc) else {
            return Ok(RelocationBlocks::new(0, &[]));
        };
        let (base, region) =
            self.range_at_rva(directory.rva, directory.size, "relocation directory")?;
        Ok(RelocationBlocks::new(base, region))
    }
}

/// A relocation vector with room for `count` entries. The count comes from the validated walk and the block iterator
/// bounds it by [`MAX_RELOCATION_ENTRIES`], so the collection never has to grow; a refused reservation is the typed
/// error, never an abort.
fn reserve_relocations(count: usize) -> Result<Vec<Relocation>, PeError> {
    let mut relocations = Vec::new();
    relocations
        .try_reserve_exact(count)
        .map_err(|_| PeError::Allocate {
            what: "relocation entries",
            bytes: count.saturating_mul(size_of::<Relocation>()),
        })?;
    Ok(relocations)
}

#[cfg(test)]
mod tests {
    use super::{MAX_RELOCATION_ENTRIES, RelocSummary, Relocation, reserve_relocations};
    use crate::test_builder::{full_directory_fixture, image_with_data, put_u16, put_u32};
    use crate::{DirectoryIndex, PeError, PeImage, Rva};

    fn image(data: &[u8]) -> Vec<u8> {
        image_with_data(data, &[(DirectoryIndex::BaseReloc, 0, data.len() as u32)])
    }

    /// Both views share the block walk and the entry validator, so a directory either rejects must be rejected by
    /// both with the same kind of error.
    fn assert_both_views_reject(image: &PeImage<'_>, expected: impl Fn(&PeError) -> bool) {
        for (view, error) in [
            ("summary", image.relocations().err()),
            ("listing", image.relocation_entries().err()),
        ] {
            let error =
                error.unwrap_or_else(|| panic!("{view} view accepted a rejected directory"));
            assert!(expected(&error), "{view} view returned {error:?}");
        }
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
    fn relocation_entries_list_every_entry_with_its_kind() {
        // Two blocks: block 1 has two DIR64 entries and an ABSOLUTE padding entry, block 2 one DIR64 entry and one
        // entry of a type only the loader can judge.
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0x1000);
        put_u32(&mut data, 4, 8 + 2 * 3);
        for (index, entry) in [0xA010u16, 0xA018, 0x0000].into_iter().enumerate() {
            put_u16(&mut data, 8 + 2 * index, entry);
        }
        put_u32(&mut data, 14, 0x2000);
        put_u32(&mut data, 18, 8 + 2 * 2);
        put_u16(&mut data, 22, 0xA008);
        put_u16(&mut data, 24, 0x3010);
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.relocation_entries().expect("entries parse"),
            [
                Relocation {
                    rva: Rva(0x1010),
                    kind: 10,
                },
                Relocation {
                    rva: Rva(0x1018),
                    kind: 10,
                },
                Relocation {
                    rva: Rva(0x1000),
                    kind: 0,
                },
                Relocation {
                    rva: Rva(0x2008),
                    kind: 10,
                },
                Relocation {
                    rva: Rva(0x2010),
                    kind: 3,
                },
            ]
        );
    }

    #[test]
    fn reloc_entry_rva_overflow_is_err() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0xFFFF_FFF0);
        put_u32(&mut data, 4, 8 + 2);
        put_u16(&mut data, 8, 0xA020);
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_both_views_reject(&image, |error| {
            matches!(
                error,
                PeError::Malformed {
                    what: "relocation entry RVA",
                    ..
                }
            )
        });
    }

    #[test]
    fn reloc_padding_entry_rva_overflow_is_err() {
        // ABSOLUTE padding is validated as strictly as a typed entry: its offset must not carry the page past 32 bits.
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0xFFFF_FFF0);
        put_u32(&mut data, 4, 8 + 2);
        put_u16(&mut data, 8, 0x0020);
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_both_views_reject(&image, |error| {
            matches!(
                error,
                PeError::Malformed {
                    what: "relocation entry RVA",
                    ..
                }
            )
        });
    }

    #[test]
    fn an_empty_relocation_block_is_valid() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0x1000);
        put_u32(&mut data, 4, 8);
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.relocations().expect("an empty block is valid"),
            RelocSummary {
                blocks: 1,
                entries: 0,
                dir64: 0,
            }
        );
        assert!(
            image
                .relocation_entries()
                .expect("listing is empty")
                .is_empty()
        );
    }

    #[test]
    fn relocation_block_size_errors_name_the_later_block() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0x1000);
        put_u32(&mut data, 4, 8);
        put_u32(&mut data, 8, 0x2000);
        put_u32(&mut data, 12, 4);
        let bytes = image(&data);
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.relocations().err(),
            Some(PeError::Malformed {
                what: "relocation block size",
                offset: raw + 8,
            })
        );
    }

    #[test]
    fn relocation_entry_errors_name_the_second_block() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0x1000);
        put_u32(&mut data, 4, 8);
        put_u32(&mut data, 8, 0xFFFF_FFF0);
        put_u32(&mut data, 12, 8 + 2 * 2);
        put_u16(&mut data, 16, 0);
        put_u16(&mut data, 18, 0x20);
        let bytes = image(&data);
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.relocations().err(),
            Some(PeError::Malformed {
                what: "relocation entry RVA",
                offset: raw + 8 + 8 + 2,
            })
        );
    }

    #[test]
    fn relocation_entry_errors_name_the_exact_entry() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0xFFFF_FFF0);
        put_u32(&mut data, 4, 8 + 2 * 2);
        put_u16(&mut data, 8, 0);
        put_u16(&mut data, 10, 0x20);
        let bytes = image(&data);
        let raw = PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.relocations().err(),
            Some(PeError::Malformed {
                what: "relocation entry RVA",
                offset: raw + 10,
            })
        );
    }

    #[test]
    fn reloc_entry_rva_at_the_top_of_the_space_is_accepted() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0xFFFF_F000);
        put_u32(&mut data, 4, 8 + 2 * 2);
        put_u16(&mut data, 8, 0xAFFF);
        put_u16(&mut data, 10, 0x0FFF);
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image
                .relocations()
                .expect("the summary accepts the last RVA")
                .dir64,
            1
        );
        assert_eq!(
            image
                .relocation_entries()
                .expect("the listing accepts the last RVA"),
            [
                Relocation {
                    rva: Rva(0xFFFF_FFFF),
                    kind: 10,
                },
                Relocation {
                    rva: Rva(0xFFFF_FFFF),
                    kind: 0,
                },
            ]
        );
    }

    #[test]
    fn relocation_entry_reservation_refusal_is_allocate() {
        assert_eq!(
            reserve_relocations(usize::MAX),
            Err(PeError::Allocate {
                what: "relocation entries",
                bytes: usize::MAX,
            })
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

            assert_both_views_reject(&image, |error| matches!(error, PeError::Malformed { .. }));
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

        assert_both_views_reject(&image, |error| matches!(error, PeError::Malformed { .. }));
    }

    #[test]
    fn reloc_block_with_odd_entry_bytes_is_err() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0x1000);
        put_u32(&mut data, 4, 11);
        put_u32(&mut data, 8, 0);
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_both_views_reject(&image, |error| matches!(error, PeError::Malformed { .. }));
    }

    #[test]
    fn trailing_partial_block_header_is_err() {
        let mut data = Vec::new();
        put_u32(&mut data, 0, 0x1000);
        put_u32(&mut data, 4, 8);
        put_u32(&mut data, 8, 0x2000);
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_both_views_reject(&image, |error| matches!(error, PeError::Truncated { .. }));
    }

    #[test]
    fn reloc_directory_outside_the_image_is_err() {
        let bytes = image_with_data(&[0u8; 16], &[(DirectoryIndex::BaseReloc, 0x10_000, 16)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_both_views_reject(&image, |error| {
            matches!(error, PeError::RvaOutOfBounds { .. })
        });
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn reloc_block_count_over_cap_is_err() {
        let blocks = (1usize << 20) + 1;
        let mut data = vec![0u8; 8 * blocks];
        for block in 0..blocks {
            put_u32(&mut data, 8 * block, 0x1000);
            put_u32(&mut data, 8 * block + 4, 8);
        }
        let bytes = image(&data);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let expected = Some(PeError::TooManyEntries {
            what: "relocation blocks",
            limit: 1 << 20,
        });
        assert_eq!(image.relocations().err(), expected);
        assert_eq!(image.relocation_entries().err(), expected);
    }

    /// A relocation directory holding `entries` type-0 padding entries in one block. Padding fills the table so the
    /// entry cap cannot be dodged by an all-`ABSOLUTE` block, which every other count ignores.
    fn padding_relocation_image(entries: usize) -> Vec<u8> {
        let len = 8 + 2 * entries;
        let mut data = vec![0u8; len];
        put_u32(&mut data, 0, 0x1000);
        put_u32(
            &mut data,
            4,
            u32::try_from(len).expect("the fixture fits in u32"),
        );
        image_with_data(
            &data,
            &[(
                DirectoryIndex::BaseReloc,
                0,
                u32::try_from(len).expect("the fixture fits in u32"),
            )],
        )
    }

    #[test]
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
    fn relocation_limit_counts_padding_in_both_views() {
        let at_limit = padding_relocation_image(MAX_RELOCATION_ENTRIES);
        let image = PeImage::parse(&at_limit).expect("the at-limit fixture parses");

        assert_eq!(
            image.relocations().expect("scanning accepts the limit"),
            RelocSummary {
                blocks: 1,
                entries: 0,
                dir64: 0,
            },
            "padding is excluded from the summary's own count"
        );
        let entries = image
            .relocation_entries()
            .expect("collection accepts the limit");
        assert_eq!(entries.len(), MAX_RELOCATION_ENTRIES);
        assert_eq!(
            (entries[0].kind, entries[MAX_RELOCATION_ENTRIES - 1].kind),
            (0, 0),
            "the table is filled with ABSOLUTE padding, which still consumes the cap"
        );

        let over = padding_relocation_image(MAX_RELOCATION_ENTRIES + 1);
        let image = PeImage::parse(&over).expect("the over-limit fixture parses");
        let expected = PeError::TooManyEntries {
            what: "relocation entries",
            limit: MAX_RELOCATION_ENTRIES,
        };
        assert_eq!(image.relocations().err(), Some(expected));
        assert_eq!(image.relocation_entries().err(), Some(expected));
    }
}
