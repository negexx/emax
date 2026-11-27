//! A title range and the interface that reports it.

/// A borrowed raw handle (a section handle, for now), kept as a plain `isize` so the range
/// interface does not leak `windows` types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RawHandle(pub isize);

/// What backs a title range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backing {
    /// A whole `VirtualAlloc` allocation: `va` is its base, `len` its full size, every page
    /// committed, one protection.
    WholeAllocation,
    /// A committed part of a private allocation (needs `ID3D12Device13`).
    PrivatePart,
    /// Pages of a section mapped as a title view at `va`. `section` is borrowed (A2 owns it);
    /// G1 maps its own second view of `[offset, offset + len)` and opens that.
    SectionView { section: RawHandle, offset: u64 },
}

/// One contiguous range of title memory and what backs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleRange {
    pub va: u64,
    pub len: u64,
    pub backing: Backing,
}

/// The kind of heap window a range becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    Whole,
    Part,
    SectionView,
}

/// What the title's memory is at a range. Slice A2's range registry implements this.
///
/// Implementations must be cheap and non-blocking, and must not call back into `emax-gpu`.
/// `pinned` runs on the `emax-gpu-open` worker. `unpinned` runs on the completion thread
/// normally, on the `emax-gpu-open` worker when a pinned range fails to open, and on the
/// thread that drops the `Spine` when its final collect retires a window.
pub trait TitleMemory: Send + Sync {
    /// What backs `[va, va + len)` now, or `None` if it isn't one contiguous, committed,
    /// uniformly protected range. It returns a range only if the title will not decommit,
    /// free or reprotect it while a heap stands on it.
    fn describe(&self, va: u64, len: u64) -> Option<TitleRange>;

    /// G1 has opened a heap over this range: the title must not decommit, free or reprotect
    /// it (whole/part), or the second view keeps the pages alive (section view). Called
    /// before the heap exists.
    fn pinned(&self, range: &TitleRange);

    /// Every queue has passed the last use of that heap and it is closed: the range is the
    /// title's again.
    fn unpinned(&self, range: &TitleRange);
}
