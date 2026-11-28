//! Process exit codes: the ones the host reserves for itself, and the test title's own "TLS broken" code.
//!
//! A title that runs returns its own code; anything the host fails at exits with one of these, far from the small
//! numbers a test title uses.
//!
//! This module also defines the fixed runtime snapshot the host and the launcher share: one aligned terminal word
//! followed by 262,144 aligned saturating counters at a 4 KiB offset. The Win32 mapping that backs it belongs to the
//! launcher's IPC layer; here it is a slice of atomics, so every operation is safe and the layout is a constant.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::events::{ImportId, MAX_IMPORT_ROWS};

/// Byte offset of the terminal word in the runtime snapshot. It is the first 64-bit word of the mapping.
pub const SNAPSHOT_TERMINAL_OFFSET: usize = 0;
/// Byte offset of the counter bank. The first counter is page-aligned, so no counter shares a cache line with the
/// terminal word.
pub const SNAPSHOT_COUNTER_OFFSET: usize = 4096;
/// One counter per manifest import id, indexed by that id.
pub const SNAPSHOT_COUNTER_COUNT: usize = MAX_IMPORT_ROWS;
/// The whole fixed mapping: one terminal word, padding to 4 KiB, then the counter bank.
pub const SNAPSHOT_BYTES: usize = SNAPSHOT_COUNTER_OFFSET + SNAPSHOT_COUNTER_COUNT * 8;
/// The snapshot as 64-bit words. [`SNAPSHOT_BYTES`] is already a multiple of the page size.
pub const SNAPSHOT_WORDS: usize = SNAPSHOT_BYTES / 8;

/// Which terminal path won the one first-writer claim. The value is the high 32 bits of the terminal word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum TerminalKind {
    /// The title's entry returned; the payload is the return code.
    EntryReturn = 1,
    /// The title called an import with no rule; the payload is the zero-based manifest import id.
    UnresolvedImport = 2,
    /// A stub call panicked; the payload is the zero-based manifest import id.
    StubPanic = 3,
}

impl TerminalKind {
    /// The kind for a raw high word, or `None` when the tag is not one this ABI defines.
    pub fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(Self::EntryReturn),
            2 => Some(Self::UnresolvedImport),
            3 => Some(Self::StubPanic),
            _ => None,
        }
    }
}

/// The single terminal event: `kind << 32 | payload`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalWord {
    raw: u64,
    kind: TerminalKind,
}

impl TerminalWord {
    /// Encodes `kind` in the high 32 bits and `payload` in the low 32 bits.
    pub fn new(kind: TerminalKind, payload: u32) -> Self {
        Self {
            raw: (u64::from(kind as u32) << 32) | u64::from(payload),
            kind,
        }
    }

    /// Decodes a claimed word, or `None` for the unclaimed zero word and for an unknown tag.
    pub fn from_raw(raw: u64) -> Option<Self> {
        let kind = u32::try_from(raw >> 32).ok()?;
        Some(Self {
            raw,
            kind: TerminalKind::from_raw(kind)?,
        })
    }

    /// The word as it sits in the mapping.
    pub fn raw(self) -> u64 {
        self.raw
    }

    pub fn kind(self) -> TerminalKind {
        self.kind
    }

    pub fn payload(self) -> u32 {
        self.raw as u32
    }

    /// The return code of an [`TerminalKind::EntryReturn`] word.
    pub fn return_code(self) -> Option<u32> {
        (self.kind() == TerminalKind::EntryReturn).then(|| self.payload())
    }

    /// The manifest import id of a trap word.
    pub fn import_id(self) -> Option<ImportId> {
        (self.kind() != TerminalKind::EntryReturn).then(|| ImportId::new(self.payload()))
    }
}

/// What the parent read from the terminal word before it interpreted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalRecord {
    /// Still zero: no terminal path published before the process ended.
    Unclaimed,
    /// One terminal path published a word this ABI defines.
    Claimed(TerminalWord),
    /// A non-zero word whose kind is not 1, 2 or 3.
    Unknown { raw: u64 },
}

impl TerminalRecord {
    /// Classifies a raw terminal word.
    pub fn from_raw(raw: u64) -> Self {
        if raw == 0 {
            Self::Unclaimed
        } else {
            match TerminalWord::from_raw(raw) {
                Some(word) => Self::Claimed(word),
                None => Self::Unknown { raw },
            }
        }
    }

    /// The raw word, with zero for [`TerminalRecord::Unclaimed`].
    pub fn raw(self) -> u64 {
        match self {
            Self::Unclaimed => 0,
            Self::Claimed(word) => word.raw(),
            Self::Unknown { raw } => raw,
        }
    }

    /// The word when one terminal path claimed it with a known kind.
    pub fn claimed(self) -> Option<TerminalWord> {
        match self {
            Self::Claimed(word) => Some(word),
            Self::Unclaimed | Self::Unknown { .. } => None,
        }
    }
}

/// The parent's bounded copy of the runtime snapshot, read after confirmed child termination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSnapshot {
    terminal: TerminalRecord,
    counts: Vec<u64>,
}

impl RuntimeSnapshot {
    /// Builds a snapshot from a terminal word and the acquired counts. `None` when `counts` is over the row cap, so a
    /// snapshot can never retain more than the fixed mapping holds.
    pub fn new(terminal: TerminalRecord, counts: Vec<u64>) -> Option<Self> {
        if counts.len() > SNAPSHOT_COUNTER_COUNT {
            return None;
        }
        Some(Self { terminal, counts })
    }

    pub fn terminal(&self) -> TerminalRecord {
        self.terminal
    }

    /// The acquired counts, indexed by manifest import id.
    pub fn counts(&self) -> &[u64] {
        &self.counts
    }

    /// The count for one import id, or `None` past the acquired rows.
    pub fn count(&self, id: ImportId) -> Option<u64> {
        self.counts.get(id.index()).copied()
    }

    /// True when any counter sits at its maximum, so its real count may have been truncated.
    pub fn possibly_saturated(&self) -> bool {
        self.counts.contains(&u64::MAX)
    }
}

/// The host's view of the fixed runtime snapshot: the terminal word at word zero and one saturating counter per
/// import id at byte 4096.
///
/// The caller supplies the words of the mapping it created; this type only ever performs atomic operations on them.
/// There is no accessor for a mutable word and no way to resize the view, so a stub call is one atomic update and
/// cannot allocate or format.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeCounters<'a> {
    words: &'a [AtomicU64],
}

impl<'a> RuntimeCounters<'a> {
    /// A view over exactly the fixed mapping.
    pub fn new(words: &'a [AtomicU64]) -> Option<Self> {
        (words.len() == SNAPSHOT_WORDS).then_some(Self { words })
    }

    /// Claims the terminal word for one path. The first claim wins and every later claim loses, so competing terminal
    /// paths keep the first status; the caller uses that outcome to decide whether it owns termination.
    pub fn claim(&self, kind: TerminalKind, payload: u32) -> bool {
        let word = TerminalWord::new(kind, payload).raw();
        self.words[0]
            .compare_exchange(0, word, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Adds one to `id`'s counter and returns the new count. The counter saturates at `u64::MAX`; `None` is an import
    /// id past the bank, which the validated manifest can never name. No allocation, no formatting, no I/O.
    ///
    /// The update is relaxed: a counter is independent of every other word, and the parent reads it only after it
    /// observed the process terminate, which already orders the writes it made before that.
    pub fn bump(&self, id: ImportId) -> Option<u64> {
        let counter = self.words.get(SNAPSHOT_COUNTER_OFFSET / 8 + id.index())?;
        // `try_update` is stable from 1.95, above this workspace's declared 1.85 MSRV; a compare-exchange loop keeps
        // the MSRV.
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            let Some(next) = current.checked_add(1) else {
                return Some(current);
            };
            match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return Some(next),
                Err(observed) => current = observed,
            }
        }
    }

    /// The terminal record as it stands.
    pub fn terminal(&self) -> TerminalRecord {
        TerminalRecord::from_raw(self.words[0].load(Ordering::Acquire))
    }

    /// The count for one import id.
    pub fn count(&self, id: ImportId) -> Option<u64> {
        self.words
            .get(SNAPSHOT_COUNTER_OFFSET / 8 + id.index())
            .map(|counter| counter.load(Ordering::Acquire))
    }

    /// Copies the terminal record and the first `rows` counters. The parent calls this only after confirmed
    /// termination; `rows` is the manifest's declared import count.
    pub fn snapshot(&self, rows: u32) -> Option<RuntimeSnapshot> {
        let rows = usize::try_from(rows).ok()?;
        if rows > SNAPSHOT_COUNTER_COUNT {
            return None;
        }
        let counts = self.words[SNAPSHOT_COUNTER_OFFSET / 8..SNAPSHOT_COUNTER_OFFSET / 8 + rows]
            .iter()
            .map(|counter| counter.load(Ordering::Acquire))
            .collect();
        RuntimeSnapshot::new(self.terminal(), counts)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ExitCode {
    /// Parsing, mapping, relocating, binding or protecting the image failed.
    LoaderFailed = 0xE0A0_0001,
    /// The title called an import with no rule; the trap event names it.
    UnresolvedImport = 0xE0A0_0002,
    /// The host's own command line is wrong.
    BadArguments = 0xE0A0_0003,
}

/// The test title's own code for "the worker thread did not see the TLS template" (`test-titles/basic`). The title
/// owns this number; it is documented here because the run tests assert on it.
pub const TITLE_TLS_BROKEN: u32 = 0x46;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    #[test]
    fn reserved_codes_are_the_documented_values() {
        assert_eq!(ExitCode::LoaderFailed as u32, 0xE0A0_0001);
        assert_eq!(ExitCode::UnresolvedImport as u32, 0xE0A0_0002);
        assert_eq!(ExitCode::BadArguments as u32, 0xE0A0_0003);
        assert_eq!(TITLE_TLS_BROKEN, 0x46);
        assert!(
            TITLE_TLS_BROKEN < ExitCode::LoaderFailed as u32,
            "a title's own code never collides with a host failure"
        );
    }

    #[test]
    fn runtime_counter_and_terminal_layout_are_fixed() {
        // The mapping is one 64-bit terminal word, then the counters at 4 KiB, eight bytes per import id.
        assert_eq!(SNAPSHOT_TERMINAL_OFFSET, 0);
        assert_eq!(SNAPSHOT_COUNTER_OFFSET, 4096);
        assert_eq!(SNAPSHOT_COUNTER_COUNT, 262_144);
        assert_eq!(SNAPSHOT_BYTES, 4096 + 262_144 * 8);
        assert_eq!(SNAPSHOT_BYTES % 8, 0);
        assert_eq!(SNAPSHOT_BYTES % 4096, 0, "the whole mapping is page-sized");
        assert_eq!(SNAPSHOT_COUNTER_OFFSET % 8, 0);
        assert_eq!(
            SNAPSHOT_COUNTER_OFFSET + (SNAPSHOT_COUNTER_COUNT - 1) * 8 + 8,
            SNAPSHOT_BYTES,
            "the last counter ends at the end of the mapping"
        );

        let words: Vec<AtomicU64> = (0..SNAPSHOT_WORDS).map(|_| AtomicU64::new(0)).collect();
        assert!(
            RuntimeCounters::new(&words[..SNAPSHOT_WORDS - 1]).is_none(),
            "the fixed layout is the whole mapping"
        );
        let counters = RuntimeCounters::new(&words).expect("the fixed mapping");

        // One first writer claims the terminal word; a competing path loses and changes nothing.
        assert_eq!(counters.terminal(), TerminalRecord::Unclaimed);
        assert!(counters.claim(TerminalKind::EntryReturn, 0x45));
        assert!(!counters.claim(TerminalKind::StubPanic, 2));
        assert_eq!(
            counters.terminal(),
            TerminalRecord::Claimed(TerminalWord::new(TerminalKind::EntryReturn, 0x45))
        );
        assert_eq!(
            counters.terminal().raw() >> 32,
            u64::from(TerminalKind::EntryReturn as u32),
            "the kind is in the high 32 bits"
        );
        assert_eq!(
            counters.terminal().raw() & u64::from(u32::MAX),
            0x45,
            "the payload is in the low 32 bits"
        );
        assert_ne!(words[0].load(Ordering::Acquire), 0);

        // Payload zero is still a claim: the word is non-zero because the kind is.
        let zero_words: Vec<AtomicU64> = (0..SNAPSHOT_WORDS).map(|_| AtomicU64::new(0)).collect();
        let zero = RuntimeCounters::new(&zero_words).expect("the fixed mapping");
        assert!(zero.claim(TerminalKind::UnresolvedImport, 0));
        assert_eq!(
            zero.terminal(),
            TerminalRecord::Claimed(TerminalWord::new(TerminalKind::UnresolvedImport, 0))
        );
        assert_ne!(zero_words[0].load(Ordering::Acquire), 0);

        // The maximum index is addressable and one past the bank is not.
        assert_eq!(counters.bump(ImportId::new(262_143)), Some(1));
        assert_eq!(counters.count(ImportId::new(262_143)), Some(1));
        assert_eq!(counters.bump(ImportId::new(262_144)), None);
        assert_eq!(counters.count(ImportId::new(262_144)), None);
        assert_eq!(
            words[(SNAPSHOT_COUNTER_OFFSET / 8) - 1].load(Ordering::Acquire),
            0,
            "nothing is written between the terminal word and the counters"
        );

        // Counters saturate at their maximum; the parent treats that as possibly truncated.
        words[SNAPSHOT_COUNTER_OFFSET / 8].store(u64::MAX, Ordering::Relaxed);
        assert_eq!(counters.bump(ImportId::new(0)), Some(u64::MAX));
        assert_eq!(counters.count(ImportId::new(0)), Some(u64::MAX));

        // A call updates one counter and produces no frame and no terminal record: the update path has no sink,
        // returns a plain count, allocates nothing and formats nothing.
        let before = counters.terminal();
        for _ in 0..1_000 {
            assert!(counters.bump(ImportId::new(2)).is_some());
        }
        assert_eq!(counters.terminal(), before, "a call produces no frame");
        assert_eq!(counters.count(ImportId::new(2)), Some(1_000));

        // The parent reads one bounded snapshot after termination.
        let snapshot = counters.snapshot(3).expect("three rows fit");
        assert_eq!(snapshot.counts(), &[u64::MAX, 0, 1_000]);
        assert_eq!(snapshot.terminal(), counters.terminal());
        assert_eq!(snapshot.count(ImportId::new(2)), Some(1_000));
        assert_eq!(snapshot.count(ImportId::new(3)), None);
        assert!(snapshot.possibly_saturated());
        assert!(counters.snapshot((MAX_IMPORT_ROWS + 1) as u32).is_none());
        assert!(
            RuntimeSnapshot::new(TerminalRecord::Unclaimed, vec![0; MAX_IMPORT_ROWS + 1]).is_none(),
            "a snapshot over the row cap is refused"
        );
        let quiet =
            RuntimeSnapshot::new(TerminalRecord::Unclaimed, vec![0, 1]).expect("two rows fit");
        assert!(!quiet.possibly_saturated());
    }
}
