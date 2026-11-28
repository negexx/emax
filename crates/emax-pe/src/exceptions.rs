//! The exception directory: x64 `RUNTIME_FUNCTION` records and their version 1 `UNWIND_INFO` metadata.
//!
//! Deliberately stricter than the Windows loader: the table must be DWORD-aligned, sorted and non-overlapping; every
//! row names unwind info; every function and handler address must be executable; every unwind header, code slot and
//! trailer must be file-backed; every chained record repeats its primary's frame register and offset; and every chain
//! is followed with a 32-link bound and cycle detection. Each record keeps the exact bytes it was validated from, so
//! the loader can compare the mapped metadata after all fixups.

use crate::error::PeError;
use crate::headers::{DirectoryIndex, Rva};
use crate::image::PeImage;
use crate::read::{u16_at, u32_at};

const RUNTIME_FUNCTION_LEN: u32 = 12;
const UNWIND_INFO_HEADER_LEN: u32 = 4;
const UNWIND_CODE_LEN: u32 = 2;
/// A chain may name at most this many further unwind records; the top-level record is link zero.
const MAX_CHAIN_LINKS: usize = 32;
/// `IMAGE_SCN_MEM_EXECUTE` (`winnt.h`).
const MEM_EXECUTE: u32 = 0x2000_0000;

/// `UNW_FLAG_EHANDLER`: the record names an exception handler.
const UNW_FLAG_EHANDLER: u8 = 0x01;
/// `UNW_FLAG_UHANDLER`: the record names a termination handler.
const UNW_FLAG_UHANDLER: u8 = 0x02;
/// `UNW_FLAG_CHAININFO`: the record ends with a chained `RUNTIME_FUNCTION`.
const UNW_FLAG_CHAININFO: u8 = 0x04;
const UNWIND_FLAGS: u8 = UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER | UNW_FLAG_CHAININFO;

/// One validated runtime-function record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeFunction {
    pub begin: Rva,
    /// Exclusive end RVA. `begin < end`, and the whole span is executable.
    pub end: Rva,
    /// The record's `UnwindData`. A present row that names no unwind info is rejected, so this is always set.
    pub unwind_rva: Option<Rva>,
    pub unwind: Option<UnwindInfo>,
}

/// A validated version 1 x64 `UNWIND_INFO` record, including its chained records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnwindInfo {
    pub rva: Rva,
    pub version: u8,
    pub flags: u8,
    pub size_of_prolog: u8,
    pub count_of_codes: u8,
    pub frame_register: u8,
    pub frame_offset: u8,
    /// The exception or termination handler named by `EHANDLER`/`UHANDLER`, validated as executable.
    pub handler: Option<Rva>,
    pub chain: Vec<ChainedFunction>,
    /// The exact file bytes of the header, aligned code slots and trailer.
    pub raw: Vec<u8>,
}

/// The embedded `RUNTIME_FUNCTION` at the end of a `CHAININFO` record, with the record it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainedFunction {
    pub begin: Rva,
    pub end: Rva,
    pub unwind: UnwindInfo,
}

/// The validated exception directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeFunctionTable {
    pub rva: Rva,
    pub entries: Vec<RuntimeFunction>,
    /// The exact file bytes of the table.
    pub table_bytes: Vec<u8>,
}

impl RuntimeFunctionTable {
    /// Every span the loader must verify against the mapped image and make read-only: the table and every unwind
    /// record, including chained ones.
    pub fn metadata_spans(&self) -> Vec<(Rva, &[u8])> {
        let mut spans = vec![(self.rva, self.table_bytes.as_slice())];
        for entry in &self.entries {
            if let Some(unwind) = &entry.unwind {
                unwind.push_spans(&mut spans);
            }
        }
        spans
    }
}

impl UnwindInfo {
    /// The record at the end of a chain: the primary unwind info that owns the frame register.
    fn primary(&self) -> &Self {
        self.chain
            .last()
            .map_or(self, |chained| chained.unwind.primary())
    }

    fn push_spans<'a>(&'a self, spans: &mut Vec<(Rva, &'a [u8])>) {
        spans.push((self.rva, self.raw.as_slice()));
        for chained in &self.chain {
            chained.unwind.push_spans(spans);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExceptionSummary {
    pub functions: u32,
}

impl PeImage<'_> {
    /// Counts `RUNTIME_FUNCTION` entries. The table must lie inside the image and its size must be a whole number of
    /// entries; the entries themselves are not interpreted. Use [`Self::exception_table`] for validated metadata.
    pub fn exception_summary(&self) -> Result<ExceptionSummary, PeError> {
        let Some(directory) = self.data_directory(DirectoryIndex::Exception) else {
            return Ok(ExceptionSummary::default());
        };
        let (offset, _) =
            self.range_at_rva(directory.rva, directory.size, "exception directory")?;
        if directory.size % RUNTIME_FUNCTION_LEN != 0 {
            return Err(PeError::Malformed {
                what: "exception directory size",
                offset,
            });
        }
        Ok(ExceptionSummary {
            functions: directory.size / RUNTIME_FUNCTION_LEN,
        })
    }

    /// Parses and validates the x64 exception directory, or returns `None` when the image declares none.
    ///
    /// Every record must be DWORD-aligned, sorted, non-overlapping, executable and backed by file bytes for its
    /// unwind header, code slots and trailer. Version 1 opcodes are interpreted only far enough to size their slots;
    /// chained records are followed to a bound of 32 links with cycle detection.
    pub fn exception_table(&self) -> Result<Option<RuntimeFunctionTable>, PeError> {
        let Some(directory) = self.data_directory(DirectoryIndex::Exception) else {
            return Ok(None);
        };
        if directory.rva.0 % 4 != 0 {
            return Err(PeError::Malformed {
                what: "exception table alignment",
                offset: directory.rva.0 as usize,
            });
        }
        if directory.size % RUNTIME_FUNCTION_LEN != 0 {
            return Err(PeError::Malformed {
                what: "exception directory size",
                offset: directory.rva.0 as usize,
            });
        }
        let (offset, bytes) =
            self.range_at_rva(directory.rva, directory.size, "exception directory")?;
        let count = (directory.size / RUNTIME_FUNCTION_LEN) as usize;
        let mut entries = Vec::with_capacity(count);
        let mut previous: Option<(u32, u32)> = None;
        for index in 0..count {
            let at = RUNTIME_FUNCTION_LEN as usize * index;
            let begin = u32_at(bytes, at, "runtime function begin")?;
            let end = u32_at(bytes, at + 4, "runtime function end")?;
            let unwind_rva = u32_at(bytes, at + 8, "runtime function unwind info")?;
            let error_offset = offset + at;
            if begin >= end {
                return Err(PeError::Malformed {
                    what: "runtime function range",
                    offset: error_offset,
                });
            }
            if let Some((previous_begin, previous_end)) = previous {
                if begin <= previous_begin {
                    return Err(PeError::Malformed {
                        what: "runtime function order",
                        offset: error_offset,
                    });
                }
                if begin < previous_end {
                    return Err(PeError::Malformed {
                        what: "runtime function overlap",
                        offset: error_offset,
                    });
                }
            }
            if !self.is_executable_span(begin, end) {
                return Err(PeError::Malformed {
                    what: "runtime function code",
                    offset: error_offset,
                });
            }
            previous = Some((begin, end));
            if unwind_rva == 0 {
                return Err(PeError::Malformed {
                    what: "runtime function unwind info",
                    offset: error_offset + 8,
                });
            }
            let mut visited = Vec::new();
            let unwind = self.parse_unwind_info(Rva(unwind_rva), 0, &mut visited)?;
            validate_prolog(&unwind, Rva(begin), Rva(end))?;
            entries.push(RuntimeFunction {
                begin: Rva(begin),
                end: Rva(end),
                unwind_rva: Some(Rva(unwind_rva)),
                unwind: Some(unwind),
            });
        }
        Ok(Some(RuntimeFunctionTable {
            rva: directory.rva,
            entries,
            table_bytes: bytes.to_vec(),
        }))
    }

    fn parse_unwind_info(
        &self,
        rva: Rva,
        links: usize,
        visited: &mut Vec<Rva>,
    ) -> Result<UnwindInfo, PeError> {
        if links > MAX_CHAIN_LINKS {
            return Err(PeError::TooManyEntries {
                what: "unwind chain",
                limit: MAX_CHAIN_LINKS,
            });
        }
        if rva.0 % 4 != 0 {
            return Err(PeError::Malformed {
                what: "unwind info alignment",
                offset: rva.0 as usize,
            });
        }
        if visited.contains(&rva) {
            return Err(PeError::Malformed {
                what: "unwind chain cycle",
                offset: rva.0 as usize,
            });
        }
        visited.push(rva);

        let (header_offset, header) =
            self.range_at_rva(rva, UNWIND_INFO_HEADER_LEN, "unwind info")?;
        let version = header[0] & 0x07;
        let flags = header[0] >> 3;
        if version != 1 {
            return Err(PeError::Malformed {
                what: "unwind version",
                offset: header_offset,
            });
        }
        if flags & !UNWIND_FLAGS != 0 || (flags & UNW_FLAG_CHAININFO != 0 && flags & 0x03 != 0) {
            return Err(PeError::Malformed {
                what: "unwind flags",
                offset: header_offset,
            });
        }
        let size_of_prolog = header[1];
        let count_of_codes = header[2];
        let frame = header[3];
        let frame_register = frame & 0x0F;
        let frame_offset = frame >> 4;
        // A frame offset is only meaningful with a frame register; a register with offset 0 (`FP = RSP`) is valid.
        if frame_register == 0 && frame_offset != 0 {
            return Err(PeError::Malformed {
                what: "unwind frame register",
                offset: header_offset,
            });
        }
        let aligned_codes = (u32::from(count_of_codes) + 1) & !1;
        let trailer_len = if flags & UNW_FLAG_CHAININFO != 0 {
            RUNTIME_FUNCTION_LEN
        } else if flags & (UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER) != 0 {
            4
        } else {
            0
        };
        let raw_len = UNWIND_INFO_HEADER_LEN + UNWIND_CODE_LEN * aligned_codes + trailer_len;
        let (_, raw) = self.range_at_rva(rva, raw_len, "unwind info")?;

        let mut cursor = UNWIND_INFO_HEADER_LEN as usize;
        let mut remaining = usize::from(count_of_codes);
        let mut previous_offset: Option<u8> = None;
        let mut has_set_fpreg = false;
        while remaining > 0 {
            let code = u16_at(raw, cursor, "unwind code")?;
            let code_offset = (code & 0xFF) as u8;
            let operation = ((code >> 8) & 0x0F) as u8;
            let operation_info = ((code >> 12) & 0x0F) as u8;
            if u32::from(code_offset) > u32::from(size_of_prolog) {
                return Err(PeError::Malformed {
                    what: "unwind code offset",
                    offset: header_offset + cursor,
                });
            }
            if let Some(previous) = previous_offset {
                if code_offset >= previous {
                    return Err(PeError::Malformed {
                        what: "unwind code order",
                        offset: header_offset + cursor,
                    });
                }
            }
            previous_offset = Some(code_offset);
            let extra_slots = match operation {
                // UWOP_PUSH_NONVOL
                0 => 0,
                // UWOP_ALLOC_LARGE
                1 => match operation_info {
                    0 => 1,
                    1 => 2,
                    _ => {
                        return Err(PeError::Malformed {
                            what: "unwind operation",
                            offset: header_offset + cursor,
                        });
                    }
                },
                // UWOP_ALLOC_SMALL
                2 => 0,
                // UWOP_SET_FPREG
                3 => {
                    if operation_info != 0 || frame_register == 0 {
                        return Err(PeError::Malformed {
                            what: "unwind operation",
                            offset: header_offset + cursor,
                        });
                    }
                    has_set_fpreg = true;
                    0
                }
                // UWOP_SAVE_NONVOL
                4 => 1,
                // UWOP_SAVE_NONVOL_FAR
                5 => 2,
                // UWOP_SAVE_XMM128
                8 => 1,
                // UWOP_SAVE_XMM128_FAR
                9 => 2,
                // UWOP_PUSH_MACHFRAME
                10 => {
                    if operation_info > 1 {
                        return Err(PeError::Malformed {
                            what: "unwind operation",
                            offset: header_offset + cursor,
                        });
                    }
                    0
                }
                _ => {
                    return Err(PeError::Malformed {
                        what: "unwind operation",
                        offset: header_offset + cursor,
                    });
                }
            };
            let consumed = 1 + extra_slots;
            if consumed > remaining {
                return Err(PeError::Malformed {
                    what: "unwind code slots",
                    offset: header_offset + cursor,
                });
            }
            remaining -= consumed;
            cursor += UNWIND_CODE_LEN as usize * consumed;
        }
        // The primary record establishes the frame; a chained secondary inherits it and needs no local UWOP_SET_FPREG.
        if flags & UNW_FLAG_CHAININFO == 0 && frame_register != 0 && !has_set_fpreg {
            return Err(PeError::Malformed {
                what: "unwind operation",
                offset: header_offset,
            });
        }

        let trailer_at =
            UNWIND_INFO_HEADER_LEN as usize + UNWIND_CODE_LEN as usize * aligned_codes as usize;
        let mut handler = None;
        let mut chain = Vec::new();
        if flags & UNW_FLAG_CHAININFO != 0 {
            let begin = u32_at(raw, trailer_at, "unwind chain begin")?;
            let end = u32_at(raw, trailer_at + 4, "unwind chain end")?;
            let unwind_rva = u32_at(raw, trailer_at + 8, "unwind chain info")?;
            if begin >= end {
                return Err(PeError::Malformed {
                    what: "unwind chain range",
                    offset: header_offset + trailer_at,
                });
            }
            if !self.is_executable_span(begin, end) {
                return Err(PeError::Malformed {
                    what: "unwind chain code",
                    offset: header_offset + trailer_at,
                });
            }
            if unwind_rva == 0 {
                return Err(PeError::Malformed {
                    what: "unwind chain info",
                    offset: header_offset + trailer_at + 8,
                });
            }
            let chained = self.parse_unwind_info(Rva(unwind_rva), links + 1, visited)?;
            validate_prolog(&chained, Rva(begin), Rva(end))?;
            let primary = chained.primary();
            if primary.frame_register != frame_register || primary.frame_offset != frame_offset {
                return Err(PeError::Malformed {
                    what: "unwind chain frame fields",
                    offset: header_offset,
                });
            }
            chain.push(ChainedFunction {
                begin: Rva(begin),
                end: Rva(end),
                unwind: chained,
            });
        } else if flags & (UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER) != 0 {
            let handler_rva = u32_at(raw, trailer_at, "unwind handler")?;
            if !self.is_executable_rva(handler_rva) {
                return Err(PeError::Malformed {
                    what: "unwind handler",
                    offset: header_offset + trailer_at,
                });
            }
            handler = Some(Rva(handler_rva));
        }

        Ok(UnwindInfo {
            rva,
            version,
            flags,
            size_of_prolog,
            count_of_codes,
            frame_register,
            frame_offset,
            handler,
            chain,
            raw: raw.to_vec(),
        })
    }

    /// True when `rva` lies in a section marked executable, over the span a loader maps.
    fn is_executable_rva(&self, rva: u32) -> bool {
        let value = u64::from(rva);
        self.sections().iter().any(|section| {
            section.characteristics & MEM_EXECUTE != 0
                && value >= u64::from(section.virtual_address.0)
                && value < u64::from(section.virtual_address.0) + u64::from(section.virtual_span())
        })
    }

    /// True when the whole `[begin, end)` range is covered by executable section spans. Endpoints alone are not
    /// enough: a range that starts in one executable section and ends in another can cross a non-executable gap.
    fn is_executable_span(&self, begin: u32, end: u32) -> bool {
        if begin >= end {
            return false;
        }
        let mut spans: Vec<(u64, u64)> = self
            .sections()
            .iter()
            .filter(|section| section.characteristics & MEM_EXECUTE != 0)
            .map(|section| {
                let start = u64::from(section.virtual_address.0);
                (start, start + u64::from(section.virtual_span()))
            })
            .filter(|(start, span_end)| start < span_end)
            .collect();
        spans.sort_unstable();
        let end = u64::from(end);
        let mut cursor = u64::from(begin);
        for (start, span_end) in spans {
            if span_end <= cursor {
                continue;
            }
            if start > cursor {
                return false;
            }
            cursor = span_end;
            if cursor >= end {
                return true;
            }
        }
        false
    }
}

/// The prolog cannot extend past the function it describes.
fn validate_prolog(info: &UnwindInfo, begin: Rva, end: Rva) -> Result<(), PeError> {
    let size = end.0.checked_sub(begin.0).ok_or(PeError::Malformed {
        what: "runtime function range",
        offset: info.rva.0 as usize,
    })?;
    if u32::from(info.size_of_prolog) > size {
        return Err(PeError::Malformed {
            what: "unwind prolog size",
            offset: info.rva.0 as usize,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ExceptionSummary;
    use crate::test_builder::{PeBuilder, full_directory_fixture, image_with_data, put_u32};
    use crate::{DirectoryIndex, PeError, PeImage, Rva};

    #[test]
    fn exception_directory_counts_runtime_functions() {
        let bytes = full_directory_fixture();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.exception_summary().expect("exceptions parse"),
            ExceptionSummary { functions: 2 }
        );
    }

    #[test]
    fn exception_directory_size_not_a_multiple_of_12_is_malformed() {
        let bytes = image_with_data(&[0u8; 0x40], &[(DirectoryIndex::Exception, 0, 25)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.exception_summary(),
            Err(PeError::Malformed {
                what: "exception directory size",
                ..
            })
        ));
    }

    #[test]
    fn exception_directory_past_the_section_is_err() {
        let bytes = image_with_data(&[0u8; 0x40], &[(DirectoryIndex::Exception, 0, 0x60)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.exception_summary(),
            Err(PeError::RvaOutOfBounds { .. })
        ));
    }

    // --- validated x64 unwind metadata ------------------------------------------------------------------------

    /// The `.rdata` payload of the valid fixture: A is a one-code prolog, B has an exception handler, C is a
    /// chained record whose primary unwind info is D, and the table (at 0x30) names A, B and C.
    fn valid_unwind_data() -> Vec<u8> {
        let mut data = vec![0u8; 0x60];
        // A at 0x00: version 1, no flags, prolog 4, one code (ALLOC_SMALL 32).
        data[0x00..0x08].copy_from_slice(&[0x01, 0x04, 0x01, 0x00, 0x04, 0x32, 0x00, 0x00]);
        // B at 0x08: version 1, EHANDLER, no prolog/codes, handler at RVA 0x1000.
        data[0x08..0x0C].copy_from_slice(&[0x09, 0x00, 0x00, 0x00]);
        put_u32(&mut data, 0x0C, 0x1000);
        // C at 0x10: version 1, CHAININFO, no prolog/codes, trailer names the embedded record 0x1000..0x1020,
        // whose primary unwind info is D at 0x2028.
        data[0x10..0x14].copy_from_slice(&[0x21, 0x00, 0x00, 0x00]);
        put_u32(&mut data, 0x14, 0x1000);
        put_u32(&mut data, 0x18, 0x1020);
        put_u32(&mut data, 0x1C, 0x2028);
        // D at 0x28: version 1, no flags, no prolog/codes.
        data[0x28..0x2C].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        // Table at 0x30: 0x1000..0x1010/A, 0x1010..0x1020/B, 0x1020..0x1030/C.
        for (index, (begin, end, unwind)) in [
            (0x1000u32, 0x1010u32, 0x2000u32),
            (0x1010, 0x1020, 0x2008),
            (0x1020, 0x1030, 0x2010),
        ]
        .into_iter()
        .enumerate()
        {
            let at = 0x30 + 12 * index;
            put_u32(&mut data, at, begin);
            put_u32(&mut data, at + 4, end);
            put_u32(&mut data, at + 8, unwind);
        }
        data
    }

    fn unwind_image(data: &[u8], directory_offset: u32, directory_size: u32) -> Vec<u8> {
        PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
            .section_characteristics(0x6000_0020)
            .section(".rdata", 0x2000, data, data.len() as u32)
            .directory(
                DirectoryIndex::Exception as usize,
                0x2000 + directory_offset,
                directory_size,
            )
            .build()
    }

    fn valid_unwind_image() -> Vec<u8> {
        unwind_image(&valid_unwind_data(), 0x30, 36)
    }

    fn table_error(data: &[u8], rva: u32, size: u32) -> PeError {
        let bytes = unwind_image(data, rva - 0x2000, size);
        PeImage::parse(&bytes)
            .expect("the headers parse")
            .exception_table()
            .expect_err("the table must be rejected")
    }

    fn assert_malformed(error: PeError, what: &'static str) {
        assert!(
            matches!(error, PeError::Malformed { what: actual, .. } if actual == what),
            "{error:?}"
        );
    }

    #[test]
    fn valid_x64_unwind_metadata_is_reportable() {
        let bytes = valid_unwind_image();
        let image = PeImage::parse(&bytes).expect("the fixture parses");

        let table = image
            .exception_table()
            .expect("the unwind metadata parses")
            .expect("the fixture has an exception table");

        assert_eq!(table.rva, Rva(0x2030));
        assert_eq!(table.entries.len(), 3);
        let a = table.entries[0]
            .unwind
            .as_ref()
            .expect("the first entry has unwind info");
        assert_eq!(
            (a.version, a.flags, a.size_of_prolog, a.count_of_codes),
            (1, 0, 4, 1)
        );
        assert_eq!(a.handler, None);
        assert!(a.chain.is_empty());
        assert_eq!(table.entries[0].unwind_rva, Some(Rva(0x2000)));

        let b = table.entries[1]
            .unwind
            .as_ref()
            .expect("the handler variant has unwind info");
        assert_eq!(b.flags & 0x01, 0x01, "UNW_FLAG_EHANDLER");
        assert_eq!(b.handler, Some(Rva(0x1000)));
        assert!(b.chain.is_empty());

        let c = table.entries[2]
            .unwind
            .as_ref()
            .expect("the chained variant has unwind info");
        assert_eq!(c.flags & 0x04, 0x04, "UNW_FLAG_CHAININFO");
        assert_eq!(c.handler, None);
        assert_eq!(c.chain.len(), 1);
        assert_eq!(
            (c.chain[0].begin, c.chain[0].end),
            (Rva(0x1000), Rva(0x1020))
        );
        assert_eq!(c.chain[0].unwind.rva, Rva(0x2028));
        assert_eq!(c.chain[0].unwind.flags, 0);

        assert_eq!(
            table.metadata_spans().len(),
            5,
            "the table plus A, B, C and D"
        );
    }

    /// A one-entry image: `unwind` at 0x2000, the table at 0x2020, and a `.text` span of `text_span` from 0x1000.
    fn one_entry_unwind_image(unwind: &[u8], begin: u32, end: u32, text_span: u32) -> Vec<u8> {
        let mut data = vec![0u8; 0x40];
        data[..unwind.len()].copy_from_slice(unwind);
        put_u32(&mut data, 0x20, begin);
        put_u32(&mut data, 0x24, end);
        put_u32(&mut data, 0x28, 0x2000);
        PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x30], text_span)
            .section_characteristics(0x6000_0020)
            .section(".rdata", 0x2000, &data, 0x40)
            .directory(DirectoryIndex::Exception as usize, 0x2020, 12)
            .build()
    }

    #[test]
    fn a_table_row_with_a_zero_unwind_rva_is_rejected() {
        let mut data = valid_unwind_data();
        put_u32(&mut data, 0x38, 0);

        assert_malformed(
            table_error(&data, 0x2030, 36),
            "runtime function unwind info",
        );
    }

    #[test]
    fn primary_frame_register_without_set_fpreg_is_rejected() {
        // Version 1, no flags, prolog 4, no codes; FrameRegister=RBP with no UWOP_SET_FPREG.
        let bytes = one_entry_unwind_image(&[0x01, 0x04, 0x00, 0x05], 0x1000, 0x1010, 0x40);

        assert_malformed(
            PeImage::parse(&bytes)
                .expect("the fixture parses")
                .exception_table()
                .expect_err("a primary frame register needs UWOP_SET_FPREG"),
            "unwind operation",
        );
    }

    #[test]
    fn chained_secondary_inherits_the_primary_frame_fields() {
        let mut data = valid_unwind_data();
        // C (CHAININFO) declares RBP at offset 0 without a local UWOP_SET_FPREG; its primary D does both.
        data[0x10..0x14].copy_from_slice(&[0x21, 0x00, 0x00, 0x05]);
        data[0x28..0x2C].copy_from_slice(&[0x01, 0x04, 0x01, 0x05]);
        data[0x2C..0x2E].copy_from_slice(&[0x04, 0x03]);

        let bytes = unwind_image(&data, 0x30, 36);
        let table = PeImage::parse(&bytes)
            .expect("the fixture parses")
            .exception_table()
            .expect("the inherited frame fields are valid")
            .expect("the fixture has a table");

        let c = table.entries[2]
            .unwind
            .as_ref()
            .expect("the chained entry has unwind info");
        assert_eq!(c.frame_register, 5);
        assert_eq!(c.frame_offset, 0);
        assert_eq!(c.chain[0].unwind.frame_register, 5);
        assert_eq!(c.chain[0].unwind.frame_offset, 0);
    }

    #[test]
    fn chained_secondary_must_match_the_primary_frame_fields() {
        let mut mismatched_register = valid_unwind_data();
        mismatched_register[0x10..0x14].copy_from_slice(&[0x21, 0x00, 0x00, 0x05]);
        assert_malformed(
            table_error(&mismatched_register, 0x2030, 36),
            "unwind chain frame fields",
        );

        let mut mismatched_offset = valid_unwind_data();
        mismatched_offset[0x10..0x14].copy_from_slice(&[0x21, 0x00, 0x00, 0x05]);
        mismatched_offset[0x28..0x2C].copy_from_slice(&[0x01, 0x04, 0x01, 0x15]);
        mismatched_offset[0x2C..0x2E].copy_from_slice(&[0x04, 0x03]);
        assert_malformed(
            table_error(&mismatched_offset, 0x2030, 36),
            "unwind chain frame fields",
        );
    }

    #[test]
    fn valid_frame_register_at_zero_offset_is_accepted() {
        // Version 1, no flags, prolog 4, one SET_FPREG code at the prolog end; FrameRegister=RBP, FrameOffset=0.
        let bytes = one_entry_unwind_image(
            &[0x01, 0x04, 0x01, 0x05, 0x04, 0x03, 0x00, 0x00],
            0x1000,
            0x1010,
            0x40,
        );
        let table = PeImage::parse(&bytes)
            .expect("the fixture parses")
            .exception_table()
            .expect("the metadata parses")
            .expect("the fixture has a table");

        let unwind = table.entries[0]
            .unwind
            .as_ref()
            .expect("the entry has unwind info");
        assert_eq!(unwind.frame_register, 5, "RBP");
        assert_eq!(unwind.frame_offset, 0, "FP = RSP");
        assert_eq!(unwind.count_of_codes, 1);
        assert_eq!(
            &unwind.raw[4..6],
            &[0x04, 0x03],
            "UWOP_SET_FPREG at the prolog end"
        );
    }

    #[test]
    fn valid_unw_handler_is_reportable() {
        // Version 1, UNW_FLAG_UHANDLER, no prolog/codes, termination handler at RVA 0x1000.
        let bytes = one_entry_unwind_image(
            &[0x11, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00],
            0x1000,
            0x1010,
            0x40,
        );
        let table = PeImage::parse(&bytes)
            .expect("the fixture parses")
            .exception_table()
            .expect("the metadata parses")
            .expect("the fixture has a table");

        let unwind = table.entries[0]
            .unwind
            .as_ref()
            .expect("the entry has unwind info");
        assert_eq!(unwind.flags & 0x02, 0x02, "UNW_FLAG_UHANDLER");
        assert_eq!(unwind.handler, Some(Rva(0x1000)));
        assert!(unwind.chain.is_empty());
    }

    #[test]
    fn runtime_function_span_must_be_contiguous_executable() {
        // `.text1` 0x1000..0x1100 and `.text2` 0x2000..0x2100: the endpoints are executable but the gap is not.
        let mut data = vec![0u8; 0x40];
        data[..4].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        put_u32(&mut data, 0x20, 0x10F8);
        put_u32(&mut data, 0x24, 0x2008);
        put_u32(&mut data, 0x28, 0x3000);
        let bytes = PeBuilder::new()
            .section(".text1", 0x1000, &[0xC3; 0x30], 0x100)
            .section_characteristics(0x6000_0020)
            .section(".text2", 0x2000, &[0xC3; 0x30], 0x100)
            .section_characteristics(0x6000_0020)
            .section(".rdata", 0x3000, &data, 0x40)
            .directory(DirectoryIndex::Exception as usize, 0x3020, 12)
            .build();

        let error = PeImage::parse(&bytes)
            .expect("the fixture parses")
            .exception_table()
            .expect_err("a straddling function range is refused");

        assert_malformed(error, "runtime function code");
    }

    #[test]
    fn rejects_bad_unwind_metadata_before_registration() {
        let absent = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x10], 0x40)
            .build();
        assert_eq!(
            PeImage::parse(&absent)
                .expect("the fixture parses")
                .exception_table()
                .expect("an absent table is valid"),
            None
        );

        let valid = valid_unwind_data();
        assert_malformed(table_error(&valid, 0x2031, 36), "exception table alignment");

        let mut unsorted = valid.clone();
        put_u32(&mut unsorted, 0x30, 0x1010);
        put_u32(&mut unsorted, 0x34, 0x1020);
        put_u32(&mut unsorted, 0x3C, 0x1000);
        put_u32(&mut unsorted, 0x40, 0x1010);
        assert_malformed(table_error(&unsorted, 0x2030, 36), "runtime function order");

        let mut overlapping = valid.clone();
        put_u32(&mut overlapping, 0x34, 0x1020);
        assert_malformed(
            table_error(&overlapping, 0x2030, 36),
            "runtime function overlap",
        );

        let mut nonexecuting_function = valid.clone();
        put_u32(&mut nonexecuting_function, 0x30, 0x2000);
        put_u32(&mut nonexecuting_function, 0x34, 0x2010);
        assert_malformed(
            table_error(&nonexecuting_function, 0x2030, 36),
            "runtime function code",
        );

        let mut nonexecuting_handler = valid.clone();
        put_u32(&mut nonexecuting_handler, 0x0C, 0x2000);
        assert_malformed(
            table_error(&nonexecuting_handler, 0x2030, 36),
            "unwind handler",
        );

        let mut inaccessible = valid.clone();
        put_u32(&mut inaccessible, 0x38, 0x9000);
        assert!(matches!(
            table_error(&inaccessible, 0x2030, 36),
            PeError::RvaOutOfBounds { rva: 0x9000 }
        ));

        let mut multi_slot = valid.clone();
        multi_slot[0x04..0x06].copy_from_slice(&[0x04, 0x24]); // UWOP_SAVE_NONVOL needs a second slot
        assert_malformed(table_error(&multi_slot, 0x2030, 36), "unwind code slots");

        // B at the last four bytes of the section: its EHANDLER trailer runs past the section's mapped bytes.
        let mut truncated_trailer = valid.clone();
        put_u32(&mut truncated_trailer, 0x44, 0x205C);
        truncated_trailer[0x5C..0x60].copy_from_slice(&[0x09, 0x00, 0x00, 0x00]);
        assert!(matches!(
            table_error(&truncated_trailer, 0x2030, 36),
            PeError::RvaOutOfBounds { rva: 0x205C }
        ));

        let mut repeated = valid.clone();
        put_u32(&mut repeated, 0x1C, 0x2010); // C chains to itself
        assert_malformed(table_error(&repeated, 0x2030, 36), "unwind chain cycle");

        let mut chained_straddle = valid.clone();
        put_u32(&mut chained_straddle, 0x14, 0x10F8);
        put_u32(&mut chained_straddle, 0x18, 0x2008);
        assert_malformed(
            table_error(&chained_straddle, 0x2030, 36),
            "unwind chain code",
        );

        // 34 unwind records: the first 33 are chained, so attempting the 34th is the 33rd link.
        let mut chain = vec![0u8; 0x240];
        for index in 0..33u32 {
            let at = index as usize * 0x10;
            chain[at..at + 4].copy_from_slice(&[0x21, 0x00, 0x00, 0x00]);
            put_u32(&mut chain, at + 4, 0x1000);
            put_u32(&mut chain, at + 8, 0x1020);
            put_u32(&mut chain, at + 12, 0x2000 + (index + 1) * 0x10);
        }
        let last = 33 * 0x10;
        chain[last..last + 4].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        put_u32(&mut chain, 0x220, 0x1000);
        put_u32(&mut chain, 0x224, 0x1010);
        put_u32(&mut chain, 0x228, 0x2000);
        assert_eq!(
            table_error(&chain, 0x2220, 12),
            PeError::TooManyEntries {
                what: "unwind chain",
                limit: 32,
            }
        );
    }

    #[test]
    fn exception_table_is_absent_without_a_directory() {
        let bytes = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x10], 0x40)
            .build();
        let image = PeImage::parse(&bytes).expect("the fixture parses");

        assert_eq!(
            image.exception_table().expect("an absent table is valid"),
            None
        );
    }
}
