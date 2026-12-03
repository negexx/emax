use std::ffi::c_void;
use std::marker::PhantomData;

use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
    MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_PROTECTION_FLAGS, PAGE_READWRITE, SEC_COMMIT,
    SEC_RESERVE, UnmapViewOfFile, VIRTUAL_ALLOCATION_TYPE, VirtualAlloc, VirtualFree,
};
use windows::core::PCWSTR;

use crate::error::GpuError;

/// A raw CPU view of backing memory the GPU may write between fence waits.
///
/// It holds a pointer rather than a slice so no `&[u8]` is live while the GPU writes; each slice
/// is built only after the fence that covers the writes. The raw pointer makes the type
/// `!Send`/`!Sync`, and `PhantomData<&'a [u8]>` ties it to the borrow of the backing that owns
/// the memory.
#[derive(Clone, Copy)]
pub(crate) struct MappedView<'a> {
    ptr: *const u8,
    len: usize,
    _marker: PhantomData<&'a [u8]>,
}

impl<'a> MappedView<'a> {
    /// # Safety
    /// `ptr` is valid for `len` readable bytes (non-null when `len > 0`) and the memory is not
    /// unmapped, freed or invalidated for `'a`.
    pub(crate) unsafe fn new(ptr: *const u8, len: usize) -> Self {
        Self {
            ptr,
            len,
            _marker: PhantomData,
        }
    }

    pub(crate) fn empty() -> Self {
        Self {
            ptr: std::ptr::null(),
            len: 0,
            _marker: PhantomData,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// # Safety
    /// The caller has waited for a fence that covers every GPU write to these bytes, and no
    /// further GPU write may be submitted until the returned slice is dropped.
    pub(crate) unsafe fn bytes_after_fence(&self) -> &[u8] {
        if self.is_empty() {
            return &[];
        }
        // SAFETY: `new` guarantees a non-null pointer to `len` readable bytes that stay valid
        // for `'a`, and `self` is borrowed for the returned slice. The caller guarantees the
        // fence has completed and no GPU write follows.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

/// A committed, read-write `VirtualAlloc` region, released with `VirtualFree` on drop.
pub(crate) struct VirtualRegion {
    base: *mut c_void,
    len: usize,
}

impl VirtualRegion {
    pub fn commit(bytes: usize) -> Result<VirtualRegion, GpuError> {
        // SAFETY: a null base lets the system pick the address; the size and flags are plain
        // values. A null return is the failure case and is handled below.
        let base = unsafe {
            VirtualAlloc(
                None,
                bytes,
                VIRTUAL_ALLOCATION_TYPE(MEM_RESERVE.0 | MEM_COMMIT.0),
                PAGE_READWRITE,
            )
        };
        if base.is_null() {
            return Err(GpuError::Memory(windows::core::Error::from_thread()));
        }
        Ok(VirtualRegion { base, len: bytes })
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.len
    }

    pub(super) fn address(&self) -> *const c_void {
        self.base
    }

    pub(crate) fn mapped_view(&self) -> MappedView<'_> {
        // SAFETY: `base` points at `len` committed, readable bytes that stay allocated and
        // mapped until `self` drops, and the returned view borrows `self`.
        unsafe { MappedView::new(self.base.cast::<u8>(), self.len) }
    }

    /// The region's bytes. If the GPU writes to this memory through an opened heap, call this
    /// only after the fence that covers those writes has completed.
    ///
    /// # Safety
    /// No GPU work may be writing these bytes while the slice is used. Wait for the fence that
    /// covers the GPU writes first.
    #[cfg(test)]
    pub unsafe fn as_slice(&self) -> &[u8] {
        // SAFETY: `base` points at `len` committed, readable bytes that stay allocated until
        // `self` drops, and the borrow of `self` keeps `as_mut_slice` from aliasing this slice.
        // The caller guarantees no GPU work is writing the bytes.
        unsafe { std::slice::from_raw_parts(self.base.cast::<u8>(), self.len) }
    }

    #[cfg(test)]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `base` points at `len` committed, writable bytes that stay allocated until
        // `self` drops, and `&mut self` makes this the only Rust reference to them.
        unsafe { std::slice::from_raw_parts_mut(self.base.cast::<u8>(), self.len) }
    }
}

impl Drop for VirtualRegion {
    fn drop(&mut self) {
        // SAFETY: `base` came from a successful VirtualAlloc of this exact region and is
        // released only here; MEM_RELEASE requires a size of 0. A failure leaves nothing to do.
        let _ = unsafe { VirtualFree(self.base, 0, MEM_RELEASE) };
    }
}

/// A pagefile-backed section and a read-write view of all of it. The view is unmapped and the
/// section handle closed on drop.
pub(crate) struct PagefileMapping {
    handle: HANDLE,
    view: *mut c_void,
    len: usize,
    sec_commit: bool,
}

impl PagefileMapping {
    /// `sec_commit` commits the whole section up front (`SEC_COMMIT`); otherwise it is only
    /// reserved (`SEC_RESERVE`), and pages are unusable until committed. The section is
    /// mapped into this process.
    pub fn create(bytes: usize, sec_commit: bool) -> Result<PagefileMapping, GpuError> {
        Self::create_with_view(bytes, sec_commit, true)
    }

    /// Like [`PagefileMapping::create`], but with `map_view: false` the section handle is
    /// all there is: no CPU view exists, so [`PagefileMapping::mapped_view`] returns an empty
    /// view.
    pub fn create_with_view(
        bytes: usize,
        sec_commit: bool,
        map_view: bool,
    ) -> Result<PagefileMapping, GpuError> {
        let sec = if sec_commit { SEC_COMMIT } else { SEC_RESERVE };
        let size = bytes as u64;
        // SAFETY: INVALID_HANDLE_VALUE asks for a pagefile-backed section; no security
        // attributes or name are passed. The returned handle is owned by this function until it
        // moves into the returned value.
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_PROTECTION_FLAGS(PAGE_READWRITE.0 | sec.0),
                (size >> 32) as u32,
                size as u32,
                PCWSTR::null(),
            )
        }
        .map_err(GpuError::Memory)?;

        if !map_view {
            return Ok(PagefileMapping {
                handle,
                view: std::ptr::null_mut(),
                len: bytes,
                sec_commit,
            });
        }
        // SAFETY: `handle` is a live section handle created with write access; zero offset and
        // zero length map the whole section.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_WRITE, 0, 0, 0) };
        if view.Value.is_null() {
            let error = windows::core::Error::from_thread();
            // SAFETY: `handle` is valid, owned here and not stored anywhere else.
            let _ = unsafe { CloseHandle(handle) };
            return Err(GpuError::Memory(error));
        }
        Ok(PagefileMapping {
            handle,
            view: view.Value,
            len: bytes,
            sec_commit,
        })
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[cfg(test)]
    pub fn is_sec_commit(&self) -> bool {
        self.sec_commit
    }

    pub(super) fn handle(&self) -> HANDLE {
        self.handle
    }

    fn readable(&self) -> bool {
        self.sec_commit && !self.view.is_null()
    }

    pub(crate) fn mapped_view(&self) -> MappedView<'_> {
        if !self.readable() {
            return MappedView::empty();
        }
        // SAFETY: a SEC_COMMIT section commits every page of the `len`-byte view, which stays
        // mapped until `self` drops, and the returned view borrows `self`.
        unsafe { MappedView::new(self.view.cast::<u8>(), self.len) }
    }

    /// The view's bytes, only for mapped `SEC_COMMIT` sections: touching an uncommitted page
    /// of a `SEC_RESERVE` section faults, and an unmapped one has no bytes, so those return
    /// `None`. If the GPU writes to this memory through an opened heap, call this only after
    /// the fence that covers those writes has completed.
    ///
    /// # Safety
    /// No GPU work may be writing these bytes while the slice is used. Wait for the fence that
    /// covers the GPU writes first.
    #[cfg(test)]
    pub unsafe fn as_slice(&self) -> Option<&[u8]> {
        // SAFETY: a SEC_COMMIT section commits every page of the `len`-byte view, which stays
        // mapped until `self` drops (the view is non-null here); `&self` prevents a concurrent
        // `as_mut_slice`. The caller guarantees no GPU work is writing the bytes.
        self.readable()
            .then(|| unsafe { std::slice::from_raw_parts(self.view.cast::<u8>(), self.len) })
    }

    #[cfg(test)]
    pub fn as_mut_slice(&mut self) -> Option<&mut [u8]> {
        // SAFETY: as for `as_slice`; `&mut self` makes this the only Rust reference to the view.
        self.readable()
            .then(|| unsafe { std::slice::from_raw_parts_mut(self.view.cast::<u8>(), self.len) })
    }

    #[cfg(test)]
    fn view_address(&self) -> *const c_void {
        self.view
    }
}

impl Drop for PagefileMapping {
    fn drop(&mut self) {
        if !self.view.is_null() {
            // SAFETY: `view` is the base of a view mapped by `create_with_view` and unmapped
            // only here. A failure leaves nothing actionable, so the result is ignored.
            let _ = unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view }) };
        }
        // SAFETY: `handle` is the section handle created by `create`, closed only here.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Memory::{
        MEM_COMMIT, MEM_FREE, MEMORY_BASIC_INFORMATION, VIRTUAL_ALLOCATION_TYPE, VirtualQuery,
    };

    const MIB: usize = 1 << 20;

    fn state_at(address: *const c_void) -> VIRTUAL_ALLOCATION_TYPE {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `info` is a valid out slot of the size passed; VirtualQuery only reads
        // address-space metadata, so any address may be queried.
        let written = unsafe {
            VirtualQuery(
                Some(address),
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_ne!(written, 0, "VirtualQuery failed");
        info.State
    }

    #[test]
    fn virtual_region_commits_and_frees() {
        let mut region = VirtualRegion::commit(MIB).expect("commit");
        assert_eq!(region.len(), MIB);
        assert_eq!(region.address() as usize % 65536, 0, "64 KiB aligned base");
        // SAFETY: no GPU work exists in this test, so nothing writes the region's memory; the
        // region owns the live committed mapping until it is dropped.
        let bytes = unsafe { region.as_slice() };
        assert!(bytes.iter().all(|&b| b == 0), "zero-filled");
        region.as_mut_slice()[MIB - 1] = 0xAB;
        // SAFETY: no GPU work exists in this test, so nothing writes the region's memory.
        assert_eq!(unsafe { region.as_slice() }[MIB - 1], 0xAB);

        let address = region.address();
        assert_eq!(state_at(address), MEM_COMMIT);
        drop(region);
        assert_eq!(state_at(address), MEM_FREE);
    }

    #[test]
    fn pagefile_mapping_sec_commit_and_reserve() {
        let mut committed = PagefileMapping::create(MIB, true).expect("SEC_COMMIT mapping");
        assert_eq!(committed.len(), MIB);
        assert!(committed.is_sec_commit());
        let bytes = committed
            .as_mut_slice()
            .expect("committed view is readable");
        bytes[0] = 1;
        bytes[MIB - 1] = 2;
        // SAFETY: no GPU work exists in this test, so nothing writes the section's memory.
        let view = unsafe { committed.as_slice() }.expect("committed view");
        assert_eq!((view[0], view[MIB - 1]), (1, 2));
        assert_eq!(committed.mapped_view().len(), MIB);

        let address = committed.view_address();
        assert_eq!(state_at(address), MEM_COMMIT);
        drop(committed);
        assert_eq!(state_at(address), MEM_FREE);

        let mut reserved = PagefileMapping::create(MIB, false).expect("SEC_RESERVE mapping");
        assert!(!reserved.is_sec_commit());
        // SAFETY: no GPU work exists in this test; SEC_RESERVE returns `None` without reading.
        assert!(unsafe { reserved.as_slice() }.is_none());
        assert!(reserved.as_mut_slice().is_none());
        assert!(
            reserved.mapped_view().is_empty(),
            "an uncommitted section has no readable CPU view"
        );
    }

    #[test]
    fn pagefile_mapping_without_a_view_has_no_bytes_but_a_handle() {
        let mut mapping = PagefileMapping::create_with_view(MIB, true, false).expect("section");
        assert_eq!(mapping.len(), MIB);
        assert!(mapping.is_sec_commit());
        // SAFETY: no GPU work exists in this test; the view is unmapped, so this returns `None`.
        assert!(unsafe { mapping.as_slice() }.is_none());
        assert!(mapping.as_mut_slice().is_none());
        assert!(
            mapping.mapped_view().is_empty(),
            "a section with no mapped view has no readable bytes"
        );
        assert!(!mapping.handle().is_invalid());
    }

    #[test]
    fn mapped_view_is_empty_or_reads_its_region() {
        let empty = MappedView::empty();
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        // SAFETY: the view is empty, so no bytes are read; there is no GPU work in this test.
        assert!(unsafe { empty.bytes_after_fence() }.is_empty());

        let mut region = VirtualRegion::commit(MIB).expect("commit");
        region.as_mut_slice()[0] = 0x5A;
        let view = region.mapped_view();
        assert_eq!(view.len(), MIB);
        assert!(!view.is_empty());
        // SAFETY: the region is live and no GPU work exists in this test.
        assert_eq!(unsafe { view.bytes_after_fence() }[0], 0x5A);
    }
}
