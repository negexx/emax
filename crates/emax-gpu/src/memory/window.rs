//! In-place heap windows: a D3D12 heap opened over title memory, one buffer placed over all of
//! it, and the table that owns them.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex, MutexGuard};

use windows::Win32::Foundation::{E_POINTER, HANDLE};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
    D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12Device, ID3D12Device3,
    ID3D12Device13, ID3D12Heap, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Memory::{
    MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile3, PAGE_READWRITE, UnmapViewOfFile,
    VIRTUAL_ALLOCATION_TYPE,
};
use windows::core::{Error, Interface};

use super::{Backing, TitleMemory, TitleRange, WindowKind};
use crate::device::GpuDevice;
use crate::error::GpuError;

/// At most this many windows may be open at once: XCL's widest aperture.
pub const MAX_WINDOWS: usize = 16;
/// The largest window: an adapter's probed maximum, capped at the 4 GiB stride minus its tail.
pub const MAX_WINDOW_BYTES: u64 = 4_294_901_760;

/// The allocation granularity every window base and length is aligned to.
const GRANULARITY: u64 = 65_536;

/// Which window kinds a [`WindowTable`] may open. Part windows and section views are measured
/// shapes: they stay off until their probes clear (ADR 0003, ADR 0005).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowPolicy {
    pub parts: bool,
    pub section_views: bool,
}

impl WindowPolicy {
    /// What a shipping build opens: whole allocations only.
    pub const SHIPPING: WindowPolicy = WindowPolicy {
        parts: false,
        section_views: false,
    };

    /// Turns every kind on. Only the crate's tests and `g1_measure` use it.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn measuring() -> Self {
        Self {
            parts: true,
            section_views: true,
        }
    }
}

/// A window's identity within one [`WindowTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(pub u32);

/// An `ID3D12Heap` opened over title memory, plus G1's own view when a section backs it.
///
/// It exposes no tile-mapping operation and has no constructor other than [`WindowTable::open`],
/// so nothing can tile-map into a heap opened from an address.
pub(crate) struct InPlaceHeap {
    heap: ManuallyDrop<ID3D12Heap>,
    view: Option<MEMORY_MAPPED_VIEW_ADDRESS>,
}

impl InPlaceHeap {
    fn new(heap: ID3D12Heap, view: Option<MEMORY_MAPPED_VIEW_ADDRESS>) -> Self {
        Self {
            heap: ManuallyDrop::new(heap),
            view,
        }
    }

    fn heap(&self) -> &ID3D12Heap {
        &self.heap
    }
}

impl Drop for InPlaceHeap {
    fn drop(&mut self) {
        // The heap goes before G1's view: the view is what keeps a section's pages alive for it.
        // SAFETY: `heap` is dropped exactly once, here, and nothing reads it afterwards.
        unsafe { ManuallyDrop::drop(&mut self.heap) };
        if let Some(view) = self.view.take() {
            // SAFETY: `view` was mapped by `WindowTable::open` and is unmapped only here, after
            // the heap over it is released.
            let _ = unsafe { UnmapViewOfFile(view) };
        }
    }
}

/// One open window: its heap, the buffer placed over all of it, and the title range behind them.
pub(crate) struct Window {
    heap: ManuallyDrop<InPlaceHeap>,
    buffer: ManuallyDrop<ID3D12Resource>,
    gpu_va: u64,
    range: TitleRange,
    memory: Arc<dyn TitleMemory>,
}

impl Window {
    fn new(
        heap: InPlaceHeap,
        buffer: ID3D12Resource,
        range: TitleRange,
        memory: Arc<dyn TitleMemory>,
    ) -> Self {
        // SAFETY: `buffer` is live; the call only reads its GPU virtual address.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        Self {
            heap: ManuallyDrop::new(heap),
            buffer: ManuallyDrop::new(buffer),
            gpu_va,
            range,
            memory,
        }
    }

    fn buffer(&self) -> &ID3D12Resource {
        &self.buffer
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // The probes' `OpenHeap` teardown order, minus the fence wait that `Retirement` adds:
        // the buffer, then the heap, then G1's view, then `unpinned`.
        // SAFETY: each field is dropped exactly once, here, and nothing reads it afterwards.
        unsafe { ManuallyDrop::drop(&mut self.buffer) };
        // SAFETY: as above; `InPlaceHeap` releases the heap before unmapping G1's view.
        unsafe { ManuallyDrop::drop(&mut self.heap) };
        self.memory.unpinned(&self.range);
    }
}

#[derive(Default)]
struct State {
    windows: HashMap<WindowId, Window>,
    next: u32,
}

impl State {
    fn next_id(&mut self) -> WindowId {
        loop {
            let id = WindowId(self.next);
            self.next = self.next.wrapping_add(1);
            if !self.windows.contains_key(&id) {
                return id;
            }
        }
    }
}

/// The open in-place windows over one device, and the [`TitleMemory`] they pin.
pub struct WindowTable {
    device: ID3D12Device,
    memory: Arc<dyn TitleMemory>,
    policy: WindowPolicy,
    state: Mutex<State>,
}

impl WindowTable {
    pub fn new(dev: &GpuDevice, memory: Arc<dyn TitleMemory>, policy: WindowPolicy) -> Self {
        Self {
            device: dev.device.clone(),
            memory,
            policy,
            state: Mutex::new(State::default()),
        }
    }

    /// Opens one window over `[va, va + len)` and returns its id.
    pub fn open(&self, va: u64, len: u64) -> Result<WindowId, GpuError> {
        validate(va, len)?;

        let mut state = self.lock();
        if let Some(open) = state
            .windows
            .values()
            .find(|window| overlaps(window.range.va, window.range.len, va, len))
        {
            return Err(GpuError::WindowOverlap { va: open.range.va });
        }
        if state.windows.len() >= MAX_WINDOWS {
            return Err(GpuError::TooManyWindows);
        }

        let range = self.memory.describe(va, len).ok_or(GpuError::BadRange {
            va,
            len,
            reason: "not one committed range",
        })?;
        let kind = kind_of(&range.backing);
        let gated = match kind {
            WindowKind::Whole => false,
            WindowKind::Part => !self.policy.parts,
            WindowKind::SectionView => !self.policy.section_views,
        };
        if gated {
            return Err(GpuError::WindowKindGated(kind));
        }

        self.memory.pinned(&range);
        let (heap, buffer) = match self.open_window(&range) {
            Ok(opened) => opened,
            Err(err) => {
                // Any heap and G1's view were released before the error came back.
                self.memory.unpinned(&range);
                return Err(err);
            }
        };

        let id = state.next_id();
        state.windows.insert(
            id,
            Window::new(heap, buffer, range, Arc::clone(&self.memory)),
        );
        Ok(id)
    }

    /// Where `[va, va + len)` lands in a window's GPU address space, or `None` if it is not
    /// wholly inside one window.
    pub fn translate(&self, va: u64, len: u64) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let end = va.checked_add(len)?;
        let state = self.lock();
        state.windows.values().find_map(|window| {
            let window_end = window.range.va.checked_add(window.range.len)?;
            (va >= window.range.va && end <= window_end)
                .then(|| window.gpu_va.checked_add(va - window.range.va))
                .flatten()
        })
    }

    /// The buffer placed over the window's whole heap, if the window is still open.
    pub fn buffer(&self, id: WindowId) -> Option<ID3D12Resource> {
        self.lock()
            .windows
            .get(&id)
            .map(|window| window.buffer().clone())
    }

    /// Removes a window from the table so it can be retired; Task 6 hands it to `Retirement`.
    pub(crate) fn take(&self, id: WindowId) -> Option<Window> {
        self.lock().windows.remove(&id)
    }

    /// Closes a window now. Until Task 6 wires `Retirement`, this drops it without waiting for
    /// fences; callers must not close a window whose work a queue may still use.
    pub fn close(&self, id: WindowId) {
        drop(self.take(id));
    }

    fn open_window(&self, range: &TitleRange) -> Result<(InPlaceHeap, ID3D12Resource), GpuError> {
        let heap = match &range.backing {
            Backing::WholeAllocation => {
                let device3: ID3D12Device3 = self
                    .device
                    .cast()
                    .map_err(|_| GpuError::Unsupported("ID3D12Device3"))?;
                // SAFETY: `range.va` is the base of one whole committed allocation that the
                // title keeps untouched while the range is pinned; the call takes no size and
                // covers all of it.
                let heap: ID3D12Heap = unsafe {
                    device3.OpenExistingHeapFromAddress(range.va as usize as *const c_void)
                }
                .map_err(GpuError::OpenHeap)?;
                InPlaceHeap::new(heap, None)
            }
            Backing::PrivatePart => {
                let device13 = self.device13()?;
                // SAFETY: `range.va` is the start of one committed private range the title keeps
                // untouched while the range is pinned, and `range.len` was validated.
                let heap: ID3D12Heap = unsafe {
                    device13.OpenExistingHeapFromAddress1(
                        range.va as usize as *const c_void,
                        range.len as usize,
                    )
                }
                .map_err(GpuError::OpenHeap)?;
                InPlaceHeap::new(heap, None)
            }
            Backing::SectionView { section, offset } => {
                let device13 = self.device13()?;
                // SAFETY: `section` is the title's live section handle, kept open by A2 while the
                // range is pinned; `offset` and `range.len` describe a validated view of it.
                let view = unsafe {
                    MapViewOfFile3(
                        HANDLE(section.0 as *mut c_void),
                        None,
                        None,
                        *offset,
                        range.len as usize,
                        VIRTUAL_ALLOCATION_TYPE(0),
                        PAGE_READWRITE.0,
                        None,
                    )
                };
                if view.Value.is_null() {
                    return Err(GpuError::Memory(Error::from_thread()));
                }
                // SAFETY: `view` is G1's own mapping of `range.len` bytes of the section, made
                // just above; it stays mapped until `InPlaceHeap` drops, and the title's own view
                // keeps the pages' contents.
                let opened = unsafe {
                    device13
                        .OpenExistingHeapFromAddress1(view.Value.cast_const(), range.len as usize)
                };
                match opened {
                    Ok(heap) => InPlaceHeap::new(heap, Some(view)),
                    Err(err) => {
                        // SAFETY: `view` was mapped above and no heap was opened over it; this is
                        // its only unmap.
                        let _ = unsafe { UnmapViewOfFile(view) };
                        return Err(GpuError::OpenHeap(err));
                    }
                }
            }
        };

        // A heap opened from an address carries the cross-adapter flag, so its buffer must say
        // ALLOW_CROSS_ADAPTER; no other flag is set.
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: range.len,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: `heap` is a live heap of `range.len` bytes, `desc` and the out slot outlive the
        // call, and offset 0 is 64 KiB aligned. `heap` is released here if the call fails.
        let placed = unsafe {
            self.device.CreatePlacedResource(
                heap.heap(),
                0,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
        };
        match placed {
            Ok(()) => {
                let buffer =
                    buffer.ok_or_else(|| GpuError::OpenHeap(Error::from_hresult(E_POINTER)))?;
                Ok((heap, buffer))
            }
            Err(err) => Err(GpuError::OpenHeap(err)),
        }
    }

    fn device13(&self) -> Result<ID3D12Device13, GpuError> {
        self.device
            .cast()
            .map_err(|_| GpuError::Unsupported("ID3D12Device13"))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

fn kind_of(backing: &Backing) -> WindowKind {
    match backing {
        Backing::WholeAllocation => WindowKind::Whole,
        Backing::PrivatePart => WindowKind::Part,
        Backing::SectionView { .. } => WindowKind::SectionView,
    }
}

fn validate(va: u64, len: u64) -> Result<(), GpuError> {
    if len == 0 {
        return Err(GpuError::BadRange {
            va,
            len,
            reason: "zero length",
        });
    }
    if va.checked_add(len).is_none() {
        return Err(GpuError::BadRange {
            va,
            len,
            reason: "the range overflows the address space",
        });
    }
    if va % GRANULARITY != 0 || len % GRANULARITY != 0 {
        return Err(GpuError::BadRange {
            va,
            len,
            reason: "not 64 KiB aligned",
        });
    }
    if len > MAX_WINDOW_BYTES {
        return Err(GpuError::BadRange {
            va,
            len,
            reason: "larger than the maximum window",
        });
    }
    Ok(())
}

fn overlaps(open_va: u64, open_len: u64, va: u64, len: u64) -> bool {
    let open_end = open_va.saturating_add(open_len);
    let end = va.saturating_add(len);
    va < open_end && open_va < end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipping_keeps_both_measured_kinds_off() {
        const {
            assert!(!WindowPolicy::SHIPPING.parts);
            assert!(!WindowPolicy::SHIPPING.section_views);
        }
    }

    #[test]
    fn the_maximum_window_is_64_kib_aligned_and_inside_one_stride() {
        const {
            assert!(MAX_WINDOW_BYTES % GRANULARITY == 0);
            assert!(MAX_WINDOW_BYTES < 1 << 32);
            assert!(MAX_WINDOWS == 16);
        }
    }

    #[test]
    fn window_ids_are_copy_eq_and_hash() {
        fn traits<T: Copy + Eq + std::hash::Hash + std::fmt::Debug>() {}
        traits::<WindowId>();
    }

    fn reason(result: Result<(), GpuError>) -> Option<&'static str> {
        match result {
            Err(GpuError::BadRange { reason, .. }) => Some(reason),
            _ => None,
        }
    }

    #[test]
    fn validation_reports_the_first_fault_in_order() {
        assert_eq!(
            reason(validate(0x1001, 0)),
            Some("zero length"),
            "zero length wins over alignment"
        );
        assert_eq!(
            reason(validate(u64::MAX - 1, 4)),
            Some("the range overflows the address space"),
            "overflow wins over alignment"
        );
        assert_eq!(
            reason(validate(0x1000, GRANULARITY)),
            Some("not 64 KiB aligned")
        );
        assert_eq!(
            reason(validate(GRANULARITY, MAX_WINDOW_BYTES + GRANULARITY)),
            Some("larger than the maximum window")
        );
        assert!(validate(GRANULARITY, MAX_WINDOW_BYTES).is_ok());
    }

    #[test]
    fn overlap_includes_the_interior_and_excludes_the_boundaries() {
        assert!(overlaps(0x1000, 0x1000, 0x1800, 0x100));
        assert!(overlaps(0x1000, 0x1000, 0x0F00, 0x2000));
        assert!(!overlaps(0x1000, 0x1000, 0x2000, 0x100));
        assert!(!overlaps(0x1000, 0x1000, 0x0800, 0x100));
    }
}
