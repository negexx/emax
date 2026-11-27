//! A [`TitleMemory`] for tests that makes real memory: whole `VirtualAlloc` allocations,
//! parts of a private allocation, and pagefile sections with a mapped title view.

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard};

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

/// A `pinned` or `unpinned` call, in the order it happened, with the range's `va`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum Event {
    Pinned,
    Unpinned,
}

struct WholeAllocation {
    base: u64,
    len: u64,
}

struct PartAllocation {
    base: u64,
    offset: u64,
    len: u64,
}

struct SectionAllocation {
    view: u64,
    len: u64,
    section: isize,
}

#[derive(Default)]
struct State {
    whole: Vec<WholeAllocation>,
    /// Windows of strides the test adopted; the `Stride`s own the memory and free it.
    adopted: Vec<WholeAllocation>,
    parts: Vec<PartAllocation>,
    sections: Vec<SectionAllocation>,
    events: Vec<(Event, u64)>,
    pinned: HashSet<u64>,
    /// A backing the next successful `describe` reports instead of what it found.
    lie: Option<Backing>,
    /// Overrides the system's commit headroom, so a refusal can be reproduced on any machine.
    headroom_override: Option<u64>,
}

/// Real title memory for tests. Every allocation is freed on drop, which also asserts in
/// debug builds that no range is still pinned.
#[doc(hidden)]
pub struct TestTitleMemory {
    state: Mutex<State>,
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
        }
    }

    /// A whole committed read-write `VirtualAlloc` allocation; returns its base.
    pub fn alloc_whole(&self, len: u64) -> Result<u64, GpuError> {
        check_headroom(len, self.headroom())?;
        let base = virtual_alloc(len)?;
        self.lock().whole.push(WholeAllocation { base, len });
        Ok(base)
    }

    /// Frees a whole allocation made by [`TestTitleMemory::alloc_whole`]; returns whether it was
    /// one of this double's allocations and no window was still pinning it.
    ///
    /// A heap opened over the range pins its pages, so the title can free them only after the
    /// window's `unpinned` has run.
    pub fn free_whole(&self, va: u64) -> bool {
        let mut state = self.lock();
        let Some(index) = state
            .whole
            .iter()
            .position(|allocation| allocation.base == va)
        else {
            return false;
        };
        if state.pinned.contains(&va) {
            return false;
        }
        let allocation = state.whole.remove(index);
        free(allocation.base)
    }

    /// Reports a stride's window as a whole allocation without owning it: the [`Stride`] frees
    /// the memory, this double only describes it.
    pub fn adopt_stride(&self, stride: &Stride) {
        self.lock().adopted.push(WholeAllocation {
            base: stride.base(),
            len: stride.window_bytes(),
        });
    }

    /// A private allocation of `total` bytes with the designated part at `part_offset`;
    /// returns `(allocation base, part va)`.
    pub fn alloc_with_part(
        &self,
        total: u64,
        part_offset: u64,
        part_len: u64,
    ) -> Result<(u64, u64), GpuError> {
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
        self.lock().parts.push(PartAllocation {
            base,
            offset: part_offset,
            len: part_len,
        });
        Ok((base, base + part_offset))
    }

    /// A pagefile-backed section with a mapped title view; returns the view's `va`. With
    /// `committed` the section is `SEC_COMMIT`; otherwise it is `SEC_RESERVE` and the view's
    /// pages are committed through `VirtualAlloc(MEM_COMMIT)`.
    pub fn alloc_section(&self, len: u64, committed: bool) -> Result<u64, GpuError> {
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

        let va = view.Value as usize as u64;
        self.lock().sections.push(SectionAllocation {
            view: va,
            len,
            section: section.0 as isize,
        });
        Ok(va)
    }

    /// Every `pinned` and `unpinned` call so far, in order.
    pub fn events(&self) -> Vec<(Event, u64)> {
        self.lock().events.clone()
    }

    /// Makes the next successful `describe` report `backing` instead of what it found, so a
    /// test can drive the failure path of an open call that refuses the reported kind.
    #[doc(hidden)]
    pub fn lie_next(&self, backing: Backing) {
        self.lock().lie = Some(backing);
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

impl TitleMemory for TestTitleMemory {
    fn describe(&self, va: u64, len: u64) -> Option<TitleRange> {
        if len == 0 {
            return None;
        }
        let end = va.checked_add(len)?;
        let mut state = self.lock();

        let found = state
            .whole
            .iter()
            .chain(state.adopted.iter())
            .find(|allocation| contains(allocation.base, allocation.len, va, end))
            .map(|allocation| {
                if va == allocation.base && len == allocation.len {
                    Backing::WholeAllocation
                } else {
                    Backing::PrivatePart
                }
            })
            .or_else(|| {
                state
                    .parts
                    .iter()
                    .any(|part| contains(part.base + part.offset, part.len, va, end))
                    .then_some(Backing::PrivatePart)
            })
            .or_else(|| {
                state.sections.iter().find_map(|section| {
                    contains(section.view, section.len, va, end).then(|| Backing::SectionView {
                        section: RawHandle(section.section),
                        offset: va - section.view,
                    })
                })
            });

        let real = found?;
        let backing = state.lie.take().unwrap_or(real);
        Some(TitleRange { va, len, backing })
    }

    fn pinned(&self, range: &TitleRange) {
        let mut state = self.lock();
        state.events.push((Event::Pinned, range.va));
        state.pinned.insert(range.va);
    }

    fn unpinned(&self, range: &TitleRange) {
        let mut state = self.lock();
        state.events.push((Event::Unpinned, range.va));
        state.pinned.remove(&range.va);
    }
}

impl Drop for TestTitleMemory {
    fn drop(&mut self) {
        let state = self.lock();
        debug_assert!(
            state.pinned.is_empty(),
            "ranges still pinned at drop: {:#x?}",
            state.pinned
        );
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
                    Value: section.view as usize as *mut c_void,
                })
            };
            // SAFETY: `section` is the handle created by `alloc_section`, closed only here.
            let _ = unsafe { CloseHandle(HANDLE(section.section as *mut c_void)) };
        }
    }
}

fn contains(base: u64, len: u64, va: u64, end: u64) -> bool {
    va >= base
        && base
            .checked_add(len)
            .is_some_and(|allocation_end| end <= allocation_end)
}

fn virtual_alloc(len: u64) -> Result<u64, GpuError> {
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
    Ok(base as usize as u64)
}

fn free(base: u64) -> bool {
    // SAFETY: `base` came from a successful `VirtualAlloc` of a whole allocation and is
    // released only here; `MEM_RELEASE` requires a size of 0.
    unsafe { VirtualFree(base as usize as *mut c_void, 0, MEM_RELEASE) }.is_ok()
}
