use std::fmt;

use emax_core::TitleVa;

use crate::error::PeError;
use crate::headers::{self, DataDirectory, DirectoryIndex, Headers, Rva};
use crate::read::{NameBudget, slice_at};
use crate::sections::{self, Section};

/// Longest name any directory parser accepts, not counting the NUL.
const MAX_NAME_LEN: usize = 4096;

/// Longest prefix [`PePrefix::parse`] accepts. The loader reads at most this much before it reserves the image, so
/// every header and the complete section table must fit.
pub const MAX_PREFIX_BYTES: usize = 64 << 10;

/// Largest file and, independently, largest mapped image the loader accepts.
pub const MAX_IMAGE_BYTES: u64 = 2 << 30;

/// One section's span in the mapped image, rounded out to the protection page on both ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageSpan {
    /// The first page the section occupies.
    pub start: Rva,
    /// One past the last page the section occupies.
    pub end: Rva,
}

/// The validated virtual layout of an image, shared by the bounded prefix and the complete file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageLayout {
    /// `ImageBase`: the preferred address the section spans below are relative to.
    pub preferred_base: TitleVa,
    /// `SizeOfImage`: non-zero, section-aligned and no larger than [`MAX_IMAGE_BYTES`].
    pub image_len: u32,
    /// `SizeOfHeaders`: inside the image and covering the whole section table.
    pub headers_len: u32,
    pub stack_reserve: u64,
    pub stack_commit: u64,
    pub heap_reserve: u64,
    pub heap_commit: u64,
    /// Every section's page-rounded span, in section-table order. No two non-empty spans overlap.
    pub sections: Vec<PageSpan>,
}

/// `IMAGE_OPTIONAL_HEADER64` fields named by a layout error, relative to the optional header. `SizeOfImage`,
/// `SizeOfHeaders` and `SectionAlignment` respectively.
const SIZE_OF_IMAGE_FROM_OPTIONAL: usize = 56;
const SIZE_OF_HEADERS_FROM_OPTIONAL: usize = 60;
const SECTION_ALIGNMENT_FROM_OPTIONAL: usize = 32;
/// Section-header fields named by a layout error, relative to that header.
const VIRTUAL_SIZE_FROM_SECTION: usize = 8;
const VIRTUAL_ADDRESS_FROM_SECTION: usize = 12;
/// The protection granularity: `VirtualProtect` rounds every span out to whole pages of this size.
const PAGE_SIZE: u64 = 0x1000;
const SECTION_HEADER_LEN: usize = 40;

/// A bounded prefix of a PE32+ file: its headers and complete section table, without any section's raw data.
///
/// This is the parser the complete image also uses, so the validated headers and section table can be compared against
/// the full file before it is committed.
#[derive(Debug, Clone)]
pub struct PePrefix {
    headers: Headers,
    directories: Vec<DataDirectory>,
    sections: Vec<Section>,
    optional_at: usize,
    section_table: usize,
}

impl PePrefix {
    /// Parses at most [`MAX_PREFIX_BYTES`] of a PE32+ x64 image. The headers and the whole section table must fit; raw
    /// section data is not read and its file bounds are validated by [`PeImage::parse`].
    pub fn parse(bytes: &[u8]) -> Result<Self, PeError> {
        if bytes.len() as u64 > MAX_PREFIX_BYTES as u64 {
            return Err(PeError::PrefixTooLarge {
                size: bytes.len() as u64,
                limit: MAX_PREFIX_BYTES,
            });
        }
        Self::parse_unbounded(bytes)
    }

    /// The prefix parser without the prefix cap, so the complete parse can share it on any file the image cap allows.
    fn parse_unbounded(bytes: &[u8]) -> Result<Self, PeError> {
        let parsed = headers::parse(bytes)?;
        let sections = sections::parse_table(bytes, parsed.section_table, parsed.section_count)?;
        Ok(Self {
            headers: parsed.headers,
            directories: parsed.directories,
            sections,
            optional_at: parsed.optional_at,
            section_table: parsed.section_table,
        })
    }

    pub fn headers(&self) -> &Headers {
        &self.headers
    }

    pub fn sections(&self) -> &[Section] {
        &self.sections
    }

    /// Returns the directory at `index`, or `None` when it is not declared or is empty.
    pub fn data_directory(&self, index: DirectoryIndex) -> Option<DataDirectory> {
        self.directories
            .get(index as usize)
            .copied()
            .filter(|directory| directory.rva.0 != 0 || directory.size != 0)
    }

    /// Validates the shared image extent and section layout.
    pub fn layout(&self) -> Result<ImageLayout, PeError> {
        layout_of(
            &self.headers,
            &self.sections,
            self.optional_at,
            self.section_table,
        )
    }
}

/// Validates and describes the virtual layout every consumer must agree on.
fn layout_of(
    headers: &Headers,
    sections: &[Section],
    optional_at: usize,
    section_table: usize,
) -> Result<ImageLayout, PeError> {
    let alignment = headers.section_alignment;
    if !alignment.is_power_of_two() || alignment < PAGE_SIZE as u32 {
        return Err(PeError::Malformed {
            what: "section alignment",
            offset: optional_at + SECTION_ALIGNMENT_FROM_OPTIONAL,
        });
    }
    let image_len = headers.size_of_image;
    if image_len == 0 {
        return Err(PeError::Malformed {
            what: "size of image",
            offset: optional_at + SIZE_OF_IMAGE_FROM_OPTIONAL,
        });
    }
    if u64::from(image_len) > MAX_IMAGE_BYTES {
        return Err(PeError::ImageTooLarge {
            size: u64::from(image_len),
            limit: MAX_IMAGE_BYTES,
        });
    }
    if !image_len.is_multiple_of(alignment) {
        return Err(PeError::Malformed {
            what: "size of image alignment",
            offset: optional_at + SIZE_OF_IMAGE_FROM_OPTIONAL,
        });
    }
    let headers_len = headers.size_of_headers;
    if headers_len > image_len {
        return Err(PeError::Malformed {
            what: "size of image below headers",
            offset: optional_at + SIZE_OF_HEADERS_FROM_OPTIONAL,
        });
    }
    let table_end = section_table
        .checked_add(SECTION_HEADER_LEN * sections.len())
        .ok_or(PeError::Malformed {
            what: "size of headers",
            offset: optional_at + SIZE_OF_HEADERS_FROM_OPTIONAL,
        })?;
    if usize::try_from(headers_len).map_or(true, |headers_len| headers_len < table_end) {
        return Err(PeError::Malformed {
            what: "size of headers below the section table",
            offset: optional_at + SIZE_OF_HEADERS_FROM_OPTIONAL,
        });
    }

    let mut spans = Vec::with_capacity(sections.len());
    for (index, section) in sections.iter().enumerate() {
        let header_at = section_table + SECTION_HEADER_LEN * index;
        if section.virtual_address.0 % alignment != 0 {
            return Err(PeError::Malformed {
                what: "section virtual address",
                offset: header_at + VIRTUAL_ADDRESS_FROM_SECTION,
            });
        }
        let start = u64::from(section.virtual_address.0);
        let span = u64::from(section.virtual_span());
        let end = start.checked_add(span).ok_or(PeError::Malformed {
            what: "section virtual span",
            offset: header_at + VIRTUAL_SIZE_FROM_SECTION,
        })?;
        if end > u64::from(image_len) {
            return Err(PeError::Malformed {
                what: "size of image below section",
                offset: header_at + VIRTUAL_SIZE_FROM_SECTION,
            });
        }
        if span > 0 && start < u64::from(headers_len) {
            return Err(PeError::Malformed {
                what: "section below headers",
                offset: header_at + VIRTUAL_ADDRESS_FROM_SECTION,
            });
        }
        spans.push(PageSpan {
            start: Rva(page_start(start)),
            end: Rva(page_end(end)),
        });
    }

    // Protection applies per section over whole pages, so a page shared by two sections makes the later protection
    // win over the earlier: reject that conflict before it can invalidate an executable check. Empty spans are
    // filtered out: a loader skips them too, so an empty section can neither own a page nor stand between two spans
    // that do. The sweep tracks the farthest end of every span seen, so a short span nested inside a long earlier one
    // is still caught.
    let mut order: Vec<usize> = (0..spans.len())
        .filter(|&index| spans[index].start < spans[index].end)
        .collect();
    order.sort_by_key(|&index| spans[index].start);
    let mut farthest_end: Option<Rva> = None;
    for &index in &order {
        let span = spans[index];
        if farthest_end.is_some_and(|end| end > span.start) {
            return Err(PeError::Malformed {
                what: "overlapping section virtual spans",
                offset: section_table + SECTION_HEADER_LEN * index + VIRTUAL_ADDRESS_FROM_SECTION,
            });
        }
        farthest_end = Some(farthest_end.map_or(span.end, |end| end.max(span.end)));
    }

    Ok(ImageLayout {
        preferred_base: headers.preferred_base,
        image_len,
        headers_len,
        stack_reserve: headers.size_of_stack_reserve,
        stack_commit: headers.size_of_stack_commit,
        heap_reserve: headers.size_of_heap_reserve,
        heap_commit: headers.size_of_heap_commit,
        sections: spans,
    })
}

/// `address` rounded down to the page containing it.
fn page_start(address: u64) -> u32 {
    address as u32 & !(PAGE_SIZE as u32 - 1)
}

/// One past the last page containing a byte below `end`, rounded up.
fn page_end(end: u64) -> u32 {
    let page = (end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    page as u32
}

/// A parsed PE32+ image borrowing its bytes. Parsing validates the headers, the section table and the raw-data bounds; directory contents are parsed on demand.
pub struct PeImage<'a> {
    bytes: &'a [u8],
    headers: Headers,
    directories: Vec<DataDirectory>,
    sections: Vec<Section>,
    optional_at: usize,
    section_table: usize,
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
        let prefix = PePrefix::parse_unbounded(bytes)?;
        sections::validate_file_backing(bytes, &prefix.sections)?;
        let header_end = mapped_header_end(
            bytes.len(),
            prefix.headers.size_of_headers,
            &prefix.sections,
        );
        Ok(Self {
            bytes,
            headers: prefix.headers,
            directories: prefix.directories,
            sections: prefix.sections,
            optional_at: prefix.optional_at,
            section_table: prefix.section_table,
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

    /// Validates the image's extent and section layout, from the same shared check [`PePrefix::layout`] runs.
    pub fn layout(&self) -> Result<ImageLayout, PeError> {
        layout_of(
            &self.headers,
            &self.sections,
            self.optional_at,
            self.section_table,
        )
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
    use super::{MAX_NAME_LEN, PageSpan, PeImage, PePrefix};
    use crate::read::NameBudget;
    use crate::test_builder::{
        HEAP_COMMIT_AT, HEAP_RESERVE_AT, NT_OFFSET, PeBuilder, SECTION_TABLE_OFFSET,
        SIZE_OF_HEADERS_AT, SIZE_OF_IMAGE_AT, STACK_COMMIT_AT, STACK_RESERVE_AT,
        header_field_spans, patch,
    };
    use crate::{DataDirectory, DirectoryIndex, MAX_IMAGE_BYTES, PeError, Rva, TitleVa};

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
        assert_eq!(image.headers().preferred_base, TitleVa::new(0x1_4000_0000));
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
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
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
    #[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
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
    fn mapped_tail_starts_at_a_section_at_the_header_end() {
        let bytes = PeBuilder::new().section(".hdr", 0x200, b"abc\0", 4).build();
        let image = PeImage::parse(&bytes).expect("fixture parses");
        let raw = image.sections()[0].raw_offset as usize;

        assert_eq!(image.mapped_tail(Rva(0x200)), Some((raw, &b"abc\0"[..])));
    }

    #[test]
    fn names_start_at_the_header_end_and_not_one_byte_below() {
        let bytes = PeBuilder::new().section(".hdr", 0x200, b"abc\0", 4).build();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.name_at(Rva(0x200), "name", &mut NameBudget::new()),
            Ok("abc".to_owned())
        );
        assert_eq!(
            image.name_at(Rva(0x1FF), "name", &mut NameBudget::new()),
            Err(PeError::Malformed {
                what: "name",
                offset: 0x1FF,
            })
        );
    }

    #[test]
    fn name_length_cap_is_inclusive() {
        for (length, expected) in [
            (MAX_NAME_LEN, Ok("a".repeat(MAX_NAME_LEN))),
            (
                MAX_NAME_LEN + 1,
                Err(PeError::Malformed {
                    what: "name",
                    offset: 0x200,
                }),
            ),
        ] {
            let mut raw = vec![b'a'; length];
            raw.push(0);
            let bytes = PeBuilder::new()
                .section(".names", 0x200, &raw, raw.len() as u32)
                .build();
            let image = PeImage::parse(&bytes).expect("fixture parses");

            assert_eq!(
                image.name_at(Rva(0x200), "name", &mut NameBudget::new()),
                expected,
                "name length {length}"
            );
        }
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

    #[test]
    fn prefix_and_full_image_share_layout() {
        let mut bytes = PeBuilder::new()
            .image_base(0x1_4000_0000)
            .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
            .section(".data", 0x2000, &[0x11; 0x10], 0x100)
            .build();
        for (at, value) in [
            (STACK_RESERVE_AT, 0x10_0000u64),
            (STACK_COMMIT_AT, 0x1_0000),
            (HEAP_RESERVE_AT, 0x20_0000),
            (HEAP_COMMIT_AT, 0x2_0000),
        ] {
            patch(&mut bytes, at, &value.to_le_bytes());
        }
        // The prefix holds the headers and the whole section table. The first section's raw data starts at file offset
        // 0x200, past the prefix's content.
        let prefix_len = SECTION_TABLE_OFFSET + 2 * 40;
        let prefix =
            PePrefix::parse(&bytes[..prefix_len]).expect("the prefix holds the header table");

        let image = PeImage::parse(&bytes).expect("the complete image parses");
        let from_prefix = prefix.layout().expect("the prefix layout validates");
        let from_image = image.layout().expect("the complete layout validates");

        assert_eq!(prefix.headers(), image.headers());
        assert_eq!(prefix.sections(), image.sections());
        assert_eq!(from_prefix, from_image);
        assert_eq!(from_prefix.preferred_base, TitleVa::new(0x1_4000_0000));
        assert_eq!(from_prefix.image_len, 0x3000);
        assert_eq!(from_prefix.headers_len, 0x200);
        assert_eq!(
            (
                from_prefix.stack_reserve,
                from_prefix.stack_commit,
                from_prefix.heap_reserve,
                from_prefix.heap_commit,
            ),
            (0x10_0000, 0x1_0000, 0x20_0000, 0x2_0000),
            "the optional header's stack and heap sizing is part of the shared layout"
        );
        assert_eq!(
            from_prefix.sections,
            [
                PageSpan {
                    start: Rva(0x1000),
                    end: Rva(0x2000),
                },
                PageSpan {
                    start: Rva(0x2000),
                    end: Rva(0x3000),
                },
            ]
        );
    }

    #[test]
    fn prefix_over_the_prefix_cap_is_rejected() {
        let bytes = vec![0u8; super::MAX_PREFIX_BYTES + 1];

        assert_eq!(
            PePrefix::parse(&bytes).err(),
            Some(PeError::PrefixTooLarge {
                size: super::MAX_PREFIX_BYTES as u64 + 1,
                limit: super::MAX_PREFIX_BYTES,
            })
        );
    }

    #[test]
    fn invalid_image_extents_are_typed_errors() {
        fn one_section() -> Vec<u8> {
            PeBuilder::new()
                .section(".text", 0x1000, &[0xC3; 0x10], 0x100)
                .build()
        }

        fn layout_error(bytes: &[u8]) -> PeError {
            PeImage::parse(bytes)
                .expect("the fixture parses")
                .layout()
                .expect_err("the layout must be rejected")
        }

        let mut zero = one_section();
        patch(&mut zero, SIZE_OF_IMAGE_AT, &0u32.to_le_bytes());
        assert_eq!(
            layout_error(&zero),
            PeError::Malformed {
                what: "size of image",
                offset: SIZE_OF_IMAGE_AT,
            }
        );

        let mut unaligned = one_section();
        patch(&mut unaligned, SIZE_OF_IMAGE_AT, &0x1800u32.to_le_bytes());
        assert_eq!(
            layout_error(&unaligned),
            PeError::Malformed {
                what: "size of image alignment",
                offset: SIZE_OF_IMAGE_AT,
            }
        );

        let mut below_headers = one_section();
        patch(
            &mut below_headers,
            SIZE_OF_HEADERS_AT,
            &0x4000u32.to_le_bytes(),
        );
        assert_eq!(
            layout_error(&below_headers),
            PeError::Malformed {
                what: "size of image below headers",
                offset: SIZE_OF_HEADERS_AT,
            }
        );

        let mut below_section = one_section();
        patch(
            &mut below_section,
            SIZE_OF_IMAGE_AT,
            &0x1000u32.to_le_bytes(),
        );
        assert_eq!(
            layout_error(&below_section),
            PeError::Malformed {
                what: "size of image below section",
                offset: SECTION_TABLE_OFFSET + 8,
            }
        );

        // `.a`'s virtual size reaches into `.b`'s page even though both starts are aligned: protection of `.a` would
        // cover `.b`'s first page.
        let rounded_overlap = PeBuilder::new()
            .section(".a", 0x1000, &[0x11; 0x10], 0x1800)
            .section(".b", 0x2000, &[0x22; 0x10], 0x100)
            .build();
        assert_eq!(
            layout_error(&rounded_overlap),
            PeError::Malformed {
                what: "overlapping section virtual spans",
                offset: SECTION_TABLE_OFFSET + 40 + 12,
            }
        );

        let mut over_cap = one_section();
        let image_len = (MAX_IMAGE_BYTES + 0x1000) as u32;
        patch(&mut over_cap, SIZE_OF_IMAGE_AT, &image_len.to_le_bytes());
        assert_eq!(
            layout_error(&over_cap),
            PeError::ImageTooLarge {
                size: u64::from(image_len),
                limit: MAX_IMAGE_BYTES,
            }
        );
    }

    #[test]
    fn empty_section_does_not_mask_overlapping_page_spans() {
        // `.empty` shares `.b`'s start and is earlier in the table, so a stable sort by start places it between `.a`
        // and `.b`. It must not stand between the two non-empty spans the overlap check has to compare.
        let bytes = PeBuilder::new()
            .section(".a", 0x1000, &[0x11; 0x10], 0x1800)
            .section(".empty", 0x2000, &[], 0)
            .section(".b", 0x2000, &[0x22; 0x10], 0x100)
            .build();

        let error = PeImage::parse(&bytes)
            .expect("the fixture parses")
            .layout()
            .expect_err("an empty section must not hide the protected spans' overlap");

        assert_eq!(
            error,
            PeError::Malformed {
                what: "overlapping section virtual spans",
                offset: SECTION_TABLE_OFFSET + 2 * 40 + 12,
            },
            "the error names `.b`, the later section whose protection would win"
        );
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;
        use crate::MAX_PREFIX_BYTES;
        use crate::test_builder::full_directory_fixture;

        const SECTION_ALIGNMENT_AT: usize = NT_OFFSET + 24 + 32;

        fn config() -> ProptestConfig {
            ProptestConfig {
                cases: 128,
                failure_persistence: None,
                ..ProptestConfig::default()
            }
        }

        /// Up to four sections, back to back on page boundaries from 0x1000: `(raw bytes, virtual size)`.
        fn sections() -> impl Strategy<Value = Vec<(usize, u32)>> {
            prop::collection::vec((1usize..0x1800, 0u32..0x3000), 1..5)
        }

        /// The image for `sections`, with each section's RVA.
        fn image(sections: &[(usize, u32)]) -> (Vec<u8>, Vec<u32>) {
            let mut builder = PeBuilder::new();
            let mut rva = 0x1000u32;
            let mut rvas = Vec::new();
            for (index, &(raw, virtual_size)) in sections.iter().enumerate() {
                let virtual_size = virtual_size.max(raw as u32);
                builder =
                    builder.section(&format!(".s{index}"), rva, &vec![0x5A; raw], virtual_size);
                rvas.push(rva);
                rva += virtual_size.next_multiple_of(0x1000);
            }
            (builder.build(), rvas)
        }

        fn layout_error(bytes: &[u8]) -> Result<(), PeError> {
            let image = PeImage::parse(bytes);
            require_parse(&image);
            image.and_then(|image| image.layout()).map(|_| ())
        }

        fn require_parse<T>(result: &Result<T, PeError>) {
            if let Err(error) = result {
                panic!("the headers and section table parse: {error:?}");
            }
        }

        fn size_of_image(bytes: &[u8]) -> u32 {
            u32::from_le_bytes([
                bytes[SIZE_OF_IMAGE_AT],
                bytes[SIZE_OF_IMAGE_AT + 1],
                bytes[SIZE_OF_IMAGE_AT + 2],
                bytes[SIZE_OF_IMAGE_AT + 3],
            ])
        }

        proptest! {
            #![proptest_config(config())]

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn the_prefix_agrees_with_the_image_after_any_header_change(
                field in prop::sample::select(header_field_spans(2)),
                value in any::<u64>(),
            ) {
                let mut bytes = full_directory_fixture();
                patch(&mut bytes, field.at, &value.to_le_bytes()[..field.len]);
                let Ok(image) = PeImage::parse(&bytes) else { return Ok(()) };
                let prefix = PePrefix::parse(&bytes[..bytes.len().min(MAX_PREFIX_BYTES)]);
                prop_assert!(prefix.is_ok(), "{prefix:?}");
                let Ok(prefix) = prefix else { return Ok(()) };
                prop_assert_eq!(prefix.headers(), image.headers());
                prop_assert_eq!(prefix.sections(), image.sections());
                for index in ALL_DIRECTORIES {
                    prop_assert_eq!(prefix.data_directory(index), image.data_directory(index));
                }
                prop_assert_eq!(prefix.layout(), image.layout());
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn generated_images_lay_out_every_section(sections in sections()) {
                let (bytes, rvas) = image(&sections);
                let layout = PeImage::parse(&bytes).and_then(|image| image.layout());
                prop_assert!(layout.is_ok(), "{layout:?}");
                let Ok(layout) = layout else { return Ok(()) };
                prop_assert_eq!(PeImage::parse(&bytes).map(|image| image.bytes()), Ok(&bytes[..]));
                prop_assert_eq!(layout.sections.len(), rvas.len());
                for (span, rva) in layout.sections.iter().zip(rvas) {
                    prop_assert_eq!(span.start, Rva(rva));
                }
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn a_bad_section_alignment_names_its_field(
                sections in sections(),
                alignment in prop_oneof![
                    (0u32..12).prop_map(|log2| 1 << log2),
                    any::<u32>().prop_filter("not a power of two", |a| !a.is_power_of_two()),
                ],
            ) {
                let (mut bytes, _) = image(&sections);
                patch(&mut bytes, SECTION_ALIGNMENT_AT, &alignment.to_le_bytes());
                prop_assert_eq!(
                    layout_error(&bytes),
                    Err(PeError::Malformed { what: "section alignment", offset: SECTION_ALIGNMENT_AT })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn a_bad_size_of_image_names_its_field(sections in sections(), skew in 0u32..0x1000) {
                let (mut bytes, _) = image(&sections);
                let image_len = size_of_image(&bytes);
                let (value, what) = if skew == 0 {
                    (0, "size of image")
                } else {
                    (image_len + skew, "size of image alignment")
                };
                patch(&mut bytes, SIZE_OF_IMAGE_AT, &value.to_le_bytes());
                prop_assert_eq!(
                    layout_error(&bytes),
                    Err(PeError::Malformed { what, offset: SIZE_OF_IMAGE_AT })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn headers_past_the_image_name_their_field(sections in sections(), past in 1u32..0x10000) {
                let (mut bytes, _) = image(&sections);
                let value = size_of_image(&bytes) + past;
                patch(&mut bytes, SIZE_OF_HEADERS_AT, &value.to_le_bytes());
                prop_assert_eq!(
                    layout_error(&bytes),
                    Err(PeError::Malformed { what: "size of image below headers", offset: SIZE_OF_HEADERS_AT })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn a_bad_section_names_its_header_field(
                sections in sections(),
                index in any::<prop::sample::Index>(),
                bad in 0usize..4,
                skew in 1u32..0x1000,
            ) {
                let (mut bytes, rvas) = image(&sections);
                let index = index.index(rvas.len());
                let header = SECTION_TABLE_OFFSET + 40 * index;
                let image_len = size_of_image(&bytes);
                let (at, value, what, field) = match bad {
                    0 => (header + 12, rvas[index] + skew, "section virtual address", header + 12),
                    1 => (header + 8, image_len - rvas[index] + skew, "size of image below section", header + 8),
                    2 => (header + 12, 0, "section below headers", header + 12),
                    _ if index == 0 => (header + 12, 0, "section below headers", header + 12),
                    _ => (
                        header + 12,
                        rvas[index - 1],
                        "overlapping section virtual spans",
                        header + 12,
                    ),
                };
                patch(&mut bytes, at, &value.to_le_bytes());
                prop_assert_eq!(layout_error(&bytes), Err(PeError::Malformed { what, offset: field }));
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn a_last_section_ending_at_the_image_end_fits(sections in sections()) {
                let (mut bytes, rvas) = image(&sections);
                let last = rvas.len() - 1;
                let virtual_size = size_of_image(&bytes) - rvas[last];
                patch(&mut bytes, SECTION_TABLE_OFFSET + 40 * last + 8, &virtual_size.to_le_bytes());
                prop_assert_eq!(layout_error(&bytes), Ok(()));
            }
        }

        #[test]
        fn an_optional_header_of_only_the_fixed_part_has_no_directories() {
            let bytes = PeBuilder::new()
                .optional_len(112)
                .section(".a", 0x1000, &[1; 0x10], 0x10)
                .build();
            let image = PeImage::parse(&bytes);
            assert!(image.is_ok(), "{image:?}");
            if let Ok(image) = image {
                assert!(
                    ALL_DIRECTORIES
                        .iter()
                        .all(|&index| image.data_directory(index).is_none())
                );
            }
        }

        #[test]
        fn an_empty_section_below_the_headers_lays_out() {
            let bytes = PeBuilder::new()
                .section(".empty", 0, &[], 0)
                .section(".a", 0x1000, &[1; 0x10], 0x10)
                .build();
            assert!(
                PeImage::parse(&bytes)
                    .and_then(|image| image.layout())
                    .is_ok()
            );
        }

        #[test]
        fn a_section_starting_exactly_at_the_headers_end_lays_out() {
            let mut bytes = PeBuilder::new()
                .section(".a", 0x1000, &[1; 0x10], 0x10)
                .build();
            patch(&mut bytes, SIZE_OF_HEADERS_AT, &0x1000u32.to_le_bytes());
            assert!(
                PeImage::parse(&bytes)
                    .and_then(|image| image.layout())
                    .is_ok()
            );
        }

        #[test]
        fn a_prefix_of_exactly_the_cap_parses() {
            let mut bytes = full_directory_fixture();
            bytes.resize(MAX_PREFIX_BYTES, 0);
            assert!(PePrefix::parse(&bytes).is_ok());
            bytes.push(0);
            assert!(matches!(
                PePrefix::parse(&bytes),
                Err(PeError::PrefixTooLarge { .. })
            ));
        }

        #[test]
        fn headers_filling_the_image_with_no_sections_lay_out() {
            let mut bytes = PeBuilder::new().build();
            patch(&mut bytes, SIZE_OF_HEADERS_AT, &0x1000u32.to_le_bytes());
            patch(&mut bytes, SIZE_OF_IMAGE_AT, &0x1000u32.to_le_bytes());
            assert_eq!(
                PeImage::parse(&bytes)
                    .and_then(|image| image.layout())
                    .map(|layout| layout.headers_len),
                Ok(0x1000)
            );
        }

        #[test]
        fn an_image_of_exactly_the_cap_lays_out() {
            let mut bytes = PeBuilder::new()
                .section(".a", 0x1000, &[1; 0x10], 0x10)
                .build();
            let at_cap = u32::try_from(MAX_IMAGE_BYTES).unwrap_or(u32::MAX);
            patch(&mut bytes, SIZE_OF_IMAGE_AT, &at_cap.to_le_bytes());
            assert_eq!(
                PeImage::parse(&bytes)
                    .and_then(|image| image.layout())
                    .map(|layout| layout.image_len),
                Ok(at_cap)
            );
        }

        #[test]
        fn headers_ending_exactly_at_the_section_table_lay_out() {
            let mut bytes = PeBuilder::new().build();
            let table_end = SECTION_TABLE_OFFSET as u32;
            patch(&mut bytes, SIZE_OF_HEADERS_AT, &table_end.to_le_bytes());
            assert!(
                PeImage::parse(&bytes)
                    .and_then(|image| image.layout())
                    .is_ok()
            );
            patch(
                &mut bytes,
                SIZE_OF_HEADERS_AT,
                &(table_end - 1).to_le_bytes(),
            );
            assert_eq!(
                PeImage::parse(&bytes)
                    .and_then(|image| image.layout())
                    .map(|_| ()),
                Err(PeError::Malformed {
                    what: "size of headers below the section table",
                    offset: SIZE_OF_HEADERS_AT,
                })
            );
        }
    }
}
