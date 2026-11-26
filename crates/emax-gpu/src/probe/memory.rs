use std::ffi::c_void;

use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
    MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_PROTECTION_FLAGS, PAGE_READWRITE, SEC_COMMIT,
    SEC_RESERVE, UnmapViewOfFile, VIRTUAL_ALLOCATION_TYPE, VirtualAlloc, VirtualFree,
};
use windows::core::PCWSTR;

use crate::error::GpuError;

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

    /// The region's bytes. If the GPU writes to this memory through an opened heap, call this
    /// only after the fence that covers those writes has completed.
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `base` points at `len` committed, readable bytes that stay allocated until
        // `self` drops, and the borrow of `self` keeps `as_mut_slice` from aliasing this slice.
        // The caller reads only after the GPU work that writes it has finished.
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
    /// all there is: no CPU view exists, so [`PagefileMapping::as_slice`] returns `None`.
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

    /// The view's bytes, only for mapped `SEC_COMMIT` sections: touching an uncommitted page
    /// of a `SEC_RESERVE` section faults, and an unmapped one has no bytes, so those return
    /// `None`. If the GPU writes to this memory through an opened heap, call this only after
    /// the fence that covers those writes has completed.
    pub fn as_slice(&self) -> Option<&[u8]> {
        // SAFETY: a SEC_COMMIT section commits every page of the `len`-byte view, which stays
        // mapped until `self` drops (the view is non-null here); `&self` prevents a concurrent
        // `as_mut_slice`. The caller reads only after the GPU work that writes it has finished.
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
        assert!(region.as_slice().iter().all(|&b| b == 0), "zero-filled");
        region.as_mut_slice()[MIB - 1] = 0xAB;
        assert_eq!(region.as_slice()[MIB - 1], 0xAB);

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
        let view = committed.as_slice().expect("committed view");
        assert_eq!((view[0], view[MIB - 1]), (1, 2));

        let address = committed.view_address();
        assert_eq!(state_at(address), MEM_COMMIT);
        drop(committed);
        assert_eq!(state_at(address), MEM_FREE);

        let mut reserved = PagefileMapping::create(MIB, false).expect("SEC_RESERVE mapping");
        assert!(!reserved.is_sec_commit());
        assert!(reserved.as_slice().is_none());
        assert!(reserved.as_mut_slice().is_none());
    }

    #[test]
    fn pagefile_mapping_without_a_view_has_no_bytes_but_a_handle() {
        let mut mapping = PagefileMapping::create_with_view(MIB, true, false).expect("section");
        assert_eq!(mapping.len(), MIB);
        assert!(mapping.is_sec_commit());
        assert!(mapping.as_slice().is_none());
        assert!(mapping.as_mut_slice().is_none());
        assert!(!mapping.handle().is_invalid());
    }
}
