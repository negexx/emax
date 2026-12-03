//! A [`TitleMemory`] for tests that makes real memory: whole `VirtualAlloc` allocations,
//! parts of a private allocation, and pagefile sections with a mapped title view.
//!
//! Every acquire and every mutation the title can make to a range takes the same [`Mutex`], so
//! the double linearizes them as the real registry must: `try_pin` records the pin before it
//! returns, and [`TestTitleMemory::free_whole`], [`TestTitleMemory::free_private`] and
//! [`TestTitleMemory::close_section`] refuse any range a pin holds. Every allocation and
//! section handle it reports stays valid until the pin's release, and the double frees or
//! closes it only afterwards.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use emax_core::TitleVa;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
    MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_PROTECTION_FLAGS, PAGE_READWRITE, SEC_COMMIT,
    SEC_RESERVE, UnmapViewOfFile, VIRTUAL_ALLOCATION_TYPE, VirtualAlloc, VirtualFree,
};
use windows::core::PCWSTR;

use super::stride::check_headroom;
use super::{Backing, RawHandle, Stride, TitleMemory, TitleRange};
use crate::error::GpuError;
use crate::probe::context::commit_headroom;

/// A `try_pin` or `unpin` call, in the order it happened, with the range's address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum Event {
    Pinned,
    Unpinned,
}

struct WholeAllocation {
    base: TitleVa,
    len: u64,
}

struct PartAllocation {
    base: TitleVa,
    total: u64,
    offset: u64,
    len: u64,
}

struct SectionAllocation {
    view: TitleVa,
    len: u64,
    section: isize,
}

#[derive(Default)]
struct State {
    whole: Vec<WholeAllocation>,
    /// Windows of strides the test adopted; the double owns the `Stride`s and drops them with
    /// this state, after the `Drop` pin check.
    adopted: Vec<Stride>,
    parts: Vec<PartAllocation>,
    sections: Vec<SectionAllocation>,
    events: Vec<(Event, TitleVa)>,
    /// Every range an acquire currently holds, with the length it was acquired at.
    pinned: Vec<(TitleVa, u64)>,
    /// A backing the next successful `try_pin` reports instead of what it found.
    lie: Option<Backing>,
    /// A range the next `try_pin` reports without validating it, for fault injection.
    lie_range: Option<TitleRange>,
    /// Overrides the system's commit headroom, so a refusal can be reproduced on any machine.
    headroom_override: Option<u64>,
}

/// Real title memory for tests. Every allocation is freed on drop, unless a pin is still live:
/// a debug build asserts, and a release build logs and leaks the state instead of freeing memory
/// a pin names.
#[doc(hidden)]
pub struct TestTitleMemory {
    state: Mutex<State>,
    /// How many times this double's `Drop` leaked its state because a pin was still live.
    leaked_at_drop: Arc<AtomicUsize>,
}

impl Default for TestTitleMemory {
    fn default() -> Self {
        Self::new()
    }
}

impl TestTitleMemory {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            leaked_at_drop: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// A whole committed read-write `VirtualAlloc` allocation; returns its base.
    pub fn alloc_whole(&self, len: u64) -> Result<TitleVa, GpuError> {
        check_headroom(len, self.headroom())?;
        let base = virtual_alloc(len)?;
        self.lock().whole.push(WholeAllocation { base, len });
        Ok(base)
    }

    /// Frees a whole allocation made by [`TestTitleMemory::alloc_whole`]; returns whether it
    /// was one of this double's allocations and no acquire still held any of its pages.
    ///
    /// A heap opened over the range pins its pages, so the title can free them only after the
    /// window's release has run.
    pub fn free_whole(&self, va: TitleVa) -> bool {
        let mut state = self.lock();
        let Some(index) = state
            .whole
            .iter()
            .position(|allocation| allocation.base == va)
        else {
            return false;
        };
        let allocation = &state.whole[index];
        if state.pinned.iter().any(|(pinned_va, pinned_len)| {
            overlaps(allocation.base, allocation.len, *pinned_va, *pinned_len)
        }) {
            return false;
        }
        let allocation = state.whole.remove(index);
        free(allocation.base)
    }

    /// Reports a stride's window as a whole allocation and owns the [`Stride`], so the memory
    /// stays committed for as long as this double or any pin it reports lives.
    ///
    /// Taking the stride by value makes the old misuse impossible to write: a caller cannot keep
    /// its own handle and drop it before the double. The double drops every adopted stride with
    /// its state, after the `Drop` pin check.
    ///
    /// ```compile_fail,E0308
    /// use emax_gpu::memory::{Stride, TestTitleMemory};
    ///
    /// fn stride() -> Stride {
    ///     unimplemented!()
    /// }
    ///
    /// let memory = TestTitleMemory::new();
    /// memory.adopt_stride(&stride());
    /// ```
    pub fn adopt_stride(&self, stride: Stride) {
        self.lock().adopted.push(stride);
    }

    /// A private allocation of `total` bytes with the designated part at `part_offset`;
    /// returns `(allocation base, part va)`.
    pub fn alloc_with_part(
        &self,
        total: u64,
        part_offset: u64,
        part_len: u64,
    ) -> Result<(TitleVa, TitleVa), GpuError> {
        let within = part_offset
            .checked_add(part_len)
            .is_some_and(|end| end <= total);
        if part_len == 0 || !within {
            return Err(GpuError::BadRange {
                va: part_offset,
                len: part_len,
                reason: "the part is not inside the allocation",
            });
        }
        check_headroom(total, self.headroom())?;
        let base = virtual_alloc(total)?;
        let part = TitleVa::new(base.get() + part_offset);
        self.lock().parts.push(PartAllocation {
            base,
            total,
            offset: part_offset,
            len: part_len,
        });
        Ok((base, part))
    }

    /// Frees a private allocation made by [`TestTitleMemory::alloc_with_part`], given its base
    /// or the part inside it; returns whether it was one of this double's allocations and no
    /// acquire still held any of its pages.
    pub fn free_private(&self, va: TitleVa) -> bool {
        let mut state = self.lock();
        let Some(index) = state
            .parts
            .iter()
            .position(|part| part.base == va || TitleVa::new(part.base.get() + part.offset) == va)
        else {
            return false;
        };
        let part = &state.parts[index];
        if state
            .pinned
            .iter()
            .any(|(pinned_va, pinned_len)| overlaps(part.base, part.total, *pinned_va, *pinned_len))
        {
            return false;
        }
        let part = state.parts.remove(index);
        free(part.base)
    }

    /// A pagefile-backed section with a mapped title view; returns the view's `va`. With
    /// `committed` the section is `SEC_COMMIT`; otherwise it is `SEC_RESERVE` and the view's
    /// pages are committed through `VirtualAlloc(MEM_COMMIT)`.
    pub fn alloc_section(&self, len: u64, committed: bool) -> Result<TitleVa, GpuError> {
        check_headroom(len, self.headroom())?;
        let protection = if committed { SEC_COMMIT } else { SEC_RESERVE };
        // SAFETY: INVALID_HANDLE_VALUE asks for a pagefile-backed section; no security
        // attributes or name are passed. The returned handle is owned here until it is
        // stored in `State`.
        let section = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_PROTECTION_FLAGS(PAGE_READWRITE.0 | protection.0),
                (len >> 32) as u32,
                len as u32,
                PCWSTR::null(),
            )
        }
        .map_err(GpuError::Memory)?;

        // SAFETY: `section` is a live section handle created with write access; a zero offset
        // and zero length map all of it.
        let view = unsafe { MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 0) };
        if view.Value.is_null() {
            let error = windows::core::Error::from_thread();
            // SAFETY: `section` is valid, owned here and stored nowhere else.
            let _ = unsafe { CloseHandle(section) };
            return Err(GpuError::Memory(error));
        }

        if !committed {
            // SAFETY: `view` is the base of a mapped SEC_RESERVE view, and `len` covers the
            // whole section. Committing there makes the view's pages usable; a null return is
            // the failure case, handled below.
            let committed_base = unsafe {
                VirtualAlloc(
                    Some(view.Value.cast_const()),
                    len as usize,
                    MEM_COMMIT,
                    PAGE_READWRITE,
                )
            };
            if committed_base.is_null() {
                let error = windows::core::Error::from_thread();
                // SAFETY: `view` is the view mapped above; `section` its live handle. Neither
                // is stored anywhere else yet.
                let _ = unsafe { UnmapViewOfFile(view) };
                // SAFETY: as above; the handle is closed only on this failure path now.
                let _ = unsafe { CloseHandle(section) };
                return Err(GpuError::Memory(error));
            }
        }

        let va = TitleVa::new(view.Value as usize as u64);
        self.lock().sections.push(SectionAllocation {
            view: va,
            len,
            section: section.0 as isize,
        });
        Ok(va)
    }

    /// Closes a section made by [`TestTitleMemory::alloc_section`], unmapping the title's view
    /// and closing its handle; returns whether it was this double's section and no acquire
    /// held any of its pages.
    ///
    /// A section view's pin keeps the handle valid through the secondary view's teardown, so
    /// the title can close it only after the release has run.
    pub fn close_section(&self, va: TitleVa) -> bool {
        let section = {
            let mut state = self.lock();
            let Some(index) = state.sections.iter().position(|section| section.view == va) else {
                return false;
            };
            let section = &state.sections[index];
            if state.pinned.iter().any(|(pinned_va, pinned_len)| {
                overlaps(section.view, section.len, *pinned_va, *pinned_len)
            }) {
                return false;
            }
            state.sections.remove(index)
        };
        // SAFETY: `view` was mapped by `alloc_section` and no pin or other frame holds it now;
        // this is its only unmap.
        let _ = unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: section.view.get() as usize as *mut c_void,
            })
        };
        // SAFETY: `section` is the handle `alloc_section` created and stored; it is closed only
        // here, after the view above is gone.
        let _ = unsafe { CloseHandle(HANDLE(section.section as *mut c_void)) };
        true
    }

    /// The section handle behind the view at `va`, while the double owns it.
    pub fn section_handle(&self, va: TitleVa) -> Option<RawHandle> {
        self.lock()
            .sections
            .iter()
            .find(|section| section.view == va)
            .map(|section| RawHandle(section.section))
    }

    /// Every `try_pin` and `unpin` call so far, in order.
    pub fn events(&self) -> Vec<(Event, TitleVa)> {
        self.lock().events.clone()
    }

    /// How many ranges an acquire currently holds, so a test can prove a release ran.
    pub fn pinned_len(&self) -> usize {
        self.lock().pinned.len()
    }

    /// A handle to this double's leak counter: it counts each `Drop` that leaked its state
    /// because a pin was still live.
    pub fn leak_probe_for_test(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.leaked_at_drop)
    }

    /// Makes the next successful `try_pin` report `backing` instead of what it found, so a
    /// test can drive the failure path of an open call that refuses the reported kind.
    ///
    /// # Safety
    ///
    /// The caller must arrange that every open consuming the lied pin fails before it creates or
    /// uses a GPU object over the reported range, and that any heap or view a failed open made is
    /// released before the pin. A successful open would name memory the backing does not
    /// truthfully describe.
    #[doc(hidden)]
    pub unsafe fn lie_next(&self, backing: Backing) {
        self.lock().lie = Some(backing);
    }

    /// Fault-injection seam: makes the next `try_pin` report `range` without validating it, so
    /// a test can over-claim a window and fail an open *after* a heap exists. The reported
    /// range is not checked against the title's allocations.
    ///
    /// # Safety
    ///
    /// The caller must arrange that every open consuming the lied pin fails before any GPU work
    /// is recorded or executed against the reported range, that any heap or view the failed open
    /// made is released before the pin, and that no GPU object is used over the part of the range
    /// the double does not own. An open that succeeded would back a heap with memory outside the
    /// double's owned range.
    #[doc(hidden)]
    pub unsafe fn lie_next_range(&self, range: TitleRange) {
        self.lock().lie_range = Some(range);
    }

    /// Test hook: replaces the system's commit headroom for the following allocations, so the
    /// `CommitHeadroom` refusal can be tested deterministically. `None` restores the query.
    #[doc(hidden)]
    pub fn set_headroom_override(&self, headroom: Option<u64>) {
        self.lock().headroom_override = headroom;
    }

    fn headroom(&self) -> Option<u64> {
        self.lock().headroom_override.or_else(commit_headroom)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

// SAFETY: every range the double allocates is owned by it and protected by the one `Mutex`:
// `try_pin` validates the range and records the pin before it returns, except through the unsafe
// `lie_next` and `lie_next_range` seams, whose callers accept the guarantee their `# Safety`
// states: the consuming open fails before any GPU work is recorded or executed against the
// reported range, and any heap or view it made is released before the pin. `free_whole`,
// `free_private` and `close_section` refuse any range a pin holds, so a mutation either wins
// before the acquire (and `try_pin` reports `None`) or waits for the release. A whole allocation
// and a private part stay committed and uniformly protected until freed, which only happens after
// every pin on them is released; a section's handle stays open, and its view stays mapped, until
// the pin is released, so `offset` and `len` stay valid through G1's secondary view. `Drop` leaks
// the state when a pin is still live in a release build and asserts in a debug build, instead of
// freeing or unmapping a range a pin names. Each successful `try_pin` is released once by
// `unpin`, which only removes the recorded pin. An adopted stride is owned by the double and
// dropped with its state after that pin check, so its window stays committed while the double or
// any pin it reported lives.
unsafe impl TitleMemory for TestTitleMemory {
    fn try_pin(&self, va: TitleVa, len: u64) -> Option<TitleRange> {
        if len == 0 {
            return None;
        }
        let end = va.checked_add(len)?;
        let mut state = self.lock();

        if let Some(reported) = state.lie_range.take() {
            state.events.push((Event::Pinned, reported.va));
            state.pinned.push((reported.va, reported.len));
            return Some(reported);
        }

        let found = state
            .whole
            .iter()
            .map(|allocation| (allocation.base, allocation.len))
            .chain(
                state
                    .adopted
                    .iter()
                    .map(|stride| (TitleVa::new(stride.base()), stride.window_bytes())),
            )
            .find(|(base, allocation_len)| contains(*base, *allocation_len, va, end))
            .map(|(base, allocation_len)| {
                if va == base && len == allocation_len {
                    Backing::WholeAllocation
                } else {
                    Backing::PrivatePart
                }
            })
            .or_else(|| {
                state
                    .parts
                    .iter()
                    .any(|part| {
                        let part_va = TitleVa::new(part.base.get() + part.offset);
                        contains(part_va, part.len, va, end)
                    })
                    .then_some(Backing::PrivatePart)
            })
            .or_else(|| {
                state.sections.iter().find_map(|section| {
                    let offset = va.checked_sub(section.view)?;
                    contains(section.view, section.len, va, end).then_some(Backing::SectionView {
                        section: RawHandle(section.section),
                        offset,
                    })
                })
            });

        let real = found?;
        let backing = state.lie.take().unwrap_or(real);
        state.events.push((Event::Pinned, va));
        state.pinned.push((va, len));
        Some(TitleRange { va, len, backing })
    }

    unsafe fn unpin(&self, range: &TitleRange) {
        let mut state = self.lock();
        state.events.push((Event::Unpinned, range.va));
        let released = state
            .pinned
            .iter()
            .position(|(pinned_va, _)| *pinned_va == range.va)
            .map(|index| state.pinned.remove(index));
        debug_assert!(
            released.is_some(),
            "a release of a range no acquire held: {:#x}",
            range.va.get()
        );
    }
}

impl Drop for TestTitleMemory {
    fn drop(&mut self) {
        let mut state = self.lock();
        debug_assert!(
            state.pinned.is_empty(),
            "ranges still held by an acquire at drop: {:#x?}",
            state.pinned
        );
        if !state.pinned.is_empty() {
            self.leaked_at_drop.fetch_add(1, Ordering::SeqCst);
            tracing::error!(
                pinned = state.pinned.len(),
                "TestTitleMemory dropped with pinned ranges; leaking its state"
            );
            // Freeing or unmapping here would end a range a live pin still names. The leaked
            // state is reclaimed by the OS at process exit.
            std::mem::forget(std::mem::take(&mut *state));
            return;
        }
        for allocation in &state.whole {
            free(allocation.base);
        }
        for allocation in &state.parts {
            free(allocation.base);
        }
        for section in &state.sections {
            // SAFETY: `view` was mapped by `alloc_section` and is unmapped only here.
            let _ = unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: section.view.get() as usize as *mut c_void,
                })
            };
            // SAFETY: `section` is the handle created by `alloc_section`, closed only here.
            let _ = unsafe { CloseHandle(HANDLE(section.section as *mut c_void)) };
        }
    }
}

fn contains(base: TitleVa, len: u64, va: TitleVa, end: TitleVa) -> bool {
    va >= base
        && base
            .checked_add(len)
            .is_some_and(|allocation_end| end <= allocation_end)
}

fn overlaps(base: TitleVa, len: u64, pinned: TitleVa, pinned_len: u64) -> bool {
    let base_end = base.get().saturating_add(len);
    let pinned_end = pinned.get().saturating_add(pinned_len);
    pinned.get() < base_end && base.get() < pinned_end
}

fn virtual_alloc(len: u64) -> Result<TitleVa, GpuError> {
    // SAFETY: a null base lets the system pick the address; the size and flags are plain
    // values. A null return is the failure case and is handled below.
    let base = unsafe {
        VirtualAlloc(
            None,
            len as usize,
            VIRTUAL_ALLOCATION_TYPE(MEM_RESERVE.0 | MEM_COMMIT.0),
            PAGE_READWRITE,
        )
    };
    if base.is_null() {
        return Err(GpuError::Memory(windows::core::Error::from_thread()));
    }
    Ok(TitleVa::new(base as usize as u64))
}

fn free(base: TitleVa) -> bool {
    // SAFETY: `base` came from a successful `VirtualAlloc` of a whole allocation and is
    // released only here; `MEM_RELEASE` requires a size of 0.
    unsafe { VirtualFree(base.get() as usize as *mut c_void, 0, MEM_RELEASE) }.is_ok()
}
