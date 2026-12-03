//! In-place heap windows: a D3D12 heap opened over title memory, one buffer placed over all of
//! it, and the table that owns them.
//!
//! A recording admitted through [`WindowTable::record_window`] owns a reference to its window, so
//! it may submit and run after [`WindowTable::close`]: the window's range stays reserved, and its
//! buffer, heap and pin stay alive, until that reference retires. A recording made with the raw
//! test helpers instead must be submitted before `close`, which retires the window behind the
//! last values the spine had submitted at that call; a recording submitted later does not extend
//! that retirement.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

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
use crate::ownership::QueueKind;
use crate::submit::{CommandRecorder, Recorded, Spine};

/// At most this many windows may be held at once — each reserved open, open window and closing
/// window counts once — which is XCL's widest aperture.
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
        // Section views stay off in shipping until the unmap moves to the last pin owner: a live
        // `BufferLease` can keep the heap alive past `release_view`'s unmap, which is undefined
        // behaviour under the `OpenExistingHeapFromAddress1` contract.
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

/// A recording admitted through [`WindowTable::record_window`]: it records with the worker's
/// [`CommandRecorder`], the window's placed buffer, and the window's GPU base address.
///
/// The buffer is valid while the job runs and, once the recording is submitted, until its queue
/// has passed the submission's private fence. The GPU base is valid for the same window lifetime:
/// a job adds the window offset a title address maps to. The shipping path obtains either only
/// here.
pub type WindowRecordJob =
    Box<dyn FnOnce(&CommandRecorder<'_>, &ID3D12Resource, u64) -> Result<(), GpuError> + Send>;

/// An admitted recording together with the window reference its buffer is borrowed from.
///
/// The job is declared first so it is dropped first: a request that never reaches a worker is
/// dropped whole, and its job must be cleaned up while the buffer it would have borrowed, and
/// the heap behind it, are still alive. The request's own hold is a second reference to the same
/// window, so the window outlives both.
struct BoundJob {
    job: WindowRecordJob,
    window: Arc<Window>,
}

impl BoundJob {
    fn run(self, recorder: &CommandRecorder<'_>) -> Result<(), GpuError> {
        let Self { job, window } = self;
        job(recorder, window.buffer(), window.gpu_va)
    }
}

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

    /// Unmaps G1's own view.
    ///
    /// G1 releases its own heap reference before this call, but a live [`BufferLease`] owns its
    /// own clone of the placed buffer and can keep the heap alive past the unmap. That is only
    /// reachable through [`WindowPolicy::measuring`] (the `test-memory` feature); shipping keeps
    /// section views off. `a_lease_copy_after_close_observes_the_title_view` pins the observed
    /// WARP/hardware behaviour, not a contract.
    fn release_view(&mut self) {
        let Some(view) = self.view.take() else {
            return;
        };
        // SAFETY: `view` is the address `MapViewOfFile3` returned in `Shared::open_window` for this
        // heap's section, and this `Option` took exclusive ownership of it only when the heap
        // opened; `Window::drop` and `InPlaceHeap::drop` call this after releasing G1's own heap
        // reference. A live `BufferLease` can keep the heap alive past this unmap, which is
        // undefined behaviour under the `OpenExistingHeapFromAddress1` contract; it is only
        // reachable through `WindowPolicy::measuring()` because `SHIPPING` has
        // `section_views: false`. `a_lease_copy_after_close_observes_the_title_view` pins the
        // observed WARP/hardware behaviour, not the contract. The `OpenExistingHeapFromAddress1`
        // failure never stores its mapping here and unmaps its own address directly; a later
        // failure (`CreatePlacedResource`) drops an `InPlaceHeap` that holds the stored view and
        // unmaps it here. Each mapping still has exactly one unmap.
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
    /// The window's GPU base: the managed recording job and the test translation helper expose it.
    gpu_va: u64,
    /// The pin share drops after the window releases the buffer, heap and view.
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
    // Dropped after unpin, so the range is reserved for the entire lifetime of the pin.
    closing: Mutex<Option<Tombstone>>,
}

impl RangePin {
    /// Acquires `[va, va + len)`, or returns `None` when the provider does not hold it.
    fn acquire(memory: Arc<dyn TitleMemory>, va: TitleVa, len: u64) -> Option<Self> {
        let range = memory.try_pin(va, len)?;
        Some(Self {
            memory,
            range,
            closing: Mutex::new(None),
        })
    }

    fn range(&self) -> &TitleRange {
        &self.range
    }

    /// Installs the tombstone while close still owns its window reference and pin share.
    fn attach_closing(&self, shared: &Arc<Shared>, id: WindowId) {
        let mut closing = match self.closing.lock() {
            Ok(closing) => closing,
            Err(poisoned) => poisoned.into_inner(),
        };
        *closing = Some(Tombstone {
            id,
            table: Arc::downgrade(shared),
        });
    }
}

impl Drop for RangePin {
    fn drop(&mut self) {
        // SAFETY: `range` came from `self.memory.try_pin` in `acquire`, and this is the only
        // release. The window and leases release their GPU objects before their pin shares.
        // Submitted window references reach this point after retirement. Failed opens and
        // unsubmitted recordings have no work that can reach the backing.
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
            pin: Arc::clone(&self.pin),
        }
    }
}

/// The table entry a closed window keeps until its last pin share drops.
///
/// Its weak link allows the table to disappear independently. The pin drops this entry after
/// releasing the range, even when a buffer lease outlives the window.
struct Tombstone {
    id: WindowId,
    table: Weak<Shared>,
}

impl Drop for Tombstone {
    fn drop(&mut self) {
        let Some(table) = self.table.upgrade() else {
            return;
        };
        table.lock().closing.remove(&self.id);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // Release the buffer, then the heap, check the device, and release G1's view. The pin
        // share drops after this body. Retirement holds submitted windows until GPU use ends.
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
/// the one it holds. A `test-memory` build lends the resource through
/// `BufferLease::with_resource`, so tests and the G1 measurements can record a copy; any
/// recording that names it must be submitted before [`WindowTable::close`], under the window's
/// retirement rule.
///
/// The fields drop in declaration order, so the resource reference is released before the pin
/// share: the backing cannot be unpinned while a resource reference the lease owns is alive.
///
/// A lease held past [`WindowTable::close`] still keeps the title range pinned, but the window's
/// heap is released once its retirement passes: the range stays valid, the placed buffer does not.
///
/// A lease exposes no GPU address. The only way to obtain one is the third argument of a
/// [`WindowRecordJob`], whose recording keeps the window alive until its queue passes the private
/// fence.
///
/// ```compile_fail,E0599
/// use emax_gpu::memory::BufferLease;
///
/// fn leak(lease: &BufferLease) -> u64 {
///     lease.gpu_va()
/// }
/// ```
pub struct BufferLease {
    #[cfg_attr(
        not(feature = "test-memory"),
        expect(dead_code, reason = "held for its Drop: the pin keeps the range alive")
    )]
    resource: ID3D12Resource,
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
}

/// A range an open has claimed while its heap is being opened, so overlaps and the window
/// count see it before the window exists.
struct Reserved {
    va: TitleVa,
    len: u64,
}

/// A range a [`WindowTable::close`] removed from discovery whose window still has a reference.
/// A reopen of an overlapping range is [`GpuError::WindowOverlap`], and the entry counts against
/// [`MAX_WINDOWS`], until the old window's last reference releases it.
struct ClosingRange {
    va: TitleVa,
    len: u64,
}

#[derive(Default)]
struct State {
    windows: HashMap<WindowId, Arc<Window>>,
    reserved: Vec<Reserved>,
    closing: HashMap<WindowId, ClosingRange>,
    next: u32,
}

impl State {
    fn next_id(&mut self) -> WindowId {
        loop {
            let id = WindowId(self.next);
            self.next = self.next.wrapping_add(1);
            if !self.windows.contains_key(&id) && !self.closing.contains_key(&id) {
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
                    .values()
                    .map(|closing| (closing.va, closing.len)),
            )
            .find(|(open_va, open_len)| overlaps(*open_va, *open_len, va, len));
        if let Some((open_va, _)) = overlapping {
            return Err(GpuError::WindowOverlap { va: open_va.get() });
        }
        if state.windows.len() + state.reserved.len() + state.closing.len() >= MAX_WINDOWS {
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
            Arc::new(Window::new(
                heap,
                buffer,
                self.device.clone(),
                Arc::new(pin),
            )),
        );
        // Publish the open and remove its reservation together, so the cap counts it once.
        state.reserved.retain(|reserved| reserved.va != va);
        Ok(id)
    }

    fn open_window(&self, range: &TitleRange) -> Result<(InPlaceHeap, ID3D12Resource), GpuError> {
        let heap = match &range.backing {
            Backing::WholeAllocation => {
                let device3: ID3D12Device3 = self
                    .device
                    .cast()
                    .map_err(|_| GpuError::Unsupported("ID3D12Device3"))?;
                // SAFETY: `range` came from a successful `try_pin` reporting
                // `Backing::WholeAllocation`, so `va` is the base of the whole allocation and the
                // `TitleMemory` contract keeps it committed, uniformly protected and unfreed
                // until `unpin`; the call takes no size and covers all of it. `RangePin::drop`
                // runs only after `Window::drop` released this heap and G1's view, and its one
                // action is `unpin`.
                let heap: ID3D12Heap = unsafe {
                    device3.OpenExistingHeapFromAddress(range.va.get() as usize as *const c_void)
                }
                .map_err(GpuError::OpenHeap)?;
                self.in_place_heap(heap, None, range.va)
            }
            Backing::PrivatePart => {
                let device13 = self.device13()?;
                // SAFETY: `range` came from a successful `try_pin` reporting
                // `Backing::PrivatePart`, so `va` starts one committed private range inside an
                // allocation the contract keeps mapped, uniformly protected and unfreed until
                // `unpin`, and `len` was validated; the call covers exactly `len` bytes.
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
                // SAFETY: `range` came from a successful `try_pin` reporting
                // `Backing::SectionView`, so the provider keeps this section handle open and the
                // checked `offset` and `len` valid until `unpin`; the call maps exactly that span
                // of the live section read-write.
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
    /// A test's one-shot pause after an admission and before its request is queued.
    #[cfg(feature = "test-memory")]
    admission_pause: Mutex<Option<Box<dyn FnOnce() + Send>>>,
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
            #[cfg(feature = "test-memory")]
            admission_pause: Mutex::new(None),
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

    /// Admits one recording that names an open window's placed buffer, for the queue it records
    /// with, and returns the handle that submits it.
    ///
    /// The window's device is checked before admission. Two references to the window are taken
    /// under the table lock: the job owns one and borrows the buffer from it, so the buffer cannot
    /// outlive the heap during request cleanup even when the request's own hold drops first; the
    /// other travels with the request and, on success, with the allocator the spine retires. The
    /// recording may therefore submit even after [`WindowTable::close`], and the allocator hold
    /// keeps the window from releasing until its private fence passes.
    pub fn record_window(
        &self,
        spine: &Spine,
        id: WindowId,
        queue: QueueKind,
        job: WindowRecordJob,
    ) -> Result<Recorded, GpuError> {
        if self.shared.device.as_raw() != spine.device().as_raw() {
            return Err(GpuError::WindowRecordingMismatch);
        }
        let window = {
            let state = self.shared.lock();
            state
                .windows
                .get(&id)
                .cloned()
                .ok_or(GpuError::UnknownWindow { id })?
        };
        #[cfg(feature = "test-memory")]
        self.run_admission_pause();
        let bound = BoundJob {
            job,
            window: Arc::clone(&window),
        };
        let job = Box::new(move |recorder: &CommandRecorder<'_>| bound.run(recorder));
        Ok(spine
            .recorder()
            .record_holding(queue, Box::new(window), job))
    }

    /// Where `[va, va + len)` lands in a window's GPU address space, or `None` if it is not
    /// wholly inside one window.
    ///
    /// A test and measurement helper: the shipping path reaches a window's buffer only through
    /// [`WindowTable::record_window`].
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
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
    /// The lease owns a COM reference and a share of the range's pin. Test and measurement code
    /// can also borrow the resource; only a managed recording job receives the GPU address. Any
    /// recording made through the lease must be submitted before closing the window.
    pub fn buffer(&self, id: WindowId) -> Option<BufferLease> {
        self.shared
            .lock()
            .windows
            .get(&id)
            .map(|window| window.lease())
    }

    /// Closes a window and removes it from lookup immediately. The range remains reserved
    /// and counts against [`MAX_WINDOWS`] until the last pin share releases it.
    ///
    /// This call holds one of those references and retires it on the completion thread only
    /// after every queue has passed the last value it had submitted at this call. A recording
    /// admitted through [`WindowTable::record_window`] holds another, so it may submit
    /// afterwards; a recording made with the raw test helpers must be submitted *before* `close`,
    /// because the snapshot does not cover it. The drop releases the buffer, the heap and G1's
    /// view. The acquired range is released once the window and all buffer leases have dropped.
    pub fn close(&self, id: WindowId, spine: &Spine) {
        let window = {
            let mut state = self.shared.lock();
            let Some(window) = state.windows.remove(&id) else {
                return;
            };
            let range = window.range();
            state.closing.insert(
                id,
                ClosingRange {
                    va: range.va,
                    len: range.len,
                },
            );
            window.pin.attach_closing(&self.shared, id);
            window
        };
        // The last reference must never drop under the table lock: retire this one, and let the
        // tombstone remove the entry only when no reference is left.
        spine.retire(
            Box::new(ClosingWindow {
                window: Some(window),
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

    /// Test hook: runs `pause` once, in the next [`WindowTable::record_window`] after it has taken
    /// its window reference and before it queues the request, so a test can remove the window's
    /// other references while the request is still undelivered.
    #[cfg(feature = "test-memory")]
    #[doc(hidden)]
    pub fn pause_next_admission_for_test(&self, pause: Box<dyn FnOnce() + Send>) {
        let mut slot = match self.admission_pause.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        *slot = Some(pause);
    }

    #[cfg(feature = "test-memory")]
    fn run_admission_pause(&self) {
        let pause = {
            let mut slot = match self.admission_pause.lock() {
                Ok(slot) => slot,
                Err(poisoned) => poisoned.into_inner(),
            };
            slot.take()
        };
        if let Some(pause) = pause {
            pause();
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
        let window = {
            let mut state = self.shared.lock();
            state.windows.remove(&id)
        };
        // The last reference must never drop under the table lock.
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
        let open: Vec<(WindowId, Arc<Window>)> = {
            let mut state = self.shared.lock();
            state.windows.drain().collect()
        };
        debug_assert!(
            open.is_empty(),
            "a WindowTable dropped with {} windows still open; close them through the spine",
            open.len()
        );
        if !open.is_empty() {
            tracing::error!(
                windows = open.len(),
                "a WindowTable dropped with open windows; their heaps are released without retirement"
            );
        }
        // The last reference must never drop under the table lock.
        drop(open);
    }
}

/// One closed window's reference in retirement. Dropping it may be the window's last reference,
/// which releases the buffer, the heap, G1's view, the pin and only then the tombstone.
struct ClosingWindow {
    window: Option<Arc<Window>>,
}

impl Drop for ClosingWindow {
    fn drop(&mut self) {
        drop(self.window.take());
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
    if !va.get().is_multiple_of(GRANULARITY) || !len.is_multiple_of(GRANULARITY) {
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
            assert!(MAX_WINDOW_BYTES.is_multiple_of(GRANULARITY));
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
