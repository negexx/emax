use std::fmt;

use crate::error::PeError;
use crate::headers::{self, DataDirectory, DirectoryIndex, Headers, Rva};
use crate::read::{NameBudget, slice_at};
use crate::sections::{self, Section};

/// Longest name any directory parser accepts, not counting the NUL.
const MAX_NAME_LEN: usize = 4096;

/// A parsed PE32+ image borrowing its bytes. Parsing validates the headers, the section table and the raw-data bounds; directory contents are parsed on demand.
pub struct PeImage<'a> {
    bytes: &'a [u8],
    headers: Headers,
    directories: Vec<DataDirectory>,
    sections: Vec<Section>,
    /// End of the RVA range that maps to the headers: `SizeOfHeaders`, capped by the file and by the lowest section.
    header_end: u64,
}

impl<'a> PeImage<'a> {
    /// Parses a PE32+ x64 image. Malformed or truncated input returns `Err`; it never panics.
    ///
    /// ```
    /// let bytes: &[u8] = &[];
    /// assert!(emax_pe::PeImage::parse(bytes).is_err());
    /// ```
    pub fn parse(bytes: &'a [u8]) -> Result<Self, PeError> {
        let parsed = headers::parse(bytes)?;
        let sections = sections::parse_table(bytes, parsed.section_table, parsed.section_count)?;
        let header_end = mapped_header_end(bytes.len(), parsed.headers.size_of_headers, &sections);
        Ok(Self {
            bytes,
            headers: parsed.headers,
            directories: parsed.directories,
            sections,
            header_end,
        })
    }

    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    pub fn headers(&self) -> &Headers {
        &self.headers
    }

    pub fn sections(&self) -> &[Section] {
        &self.sections
    }

    /// Maps `[rva, rva + len)` to a file offset.
    ///
    /// For `len > 0` the whole range must lie in one section's mapped file bytes (`Section::mapped_size`), or in the headers below the
    /// effective header end. For `len == 0`, a range that sits anywhere in a mapped range, or exactly at its end, maps
    /// to the matching offset. Sections with no raw size or with `PointerToRawData` 0 map nothing. When two sections'
    /// virtual ranges overlap, the first section in the table wins.
    pub fn rva_to_offset(&self, rva: Rva, len: u32) -> Option<usize> {
        let start = u64::from(rva.0);
        let end = start.checked_add(u64::from(len))?;
        if start < self.header_end {
            return if end <= self.header_end {
                usize::try_from(start).ok()
            } else {
                None
            };
        }
        if let Some(section) = self
            .sections
            .iter()
            .find(|section| section_maps(section, start, end))
        {
            let relative = start.checked_sub(u64::from(section.virtual_address.0))?;
            let offset = u64::from(section.raw_offset).checked_add(relative)?;
            return usize::try_from(offset).ok();
        }
        if start == self.header_end && len == 0 {
            return usize::try_from(start).ok();
        }
        None
    }

    /// The file offset and the contiguous file-backed bytes from `rva` to the end of its section (or of the headers).
    /// `None` when `rva` is not file-backed. A table walked through this slice can never leave its section.
    pub(crate) fn mapped_tail(&self, rva: Rva) -> Option<(usize, &'a [u8])> {
        let start = u64::from(rva.0);
        let (offset, end) = if start < self.header_end {
            (start, self.header_end)
        } else {
            let end = start.checked_add(1)?;
            let section = self
                .sections
                .iter()
                .find(|section| section_maps(section, start, end))?;
            let relative = start.checked_sub(u64::from(section.virtual_address.0))?;
            let offset = u64::from(section.raw_offset).checked_add(relative)?;
            let end =
                u64::from(section.raw_offset).checked_add(u64::from(section.mapped_size()))?;
            (offset, end)
        };
        let offset = usize::try_from(offset).ok()?;
        let tail = self.bytes.get(offset..usize::try_from(end).ok()?)?;
        Some((offset, tail))
    }

    /// Like `mapped_tail`, but a typed error for an RVA that is not file-backed.
    pub(crate) fn table_at(&self, rva: Rva) -> Result<(usize, &'a [u8]), PeError> {
        self.mapped_tail(rva)
            .ok_or(PeError::RvaOutOfBounds { rva: rva.0 })
    }

    /// Borrows exactly `len` file bytes at `rva`, with their file offset. The whole range must be file-backed.
    pub(crate) fn range_at_rva(
        &self,
        rva: Rva,
        len: u32,
        what: &'static str,
    ) -> Result<(usize, &'a [u8]), PeError> {
        let offset = self
            .rva_to_offset(rva, len)
            .ok_or(PeError::RvaOutOfBounds { rva: rva.0 })?;
        Ok((offset, slice_at(self.bytes, offset, len as usize, what)?))
    }

    /// Like `range_at_rva`, without the offset.
    pub(crate) fn bytes_at_rva(
        &self,
        rva: Rva,
        len: u32,
        what: &'static str,
    ) -> Result<&'a [u8], PeError> {
        self.range_at_rva(rva, len, what).map(|(_, bytes)| bytes)
    }

    /// Reads a NUL-terminated name of at most `MAX_NAME_LEN` bytes and charges its length to `budget`. A name that
    /// runs to the end of its section, or past the cap, without a NUL is `Malformed`, and so is an RVA inside the
    /// headers, which no real table points a name at.
    pub(crate) fn name_at(
        &self,
        rva: Rva,
        what: &'static str,
        budget: &mut NameBudget,
    ) -> Result<String, PeError> {
        if u64::from(rva.0) < self.header_end {
            return Err(PeError::Malformed {
                what,
                offset: rva.0 as usize,
            });
        }
        let (offset, tail) = self.table_at(rva)?;
        let window = tail.get(..tail.len().min(MAX_NAME_LEN + 1)).unwrap_or(tail);
        let length = window
            .iter()
            .position(|&byte| byte == 0)
            .ok_or(PeError::Malformed { what, offset })?;
        budget.spend(length)?;
        let name = window.get(..length).unwrap_or_default();
        Ok(String::from_utf8_lossy(name).into_owned())
    }

    /// Returns the directory at `index`, or `None` when it is not declared or is empty (zero RVA and size).
    pub fn data_directory(&self, index: DirectoryIndex) -> Option<DataDirectory> {
        self.directories
            .get(index as usize)
            .copied()
            .filter(|directory| directory.rva.0 != 0 || directory.size != 0)
    }
}

impl fmt::Debug for PeImage<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeImage")
            .field("len", &self.bytes.len())
            .field("headers", &self.headers)
            .field("sections", &self.sections)
            .finish_non_exhaustive()
    }
}

/// The headers map to their own offsets only below the first section. Without the section cap, a bogus
/// `SizeOfHeaders` could shadow a section that starts lower in the image.
fn mapped_header_end(file_len: usize, size_of_headers: u32, sections: &[Section]) -> u64 {
    let lowest_section_va = sections
        .iter()
        .map(|section| u64::from(section.virtual_address.0))
        .filter(|&va| va != 0)
        .min()
        .unwrap_or(u64::MAX);
    u64::from(size_of_headers)
        .min(file_len as u64)
        .min(lowest_section_va)
}

/// True when `[start, end)` lies in the section's mapped file bytes (`Section::mapped_size`), or ends exactly at their
/// end (a zero-length range there is valid). Neither `VirtualSize` past `SizeOfRawData` (no file bytes) nor raw bytes
/// past `VirtualSize` (never mapped) are included.
fn section_maps(section: &Section, start: u64, end: u64) -> bool {
    if section.mapped_size() == 0 || section.raw_offset == 0 {
        return false;
    }
    let virtual_address = u64::from(section.virtual_address.0);
    let Some(raw_backed_end) = virtual_address.checked_add(u64::from(section.mapped_size())) else {
        return false;
    };
    (virtual_address..=raw_backed_end).contains(&start) && end <= raw_backed_end
}

#[cfg(test)]
mod tests {
    use super::PeImage;
    use crate::test_builder::{
        NT_OFFSET, PeBuilder, SECTION_TABLE_OFFSET, SIZE_OF_HEADERS_AT, header_field_spans, patch,
    };
    use crate::{DataDirectory, DirectoryIndex, PeError, Rva};

    const ALL_DIRECTORIES: [DirectoryIndex; 11] = [
        DirectoryIndex::Export,
        DirectoryIndex::Import,
        DirectoryIndex::Resource,
        DirectoryIndex::Exception,
        DirectoryIndex::Security,
        DirectoryIndex::BaseReloc,
        DirectoryIndex::Debug,
        DirectoryIndex::Tls,
        DirectoryIndex::LoadConfig,
        DirectoryIndex::Iat,
        DirectoryIndex::DelayImport,
    ];

    /// Two sections (code, then data with a virtual tail) and three data directories.
    fn two_section_image() -> Vec<u8> {
        PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
            .section(".data", 0x2000, &[0x11; 0x10], 0x100)
            .directory(DirectoryIndex::Export as usize, 0x2000, 0x10)
            .directory(DirectoryIndex::Import as usize, 0x2010, 0x28)
            .directory(DirectoryIndex::Tls as usize, 0x2040, 0x28)
            .build()
    }

    /// Calls every accessor and maps RVAs at header, section and virtual-tail boundaries. A panic fails the calling test.
    fn exercise(image: &PeImage<'_>) {
        let _ = format!("{image:?}");
        let _ = image.bytes();
        let _ = image.headers();
        let _ = image.sections();
        for index in ALL_DIRECTORIES {
            let _ = image.data_directory(index);
        }
        let mut rvas = vec![0, u32::MAX, image.headers().size_of_headers];
        for section in image.sections() {
            let va = section.virtual_address.0;
            rvas.extend([
                va,
                va.saturating_sub(1),
                va.saturating_add(section.raw_size),
                va.saturating_add(section.raw_size).saturating_sub(1),
                va.saturating_add(section.virtual_size),
            ]);
        }
        for rva in rvas {
            for len in [0, 1, 0x10, u32::MAX] {
                let _ = image.rva_to_offset(Rva(rva), len);
            }
        }
    }

    #[test]
    fn parses_minimal_pe32plus() {
        let bytes = PeBuilder::new()
            .image_base(0x1_4000_0000)
            .entry_rva(0x1000)
            .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
            .section(".data", 0x2000, &[0x11; 0x10], 0x100)
            .build();

        let image = PeImage::parse(&bytes).expect("minimal PE32+ image parses");

        assert_eq!(image.headers().machine, 0x8664);
        assert_eq!(image.headers().image_base, 0x1_4000_0000);
        assert_eq!(image.headers().entry_rva, Rva(0x1000));
        let names: Vec<&str> = image.sections().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [".text", ".data"]);
    }

    #[test]
    fn rejects_bad_dos_magic() {
        let mut bytes = two_section_image();
        patch(&mut bytes, 0, b"ZM");

        assert_eq!(PeImage::parse(&bytes).err(), Some(PeError::BadDosMagic));
    }

    #[test]
    fn rejects_bad_nt_signature() {
        let mut bytes = two_section_image();
        patch(&mut bytes, NT_OFFSET, b"XX\0\0");

        assert_eq!(PeImage::parse(&bytes).err(), Some(PeError::BadNtSignature));
    }

    #[test]
    fn rejects_e_lfanew_past_eof() {
        let mut bytes = two_section_image();
        patch(&mut bytes, 0x3C, &0xFFFF_FFF0u32.to_le_bytes());

        assert!(matches!(
            PeImage::parse(&bytes),
            Err(PeError::Truncated { .. })
        ));
    }

    #[test]
    fn rejects_pe32_optional_header() {
        let bytes = PeBuilder::new()
            .optional_magic(0x10B)
            .section(".text", 0x1000, &[0xC3; 0x10], 0x10)
            .build();

        assert_eq!(
            PeImage::parse(&bytes).err(),
            Some(PeError::NotPe32Plus(0x10B))
        );
    }

    #[test]
    fn rejects_non_amd64() {
        let bytes = PeBuilder::new()
            .machine(0x14C)
            .section(".text", 0x1000, &[0xC3; 0x10], 0x10)
            .build();

        assert_eq!(
            PeImage::parse(&bytes).err(),
            Some(PeError::UnsupportedMachine(0x14C))
        );
    }

    #[test]
    fn rejects_optional_header_shorter_than_fixed_part() {
        let mut bytes = two_section_image();
        patch(&mut bytes, NT_OFFSET + 20, &100u16.to_le_bytes());

        assert_eq!(
            PeImage::parse(&bytes).err(),
            Some(PeError::Malformed {
                what: "optional header size",
                offset: NT_OFFSET + 20,
            })
        );
    }

    #[test]
    fn trimmed_optional_header_limits_directory_count() {
        let bytes = PeBuilder::new()
            .optional_len(112 + 8 * 3)
            .declared_directories(16)
            .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
            .section(".data", 0x2000, &[0x11; 0x10], 0x100)
            .directory(DirectoryIndex::Export as usize, 0x2000, 0x10)
            .directory(DirectoryIndex::Import as usize, 0x2010, 0x28)
            // Slot 9 falls inside the section table once the optional header is trimmed. Reading it would return
            // section bytes, so `None` shows the count was capped at 3.
            .directory(DirectoryIndex::Tls as usize, 0x2040, 0x28)
            .build();

        let image = PeImage::parse(&bytes).expect("trimmed optional header is accepted");

        let names: Vec<&str> = image.sections().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [".text", ".data"]);
        assert_eq!(
            image.data_directory(DirectoryIndex::Import),
            Some(DataDirectory {
                rva: Rva(0x2010),
                size: 0x28,
            })
        );
        assert_eq!(image.data_directory(DirectoryIndex::Tls), None);
    }

    #[test]
    fn truncated_at_every_offset_never_panics() {
        let minimal = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x10], 0x10)
            .build();
        for bytes in [minimal, two_section_image()] {
            PeImage::parse(&bytes).expect("full image parses");
            for len in 0..=bytes.len() {
                if let Ok(image) = PeImage::parse(&bytes[..len]) {
                    exercise(&image);
                }
            }
        }
    }

    #[test]
    fn hostile_header_fields_never_panic() {
        let bytes = two_section_image();
        for span in header_field_spans(2) {
            for value in [0u64, 0x7FFF_FFFF, 0xFFFF_FFFF] {
                let mut mutated = bytes.clone();
                patch(&mut mutated, span.at, &value.to_le_bytes()[..span.len]);
                if let Ok(image) = PeImage::parse(&mutated) {
                    exercise(&image);
                }
            }
            for offset in 0..span.len {
                let mut mutated = bytes.clone();
                mutated[span.at + offset] ^= 0xFF;
                if let Ok(image) = PeImage::parse(&mutated) {
                    exercise(&image);
                }
            }
        }
    }

    #[test]
    fn debug_output_is_bounded_for_large_images() {
        let raw = vec![0xC3u8; 1 << 20];
        let bytes = PeBuilder::new()
            .section(".text", 0x1000, &raw, 1 << 20)
            .build();
        let image = PeImage::parse(&bytes).expect("1 MiB image parses");

        assert!(format!("{image:?}").len() < 4096);
    }

    #[test]
    fn rejects_section_count_over_cap() {
        let mut builder = PeBuilder::new();
        for index in 0..97 {
            builder = builder.section(&format!(".s{index}"), 0x1000 * (index + 1), &[], 0x10);
        }

        assert_eq!(
            PeImage::parse(&builder.build()).err(),
            Some(PeError::TooManySections(97))
        );
    }

    #[test]
    fn accepts_exactly_96_sections() {
        let mut builder = PeBuilder::new();
        for index in 0..96 {
            builder = builder.section(&format!(".s{index}"), 0x1000 * (index + 1), &[], 0x10);
        }

        let bytes = builder.build();
        let image = PeImage::parse(&bytes).expect("96 sections is within the cap");

        assert_eq!(image.sections().len(), 96);
    }

    #[test]
    fn rejects_section_raw_data_past_eof() {
        let bytes = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x30], 0x30)
            .build();
        let short = &bytes[..bytes.len() - 8];

        assert!(matches!(
            PeImage::parse(short),
            Err(PeError::Truncated {
                what: "section raw data",
                ..
            })
        ));
    }

    #[test]
    fn rejects_overlapping_section_raw_data() {
        let mut bytes = two_section_image();
        let first_raw_offset =
            PeImage::parse(&bytes).expect("fixture parses").sections()[0].raw_offset;
        patch(
            &mut bytes,
            SECTION_TABLE_OFFSET + 40 + 20,
            &first_raw_offset.to_le_bytes(),
        );

        assert_eq!(
            PeImage::parse(&bytes).err(),
            Some(PeError::Malformed {
                what: "overlapping section raw data",
                offset: first_raw_offset as usize,
            })
        );
    }

    #[test]
    fn section_without_file_backing_maps_to_none() {
        let mut bytes = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x10], 0x10)
            .build();
        patch(&mut bytes, SECTION_TABLE_OFFSET + 20, &0u32.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(image.rva_to_offset(Rva(0x1000), 4), None);
    }

    #[test]
    fn rva_maps_inside_raw_data() {
        let bytes = two_section_image();
        let image = PeImage::parse(&bytes).expect("fixture parses");
        let text_raw = image.sections()[0].raw_offset as usize;

        let offset = image
            .rva_to_offset(Rva(0x1004), 8)
            .expect("range lies in .text raw data");

        assert_eq!(offset, text_raw + 4);
        assert_eq!(bytes[offset], 0xC3);
    }

    #[test]
    fn rva_inside_headers_maps_to_identity_offsets() {
        let bytes = two_section_image();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(image.rva_to_offset(Rva(0), 0x10), Some(0));
        assert_eq!(image.rva_to_offset(Rva(0x1F0), 0x20), None);
    }

    #[test]
    fn rva_exactly_at_header_end_maps_only_for_zero_length() {
        let bytes = two_section_image();
        let image = PeImage::parse(&bytes).expect("fixture parses");
        let header_end = image.headers().size_of_headers;

        assert_eq!(
            image.rva_to_offset(Rva(header_end), 0),
            Some(header_end as usize)
        );
        assert_eq!(image.rva_to_offset(Rva(header_end), 1), None);
    }

    #[test]
    fn size_of_headers_beyond_first_section_does_not_shadow_it() {
        let mut bytes = PeBuilder::new()
            .section(".text", 0x400, &[0xC3; 0x400], 0x400)
            .build();
        patch(&mut bytes, SIZE_OF_HEADERS_AT, &0x1000u32.to_le_bytes());
        let image = PeImage::parse(&bytes).expect("fixture parses");
        let text_raw = image.sections()[0].raw_offset as usize;

        assert_eq!(image.rva_to_offset(Rva(0x400), 4), Some(text_raw));
        assert_eq!(bytes[text_raw], 0xC3);
        assert_eq!(image.rva_to_offset(Rva(0x3F0), 0x10), Some(0x3F0));
    }

    #[test]
    fn rva_in_virtual_tail_maps_to_none() {
        let bytes = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x10], 0x100)
            .section(".data", 0x2000, &[0x11; 0x10], 0x10)
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(image.rva_to_offset(Rva(0x1000), 0x10).is_some());
        assert_eq!(image.rva_to_offset(Rva(0x1010), 1), None);
        assert_eq!(image.rva_to_offset(Rva(0x1080), 4), None);
    }

    #[test]
    fn rva_range_crossing_section_end_is_none() {
        let bytes = two_section_image();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(image.rva_to_offset(Rva(0x1028), 8).is_some());
        assert_eq!(image.rva_to_offset(Rva(0x1028), 9), None);
        assert_eq!(image.rva_to_offset(Rva(0x1020), 0x40), None);
    }

    #[test]
    fn rva_exactly_at_section_end_maps_only_for_zero_length() {
        let bytes = two_section_image();
        let image = PeImage::parse(&bytes).expect("fixture parses");
        let text_raw = image.sections()[0].raw_offset as usize;

        assert_eq!(image.rva_to_offset(Rva(0x1030), 0), Some(text_raw + 0x30));
        assert_eq!(image.rva_to_offset(Rva(0x1030), 1), None);
    }

    #[test]
    fn zero_length_range_is_some_only_inside_a_mapped_range() {
        let bytes = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
            .section(".bss", 0x2000, &[], 0x100)
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");
        let text_raw = image.sections()[0].raw_offset as usize;

        assert_eq!(image.rva_to_offset(Rva(0x1004), 0), Some(text_raw + 4));
        assert_eq!(image.rva_to_offset(Rva(0x3000), 0), None);
        // A section with no raw bytes maps nothing, not even its start.
        assert_eq!(image.rva_to_offset(Rva(0x2000), 0), None);
    }

    #[test]
    fn sections_in_descending_rva_order_map_to_their_own_raw_data() {
        let bytes = PeBuilder::new()
            .section(".data", 0x2000, &[0x11; 0x10], 0x10)
            .section(".text", 0x1000, &[0xC3; 0x30], 0x30)
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");
        let data_raw = image.sections()[0].raw_offset as usize;
        let text_raw = image.sections()[1].raw_offset as usize;

        let names: Vec<&str> = image.sections().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [".data", ".text"]);
        assert_eq!(image.rva_to_offset(Rva(0x2000), 4), Some(data_raw));
        assert_eq!(image.rva_to_offset(Rva(0x1010), 4), Some(text_raw + 0x10));
        assert_eq!(bytes[text_raw + 0x10], 0xC3);
    }

    #[test]
    fn virtual_size_below_raw_size_limits_the_mapped_span() {
        let bytes = PeBuilder::new()
            .section(".a", 0x1000, &[0x11; 0x3000], 0x100)
            .section(".b", 0x2000, &[0x22; 0x10], 0x10)
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");
        let a_raw = image.sections()[0].raw_offset as usize;
        let b_raw = image.sections()[1].raw_offset as usize;

        let offset = image
            .rva_to_offset(Rva(0x2000), 4)
            .expect("0x2000 is section B's first byte");
        assert_eq!(offset, b_raw);
        assert_eq!(bytes[offset], 0x22);
        assert_eq!(image.rva_to_offset(Rva(0x10FC), 4), Some(a_raw + 0xFC));
        assert_eq!(image.rva_to_offset(Rva(0x10FD), 4), None);
        assert_eq!(image.rva_to_offset(Rva(0x1100), 1), None);
        let (_, tail) = image.mapped_tail(Rva(0x1000)).expect("A is mapped");
        assert_eq!(tail.len(), 0x100);
    }

    #[test]
    fn zero_virtual_size_maps_the_whole_raw_size() {
        let bytes = PeBuilder::new()
            .section(".a", 0x1000, &[0x11; 0x40], 0)
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");
        let a_raw = image.sections()[0].raw_offset as usize;

        assert_eq!(image.rva_to_offset(Rva(0x1000), 0x40), Some(a_raw));
        assert_eq!(image.rva_to_offset(Rva(0x1000), 0x41), None);
    }

    #[test]
    fn section_name_trims_nuls() {
        let bytes = PeBuilder::new()
            .section("text", 0x1000, &[0xC3; 4], 4)
            .section("12345678", 0x2000, &[0x11; 4], 4)
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        let names: Vec<&str> = image.sections().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["text", "12345678"]);
    }

    #[test]
    fn section_name_stops_at_first_nul() {
        let bytes = PeBuilder::new()
            .section("a\0bc", 0x1000, &[0xC3; 4], 4)
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(image.sections()[0].name, "a");
    }

    #[test]
    fn section_flags_and_declared_raw_size_come_from_the_header() {
        let bytes = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
            .section_characteristics(0x6000_0020)
            .section_raw_size(0x10)
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");
        let text = &image.sections()[0];
        let text_raw = text.raw_offset as usize;

        assert_eq!(text.characteristics, 0x6000_0020);
        assert_eq!(text.raw_size, 0x10);
        assert_eq!(image.rva_to_offset(Rva(0x100F), 1), Some(text_raw + 0xF));
        assert_eq!(image.rva_to_offset(Rva(0x1010), 1), None);
    }

    #[test]
    fn data_directory_respects_declared_count_and_zero_entries() {
        let bytes = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
            .declared_directories(3)
            .directory(DirectoryIndex::Export as usize, 0x2000, 0x10)
            .directory(DirectoryIndex::Import as usize, 0, 0)
            .directory(DirectoryIndex::Tls as usize, 0x2040, 0x28)
            .build();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.data_directory(DirectoryIndex::Export),
            Some(DataDirectory {
                rva: Rva(0x2000),
                size: 0x10,
            })
        );
        assert_eq!(image.data_directory(DirectoryIndex::Import), None);
        assert_eq!(image.data_directory(DirectoryIndex::Tls), None);
    }

    #[test]
    fn declared_directory_count_is_capped_at_16() {
        let bytes = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
            .declared_directories(20)
            .directory(DirectoryIndex::Tls as usize, 0x2040, 0x28)
            .build();
        let image = PeImage::parse(&bytes).expect("a count above 16 is capped, not rejected");

        assert_eq!(
            image.data_directory(DirectoryIndex::Tls),
            Some(DataDirectory {
                rva: Rva(0x2040),
                size: 0x28,
            })
        );
    }
}
