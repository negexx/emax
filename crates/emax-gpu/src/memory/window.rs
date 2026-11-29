//! In-place heap windows: a D3D12 heap opened over title memory, one buffer placed over all of
//! it, and the table that owns them.
//!
//! Every recording that names a window's buffer must be submitted before
//! [`WindowTable::close`]: `close` retires the window behind the last values the spine had
//! submitted at that call, and a recording submitted later does not extend that retirement.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::mpsc;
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

use emax_core::TitleVa;

use super::{Backing, TitleMemory, TitleRange, WindowKind};
use crate::device::GpuDevice;
use crate::error::GpuError;
use crate::submit::Spine;

/// At most this many windows may be open at once: XCL's widest aperture.
pub const MAX_WINDOWS: usize = 16;
/// The largest window: an adapter's probed maximum, capped at the 4 GiB stride minus its tail.
pub const MAX_WINDOW_BYTES: u64 = 4_294_901_760;

/// The allocation granularity every window base and length is aligned to.
const GRANULARITY: u64 = 65_536;

/// The name of the worker every window open runs on.
const OPEN_THREAD_NAME: &str = "emax-gpu-open";

/// Which window kinds a [`WindowTable`] may open. Part windows and section views are measured
/// shapes: they stay off until their probes clear (ADR 0003, ADR 0005).
///
/// The fields are private so a non-test caller can name only [`WindowPolicy::SHIPPING`]; the
/// measuring policy exists only behind the `test-memory` feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowPolicy {
    parts: bool,
    section_views: bool,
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

/// A GPU object an open makes over a title range.
#[cfg(feature = "test-memory")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum GpuObject {
    /// The window's own COM reference to its placed buffer, created with the window and released
    /// by its teardown before the heap. A lease's reference is the caller's, not this one.
    Buffer,
    Heap,
    View,
}

/// Whether an open created a GPU object or a teardown released it.
#[cfg(feature = "test-memory")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum ObjectChange {
    Created,
    Released,
}

/// Reports the GPU objects an open creates and the teardown releases them, so a test can prove
/// the order: a window's buffer, heap and G1's own view are gone before its range is released.
///
/// Only a `test-memory` build has one; a shipping build carries no probe and no call.
#[cfg(feature = "test-memory")]
#[doc(hidden)]
pub trait ReleaseObserver: Send + Sync {
    fn object_event(&self, va: TitleVa, object: GpuObject, change: ObjectChange);
}

/// An `ID3D12Heap` opened over title memory, plus G1's own view when a section backs it.
///
/// It exposes no tile-mapping operation and has no constructor other than [`WindowTable::open`],
/// so nothing can tile-map into a heap opened from an address.
pub(crate) struct InPlaceHeap {
    heap: Option<ID3D12Heap>,
    /// G1's own view of a section, kept as a plain address so the heap can cross threads.
    view: Option<usize>,
    /// A test's release observer and the range this heap covers, in a `test-memory` build only.
    #[cfg(feature = "test-memory")]
    probe: Option<(Arc<dyn ReleaseObserver>, TitleVa)>,
}

impl InPlaceHeap {
    fn new(heap: ID3D12Heap, view: Option<usize>) -> Self {
        Self {
            heap: Some(heap),
            view,
            #[cfg(feature = "test-memory")]
            probe: None,
        }
    }

    /// [`InPlaceHeap::new`] with a test's release observer attached; it reports the heap's
    /// creation now, and the heap's and the view's release as they happen.
    #[cfg(feature = "test-memory")]
    fn watched(
        heap: ID3D12Heap,
        view: Option<usize>,
        observer: Option<Arc<dyn ReleaseObserver>>,
        va: TitleVa,
    ) -> Self {
        let mut in_place = Self::new(heap, view);
        if let Some(observer) = observer {
            observer.object_event(va, GpuObject::Heap, ObjectChange::Created);
            in_place.probe = Some((observer, va));
        }
        in_place
    }

    fn heap(&self) -> Option<&ID3D12Heap> {
        self.heap.as_ref()
    }

    /// Releases the heap. [`Window`]'s teardown calls this, checks the device, then calls
    /// [`InPlaceHeap::release_view`], so the check sits between the two as the probes do.
    fn release_heap(&mut self) {
        let Some(heap) = self.heap.take() else {
            return;
        };
        drop(heap);
        #[cfg(feature = "test-memory")]
        if let Some((observer, va)) = &self.probe {
            observer.object_event(*va, GpuObject::Heap, ObjectChange::Released);
        }
    }

    /// Unmaps G1's own view, after the heap over it is released.
    fn release_view(&mut self) {
        let Some(view) = self.view.take() else {
            return;
        };
        // SAFETY: `view` was mapped by `WindowTable::open` and is unmapped only here, after
        // the heap over it is released.
        let _ = unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: view as *mut c_void,
            })
        };
        #[cfg(feature = "test-memory")]
        if let Some((observer, va)) = &self.probe {
            observer.object_event(*va, GpuObject::View, ObjectChange::Released);
        }
    }
}

impl Drop for InPlaceHeap {
    fn drop(&mut self) {
        // On the normal path `Window::drop` releases each piece around its device check; this
        // finishes whichever piece is still live after an earlier panic or an error path.
        self.release_heap();
        self.release_view();
    }
}

/// One open window: its heap, the buffer placed over all of it, and the title range behind them.
pub(crate) struct Window {
    heap: InPlaceHeap,
    buffer: ManuallyDrop<ID3D12Resource>,
    /// A COM clone of the device, so teardown can check why it went away, as the probes do.
    device: ID3D12Device,
    gpu_va: u64,
    /// The acquired range, shared with every [`BufferLease`] the table hands out. It is the last
    /// field so it drops last: after `Drop::drop` has released the buffer, the heap and G1's own
    /// view, and the fields before it are gone. A lease that outlives the window keeps the range
    /// held until the lease itself drops.
    pin: Arc<RangePin>,
}

/// A title range held for as long as its window, or a lease on that window's buffer, lives, plus
/// the provider that must see exactly one release.
///
/// The window owns one share of the pin and every [`BufferLease`] another; the last share to drop
/// issues the one release. Nothing else in a production path calls [`TitleMemory::unpin`].
struct RangePin {
    memory: Arc<dyn TitleMemory>,
    range: TitleRange,
}

impl RangePin {
    /// Acquires `[va, va + len)`, or returns `None` when the provider does not hold it.
    fn acquire(memory: Arc<dyn TitleMemory>, va: TitleVa, len: u64) -> Option<Self> {
        let range = memory.try_pin(va, len)?;
        Some(Self { memory, range })
    }

    fn range(&self) -> &TitleRange {
        &self.range
    }
}

impl Drop for RangePin {
    fn drop(&mut self) {
        // SAFETY: `range` came from `self.memory.try_pin` in `acquire`, and this is the only
        // release: the shares of the pin are never cloned out of the `Arc` that holds them, and
        // every path that drops the last share (a gated or failed open, or a window's teardown
        // once no lease is left) has already released the GPU objects that used the range. A
        // window's pin is its last field, and a lease's is too, so all queues' last use and every
        // resource reference have passed by the time `Drop` runs this guard.
        unsafe { self.memory.unpin(&self.range) };
    }
}

impl Window {
    fn new(
        heap: InPlaceHeap,
        buffer: ID3D12Resource,
        device: ID3D12Device,
        pin: Arc<RangePin>,
    ) -> Self {
        // SAFETY: `buffer` is live; the call only reads its GPU virtual address.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        Self {
            heap,
            buffer: ManuallyDrop::new(buffer),
            device,
            gpu_va,
            pin,
        }
    }

    fn buffer(&self) -> &ID3D12Resource {
        &self.buffer
    }

    fn range(&self) -> &TitleRange {
        self.pin.range()
    }

    /// One caller's lease on the buffer: a COM reference plus a share of the range's pin.
    fn lease(&self) -> BufferLease {
        BufferLease {
            resource: self.buffer().clone(),
            gpu_va: self.gpu_va,
            pin: Arc::clone(&self.pin),
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // The probes' `OpenHeap` teardown order, with the fence wait done by `Retirement`: the
        // buffer, then the heap, then the device check, then G1's view. The `pin` field drops
        // after this body, so the range is released only once every GPU object is gone and no
        // lease is left.
        // SAFETY: the buffer is dropped exactly once, here, and nothing reads it afterwards.
        unsafe { ManuallyDrop::drop(&mut self.buffer) };
        #[cfg(feature = "test-memory")]
        if let Some((observer, va)) = &self.heap.probe {
            observer.object_event(*va, GpuObject::Buffer, ObjectChange::Released);
        }
        self.heap.release_heap();
        // SAFETY: the device is live; the call only reads its removal reason. A failed check is
        // logged, not acted on: teardown has no return path.
        match unsafe { self.device.GetDeviceRemovedReason() } {
            Ok(()) => {}
            Err(reason) => tracing::error!(
                va = self.pin.range().va.get(),
                len = self.pin.range().len,
                %reason,
                "the device was removed while a window was being torn down"
            ),
        }
        self.heap.release_view();
    }
}

/// A caller's hold on an open window's placed buffer.
///
/// It owns one COM reference to the resource and one share of the window's range pin, and it is
/// not `Clone`: a caller can take another lease through [`WindowTable::buffer`], never duplicate
/// the one it holds. A shipping build exposes only [`BufferLease::gpu_va`]. A `test-memory` build
/// also lends the resource through `BufferLease::with_resource`, so tests and the G1
/// measurements can record a copy; any recording that names it must be submitted before
/// [`WindowTable::close`], under the window's retirement rule.
///
/// The fields drop in declaration order, so the resource reference is released before the pin
/// share: the backing cannot be unpinned while a resource reference the lease owns is alive.
///
/// A lease held past [`WindowTable::close`] still keeps the title range pinned, but the window's
/// heap is released once its retirement passes: the range stays valid, the placed buffer does not.
pub struct BufferLease {
    #[cfg_attr(
        not(feature = "test-memory"),
        expect(
            dead_code,
            reason = "held for its Drop: a shipping build exposes only the GPU address"
        )
    )]
    resource: ID3D12Resource,
    gpu_va: u64,
    #[expect(
        dead_code,
        reason = "held for its Drop: the last share releases the range"
    )]
    pin: Arc<RangePin>,
}

impl BufferLease {
    /// Lends the placed buffer for one call: how a `test-memory` build records a copy.
    ///
    /// The closure returns `()`, so the call has no way to hand the resource back; a caller must
    /// not clone it into state that outlives the lease. A recording that names the buffer must be
    /// submitted before [`WindowTable::close`]; a recording submitted afterwards does not extend
    /// the window's retirement.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn with_resource(&self, f: impl FnOnce(&ID3D12Resource)) {
        f(&self.resource);
    }

    /// The GPU virtual address the placed buffer starts at.
    pub fn gpu_va(&self) -> u64 {
        self.gpu_va
    }
}

/// A range an open has claimed while its heap is being opened, so overlaps and the window
/// count see it before the window exists.
struct Reserved {
    va: TitleVa,
    len: u64,
}

/// A range a [`WindowTable::close`] has released whose heap is still in retirement. A reopen of
/// an overlapping range is [`GpuError::WindowOverlap`] until the old window's release ran.
struct ClosingRange {
    va: TitleVa,
    len: u64,
}

#[derive(Default)]
struct State {
    windows: HashMap<WindowId, Window>,
    reserved: Vec<Reserved>,
    closing: Vec<ClosingRange>,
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

/// What the table and its `emax-gpu-open` worker share: everything an open needs, without the
/// table itself.
struct Shared {
    device: ID3D12Device,
    memory: Arc<dyn TitleMemory>,
    policy: WindowPolicy,
    state: Mutex<State>,
    /// A test's observer of the GPU objects an open creates and a teardown releases.
    #[cfg(feature = "test-memory")]
    release_observer: Mutex<Option<Arc<dyn ReleaseObserver>>>,
}

impl Shared {
    /// [`InPlaceHeap::new`], with a test's release observer attached in a `test-memory` build:
    /// the observer then sees the heap's creation here and its and the view's release later.
    fn in_place_heap(&self, heap: ID3D12Heap, view: Option<usize>, va: TitleVa) -> InPlaceHeap {
        #[cfg(feature = "test-memory")]
        {
            InPlaceHeap::watched(heap, view, self.release_observer(), va)
        }
        #[cfg(not(feature = "test-memory"))]
        {
            let _ = va;
            InPlaceHeap::new(heap, view)
        }
    }

    #[cfg(feature = "test-memory")]
    fn release_observer(&self) -> Option<Arc<dyn ReleaseObserver>> {
        match self.release_observer.lock() {
            Ok(observer) => observer.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Reports one GPU object event to a test's observer, if one is installed.
    #[cfg(feature = "test-memory")]
    fn report_object(&self, va: TitleVa, object: GpuObject, change: ObjectChange) {
        if let Some(observer) = self.release_observer() {
            observer.object_event(va, object, change);
        }
    }

    /// Opens one window over `[va, va + len)` and returns its id.
    ///
    /// The range is reserved under the state lock, the lock is dropped while the acquire, the
    /// gate check and the heap open run, and the finished window (or the cleared reservation)
    /// is written back under the lock. `translate`, `buffer` and `take` never wait for an open.
    fn open_blocking(&self, va: TitleVa, len: u64) -> Result<WindowId, GpuError> {
        validate(va, len)?;
        self.reserve(va, len)?;
        let result = self.open_reserved(va, len);
        self.release_reservation(va);
        result
    }

    /// Claims `[va, va + len)` against overlaps and the window count. Dropping the lock after
    /// this is what keeps the table serving while the heap is opened.
    fn reserve(&self, va: TitleVa, len: u64) -> Result<(), GpuError> {
        let mut state = self.lock();
        let overlapping = state
            .windows
            .values()
            .map(|window| (window.range().va, window.range().len))
            .chain(
                state
                    .reserved
                    .iter()
                    .map(|reserved| (reserved.va, reserved.len)),
            )
            .chain(
                state
                    .closing
                    .iter()
                    .map(|closing| (closing.va, closing.len)),
            )
            .find(|(open_va, open_len)| overlaps(*open_va, *open_len, va, len));
        if let Some((open_va, _)) = overlapping {
            return Err(GpuError::WindowOverlap { va: open_va.get() });
        }
        if state.windows.len() + state.reserved.len() >= MAX_WINDOWS {
            return Err(GpuError::TooManyWindows);
        }
        state.reserved.push(Reserved { va, len });
        Ok(())
    }

    /// Clears the claim `reserve` made, on success and on every failure path alike.
    fn release_reservation(&self, va: TitleVa) {
        self.lock().reserved.retain(|reserved| reserved.va != va);
    }

    /// Acquires the range, refuses a gated kind, and opens the heap: in that order.
    ///
    /// The acquire is made before the gate check and before any GPU object exists, and the
    /// guard is moved into the [`Window`] only on success. A gated kind or a failed open drops
    /// the guard after `open_window` has released every heap and view it had made, so each
    /// successful acquire has exactly one release, and it comes after any partial GPU objects.
    fn open_reserved(&self, va: TitleVa, len: u64) -> Result<WindowId, GpuError> {
        let pin =
            RangePin::acquire(Arc::clone(&self.memory), va, len).ok_or(GpuError::BadRange {
                va: va.get(),
                len,
                reason: "not one committed, uniformly protected range",
            })?;
        let kind = kind_of(&pin.range().backing);
        let gated = match kind {
            WindowKind::Whole => false,
            WindowKind::Part => !self.policy.parts,
            WindowKind::SectionView => !self.policy.section_views,
        };
        if gated {
            return Err(GpuError::WindowKindGated(kind));
        }

        let (heap, buffer) = match self.open_window(pin.range()) {
            Ok(opened) => opened,
            Err(err) => {
                // Any heap and G1's view were released before the error came back, so the
                // guard below is the last thing to let go of the range.
                return Err(err);
            }
        };

        let mut state = self.lock();
        let id = state.next_id();
        state.windows.insert(
            id,
            Window::new(heap, buffer, self.device.clone(), Arc::new(pin)),
        );
        Ok(id)
    }

    fn open_window(&self, range: &TitleRange) -> Result<(InPlaceHeap, ID3D12Resource), GpuError> {
        let heap = match &range.backing {
            Backing::WholeAllocation => {
                let device3: ID3D12Device3 = self
                    .device
                    .cast()
                    .map_err(|_| GpuError::Unsupported("ID3D12Device3"))?;
                // SAFETY: `range.va` is the base of one whole committed allocation that the
                // title keeps untouched while the range is held; the call takes no size and
                // covers all of it.
                let heap: ID3D12Heap = unsafe {
                    device3.OpenExistingHeapFromAddress(range.va.get() as usize as *const c_void)
                }
                .map_err(GpuError::OpenHeap)?;
                self.in_place_heap(heap, None, range.va)
            }
            Backing::PrivatePart => {
                let device13 = self.device13()?;
                // SAFETY: `range.va` is the start of one committed private range the title keeps
                // untouched while the range is held, and `range.len` was validated.
                let heap: ID3D12Heap = unsafe {
                    device13.OpenExistingHeapFromAddress1(
                        range.va.get() as usize as *const c_void,
                        range.len as usize,
                    )
                }
                .map_err(GpuError::OpenHeap)?;
                self.in_place_heap(heap, None, range.va)
            }
            Backing::SectionView { section, offset } => {
                let device13 = self.device13()?;
                // SAFETY: `section` is the title's live section handle, kept open by the
                // provider while the range is held; `offset` and `range.len` describe a
                // validated view of it.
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
                #[cfg(feature = "test-memory")]
                self.report_object(range.va, GpuObject::View, ObjectChange::Created);
                // SAFETY: `view` is G1's own mapping of `range.len` bytes of the section, made
                // just above; it stays mapped until `InPlaceHeap` drops, and the title's own view
                // keeps the pages' contents.
                let opened = unsafe {
                    device13
                        .OpenExistingHeapFromAddress1(view.Value.cast_const(), range.len as usize)
                };
                match opened {
                    Ok(heap) => self.in_place_heap(heap, Some(view.Value as usize), range.va),
                    Err(err) => {
                        // SAFETY: `view` was mapped above and no heap was opened over it; this is
                        // its only unmap.
                        let _ = unsafe { UnmapViewOfFile(view) };
                        #[cfg(feature = "test-memory")]
                        self.report_object(range.va, GpuObject::View, ObjectChange::Released);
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
        let heap_ref = heap
            .heap()
            .ok_or_else(|| GpuError::OpenHeap(Error::from_hresult(E_POINTER)))?;
        // SAFETY: `heap_ref` is a live heap of `range.len` bytes, `desc` and the out slot outlive
        // the call, and offset 0 is 64 KiB aligned. `heap` is released here if the call fails.
        let placed = unsafe {
            self.device.CreatePlacedResource(
                heap_ref,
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
                #[cfg(feature = "test-memory")]
                self.report_object(range.va, GpuObject::Buffer, ObjectChange::Created);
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

/// The open in-place windows over one device, and the [`TitleMemory`] they acquire ranges from.
pub struct WindowTable {
    shared: Arc<Shared>,
    opener: Mutex<Option<Opener>>,
}

impl WindowTable {
    pub fn new(dev: &GpuDevice, memory: Arc<dyn TitleMemory>, policy: WindowPolicy) -> Self {
        Self {
            shared: Arc::new(Shared {
                device: dev.device.clone(),
                memory,
                policy,
                state: Mutex::new(State::default()),
                #[cfg(feature = "test-memory")]
                release_observer: Mutex::new(None),
            }),
            opener: Mutex::new(None),
        }
    }

    /// Opens one window over `[va, va + len)` and returns its id. The blocking form of
    /// [`WindowTable::open_async`], for tests and boot.
    pub fn open(&self, va: TitleVa, len: u64) -> Result<WindowId, GpuError> {
        self.open_async(va, len).wait()
    }

    /// Starts opening one window over `[va, va + len)` on the `emax-gpu-open` worker and
    /// returns a ticket for its result. The worker is started lazily and joined on drop.
    pub fn open_async(&self, va: TitleVa, len: u64) -> Ticket {
        let (reply, result) = mpsc::channel();
        let mut opener = self.lock_opener();
        if opener.is_none() {
            *opener = self.start_opener().ok();
        }
        let job = Job { va, len, reply };
        let unsent = match opener.as_ref() {
            Some(opener) => opener.send(job),
            None => Err(job),
        };
        if let Err(job) = unsent {
            // A worker that cannot start or has died fails its open; it is never a silent no-op.
            let _ = job.reply.send(OpenDone {
                result: Err(GpuError::SpineThread(OPEN_THREAD_NAME)),
                thread: None,
            });
        }
        Ticket { reply: result }
    }

    /// Where `[va, va + len)` lands in a window's GPU address space, or `None` if it is not
    /// wholly inside one window.
    pub fn translate(&self, va: TitleVa, len: u64) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let end = va.checked_add(len)?;
        let state = self.shared.lock();
        state.windows.values().find_map(|window| {
            let range = window.range();
            let window_end = range.va.checked_add(range.len)?;
            if va < range.va || end > window_end {
                return None;
            }
            window.gpu_va.checked_add(va.checked_sub(range.va)?)
        })
    }

    /// A lease on the buffer placed over the window's whole heap, if the window is still open.
    ///
    /// The lease owns one COM reference to the buffer and one share of the range's pin, so the
    /// range stays held until the window's teardown has released its GPU objects *and* every
    /// lease has dropped. A shipping build exposes the buffer only as [`BufferLease::gpu_va`]; a
    /// `test-memory` build also lends the resource through `BufferLease::with_resource`, and a
    /// recording that names it must be submitted before [`WindowTable::close`].
    pub fn buffer(&self, id: WindowId) -> Option<BufferLease> {
        self.shared.lock().windows.get(&id).map(Window::lease)
    }

    /// Closes a window: it is taken out of the table at once and dropped on the completion
    /// thread only after every queue has passed the last value it had submitted at this call.
    /// The drop releases the buffer, the heap and G1's view first and the acquired range last; a
    /// [`BufferLease`] that outlives the window keeps the range held until that lease drops.
    ///
    /// Every recording that names the window's buffer must be submitted to a queue *before*
    /// `close`; the snapshot of last submitted values covers only submissions already made. A
    /// recording submitted afterwards does not extend the window's retirement, so the caller
    /// must order that recording before `close`, not race it.
    pub fn close(&self, id: WindowId, spine: &Spine) {
        let window = {
            let mut state = self.shared.lock();
            let Some(window) = state.windows.remove(&id) else {
                return;
            };
            state.closing.push(ClosingRange {
                va: window.range().va,
                len: window.range().len,
            });
            window
        };
        let range_va = window.range().va;
        spine.retire(
            Box::new(ClosingWindow {
                window: Some(window),
                shared: Arc::clone(&self.shared),
                va: range_va,
            }),
            spine.last_submitted(),
        );
    }

    /// Closes every open window through [`WindowTable::close`]: each is retired with the last
    /// values the spine had submitted, so no window is released on the caller's thread.
    pub fn close_all(&self, spine: &Spine) {
        let ids: Vec<WindowId> = self.shared.lock().windows.keys().copied().collect();
        for id in ids {
            self.close(id, spine);
        }
    }

    /// Test hook: releases one window synchronously, without retirement.
    ///
    /// Only for a table whose open windows no queue work can still touch, so the tests that
    /// have no [`Spine`] can drop a window before the table. A table that still holds windows at
    /// drop is a bug: their heaps would bypass retirement.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn close_without_spine_for_test(&self, id: WindowId) {
        let window = self.shared.lock().windows.remove(&id);
        drop(window);
    }

    /// Test hook: reports every GPU object an open creates and every release a teardown
    /// performs, in the order they happen, so a test can prove a window's heap and G1's view
    /// are gone before its range is released. A shipping build has no observer and no calls.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn observe_releases_for_test(&self, observer: Arc<dyn ReleaseObserver>) {
        let mut slot = match self.shared.release_observer.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        *slot = Some(observer);
    }

    fn start_opener(&self) -> std::io::Result<Opener> {
        let (jobs, work) = mpsc::channel();
        let shared = Arc::clone(&self.shared);
        let thread = std::thread::Builder::new()
            .name(OPEN_THREAD_NAME.to_owned())
            .spawn(move || run_opener(shared, work))?;
        Ok(Opener {
            jobs: Some(jobs),
            thread: Some(thread),
        })
    }

    fn lock_opener(&self) -> MutexGuard<'_, Option<Opener>> {
        match self.opener.lock() {
            Ok(opener) => opener,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl Drop for WindowTable {
    fn drop(&mut self) {
        // Join the open worker first: an open still in flight would otherwise insert a window
        // after the check, and that window would be released on this thread without retirement.
        let opener = self.lock_opener().take();
        drop(opener);
        let open = self.shared.lock().windows.len();
        debug_assert!(
            open == 0,
            "a WindowTable dropped with {open} windows still open; close them through the spine"
        );
        if open != 0 {
            tracing::error!(
                windows = open,
                "a WindowTable dropped with open windows; their heaps are released without retirement"
            );
        }
    }
}

/// One closed window in retirement. Its `Drop` releases the window (and so the range) first,
/// and only then removes the range from the table's closing set, so a reopen cannot overlap a
/// heap whose release has not run.
struct ClosingWindow {
    window: Option<Window>,
    shared: Arc<Shared>,
    va: TitleVa,
}

impl Drop for ClosingWindow {
    fn drop(&mut self) {
        drop(self.window.take());
        self.shared
            .lock()
            .closing
            .retain(|closing| closing.va != self.va);
    }
}

/// One open waiting on the worker.
struct Job {
    va: TitleVa,
    len: u64,
    reply: mpsc::Sender<OpenDone>,
}

struct OpenDone {
    result: Result<WindowId, GpuError>,
    thread: Option<String>,
}

/// The `emax-gpu-open` thread and the queue feeding it. Dropping it drains the queue, closes
/// it and joins the thread.
struct Opener {
    jobs: Option<mpsc::Sender<Job>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Opener {
    fn send(&self, job: Job) -> Result<(), Job> {
        match &self.jobs {
            Some(jobs) => jobs.send(job).map_err(|error| error.0),
            None => Err(job),
        }
    }
}

impl Drop for Opener {
    fn drop(&mut self) {
        // Closing the queue first lets the worker finish what it holds and exit; the join then
        // cannot wait for a job nobody will send.
        self.jobs.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_opener(shared: Arc<Shared>, work: mpsc::Receiver<Job>) {
    let thread = std::thread::current().name().map(str::to_owned);
    while let Ok(job) = work.recv() {
        let result = shared.open_blocking(job.va, job.len);
        let _ = job.reply.send(OpenDone {
            result,
            thread: thread.clone(),
        });
    }
}

/// A window open in flight on the `emax-gpu-open` worker.
pub struct Ticket {
    reply: mpsc::Receiver<OpenDone>,
}

impl Ticket {
    /// Waits for the open's result.
    pub fn wait(self) -> Result<WindowId, GpuError> {
        self.receive().result
    }

    /// Test hook: the result together with the name of the thread that ran the open.
    #[doc(hidden)]
    pub fn wait_with_thread_name(self) -> (Result<WindowId, GpuError>, Option<String>) {
        let done = self.receive();
        (done.result, done.thread)
    }

    fn receive(self) -> OpenDone {
        self.reply.recv().unwrap_or(OpenDone {
            result: Err(GpuError::SpineThread(OPEN_THREAD_NAME)),
            thread: None,
        })
    }
}

fn kind_of(backing: &Backing) -> WindowKind {
    match backing {
        Backing::WholeAllocation => WindowKind::Whole,
        Backing::PrivatePart => WindowKind::Part,
        Backing::SectionView { .. } => WindowKind::SectionView,
    }
}

fn validate(va: TitleVa, len: u64) -> Result<(), GpuError> {
    if len == 0 {
        return Err(GpuError::BadRange {
            va: va.get(),
            len,
            reason: "zero length",
        });
    }
    if va.checked_add(len).is_none() {
        return Err(GpuError::BadRange {
            va: va.get(),
            len,
            reason: "the range overflows the address space",
        });
    }
    if va.get() % GRANULARITY != 0 || len % GRANULARITY != 0 {
        return Err(GpuError::BadRange {
            va: va.get(),
            len,
            reason: "not 64 KiB aligned",
        });
    }
    if len > MAX_WINDOW_BYTES {
        return Err(GpuError::BadRange {
            va: va.get(),
            len,
            reason: "larger than the maximum window",
        });
    }
    Ok(())
}

fn overlaps(open_va: TitleVa, open_len: u64, va: TitleVa, len: u64) -> bool {
    let open_end = open_va.get().saturating_add(open_len);
    let end = va.get().saturating_add(len);
    va.get() < open_end && open_va.get() < end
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
            reason(validate(TitleVa::new(0x1001), 0)),
            Some("zero length"),
            "zero length wins over alignment"
        );
        assert_eq!(
            reason(validate(TitleVa::new(u64::MAX - 1), 4)),
            Some("the range overflows the address space"),
            "overflow wins over alignment"
        );
        assert_eq!(
            reason(validate(TitleVa::new(0x1000), GRANULARITY)),
            Some("not 64 KiB aligned")
        );
        assert_eq!(
            reason(validate(
                TitleVa::new(GRANULARITY),
                MAX_WINDOW_BYTES + GRANULARITY
            )),
            Some("larger than the maximum window")
        );
        assert!(validate(TitleVa::new(GRANULARITY), MAX_WINDOW_BYTES).is_ok());
    }

    #[test]
    fn overlap_includes_the_interior_and_excludes_the_boundaries() {
        assert!(overlaps(
            TitleVa::new(0x1000),
            0x1000,
            TitleVa::new(0x1800),
            0x100
        ));
        assert!(overlaps(
            TitleVa::new(0x1000),
            0x1000,
            TitleVa::new(0x0F00),
            0x2000
        ));
        assert!(!overlaps(
            TitleVa::new(0x1000),
            0x1000,
            TitleVa::new(0x2000),
            0x100
        ));
        assert!(!overlaps(
            TitleVa::new(0x1000),
            0x1000,
            TitleVa::new(0x0800),
            0x100
        ));
    }

    /// A [`TitleMemory`] that records its acquires and releases without any memory behind them.
    #[derive(Default)]
    struct CountingMemory {
        acquires: std::sync::atomic::AtomicUsize,
        releases: std::sync::atomic::AtomicUsize,
        /// Whether `try_pin` reports the range.
        holds: bool,
    }

    // SAFETY: no range it reports has any backing, and both `try_pin` and `unpin` only touch
    // the counters; a release arms nothing and frees nothing, so the contract is vacuous.
    unsafe impl TitleMemory for CountingMemory {
        fn try_pin(&self, va: TitleVa, len: u64) -> Option<TitleRange> {
            if !self.holds {
                return None;
            }
            self.acquires
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(TitleRange {
                va,
                len,
                backing: Backing::WholeAllocation,
            })
        }

        unsafe fn unpin(&self, _range: &TitleRange) {
            self.releases
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn a_range_pin_releases_exactly_once() {
        let memory = Arc::new(CountingMemory {
            holds: true,
            ..CountingMemory::default()
        });
        let dynamic: Arc<dyn TitleMemory> = memory.clone();
        let pin = RangePin::acquire(dynamic, TitleVa::new(0x1000), 0x1000)
            .expect("the memory holds the range");
        assert_eq!(
            memory.releases.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a live pin must not release yet"
        );
        drop(pin);
        assert_eq!(memory.acquires.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(memory.releases.load(std::sync::atomic::Ordering::SeqCst), 1);

        let refused = Arc::new(CountingMemory::default());
        let dynamic: Arc<dyn TitleMemory> = refused.clone();
        assert!(
            RangePin::acquire(dynamic, TitleVa::new(0x1000), 0x1000).is_none(),
            "a range the memory does not hold must not pin"
        );
        assert_eq!(
            refused.releases.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[test]
    fn shares_of_a_pin_release_only_when_the_last_owner_drops() {
        let memory = Arc::new(CountingMemory {
            holds: true,
            ..CountingMemory::default()
        });
        let dynamic: Arc<dyn TitleMemory> = memory.clone();
        let window = Arc::new(
            RangePin::acquire(dynamic, TitleVa::new(0x1000), 0x1000)
                .expect("the memory holds the range"),
        );
        let lease = Arc::clone(&window);
        drop(window);
        assert_eq!(
            memory.releases.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a held share must keep the range from being released"
        );
        drop(lease);
        assert_eq!(
            memory.acquires.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the range must be acquired once"
        );
        assert_eq!(
            memory.releases.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the last share must release the range exactly once"
        );
    }
}
