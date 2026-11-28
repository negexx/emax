//! Section table: names and virtual spans. The complete file is also checked for raw-data bounds and raw-range overlap;
//! a bounded prefix skips those, because they need the file's full length.

use crate::error::PeError;
use crate::headers::Rva;
use crate::read::{slice_at, u32_at};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub virtual_address: Rva,
    pub virtual_size: u32,
    pub raw_offset: u32,
    pub raw_size: u32,
    pub characteristics: u32,
}

impl Section {
    /// The bytes of this section that the Windows loader copies from the file: `SizeOfRawData`, cut to `VirtualSize`
    /// when that is non-zero and smaller. Raw bytes past this span are never mapped.
    pub fn mapped_size(&self) -> u32 {
        if self.virtual_size == 0 {
            self.raw_size
        } else {
            self.raw_size.min(self.virtual_size)
        }
    }

    /// The section's span in the mapped image: `VirtualSize`, or `SizeOfRawData` when the virtual size is zero. This is
    /// the span a loader copies, protects and validates addresses against; `ImageLayout` rounds it out to whole pages.
    pub fn virtual_span(&self) -> u32 {
        if self.virtual_size == 0 {
            self.raw_size
        } else {
            self.virtual_size
        }
    }
}

const SECTION_HEADER_LEN: usize = 40;
const NAME_LEN: usize = 8;

/// Reads the section table's headers. The table must be inside `bytes`; raw-data bounds are the complete file's to
/// validate, so a bounded prefix can carry the whole section table before any section's raw data is read.
pub(crate) fn parse_table(
    bytes: &[u8],
    table: usize,
    count: usize,
) -> Result<Vec<Section>, PeError> {
    let mut sections = Vec::with_capacity(count);
    for index in 0..count {
        let at = index
            .checked_mul(SECTION_HEADER_LEN)
            .and_then(|delta| table.checked_add(delta))
            .ok_or(PeError::Truncated {
                what: "section table",
                offset: table,
            })?;
        let header = slice_at(bytes, at, SECTION_HEADER_LEN, "section header")?;
        sections.push(Section {
            name: decode_name(slice_at(header, 0, NAME_LEN, "section name")?),
            virtual_size: u32_at(header, 8, "section virtual size")?,
            virtual_address: Rva(u32_at(header, 12, "section virtual address")?),
            raw_size: u32_at(header, 16, "section raw size")?,
            raw_offset: u32_at(header, 20, "section raw offset")?,
            characteristics: u32_at(header, 36, "section characteristics")?,
        });
    }
    Ok(sections)
}

/// Checks the parts of the section table that need the complete file: each raw span must be inside `bytes`, and two raw
/// spans must not share bytes.
pub(crate) fn validate_file_backing(bytes: &[u8], sections: &[Section]) -> Result<(), PeError> {
    let file_len = bytes.len() as u64;
    for section in sections {
        // Stricter than the Windows loader, which can map a section whose raw bytes run past EOF. Rejecting it here
        // keeps every `rva_to_offset` result inside the file.
        if section.raw_size > 0 && raw_end(section).is_none_or(|end| end > file_len) {
            return Err(PeError::Truncated {
                what: "section raw data",
                offset: section.raw_offset as usize,
            });
        }
    }
    reject_raw_overlap(sections)
}

/// Names are 8 bytes, NUL-padded. The name ends at the first NUL. Non-UTF-8 bytes become U+FFFD.
fn decode_name(raw: &[u8]) -> String {
    let name = raw.split(|&byte| byte == 0).next().unwrap_or_default();
    String::from_utf8_lossy(name).into_owned()
}

fn raw_end(section: &Section) -> Option<u64> {
    u64::from(section.raw_offset).checked_add(u64::from(section.raw_size))
}

fn raw_span(section: &Section) -> Option<(u64, u64)> {
    if section.raw_size == 0 {
        return None;
    }
    Some((u64::from(section.raw_offset), raw_end(section)?))
}

/// Virtual-range overlap is not checked here: it needs the page-rounded spans of [`crate::ImageLayout`], which the
/// prefix can validate too. Raw file ranges are the only spans this file-length check must keep disjoint.
fn reject_raw_overlap(sections: &[Section]) -> Result<(), PeError> {
    for (index, first) in sections.iter().enumerate() {
        let Some((first_start, first_end)) = raw_span(first) else {
            continue;
        };
        for second in sections.iter().skip(index + 1) {
            let Some((second_start, second_end)) = raw_span(second) else {
                continue;
            };
            // Stricter than the Windows loader, which tolerates two sections sharing file bytes. Shared bytes make
            // the file content of a mapped range ambiguous.
            if first_start < second_end && second_start < first_end {
                return Err(PeError::Malformed {
                    what: "overlapping section raw data",
                    offset: second.raw_offset as usize,
                });
            }
        }
    }
    Ok(())
}
