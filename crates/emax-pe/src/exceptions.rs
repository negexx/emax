//! The exception directory: x64 `RUNTIME_FUNCTION` records and their version 1 `UNWIND_INFO` metadata.
//!
//! Deliberately stricter than the Windows loader: the table must be DWORD-aligned, sorted and non-overlapping; every
//! row names unwind info; every function and handler address must be executable; every unwind header, code slot and
//! trailer must be file-backed; every chained record repeats its primary's frame register and offset; and every chain
//! is followed with a 32-link bound and cycle detection. Each record keeps the exact bytes it was validated from, so
//! the loader can compare the mapped metadata after all fixups.
//!
//! The parse is bounded: the row count is checked before anything is allocated, every row, record and reuse is
//! charged to one aggregate work budget, validated records are cached by RVA and shared through `Arc` so rows that
//! name one record reuse its parse and chain instead of copying it, and the executable section spans are computed
//! once per call.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::error::PeError;
use crate::headers::{DirectoryIndex, Rva};
use crate::image::PeImage;
use crate::read::{u16_at, u32_at};
use crate::sections::Section;

const RUNTIME_FUNCTION_LEN: u32 = 12;
const UNWIND_INFO_HEADER_LEN: u32 = 4;
const UNWIND_CODE_LEN: u32 = 2;
/// A chain may name at most this many further unwind records; the top-level record is link zero.
const MAX_CHAIN_LINKS: usize = 32;
/// Most rows one exception directory may declare, checked before the rows are read and before the entry vector is
/// reserved. Two Mi rows is a 24 MiB table plus at most 48 MiB of parsed entries — several times the exception table
/// of any shipped title — and a full cap of records still fits the work budget, so the budget never rejects a table
/// the row cap admits at realistic record sizes.
const MAX_RUNTIME_FUNCTIONS: usize = 2 << 20;
/// Work one record read and validated costs before its bytes: the header read, the flag, frame and code-slot checks,
/// and the chain recursion.
const RECORD_PARSE_WORK: usize = 32;
/// What one validated record retains besides its own bytes, rounded up: the shared record, its chain slot, the
/// shared-pointer header and the RVA-cache entry that names it. The charge sits above the actual layout, so the budget
/// never understates the memory a parse can retain.
const RECORD_NODE_WORK: usize = 256;
/// Work one row that reuses a cached record costs: the RVA lookup and the reference bump that shares it. A shared
/// record is never copied, so naming a 32-link chain twice costs nothing per link.
const RECORD_SHARE_WORK: usize = 8;
/// Aggregate work one parse may spend, in byte-equivalents, and the bound on what it may retain.
///
/// Every row spends `RUNTIME_FUNCTION_LEN` for its table bytes and `size_of::<RuntimeFunction>()` for its entry; every
/// record read and cached spends [`RECORD_PARSE_WORK`] + [`RECORD_NODE_WORK`] plus its file bytes; every row that
/// reuses a record spends [`RECORD_SHARE_WORK`]. Records are shared through `Arc`, so a row's cost does not grow with
/// the chain it names, and every charge covers allocation the parse actually makes.
///
/// A 2 Mi-row table whose every row names its own 96-byte record spends 2 Mi × (36 + 384) ≈ 840 MiB and fits; 2 Mi
/// rows that all name one 32-link chain spend 2 Mi × 44 ≈ 88 MiB plus that chain's records; and 2 Mi rows each naming
/// a distinct 32-link chain would retain tens of GiB, so they are refused after 1 GiB.
const MAX_UNWIND_WORK: usize = 1 << 30;
/// Cache entries one fallible growth step reserves. The cache holds a shared reference to each validated record, so
/// it is an index into metadata the rows share, not a second store of it.
const CACHE_GROWTH: usize = 64;
/// Spans one fallible growth step reserves for [`RuntimeFunctionTable::metadata_spans`]. The collection grows with the
/// unique records a table reaches, never with the rows that name them.
const SPAN_GROWTH: usize = 64;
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
    /// The validated record. Rows that name one record share it, so a common prolog is parsed and stored once.
    pub unwind: Option<Arc<UnwindInfo>>,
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
    /// The chained record, shared with the row or chain that named it first.
    pub unwind: Arc<UnwindInfo>,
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
    /// Every unique mapped span the loader must verify against the mapped image and make read-only, in table order:
    /// the table itself, then each distinct unwind record and chain link exactly once. Records that rows share
    /// through `Arc` are yielded once, so a table whose rows all name one chain costs one span per link, not one per
    /// row. The collection is fallible; a refused reservation is [`PeError::Allocate`], never an abort.
    pub fn metadata_spans(&self) -> Result<Vec<(Rva, &[u8])>, PeError> {
        let mut spans = SpanSet::new();
        spans.push_table(self.rva, self.table_bytes.as_slice())?;
        for entry in &self.entries {
            if let Some(unwind) = &entry.unwind {
                unwind.collect_spans(&mut spans)?;
            }
        }
        Ok(spans.finish())
    }
}

/// One span per unique RVA, with the vector and its index growing fallibly.
#[derive(Debug)]
struct SpanSet<'a> {
    spans: Vec<(Rva, &'a [u8])>,
    seen: HashSet<u32>,
}

impl<'a> SpanSet<'a> {
    fn new() -> Self {
        Self {
            spans: Vec::new(),
            seen: HashSet::new(),
        }
    }

    /// Reserves room for `additional` more spans. A refused reservation is the typed error, never an abort.
    fn reserve(&mut self, additional: usize) -> Result<(), PeError> {
        if self.spans.len() == self.spans.capacity() {
            self.spans
                .try_reserve(additional)
                .map_err(|_| PeError::Allocate {
                    what: "unwind metadata spans",
                    bytes: additional.saturating_mul(size_of::<(Rva, &[u8])>()),
                })?;
        }
        if self.seen.len() == self.seen.capacity() {
            self.seen
                .try_reserve(additional)
                .map_err(|_| PeError::Allocate {
                    what: "unwind metadata span index",
                    bytes: additional.saturating_mul(size_of::<u32>()),
                })?;
        }
        Ok(())
    }

    /// Adds the table's own span first. Its RVA is not in the index: a record that happens to begin at the table's
    /// address covers different bytes, so it must still be verified.
    fn push_table(&mut self, rva: Rva, bytes: &'a [u8]) -> Result<(), PeError> {
        self.reserve(1)?;
        self.spans.push((rva, bytes));
        Ok(())
    }

    /// Adds `(rva, bytes)` and reports whether it was new.
    fn insert(&mut self, rva: Rva, bytes: &'a [u8]) -> Result<bool, PeError> {
        self.reserve(SPAN_GROWTH)?;
        if !self.seen.insert(rva.0) {
            return Ok(false);
        }
        self.spans.push((rva, bytes));
        Ok(true)
    }

    fn finish(self) -> Vec<(Rva, &'a [u8])> {
        self.spans
    }
}

impl UnwindInfo {
    /// The record at the end of a chain: the primary unwind info that owns the frame register.
    fn primary(&self) -> &Self {
        self.chain
            .last()
            .map_or(self, |chained| chained.unwind.primary())
    }

    /// The number of chain links below this record: how far it extends a walk that names it.
    fn chain_depth(&self) -> usize {
        self.chain
            .first()
            .map_or(0, |chained| 1 + chained.unwind.chain_depth())
    }

    /// Adds this record and its chain to `spans`, each RVA once. A record already collected had its whole chain
    /// collected with it, so the walk stops there.
    fn collect_spans<'a>(&'a self, spans: &mut SpanSet<'a>) -> Result<(), PeError> {
        if !spans.insert(self.rva, self.raw.as_slice())? {
            return Ok(());
        }
        for chained in &self.chain {
            chained.unwind.collect_spans(spans)?;
        }
        Ok(())
    }
}

/// The aggregate work one exception-table parse may spend, in byte-equivalents, and how much it already has.
#[derive(Debug)]
struct WorkBudget {
    spent: usize,
    limit: usize,
}

impl WorkBudget {
    fn new(limit: usize) -> Self {
        Self { spent: 0, limit }
    }

    fn spend(&mut self, work: usize) -> Result<(), PeError> {
        self.spent = self
            .spent
            .checked_add(work)
            .filter(|&spent| spent <= self.limit)
            .ok_or(PeError::WorkBudgetExceeded {
                what: "unwind metadata",
                limit: self.limit,
            })?;
        Ok(())
    }
}

/// What one record read, validated and cached costs: the validation walk, the record and cache entry it retains, and
/// its file bytes.
fn parse_work(bytes: usize) -> usize {
    RECORD_PARSE_WORK + RECORD_NODE_WORK + bytes
}

/// The image's executable spans, sorted and merged once per parse so every row and chain trailer is checked by a binary
/// search instead of a fresh scan and sort of the section table per row.
#[derive(Debug)]
struct ExecutableSpans {
    spans: Vec<(u64, u64)>,
}

impl ExecutableSpans {
    fn new(sections: &[Section]) -> Self {
        let mut spans: Vec<(u64, u64)> = sections
            .iter()
            .filter(|section| section.characteristics & MEM_EXECUTE != 0)
            .map(|section| {
                let start = u64::from(section.virtual_address.0);
                (start, start + u64::from(section.virtual_span()))
            })
            .filter(|(start, end)| start < end)
            .collect();
        spans.sort_unstable_by_key(|&(start, _)| start);
        // Two spans that touch cover one contiguous range, so a range crossing them is still executable.
        let mut merged = 0;
        for read in 0..spans.len() {
            let (start, end) = spans[read];
            if merged > 0 && start <= spans[merged - 1].1 {
                spans[merged - 1].1 = spans[merged - 1].1.max(end);
            } else {
                spans[merged] = (start, end);
                merged += 1;
            }
        }
        spans.truncate(merged);
        Self { spans }
    }

    /// The end of the merged span that could hold `value`: spans never overlap, so only the last one starting at or
    /// below it can.
    fn span_end(&self, value: u64) -> Option<u64> {
        let index = self
            .spans
            .partition_point(|&(start, _)| start <= value)
            .checked_sub(1)?;
        Some(self.spans[index].1)
    }

    /// True when `rva` lies in an executable span.
    fn contains(&self, rva: u32) -> bool {
        let value = u64::from(rva);
        self.span_end(value).is_some_and(|end| value < end)
    }

    /// True when the whole `[begin, end)` range is covered by executable spans. Endpoints alone are not enough: a range
    /// that starts in one executable section and ends in another can cross a non-executable gap.
    fn covers(&self, begin: u32, end: u32) -> bool {
        if begin >= end {
            return false;
        }
        self.span_end(u64::from(begin))
            .is_some_and(|span_end| span_end >= u64::from(end))
    }
}

/// A validated unwind record, kept so rows and chains that name it again reuse its parse, its chain and its storage.
#[derive(Debug)]
struct CachedUnwind {
    /// Links below this record: the deepest a walk through it can be extended.
    depth: usize,
    info: Arc<UnwindInfo>,
}

/// Validated unwind records by RVA. A record is inserted only once its whole chain has validated, so a hit is a
/// record that can neither repeat work nor close a cycle; the map and the rows share one allocation per record.
#[derive(Debug, Default)]
struct UnwindCache {
    records: HashMap<u32, CachedUnwind>,
}

impl UnwindCache {
    fn get(&self, rva: Rva) -> Option<&CachedUnwind> {
        self.records.get(&rva.0)
    }

    fn insert(&mut self, info: Arc<UnwindInfo>) -> Result<(), PeError> {
        if self.records.len() == self.records.capacity() {
            self.records
                .try_reserve(CACHE_GROWTH)
                .map_err(|_| PeError::Allocate {
                    what: "unwind metadata cache",
                    bytes: CACHE_GROWTH * size_of::<(u32, CachedUnwind)>(),
                })?;
        }
        let depth = info.chain_depth();
        self.records
            .insert(info.rva.0, CachedUnwind { depth, info });
        Ok(())
    }
}

/// Copies `bytes` with a fallible allocation: an over-large table or record is a typed error, not an abort.
fn copy_bytes(bytes: &[u8], what: &'static str) -> Result<Vec<u8>, PeError> {
    let mut copy = Vec::new();
    copy.try_reserve_exact(bytes.len())
        .map_err(|_| PeError::Allocate {
            what,
            bytes: bytes.len(),
        })?;
    copy.extend_from_slice(bytes);
    Ok(copy)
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
    /// chained records are followed to a bound of 32 links with cycle detection. Work is bounded: a table over two Mi
    /// rows, or one whose rows, records and shares exceed the aggregate budget, is a typed error.
    pub fn exception_table(&self) -> Result<Option<RuntimeFunctionTable>, PeError> {
        self.exception_table_within(&mut WorkBudget::new(MAX_UNWIND_WORK))
    }

    /// [`Self::exception_table`] with an explicit work budget, so a test can exercise the aggregate cap without an
    /// image sized to exhaust the production budget.
    fn exception_table_within(
        &self,
        work: &mut WorkBudget,
    ) -> Result<Option<RuntimeFunctionTable>, PeError> {
        self.exception_table_bounded(work, MAX_RUNTIME_FUNCTIONS)
    }

    /// [`Self::exception_table_within`] with an explicit row cap, so a test can exercise the row-cap boundary
    /// without building a 24 MiB table.
    fn exception_table_bounded(
        &self,
        work: &mut WorkBudget,
        max_rows: usize,
    ) -> Result<Option<RuntimeFunctionTable>, PeError> {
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
        if count > max_rows {
            return Err(PeError::TooManyEntries {
                what: "runtime functions",
                limit: max_rows,
            });
        }
        work.spend(count * RUNTIME_FUNCTION_LEN as usize)?;
        work.spend(count * size_of::<RuntimeFunction>())?;
        let executable = ExecutableSpans::new(self.sections());
        let mut cache = UnwindCache::default();
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(count)
            .map_err(|_| PeError::Allocate {
                what: "runtime function table",
                bytes: count * size_of::<RuntimeFunction>(),
            })?;
        let table_bytes = copy_bytes(bytes, "exception table")?;
        let mut visited = Vec::new();
        visited
            .try_reserve_exact(MAX_CHAIN_LINKS + 1)
            .map_err(|_| PeError::Allocate {
                what: "unwind chain stack",
                bytes: (MAX_CHAIN_LINKS + 1) * size_of::<Rva>(),
            })?;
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
            if !executable.covers(begin, end) {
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
            visited.clear();
            let unwind = self.parse_unwind_info(
                Rva(unwind_rva),
                0,
                &mut visited,
                &executable,
                &mut cache,
                work,
            )?;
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
            table_bytes,
        }))
    }

    fn parse_unwind_info(
        &self,
        rva: Rva,
        links: usize,
        visited: &mut Vec<Rva>,
        executable: &ExecutableSpans,
        cache: &mut UnwindCache,
        work: &mut WorkBudget,
    ) -> Result<Arc<UnwindInfo>, PeError> {
        if links > MAX_CHAIN_LINKS {
            return Err(PeError::TooManyEntries {
                what: "unwind chain",
                limit: MAX_CHAIN_LINKS,
            });
        }
        if !rva.0.is_multiple_of(4) {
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
        if let Some(cached) = cache.get(rva) {
            // The record validated with its whole chain, so its depth is known: naming it here must not extend the
            // walk past the link bound the uncached traversal would enforce.
            if links + cached.depth > MAX_CHAIN_LINKS {
                return Err(PeError::TooManyEntries {
                    what: "unwind chain",
                    limit: MAX_CHAIN_LINKS,
                });
            }
            // A hit shares the validated record and its whole chain; nothing is re-read, validated or copied.
            work.spend(RECORD_SHARE_WORK)?;
            visited.push(rva);
            return Ok(Arc::clone(&cached.info));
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
        // Charged before the record is built and cached; chained records charge their own parse as the recursion
        // reaches them.
        work.spend(parse_work(raw.len()))?;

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
            // Multiple operations can describe effects that take place at the same offset.
            if let Some(previous) = previous_offset
                && code_offset > previous
            {
                return Err(PeError::Malformed {
                    what: "unwind code order",
                    offset: header_offset + cursor,
                });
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
            if !executable.covers(begin, end) {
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
            let chained = self.parse_unwind_info(
                Rva(unwind_rva),
                links + 1,
                visited,
                executable,
                cache,
                work,
            )?;
            validate_prolog(&chained, Rva(begin), Rva(end))?;
            let primary = chained.primary();
            if primary.frame_register != frame_register || primary.frame_offset != frame_offset {
                return Err(PeError::Malformed {
                    what: "unwind chain frame fields",
                    offset: header_offset,
                });
            }
            chain.try_reserve_exact(1).map_err(|_| PeError::Allocate {
                what: "unwind chain",
                bytes: size_of::<ChainedFunction>(),
            })?;
            chain.push(ChainedFunction {
                begin: Rva(begin),
                end: Rva(end),
                unwind: chained,
            });
        } else if flags & (UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER) != 0 {
            let handler_rva = u32_at(raw, trailer_at, "unwind handler")?;
            if !executable.contains(handler_rva) {
                return Err(PeError::Malformed {
                    what: "unwind handler",
                    offset: header_offset + trailer_at,
                });
            }
            handler = Some(Rva(handler_rva));
        }

        let info = Arc::new(UnwindInfo {
            rva,
            version,
            flags,
            size_of_prolog,
            count_of_codes,
            frame_register,
            frame_offset,
            handler,
            chain,
            raw: copy_bytes(raw, "unwind info")?,
        });
        cache.insert(Arc::clone(&info))?;
        Ok(info)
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
    use std::sync::Arc;

    use super::{
        ExceptionSummary, MAX_CHAIN_LINKS, MAX_RUNTIME_FUNCTIONS, MAX_UNWIND_WORK,
        RECORD_NODE_WORK, RECORD_PARSE_WORK, RECORD_SHARE_WORK, RUNTIME_FUNCTION_LEN,
        RuntimeFunction, SpanSet, WorkBudget, parse_work,
    };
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

        let spans = table.metadata_spans().expect("the metadata spans collect");
        assert_eq!(spans.len(), 5, "the table plus A, B, C and D");
        assert!(
            spans.windows(2).all(|pair| pair[0].0 != pair[1].0),
            "each unique span is yielded once"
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
    fn unwind_codes_sharing_one_prolog_offset_are_accepted() {
        // Version 1, no flags, prolog 1, three codes: UWOP_SAVE_NONVOL (RBX at [rsp+8]) and UWOP_ALLOC_SMALL (8
        // bytes) both become active at prolog offset 1, immediately after the push.
        let bytes = one_entry_unwind_image(
            &[
                0x01, 0x01, 0x03, 0x00, 0x01, 0x34, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00,
            ],
            0x1000,
            0x1010,
            0x40,
        );
        let table = PeImage::parse(&bytes)
            .expect("the fixture parses")
            .exception_table()
            .expect("codes that share a prolog offset are accepted")
            .expect("the fixture has a table");

        let unwind = table.entries[0]
            .unwind
            .as_ref()
            .expect("the entry has unwind info");
        assert_eq!(unwind.count_of_codes, 3);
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

        let mut increasing_offsets = valid.clone();
        increasing_offsets[..8].copy_from_slice(&[0x01, 0x04, 0x02, 0x00, 0x01, 0x02, 0x04, 0x02]);
        assert_malformed(
            table_error(&increasing_offsets, 0x2030, 36),
            "unwind code order",
        );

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

    #[test]
    fn a_table_over_the_row_cap_is_rejected_before_its_rows_are_read() {
        // Every row is zeroed, so none of them can be valid: only a cap checked before the rows are parsed can
        // report the cap instead of the first row's malformed range.
        let rows = MAX_RUNTIME_FUNCTIONS + 1;
        let data = vec![0u8; rows * 12];
        let bytes = image_with_data(&data, &[(DirectoryIndex::Exception, 0, data.len() as u32)]);
        let image = PeImage::parse(&bytes).expect("the fixture parses");

        assert_eq!(
            image.exception_table().err(),
            Some(PeError::TooManyEntries {
                what: "runtime functions",
                limit: MAX_RUNTIME_FUNCTIONS,
            })
        );
    }

    // --- shared metadata and aggregate work -------------------------------------------------------------------

    /// One 8-byte unwind record: version 1, prolog 4, one `UWOP_ALLOC_SMALL` code slot.
    const SHARED_RECORD: [u8; 8] = [0x01, 0x04, 0x01, 0x00, 0x04, 0x32, 0x00, 0x00];
    const SHARED_ROWS: usize = 4;

    /// Writes row `index` of a table at `table_at`: `0x1000 + 8 * index .. +8`, naming `unwind`.
    fn put_row(data: &mut [u8], table_at: usize, index: usize, unwind: u32) {
        let begin = 0x1000 + 8 * index as u32;
        let at = table_at + 12 * index;
        data[at..at + 4].copy_from_slice(&begin.to_le_bytes());
        data[at + 4..at + 8].copy_from_slice(&(begin + 8).to_le_bytes());
        data[at + 8..at + 12].copy_from_slice(&unwind.to_le_bytes());
    }

    /// Four rows that all name the one record at 0x2000, with the table directly after it.
    fn shared_record_image() -> Vec<u8> {
        let table_at = 0x2008;
        let mut data = vec![0u8; 0x08 + 12 * SHARED_ROWS];
        data[..8].copy_from_slice(&SHARED_RECORD);
        for index in 0..SHARED_ROWS {
            put_row(&mut data, 0x08, index, 0x2000);
        }
        unwind_image(&data, table_at - 0x2000, 12 * SHARED_ROWS as u32)
    }

    /// The same four rows, each naming its own copy of the record, laid out from 0x2000.
    fn distinct_record_image() -> Vec<u8> {
        let table_at = 0x2020;
        let mut data = vec![0u8; 0x20 + 12 * SHARED_ROWS];
        for index in 0..SHARED_ROWS {
            let at = 8 * index;
            data[at..at + 8].copy_from_slice(&SHARED_RECORD);
            put_row(&mut data, 0x20, index, 0x2000 + 8 * index as u32);
        }
        unwind_image(&data, table_at - 0x2000, 12 * SHARED_ROWS as u32)
    }

    /// The valid three-row fixture extended with a fourth row that names the same chained record C as the third:
    /// the second row to name C gets a cache hit that shares a whole validated chain.
    fn shared_chain_image() -> Vec<u8> {
        let mut data = valid_unwind_data();
        put_u32(&mut data, 0x54, 0x1030);
        put_u32(&mut data, 0x58, 0x1040);
        put_u32(&mut data, 0x5C, 0x2010);
        unwind_image(&data, 0x30, 48)
    }

    /// A 32-link chain C0..C31 ending at the leaf record P, plus X which chains to C0. A row naming C0 walks exactly
    /// the 32 links the bound allows; a row naming X would walk 33.
    fn long_chain_data() -> Vec<u8> {
        let mut data = vec![0u8; 0x238];
        for index in 0..32u32 {
            let at = 0x10 * index as usize;
            data[at..at + 4].copy_from_slice(&[0x21, 0x00, 0x00, 0x00]);
            put_u32(&mut data, at + 4, 0x1000);
            put_u32(&mut data, at + 8, 0x1020);
            put_u32(&mut data, at + 12, 0x2000 + 0x10 * (index + 1));
        }
        // P at 0x2200: version 1, no flags, no prolog or codes.
        data[0x200..0x204].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        // X at 0x2210: CHAININFO back to C0.
        data[0x210..0x214].copy_from_slice(&[0x21, 0x00, 0x00, 0x00]);
        put_u32(&mut data, 0x214, 0x1000);
        put_u32(&mut data, 0x218, 0x1020);
        put_u32(&mut data, 0x21C, 0x2000);
        // Table at 0x2220: row 0 names C0, row 1 names X.
        for (row, begin, end, unwind) in [
            (0x220, 0x1000u32, 0x1010u32, 0x2000u32),
            (0x22C, 0x1010, 0x1020, 0x2210),
        ] {
            put_u32(&mut data, row, begin);
            put_u32(&mut data, row + 4, end);
            put_u32(&mut data, row + 8, unwind);
        }
        data
    }

    #[test]
    fn rows_that_share_one_unwind_record_validate_it_once() {
        let shared_bytes = shared_record_image();
        let shared_image = PeImage::parse(&shared_bytes).expect("the fixture parses");
        let mut shared_work = WorkBudget::new(MAX_UNWIND_WORK);
        let shared = shared_image
            .exception_table_within(&mut shared_work)
            .expect("the shared record validates")
            .expect("the fixture has a table");
        assert_eq!(shared.entries.len(), SHARED_ROWS);
        let first = shared.entries[0]
            .unwind
            .as_ref()
            .expect("the first row has its record");
        let last = shared.entries[SHARED_ROWS - 1]
            .unwind
            .as_ref()
            .expect("the last row has its record");
        assert!(
            Arc::ptr_eq(first, last),
            "rows that name one record share the validated record, not a copy of it"
        );

        let distinct_bytes = distinct_record_image();
        let distinct_image = PeImage::parse(&distinct_bytes).expect("the fixture parses");
        let mut distinct_work = WorkBudget::new(MAX_UNWIND_WORK);
        distinct_image
            .exception_table_within(&mut distinct_work)
            .expect("the distinct records validate")
            .expect("the fixture has a table");

        assert!(
            shared_work.spent < distinct_work.spent,
            "a shared record is validated and cached once, not once per row: {} vs {}",
            shared_work.spent,
            distinct_work.spent
        );
    }

    #[test]
    fn rows_that_share_a_chained_record_share_its_whole_chain() {
        let bytes = shared_chain_image();
        let image = PeImage::parse(&bytes).expect("the fixture parses");
        let mut work = WorkBudget::new(MAX_UNWIND_WORK);
        let table = image
            .exception_table_within(&mut work)
            .expect("the shared chain validates")
            .expect("the fixture has a table");

        assert_eq!(table.entries.len(), 4);
        let third = table.entries[2]
            .unwind
            .as_ref()
            .expect("the third row has its record");
        let fourth = table.entries[3]
            .unwind
            .as_ref()
            .expect("the fourth row has its record");
        assert!(
            Arc::ptr_eq(third, fourth),
            "the second row that names the chained record shares it, chain included"
        );
        assert_eq!(third.chain.len(), 1);
        assert_eq!(third.chain[0].unwind.rva, Rva(0x2028));
        assert_eq!(fourth.chain[0].unwind.rva, Rva(0x2028));
        assert_eq!(
            table.entries[2].unwind_rva,
            Some(Rva(0x2010)),
            "both rows still name C"
        );
    }

    #[test]
    fn a_cached_record_cannot_extend_a_chain_past_the_link_bound() {
        let data = long_chain_data();
        // C0 alone is exactly 32 links from the top, so a row that names it is valid.
        let alone = unwind_image(&data, 0x220, 12);
        assert!(
            PeImage::parse(&alone)
                .expect("the fixture parses")
                .exception_table()
                .expect("32 links are within the bound")
                .is_some(),
            "the chain alone is accepted"
        );

        // The second row names X, which chains to the already-cached C0: 1 + its depth of 32 is 33 links.
        let both = unwind_image(&data, 0x220, 24);
        assert_eq!(
            PeImage::parse(&both)
                .expect("the fixture parses")
                .exception_table()
                .err(),
            Some(PeError::TooManyEntries {
                what: "unwind chain",
                limit: MAX_CHAIN_LINKS,
            })
        );
    }

    #[test]
    fn a_cached_record_exactly_at_the_link_bound_is_accepted() {
        // Both rows name C0, whose chain alone is 32 links. The second row's cache hit is links 0 + depth 32, which
        // is the last accepted value; only a 33rd link is refused.
        let mut data = long_chain_data();
        put_u32(&mut data, 0x22C + 8, 0x2000);
        let bytes = unwind_image(&data, 0x220, 24);
        let image = PeImage::parse(&bytes).expect("the fixture parses");

        let table = image
            .exception_table()
            .expect("a hit exactly at the link bound is accepted")
            .expect("the fixture has a table");
        assert_eq!(table.entries.len(), 2);
        assert!(
            Arc::ptr_eq(
                table.entries[0]
                    .unwind
                    .as_ref()
                    .expect("the first row has its record"),
                table.entries[1]
                    .unwind
                    .as_ref()
                    .expect("the second row has its record"),
            ),
            "the second row reuses the already-validated chain"
        );
    }

    #[test]
    fn unwind_work_over_the_budget_is_a_typed_error() {
        let bytes = shared_record_image();
        let image = PeImage::parse(&bytes).expect("the fixture parses");
        // The four-row table alone costs more than this, so the budget is exhausted before the first record is read.
        let mut work = WorkBudget::new(12);

        assert_eq!(
            image.exception_table_within(&mut work).err(),
            Some(PeError::WorkBudgetExceeded {
                what: "unwind metadata",
                limit: 12,
            })
        );
    }

    #[test]
    fn the_budget_stops_at_a_record_parse_the_rows_admit() {
        let bytes = shared_record_image();
        let image = PeImage::parse(&bytes).expect("the fixture parses");
        let rows = SHARED_ROWS * row_work();
        let limit = rows + 1;
        let mut work = WorkBudget::new(limit);

        assert_eq!(
            image.exception_table_within(&mut work).err(),
            Some(PeError::WorkBudgetExceeded {
                what: "unwind metadata",
                limit,
            })
        );
    }

    #[test]
    fn the_budget_stops_at_a_cache_hit_the_parse_admits() {
        let bytes = shared_record_image();
        let image = PeImage::parse(&bytes).expect("the fixture parses");
        // Exactly the rows plus one record parse: the first row fits, the second row's hit does not.
        let limit = SHARED_ROWS * row_work() + parse_work(SHARED_RECORD.len());
        let mut work = WorkBudget::new(limit);

        assert_eq!(
            image.exception_table_within(&mut work).err(),
            Some(PeError::WorkBudgetExceeded {
                what: "unwind metadata",
                limit,
            })
        );
    }

    #[test]
    fn the_work_budget_is_inclusive_at_its_exact_limit() {
        let bytes = shared_record_image();
        let image = PeImage::parse(&bytes).expect("the fixture parses");
        // Four rows, one record parse and three cache hits. The rows are charged before the first record is read;
        // every later charge is a reference bump for the shared record. The record charge is spelled out from its
        // three documented terms so this test pins the arithmetic rather than restating `parse_work`.
        let record_work = RECORD_PARSE_WORK + RECORD_NODE_WORK + SHARED_RECORD.len();
        let exact = SHARED_ROWS * row_work() + record_work + (SHARED_ROWS - 1) * RECORD_SHARE_WORK;

        let mut below = WorkBudget::new(exact - 1);
        assert_eq!(
            image.exception_table_within(&mut below).err(),
            Some(PeError::WorkBudgetExceeded {
                what: "unwind metadata",
                limit: exact - 1,
            })
        );

        for limit in [exact, exact + 1] {
            let mut work = WorkBudget::new(limit);
            image
                .exception_table_within(&mut work)
                .expect("a budget at or above the exact cost is accepted")
                .expect("the fixture has a table");
            assert_eq!(work.spent, exact, "no work is charged twice");
        }
    }

    #[test]
    fn the_row_cap_is_inclusive_and_past_it_no_work_is_charged() {
        let bytes = valid_unwind_image();
        let image = PeImage::parse(&bytes).expect("the fixture parses");

        let mut at_cap = WorkBudget::new(MAX_UNWIND_WORK);
        let table = image
            .exception_table_bounded(&mut at_cap, 3)
            .expect("exactly the cap is accepted")
            .expect("the fixture has a table");
        assert_eq!(table.entries.len(), 3);

        let mut below = WorkBudget::new(MAX_UNWIND_WORK);
        assert_eq!(
            image.exception_table_bounded(&mut below, 2).err(),
            Some(PeError::TooManyEntries {
                what: "runtime functions",
                limit: 2,
            })
        );
        assert_eq!(
            below.spent, 0,
            "the row cap is checked before the rows are charged"
        );
    }

    /// Work one row of a full table costs: its twelve table bytes and its entry.
    fn row_work() -> usize {
        RUNTIME_FUNCTION_LEN as usize + size_of::<RuntimeFunction>()
    }

    #[test]
    fn the_work_budget_admits_the_row_cap_and_stops_distinct_chains() {
        let row = row_work();
        // A full row cap whose every row names its own 96-byte record must fit, so the row cap stays the limit a
        // realistic image meets first.
        assert!(MAX_RUNTIME_FUNCTIONS * (row + parse_work(96)) < MAX_UNWIND_WORK);
        // A full row cap of rows that all share one record costs rows plus one share each: sharing is a reference
        // bump, not a per-link copy, so this fits comfortably.
        assert!(MAX_RUNTIME_FUNCTIONS * (row + RECORD_SHARE_WORK) < MAX_UNWIND_WORK);
        // The same rows each naming a distinct 32-link chain must not fit: the budget stops them well before the row
        // cap, which is where a hostile table would otherwise retain tens of GiB of records.
        assert!(MAX_RUNTIME_FUNCTIONS * (row + 32 * parse_work(16)) > MAX_UNWIND_WORK);
    }

    #[test]
    fn rows_that_share_a_chained_record_yield_each_span_once() {
        let bytes = shared_chain_image();
        let image = PeImage::parse(&bytes).expect("the fixture parses");
        let table = image
            .exception_table()
            .expect("the shared chain validates")
            .expect("the fixture has a table");

        let spans = table.metadata_spans().expect("the metadata spans collect");

        // Four rows name A, B, C and C again; C chains to D. Five unique spans, not one per row and link.
        assert_eq!(
            spans.len(),
            5,
            "the table plus the unique records A, B, C and D"
        );
        let mut rvas: Vec<Rva> = spans.iter().map(|(rva, _)| *rva).collect();
        rvas.sort_unstable();
        rvas.dedup();
        assert_eq!(rvas.len(), spans.len(), "no RVA is yielded twice");
        assert!(
            spans.iter().any(|(rva, _)| *rva == Rva(0x2028)),
            "D is reached through C"
        );
    }

    #[test]
    fn a_refused_span_reservation_is_a_typed_error() {
        // `try_reserve` reports a capacity overflow instead of aborting; the collection maps it to the typed error.
        let mut spans = SpanSet::new();

        assert_eq!(
            spans.reserve(usize::MAX),
            Err(PeError::Allocate {
                what: "unwind metadata spans",
                bytes: usize::MAX,
            })
        );
        assert!(spans.spans.is_empty(), "nothing was allocated or collected");
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;
        use crate::RuntimeFunctionTable;
        use crate::exceptions::{UNW_FLAG_CHAININFO, UNW_FLAG_EHANDLER, UNW_FLAG_UHANDLER};

        /// Where the generated record sits: the start of `.rdata`.
        const RECORD_RVA: u32 = 0x2000;
        /// Where the one-row table sits inside `.rdata`, past the largest record.
        const TABLE_OFFSET: u32 = 0x300;

        /// One unwind operation: its code, its operation info and the extra slots it consumes.
        #[derive(Debug, Clone)]
        struct Op {
            operation: u8,
            info: u8,
            extra: Vec<u16>,
        }

        /// Every valid operation except `UWOP_SET_FPREG`, which the frame register decides.
        fn valid_op() -> impl Strategy<Value = Op> {
            let slots = |n: usize| prop::collection::vec(any::<u16>(), n..=n);
            prop_oneof![
                (0u8..16).prop_map(|info| (0u8, info, 0usize)),
                Just((1u8, 0u8, 1usize)),
                Just((1u8, 1u8, 2usize)),
                (0u8..16).prop_map(|info| (2u8, info, 0usize)),
                (0u8..16).prop_map(|info| (4u8, info, 1usize)),
                (0u8..16).prop_map(|info| (5u8, info, 2usize)),
                (0u8..16).prop_map(|info| (8u8, info, 1usize)),
                (0u8..16).prop_map(|info| (9u8, info, 2usize)),
                (0u8..2).prop_map(|info| (10u8, info, 0usize)),
            ]
            .prop_flat_map(move |(operation, info, extra)| {
                slots(extra).prop_map(move |extra| Op {
                    operation,
                    info,
                    extra,
                })
            })
        }

        /// A valid record: its operations (with one `UWOP_SET_FPREG` when there is a frame register), the
        /// prolog size, and the frame byte.
        #[derive(Debug, Clone)]
        struct Record {
            ops: Vec<Op>,
            offsets: Vec<u8>,
            prolog: u8,
            frame: u8,
        }

        fn record() -> impl Strategy<Value = Record> {
            (
                prop::collection::vec(valid_op(), 0..24),
                prop::option::of((1u8..16, 0u8..16, any::<prop::sample::Index>())),
                // The one row's function is 16 bytes, and a prolog may not outgrow it.
                0u8..=16,
                prop::collection::vec(any::<u8>(), 25),
            )
                .prop_map(|(mut ops, frame, prolog, raw_offsets)| {
                    let frame = match frame {
                        Some((register, offset, at)) => {
                            let at = at.index(ops.len() + 1);
                            ops.insert(
                                at,
                                Op {
                                    operation: 3,
                                    info: 0,
                                    extra: Vec::new(),
                                },
                            );
                            register | (offset << 4)
                        }
                        None => 0,
                    };
                    // Code offsets must not exceed the prolog and must not increase.
                    let mut offsets: Vec<u8> = raw_offsets[..ops.len()]
                        .iter()
                        .map(|o| o % (prolog + 1))
                        .collect();
                    offsets.sort_unstable_by(|a, b| b.cmp(a));
                    Record {
                        ops,
                        offsets,
                        prolog,
                        frame,
                    }
                })
        }

        /// The code slots of `record`, in order, and the slot index each operation starts at.
        fn slots(record: &Record) -> (Vec<u16>, Vec<usize>) {
            let mut slots = Vec::new();
            let mut starts = Vec::new();
            for (op, &offset) in record.ops.iter().zip(&record.offsets) {
                starts.push(slots.len());
                slots.push(
                    u16::from(offset) | u16::from(op.operation) << 8 | u16::from(op.info) << 12,
                );
                slots.extend(&op.extra);
            }
            (slots, starts)
        }

        /// The record bytes for `slots` with `count` declared codes: header, slots padded to an even count.
        fn record_bytes(record: &Record, slots: &[u16], count: u8) -> Vec<u8> {
            flagged_record_bytes(record, slots, count, 0)
        }

        /// As [`record_bytes`], with `flags` in the header; any trailer is the caller's to append.
        fn flagged_record_bytes(record: &Record, slots: &[u16], count: u8, flags: u8) -> Vec<u8> {
            let mut bytes = vec![0x01 | flags << 3, record.prolog, count, record.frame];
            for slot in slots {
                bytes.extend(slot.to_le_bytes());
            }
            if slots.len() % 2 == 1 {
                bytes.extend([0, 0]);
            }
            bytes
        }

        /// A one-row table naming the record at `RECORD_RVA`, and the record's file offset.
        fn parse(record_bytes: &[u8]) -> (Result<Option<RuntimeFunctionTable>, PeError>, usize) {
            let mut data = vec![0u8; TABLE_OFFSET as usize + 12];
            data[..record_bytes.len()].copy_from_slice(record_bytes);
            put_u32(&mut data, TABLE_OFFSET as usize, 0x1000);
            put_u32(&mut data, TABLE_OFFSET as usize + 4, 0x1010);
            put_u32(&mut data, TABLE_OFFSET as usize + 8, RECORD_RVA);
            let bytes = unwind_image(&data, TABLE_OFFSET, 12);
            let Ok(image) = PeImage::parse(&bytes) else {
                panic!("the generated image's headers parse");
            };
            let Some(at) = image.rva_to_offset(Rva(RECORD_RVA), 1) else {
                panic!("the record is file-backed");
            };
            (image.exception_table(), at)
        }

        /// One runtime function row: begin, end, unwind RVA.
        type Row = (u32, u32, u32);

        /// `rows` as a table at `TABLE_OFFSET` naming a no-code record at `RECORD_RVA`, and the table's file
        /// offset.
        fn parse_rows(rows: &[Row]) -> (Result<Option<RuntimeFunctionTable>, PeError>, usize) {
            let mut data = vec![0u8; TABLE_OFFSET as usize + 12 * rows.len()];
            data[..4].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]);
            for (index, &(begin, end, unwind)) in rows.iter().enumerate() {
                let at = TABLE_OFFSET as usize + 12 * index;
                put_u32(&mut data, at, begin);
                put_u32(&mut data, at + 4, end);
                put_u32(&mut data, at + 8, unwind);
            }
            let bytes = unwind_image(&data, TABLE_OFFSET, 12 * rows.len() as u32);
            let Ok(image) = PeImage::parse(&bytes) else {
                panic!("the generated image's headers parse");
            };
            let Some(at) = image.rva_to_offset(Rva(RECORD_RVA + TABLE_OFFSET), 1) else {
                panic!("the table is file-backed");
            };
            (image.exception_table(), at)
        }

        /// Sorted, non-overlapping rows inside the 0x40-byte executable `.text`, each naming the record.
        fn rows() -> impl Strategy<Value = Vec<Row>> {
            prop::collection::btree_set(0x1000u32..0x1040, 2..16).prop_map(|bounds| {
                let bounds: Vec<u32> = bounds.into_iter().collect();
                bounds
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|[begin, end]| (*begin, *end, RECORD_RVA))
                    .collect()
            })
        }

        fn config() -> ProptestConfig {
            ProptestConfig {
                cases: 128,
                failure_persistence: None,
                ..ProptestConfig::default()
            }
        }

        proptest! {
            #![proptest_config(config())]

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn valid_unwind_codes_parse_to_their_own_bytes(record in record()) {
                let (slots, _) = slots(&record);
                let bytes = record_bytes(&record, &slots, slots.len() as u8);
                let (table, _) = parse(&bytes);
                let table = table.map(|table| table.map(|mut table| table.entries.remove(0)));
                let Ok(Some(RuntimeFunction { unwind: Some(info), .. })) = table else {
                    return Err(TestCaseError::fail(format!("{table:?}")));
                };
                prop_assert_eq!(
                    (info.size_of_prolog, info.count_of_codes, info.frame_register, info.frame_offset),
                    (record.prolog, slots.len() as u8, record.frame & 0x0F, record.frame >> 4)
                );
                prop_assert_eq!(&info.raw, &bytes);
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn an_operation_missing_its_slots_is_malformed_at_that_code(
                record in record(),
                cut in 1usize..3,
            ) {
                let (slots, starts) = slots(&record);
                let last = record.ops.len().checked_sub(1);
                prop_assume!(last.is_some_and(|last| record.ops[last].extra.len() >= cut));
                let last = last.unwrap_or_default();
                let count = slots.len() - cut;
                let bytes = record_bytes(&record, &slots[..count], count as u8);
                let (table, at) = parse(&bytes);
                prop_assert_eq!(
                    table.map(|_| ()),
                    Err(PeError::Malformed { what: "unwind code slots", offset: at + 4 + 2 * starts[last] })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn an_unknown_operation_is_malformed_at_that_code(
                record in record(),
                index in any::<prop::sample::Index>(),
                bad in prop_oneof![
                    (prop::sample::select(vec![6u8, 7, 11, 12, 13, 14, 15]), 0u8..16),
                    (Just(1u8), 2u8..16),
                    (Just(10u8), 2u8..16),
                    (Just(3u8), 1u8..16),
                ],
            ) {
                prop_assume!(!record.ops.is_empty());
                let (mut slots, starts) = slots(&record);
                let op = index.index(record.ops.len());
                let (operation, info) = bad;
                let start = starts[op];
                slots[start] = (slots[start] & 0xFF) | u16::from(operation) << 8 | u16::from(info) << 12;
                let bytes = record_bytes(&record, &slots, slots.len() as u8);
                let (table, at) = parse(&bytes);
                prop_assert_eq!(
                    table.map(|_| ()),
                    Err(PeError::Malformed { what: "unwind operation", offset: at + 4 + 2 * start })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn a_prolog_longer_than_its_function_is_malformed(record in record(), extra in 1u8..=239) {
                let (slots, _) = slots(&record);
                let mut bytes = record_bytes(&record, &slots, slots.len() as u8);
                bytes[1] = 16 + extra;
                let (table, _) = parse(&bytes);
                prop_assert_eq!(
                    table.map(|_| ()),
                    Err(PeError::Malformed { what: "unwind prolog size", offset: RECORD_RVA as usize })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn unknown_or_conflicting_flags_are_malformed(
                record in record(),
                flags in prop_oneof![8u8..32, Just(UNW_FLAG_CHAININFO | UNW_FLAG_EHANDLER),
                    Just(UNW_FLAG_CHAININFO | UNW_FLAG_UHANDLER)],
            ) {
                let (slots, _) = slots(&record);
                let bytes = flagged_record_bytes(&record, &slots, slots.len() as u8, flags);
                let (table, at) = parse(&bytes);
                prop_assert_eq!(
                    table.map(|_| ()),
                    Err(PeError::Malformed { what: "unwind flags", offset: at })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn a_bad_trailer_is_malformed_at_the_trailer(
                record in record(),
                bad in 0usize..5,
            ) {
                let (slots, _) = slots(&record);
                let (flags, trailer, what, past) = match bad {
                    // `.text` is 0x40 bytes from 0x1000, so 0x1040 is one past its last executable byte.
                    4 => (UNW_FLAG_EHANDLER, [0x1040, 0, 0], "unwind handler", 0),
                    0 => (UNW_FLAG_CHAININFO, [0x1010u32, 0x1010, 0x2000], "unwind chain range", 0),
                    1 => (UNW_FLAG_CHAININFO, [0x1000, 0x1050, 0x2000], "unwind chain code", 0),
                    2 => (UNW_FLAG_CHAININFO, [0x1000, 0x1010, 0], "unwind chain info", 8),
                    _ => (UNW_FLAG_EHANDLER, [0x2000, 0, 0], "unwind handler", 0),
                };
                let mut bytes = flagged_record_bytes(&record, &slots, slots.len() as u8, flags);
                let trailer_at = bytes.len();
                for word in trailer {
                    bytes.extend(word.to_le_bytes());
                }
                let (table, at) = parse(&bytes);
                prop_assert_eq!(
                    table.map(|_| ()),
                    Err(PeError::Malformed { what, offset: at + trailer_at + past })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn valid_rows_parse_in_order(rows in rows()) {
                let (table, _) = parse_rows(&rows);
                let table = table.map(|table| {
                    table.map(|table| {
                        table.entries.iter().map(|entry| (entry.begin.0, entry.end.0)).collect::<Vec<_>>()
                    })
                });
                let expected: Vec<(u32, u32)> = rows.iter().map(|&(begin, end, _)| (begin, end)).collect();
                prop_assert_eq!(table, Ok(Some(expected)));
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn a_bad_row_is_malformed_at_that_row(
                mut rows in rows(),
                index in any::<prop::sample::Index>(),
                bad in 0usize..5,
            ) {
                let row = index.index(rows.len());
                let (what, past) = match bad {
                    0 => {
                        rows[row].1 = rows[row].0;
                        ("runtime function range", 0)
                    }
                    1 => {
                        rows[row].2 = 0;
                        ("runtime function unwind info", 8)
                    }
                    2 => {
                        rows[row] = (0x2000, 0x2004, RECORD_RVA);
                        // A row past every later row's start is out of order before it is non-executable.
                        if row + 1 < rows.len() {
                            rows.truncate(row + 1);
                        }
                        ("runtime function code", 0)
                    }
                    _ if row == 0 => {
                        rows[row].1 = rows[row].0;
                        ("runtime function range", 0)
                    }
                    3 => {
                        rows[row].0 = rows[row - 1].0;
                        rows[row].1 = rows[row].1.max(rows[row].0 + 1);
                        ("runtime function order", 0)
                    }
                    _ => {
                        let (previous_begin, previous_end) = (rows[row - 1].0, rows[row - 1].1);
                        rows[row].0 = previous_end - 1;
                        rows[row].1 = rows[row].1.max(rows[row].0 + 1);
                        // Starting inside a one-byte previous row is also starting at its begin.
                        if previous_end - 1 == previous_begin {
                            ("runtime function order", 0)
                        } else {
                            ("runtime function overlap", 0)
                        }
                    }
                };
                let (table, at) = parse_rows(&rows);
                prop_assert_eq!(
                    table.map(|_| ()),
                    Err(PeError::Malformed { what, offset: at + 12 * row + past })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn a_code_after_a_lower_offset_is_malformed_at_that_code(
                record in record(),
                index in any::<prop::sample::Index>(),
            ) {
                prop_assume!(record.ops.len() >= 2);
                let op = 1 + index.index(record.ops.len() - 1);
                prop_assume!(record.offsets[op - 1] < record.prolog);
                let (mut slots, starts) = slots(&record);
                let start = starts[op];
                slots[start] = (slots[start] & 0xFF00) | u16::from(record.offsets[op - 1] + 1);
                let bytes = record_bytes(&record, &slots, slots.len() as u8);
                let (table, at) = parse(&bytes);
                prop_assert_eq!(
                    table.map(|_| ()),
                    Err(PeError::Malformed { what: "unwind code order", offset: at + 4 + 2 * start })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn a_code_past_the_prolog_is_malformed_at_that_code(
                record in record(),
                index in any::<prop::sample::Index>(),
            ) {
                prop_assume!(!record.ops.is_empty());
                let (mut slots, starts) = slots(&record);
                let op = index.index(record.ops.len());
                let start = starts[op];
                slots[start] = (slots[start] & 0xFF00) | u16::from(record.prolog + 1);
                let bytes = record_bytes(&record, &slots, slots.len() as u8);
                let (table, at) = parse(&bytes);
                prop_assert_eq!(
                    table.map(|_| ()),
                    Err(PeError::Malformed { what: "unwind code offset", offset: at + 4 + 2 * start })
                );
            }
        }
    }
}
