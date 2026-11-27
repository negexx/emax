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

/// An `ID3D12Heap` opened over title memory, plus G1's own view when a section backs it.
///
/// It exposes no tile-mapping operation and has no constructor other than [`WindowTable::open`],
/// so nothing can tile-map into a heap opened from an address.
pub(crate) struct InPlaceHeap {
    heap: Option<ID3D12Heap>,
    /// G1's own view of a section, kept as a plain address so the heap can cross threads.
    view: Option<usize>,
}

impl InPlaceHeap {
    fn new(heap: ID3D12Heap, view: Option<usize>) -> Self {
        Self {
            heap: Some(heap),
            view,
        }
    }

    fn heap(&self) -> Option<&ID3D12Heap> {
        self.heap.as_ref()
    }

    /// Releases the heap. [`Window`]'s teardown calls this, checks the device, then calls
    /// [`InPlaceHeap::release_view`], so the check sits between the two as the probes do.
    fn release_heap(&mut self) {
        drop(self.heap.take());
    }

    /// Unmaps G1's own view, after the heap over it is released.
    fn release_view(&mut self) {
        if let Some(view) = self.view.take() {
            // SAFETY: `view` was mapped by `WindowTable::open` and is unmapped only here, after
            // the heap over it is released.
            let _ = unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: view as *mut c_void,
                })
            };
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
    range: TitleRange,
    memory: Arc<dyn TitleMemory>,
}

impl Window {
    fn new(
        heap: InPlaceHeap,
        buffer: ID3D12Resource,
        device: ID3D12Device,
        range: TitleRange,
        memory: Arc<dyn TitleMemory>,
    ) -> Self {
        // SAFETY: `buffer` is live; the call only reads its GPU virtual address.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        Self {
            heap,
            buffer: ManuallyDrop::new(buffer),
            device,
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
        // The probes' `OpenHeap` teardown order, with the fence wait done by `Retirement`: the
        // buffer, then the heap, then the device check, then G1's view, then `unpinned`.
        // SAFETY: the buffer is dropped exactly once, here, and nothing reads it afterwards.
        unsafe { ManuallyDrop::drop(&mut self.buffer) };
        self.heap.release_heap();
        // SAFETY: the device is live; the call only reads its removal reason. A failed check is
        // logged, not acted on: teardown has no return path.
        match unsafe { self.device.GetDeviceRemovedReason() } {
            Ok(()) => {}
            Err(reason) => tracing::error!(
                va = self.range.va,
                len = self.range.len,
                %reason,
                "the device was removed while a window was being torn down"
            ),
        }
        self.heap.release_view();
        self.memory.unpinned(&self.range);
    }
}

/// A range an open has claimed while its heap is being opened, so overlaps and the window
/// count see it before the window exists.
struct Reserved {
    va: u64,
    len: u64,
}

/// A range a [`WindowTable::close`] has released whose heap is still in retirement. A reopen of
/// an overlapping range is [`GpuError::WindowOverlap`] until the old window's `unpinned` ran.
struct ClosingRange {
    va: u64,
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
}

impl Shared {
    /// Opens one window over `[va, va + len)` and returns its id.
    ///
    /// The range is reserved under the state lock, the lock is dropped while `describe`,
    /// `pinned` and the heap open run, and the finished window (or the cleared reservation) is
    /// written back under the lock. `translate`, `buffer` and `take` never wait for an open.
    fn open_blocking(&self, va: u64, len: u64) -> Result<WindowId, GpuError> {
        validate(va, len)?;
        self.reserve(va, len)?;
        let result = self.open_reserved(va, len);
        self.release_reservation(va);
        result
    }

    /// Claims `[va, va + len)` against overlaps and the window count. Dropping the lock after
    /// this is what keeps the table serving while the heap is opened.
    fn reserve(&self, va: u64, len: u64) -> Result<(), GpuError> {
        let mut state = self.lock();
        let overlapping = state
            .windows
            .values()
            .map(|window| (window.range.va, window.range.len))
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
            return Err(GpuError::WindowOverlap { va: open_va });
        }
        if state.windows.len() + state.reserved.len() >= MAX_WINDOWS {
            return Err(GpuError::TooManyWindows);
        }
        state.reserved.push(Reserved { va, len });
        Ok(())
    }

    /// Clears the claim `reserve` made, on success and on every failure path alike.
    fn release_reservation(&self, va: u64) {
        self.lock().reserved.retain(|reserved| reserved.va != va);
    }

    fn open_reserved(&self, va: u64, len: u64) -> Result<WindowId, GpuError> {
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

        let mut state = self.lock();
        let id = state.next_id();
        state.windows.insert(
            id,
            Window::new(
                heap,
                buffer,
                self.device.clone(),
                range,
                Arc::clone(&self.memory),
            ),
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
                    Ok(heap) => InPlaceHeap::new(heap, Some(view.Value as usize)),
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

/// The open in-place windows over one device, and the [`TitleMemory`] they pin.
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
            }),
            opener: Mutex::new(None),
        }
    }

    /// Opens one window over `[va, va + len)` and returns its id. The blocking form of
    /// [`WindowTable::open_async`], for tests and boot.
    pub fn open(&self, va: u64, len: u64) -> Result<WindowId, GpuError> {
        self.open_async(va, len).wait()
    }

    /// Starts opening one window over `[va, va + len)` on the `emax-gpu-open` worker and
    /// returns a ticket for its result. The worker is started lazily and joined on drop.
    pub fn open_async(&self, va: u64, len: u64) -> Ticket {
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
    pub fn translate(&self, va: u64, len: u64) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let end = va.checked_add(len)?;
        let state = self.shared.lock();
        state.windows.values().find_map(|window| {
            let window_end = window.range.va.checked_add(window.range.len)?;
            (va >= window.range.va && end <= window_end)
                .then(|| window.gpu_va.checked_add(va - window.range.va))
                .flatten()
        })
    }

    /// The buffer placed over the window's whole heap, if the window is still open.
    pub fn buffer(&self, id: WindowId) -> Option<ID3D12Resource> {
        self.shared
            .lock()
            .windows
            .get(&id)
            .map(|window| window.buffer().clone())
    }

    /// Closes a window: it is taken out of the table at once and dropped on the completion
    /// thread only after every queue has passed the last value it had submitted at this call.
    /// `unpinned` follows the drop, and only then may the range be opened again.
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
                va: window.range.va,
                len: window.range.len,
            });
            window
        };
        let range_va = window.range.va;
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

/// One closed window in retirement. Its `Drop` releases the window (and so calls `unpinned`)
/// first, and only then removes the range from the table's closing set, so a reopen cannot
/// overlap a heap whose `unpinned` has not run.
struct ClosingWindow {
    window: Option<Window>,
    shared: Arc<Shared>,
    va: u64,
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
    va: u64,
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
