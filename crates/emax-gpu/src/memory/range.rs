//! A title range, the acquire that holds it, and the interface that reports it.

use emax_core::TitleVa;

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
///
/// A value is the acquire's own token: [`TitleMemory::try_pin`] produces exactly one per
/// successful acquire and [`TitleMemory::unpin`] consumes whole tokens. It is deliberately
/// neither `Clone` nor `Copy`, so one acquire cannot be released twice through two copies.
#[derive(Debug, PartialEq, Eq)]
pub struct TitleRange {
    pub va: TitleVa,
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

/// What the title's memory is at a range, and the acquire that holds it. Slice A2's range
/// registry implements this.
///
/// Implementations must be cheap and non-blocking, and must not call back into `emax-gpu`:
/// [`TitleMemory::unpin`] runs from the spine's retirement, so reentering the spine from either
/// method would deadlock it. `unpin` may run on the `emax-gpu-open` worker (a gated or failed
/// open), on the spine's completion thread (retirement), or on any thread that drops the last
/// owner of the range: the window's retirement, or the final
/// [`BufferLease`](crate::memory::BufferLease) drop, before or after retirement. The trait is
/// `Send + Sync`; no thread affinity is promised.
///
/// # Safety
///
/// [`TitleMemory::try_pin`] must validate the range and hold it, together with any backing
/// handle it names, as one operation against the title's free, decommit, reprotect, remap and
/// close: the check that the range is still live and the record that holds it happen under one
/// lock (or one equivalent commit point), so a mutation either wins before the acquire — and
/// the call reports `None` — or loses to it and stays blocked or refused until the release.
/// The registry's own synchronization must make that ordering hold against its mutations.
///
/// After `Some` returns, and until the caller releases it, the range stays as reported:
///
/// - [`Backing::WholeAllocation`]: the whole allocation stays committed and uniformly
///   protected, and is not freed or remapped.
/// - [`Backing::PrivatePart`]: the committed span stays mapped and uniformly protected, and the
///   allocation containing it is not freed or decommitted.
/// - [`Backing::SectionView`]: the section handle stays open, and the checked `offset` and
///   `len` stay valid, through the secondary view's creation and teardown.
///
/// Each successful call arms exactly one release: the caller must call
/// [`TitleMemory::unpin`] once, after the last use of the range, with the range it received,
/// and must not call it otherwise. `None` acquires nothing and arms no release.
///
/// Implementing the trait without `unsafe` must not compile; the implementation asserts the
/// contract above for every range it reports:
///
/// ```compile_fail,E0200
/// use emax_core::TitleVa;
/// use emax_gpu::memory::{Backing, TitleMemory, TitleRange};
///
/// struct NoContract;
///
/// impl TitleMemory for NoContract {
///     fn try_pin(&self, va: TitleVa, len: u64) -> Option<TitleRange> {
///         Some(TitleRange {
///             va,
///             len,
///             backing: Backing::WholeAllocation,
///         })
///     }
///
///     unsafe fn unpin(&self, _range: &TitleRange) {}
/// }
/// ```
pub unsafe trait TitleMemory: Send + Sync {
    /// Acquires `[va, va + len)`: `Some` with the canonical range and backing, now held until
    /// [`TitleMemory::unpin`], or `None` if it is not one live, contiguous, committed and
    /// uniformly protected range. A `None` acquires and holds nothing.
    fn try_pin(&self, va: TitleVa, len: u64) -> Option<TitleRange>;

    /// Releases a range that [`TitleMemory::try_pin`] acquired, restoring the title's own
    /// control of it.
    ///
    /// # Safety
    ///
    /// `range` must be a range this provider returned from a successful
    /// [`TitleMemory::try_pin`], must not have been released before, and every GPU and CPU use
    /// of it must have finished. Releasing it twice, releasing a range this provider did not
    /// acquire, or releasing it while it is still in use ends the range's validity while a
    /// heap or the title still relies on it.
    unsafe fn unpin(&self, range: &TitleRange);
}
