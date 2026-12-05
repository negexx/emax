//! The process-wide title-memory registry behind the bound kernelx memory forwards.
//!
//! One state lock admits a [`TitleMemory::try_pin`] and publishes a mutation in progress, so a
//! pin and a mutation can never both commit for the same pages: a mutation that starts first
//! makes the pin return `None`, and a pin that starts first makes the mutation fail with
//! `ERROR_BUSY`. A separate serialization lock orders the wrapper mutations, whose native calls
//! run with the state lock released. `unpin` only touches registry state.
//!
//! Only a whole private allocation created by `VirtualAlloc(MEM_RESERVE | MEM_COMMIT,
//! PAGE_READWRITE)` is eligible: registration happens after native success and a `VirtualQuery`
//! confirms the allocation base, the committed extent and `MEM_PRIVATE`. Any other shape, or a
//! partial or overflowing range, stays untracked and keeps ordinary Win32 behavior. A
//! `VirtualAlloc2` placeholder reservation is tracked so later physical-page maps can find it,
//! but it is never eligible for a `WholeAllocation` pin.

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use emax_core::TitleVa;
use emax_gpu::memory::{Backing, RawHandle, TitleMemory, TitleRange};

use windows::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_BUSY, ERROR_INVALID_PARAMETER,
    ERROR_NOT_SUPPORTED, GetLastError, HANDLE, SetLastError,
};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_PRESERVE_PLACEHOLDER, MEM_PRIVATE, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER,
    MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile3, PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_NOACCESS, PAGE_READWRITE, UnmapViewOfFile2,
    VIRTUAL_ALLOCATION_TYPE, VirtualAlloc2, VirtualQuery,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::Owned;

/// The page granularity `VirtualAlloc`, `VirtualFree` and `VirtualProtect` round to.
const PAGE: usize = 0x1000;

/// `VirtualAlloc2` placeholder reservations are laid out on the 64 KiB allocation granularity.
const PLACEHOLDER: usize = 0x1_0000;

/// The documented `VirtualFree` modifier that merges two adjacent placeholders. The `windows`
/// crate binds `MEM_PRESERVE_PLACEHOLDER` but not this one; the value is from the `VirtualFree`
/// reference's `dwFreeType` table.
const MEM_COALESCE_PLACEHOLDERS: u32 = 0x1;

/// A section handle borrowed for the duration of one registry call. `windows` 0.62 has no
/// `BorrowedHandle` type: borrowed handles are plain references, and the registry duplicates the
/// handle before it records a view.
pub(super) type BorrowedHandle<'a> = &'a HANDLE;

/// The registry's own handle to a section backing a mapped view. The duplicate keeps the section
/// open for every pin of the view even after the physical-page table drops its original owner.
struct SectionHandle(Owned<HANDLE>);

// SAFETY: a section handle is a process-wide kernel object identifier, not an address, and
// `CloseHandle` is valid on any thread; the registry state mutex is its only owner.
unsafe impl Send for SectionHandle {}

impl SectionHandle {
    fn raw(&self) -> HANDLE {
        *self.0
    }
}

/// One mapped section view registered at a placeholder range.
struct View {
    /// The registry's duplicate of the section handle, open until the view is unmapped.
    section: SectionHandle,
    /// The offset into the section the view starts at.
    offset: u64,
}

/// What one `map_section` call left for the publish step.
#[derive(Default)]
struct MapOutcome {
    console: ConsoleBits,
    mapped: bool,
    /// The placeholder pieces the native split left when the map itself failed; `None` when a
    /// successful recovery coalesced them back or nothing was split.
    recovered: Option<Vec<(usize, usize)>>,
}

/// What one `unmap_section` call left for the publish step.
#[derive(Default)]
struct UnmapOutcome {
    console: ConsoleBits,
    /// The native reservation the unmapped view belongs to.
    reservation: usize,
    /// The placeholder pieces the native unmap and coalescing left, in ascending order.
    pieces: Vec<(usize, usize)>,
    unmapped: bool,
}

/// The console-only bits of one `XMemVirtualAlloc` request, kept for phase 2.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ConsoleBits {
    /// The raw 64-bit `XMemVirtualAlloc` attribute word, recorded opaquely. The public
    /// `XMemMapPhysicalPages` page names the `XMEM_*` attributes but no public page gives their
    /// numeric values, so no bit of this word is interpreted or acted on. Zero for requests that
    /// came through another entry point.
    pub(super) attributes: u64,
    /// The console page mode, or `None` for an ordinary host allocation.
    pub(super) page_size: Option<usize>,
    /// The `PAGE_GRAPHICS_*` protection bits the title passed.
    pub(super) graphics_protect: u32,
    /// The translated host base protection without the guard/nocache modifiers, so a later
    /// physical-page map can use the protection the title asked for. `PAGE_NOACCESS` when only
    /// graphics bits remain; zero for requests that did not come through `XMemVirtualAlloc`.
    pub(super) base_protect: u32,
}

/// The one registry a child host process uses for its one title.
static REGISTRY: OnceLock<Arc<TitleMemoryRegistry>> = OnceLock::new();

/// The process-wide provider every bound kernelx memory entry point consults.
pub(super) fn process_registry() -> Arc<dyn TitleMemory> {
    registry().clone()
}

/// The registry the ABI wrappers in the parent module call.
pub(super) fn registry() -> &'static Arc<TitleMemoryRegistry> {
    REGISTRY.get_or_init(|| Arc::new(TitleMemoryRegistry::default()))
}

/// The registry behind [`TitleMemory`] and the kernelx memory mutations.
#[derive(Default)]
pub(super) struct TitleMemoryRegistry {
    /// Orders wrapper mutations, so at most one native memory call is ever unaccounted for.
    mutations: Mutex<()>,
    /// Admits pins and publishes the mutation marker under one critical section.
    state: Mutex<State>,
    /// A test-only barrier between the marker publication and the native call.
    #[cfg(test)]
    before_native: Mutex<Option<BeforeNative>>,
}

#[cfg(test)]
type BeforeNative = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    entries: Vec<Entry>,
    /// The page range the one in-flight mutation may change, published before its native call.
    mutation: Option<PageRange>,
}

struct Entry {
    base: usize,
    /// One past the last page of the whole allocation, page-aligned.
    end: usize,
    pins: usize,
    eligible: bool,
    /// Whether this entry is a physical-page placeholder reservation.
    placeholder: bool,
    /// The base of the native reservation this entry belongs to.
    ///
    /// Windows coalesces adjacent placeholders that came from separate `VirtualAlloc2` calls, and
    /// back-to-back null-address reservations are often adjacent. An unmap must therefore only
    /// merge pieces of its own reservation: a merge across two reservations would leave one entry
    /// covering both, losing the neighbour's recorded protection, making a `MEM_RELEASE` of either
    /// range release the other, and accepting a map that spans the boundary. For a non-placeholder
    /// entry this is simply its own base and carries no meaning.
    reservation: usize,
    /// The mapped section view this entry is, when it is one.
    view: Option<View>,
    /// The console-only bits of the request that created the entry, kept for phase 2.
    console: ConsoleBits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PageRange {
    start: usize,
    end: usize,
}

impl PageRange {
    /// The pages a Win32 memory call naming `[address, address + size)` can change. The native
    /// calls round the start down and the end up to page boundaries; a zero-size call still
    /// names the page containing `address`.
    fn of(address: *mut c_void, size: usize) -> Option<Self> {
        if address.is_null() {
            return None;
        }
        let address = address as usize;
        let start = address & !(PAGE - 1);
        let end = if size == 0 {
            // A zero-size release names the allocation containing `address`, and the other calls
            // still act on that page; an empty range would let a pinned page through.
            start.checked_add(PAGE)?
        } else {
            address
                .checked_add(size)?
                .checked_add(PAGE - 1)
                .map(|last| last & !(PAGE - 1))?
        };
        Some(Self { start, end })
    }

    fn overlaps(self, entry: &Entry) -> bool {
        entry.base < self.end && self.start < entry.end
    }

    fn overlaps_range(self, start: usize, end: usize) -> bool {
        start < self.end && self.start < end
    }
}

impl TitleMemoryRegistry {
    fn lock_state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_mutations(&self) -> MutexGuard<'_, ()> {
        self.mutations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Runs one wrapper mutation: serialized, refused while any pin it could touch is held, and
    /// with its shape change published under the state lock after the native call.
    ///
    /// `native` runs with the state lock released and the mutation marker published. `prepare`
    /// runs after `native` and before the state lock, so a registration query never runs under
    /// the lock. The native result and last error are restored for the caller after the publish.
    fn guarded<T, M>(
        &self,
        touched: Option<PageRange>,
        native: impl FnOnce() -> T,
        prepare: impl FnOnce(&T) -> M,
        publish: impl FnOnce(&mut State, M),
    ) -> Option<T> {
        let _serialized = self.lock_mutations();
        let refused = {
            let mut state = self.lock_state();
            match touched {
                Some(touched)
                    if state
                        .entries
                        .iter()
                        .any(|entry| entry.pins > 0 && touched.overlaps(entry)) =>
                {
                    true
                }
                Some(touched) => {
                    state.mutation = Some(touched);
                    false
                }
                None => false,
            }
        };
        if refused {
            refuse();
            return None;
        }

        #[cfg(test)]
        self.run_before_native();

        let result = native();
        // SAFETY: `GetLastError` reads only this thread's last-error value and has no other
        // precondition.
        let last = unsafe { GetLastError() };
        let prepared = prepare(&result);
        {
            let mut state = self.lock_state();
            publish(&mut state, prepared);
            state.mutation = None;
        }
        // SAFETY: `SetLastError` writes only this thread's last-error value; this restores what
        // the native call left for the caller after the metadata work.
        unsafe { SetLastError(last) };
        Some(result)
    }

    /// Forwards to `VirtualAlloc` and registers a successful whole private read-write allocation
    /// so [`TitleMemory::try_pin`] can hold it.
    ///
    /// # Safety
    /// As `VirtualAlloc`: `address` is null or an address in this process, `size` a region size,
    /// and the allocation type and protection are the documented flags.
    pub(super) unsafe fn virtual_alloc(
        &self,
        address: *mut c_void,
        size: usize,
        allocation_type: u32,
        protect: u32,
    ) -> *mut c_void {
        // SAFETY: the caller upholds the same `VirtualAlloc` contract.
        unsafe {
            self.virtual_alloc_with_console(
                address,
                size,
                allocation_type,
                protect,
                ConsoleBits::default(),
            )
        }
    }

    /// [`TitleMemoryRegistry::virtual_alloc`] with the console-only bits of the request recorded
    /// on the resulting entry, for the phase-2 GPU ownership work.
    ///
    /// # Safety
    /// As `VirtualAlloc`: `address` is null or an address in this process, `size` a region size,
    /// and the allocation type and protection are the documented flags.
    pub(super) unsafe fn virtual_alloc_with_console(
        &self,
        address: *mut c_void,
        size: usize,
        allocation_type: u32,
        protect: u32,
        console: ConsoleBits,
    ) -> *mut c_void {
        let touched = if address.is_null() {
            None
        } else {
            PageRange::of(address, size)
        };
        let outcome = self.guarded(
            touched,
            || {
                // SAFETY: the caller upholds `VirtualAlloc`'s contract; every argument is passed
                // through unchanged.
                unsafe {
                    native::VirtualAlloc(address.cast_const(), size, allocation_type, protect)
                }
            },
            |allocated| {
                if allocated.is_null() {
                    return (false, None);
                }
                if !eligible_shape(allocation_type, protect) {
                    return (true, None);
                }
                // SAFETY: `allocated` is the live allocation this call just created; the query
                // only reports its virtual-memory layout.
                (true, eligible_extent(*allocated))
            },
            |state, (succeeded, extent)| {
                if !succeeded {
                    return;
                }
                if let Some(touched) = touched {
                    retire_overlapping(state, touched);
                }
                if let Some((base, end)) = extent {
                    register_entry(state, base, end, console);
                }
            },
        );
        outcome.unwrap_or(std::ptr::null_mut())
    }

    /// Forwards to `VirtualFree`, refusing a free that could invalidate a live pin.
    ///
    /// # Safety
    /// As `VirtualFree`: `address` is a valid allocation address or null, `size` follows the
    /// `free_type` rules, and `free_type` is `MEM_DECOMMIT` or `MEM_RELEASE`.
    pub(super) unsafe fn virtual_free(
        &self,
        address: *mut c_void,
        size: usize,
        free_type: u32,
    ) -> i32 {
        let touched = if address.is_null() {
            None
        } else {
            PageRange::of(address, size)
        };
        let outcome = self.guarded(
            touched,
            || {
                // SAFETY: the caller upholds `VirtualFree`'s contract; every argument is passed
                // through unchanged.
                unsafe { native::VirtualFree(address, size, free_type) }
            },
            |result| *result != 0,
            |state, succeeded| {
                if let Some(touched) = touched {
                    publish_free(state, touched, free_type, succeeded);
                }
            },
        );
        outcome.unwrap_or(0)
    }

    /// Forwards to `VirtualProtect`, refusing a protection change that could invalidate a live
    /// pin. A refusal leaves `old_protect` untouched.
    ///
    /// # Safety
    /// As `VirtualProtect`: `address` is an address in this process, `size` a region size,
    /// `new_protect` documented flags and `old_protect` a valid writable pointer.
    pub(super) unsafe fn virtual_protect(
        &self,
        address: *mut c_void,
        size: usize,
        new_protect: u32,
        old_protect: *mut u32,
    ) -> i32 {
        let touched = if address.is_null() {
            None
        } else {
            PageRange::of(address, size)
        };
        let outcome = self.guarded(
            touched,
            || {
                // SAFETY: the caller upholds `VirtualProtect`'s contract; every argument is
                // passed through unchanged.
                unsafe { native::VirtualProtect(address, size, new_protect, old_protect) }
            },
            |result| {
                // A successful request for exactly read-write keeps the uniform eligibility the
                // registry recorded; any other successful protection change retires it. The
                // decision must not read the caller's out-pointer after the native call: the
                // pointer is native's to write, and its memory may not be readable afterwards.
                *result != 0 && new_protect != PAGE_READWRITE.0
            },
            |state, changed| {
                if let Some(touched) = touched {
                    publish_protect(state, touched, changed);
                }
            },
        );
        outcome.unwrap_or(0)
    }

    /// The console-only bits recorded for the entry starting at `base`.
    #[cfg(test)]
    pub(super) fn console_bits(&self, base: usize) -> Option<ConsoleBits> {
        let state = self.lock_state();
        state
            .entries
            .iter()
            .find(|entry| entry.base == base)
            .map(|entry| entry.console)
    }

    /// The number of entries the registry currently tracks, for tests that assert a refused
    /// operation registers nothing.
    #[cfg(test)]
    pub(super) fn entry_count(&self) -> usize {
        self.lock_state().entries.len()
    }

    /// The end and console bits of the placeholder reservation starting at `base`.
    #[cfg(test)]
    pub(super) fn placeholder(&self, base: usize) -> Option<(usize, ConsoleBits)> {
        let state = self.lock_state();
        state
            .entries
            .iter()
            .find(|entry| entry.placeholder && entry.base == base)
            .map(|entry| (entry.end, entry.console))
    }

    /// Forwards to `VirtualAlloc2` and records a successful placeholder reservation.
    ///
    /// The plan's Task 2 interface names this exact alias; production reservations go through
    /// [`TitleMemoryRegistry::reserve_placeholder_with_console`], which carries the console bits.
    ///
    /// # Safety
    /// As `VirtualAlloc2`: `address` is null or a 64 KiB-aligned free address in this process and
    /// `size` a region size.
    #[cfg(test)]
    pub(super) unsafe fn reserve_placeholder(
        &self,
        address: *mut c_void,
        size: usize,
    ) -> *mut c_void {
        // SAFETY: the caller upholds the same `VirtualAlloc2` contract.
        unsafe {
            self.reserve_placeholder_with_console(
                address,
                size,
                ConsoleBits {
                    page_size: Some(PLACEHOLDER),
                    base_protect: PAGE_READWRITE.0,
                    ..ConsoleBits::default()
                },
            )
        }
    }

    /// A placeholder reservation with the console-only bits of the request recorded on the entry.
    /// `reserve_placeholder` is the test-only alias without them. A native reservation that is not
    /// 64 KiB-aligned or whose extent overflows is released before returning null, so a caller
    /// never receives an address the registry does not know.
    ///
    /// # Safety
    /// As `VirtualAlloc2`: `address` is null or a 64 KiB-aligned free address in this process and
    /// `size` a region size.
    pub(super) unsafe fn reserve_placeholder_with_console(
        &self,
        address: *mut c_void,
        size: usize,
        console: ConsoleBits,
    ) -> *mut c_void {
        let Some(size) = round_up(size, PLACEHOLDER).filter(|&size| size != 0) else {
            // SAFETY: `SetLastError` writes this thread's last-error value only.
            unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
            return std::ptr::null_mut();
        };
        let touched = if address.is_null() {
            None
        } else {
            PageRange::of(address, size)
        };
        let mut untracked = false;
        let outcome = self.guarded(
            touched,
            || {
                // SAFETY: the caller upholds `VirtualAlloc2`'s contract; a null process handle
                // means this process, and the documented reserve pair creates a placeholder.
                unsafe {
                    VirtualAlloc2(
                        None,
                        if address.is_null() {
                            None
                        } else {
                            Some(address.cast_const())
                        },
                        size,
                        VIRTUAL_ALLOCATION_TYPE(MEM_RESERVE.0 | MEM_RESERVE_PLACEHOLDER.0),
                        PAGE_NOACCESS.0,
                        None,
                    )
                }
            },
            |allocated| {
                if allocated.is_null() {
                    return None;
                }
                let base = *allocated as usize;
                let Some(end) = base
                    .checked_add(size)
                    .filter(|_| base & (PLACEHOLDER - 1) == 0)
                else {
                    // A direct caller must never receive a reservation the registry does not
                    // know; release it before returning null.
                    untracked = true;
                    // SAFETY: `allocated` is the reservation this call just created; it is not
                    // registered and no pin can name it, so this release cannot be refused.
                    unsafe {
                        native::VirtualFree(*allocated, 0, MEM_RELEASE.0);
                    }
                    return None;
                };
                Some((base, end))
            },
            |state, extent| {
                if let Some((base, end)) = extent {
                    if let Some(touched) = touched {
                        retire_overlapping(state, touched);
                    }
                    register_placeholder(state, base, end, console);
                }
            },
        );
        if untracked {
            // SAFETY: `SetLastError` writes this thread's last-error value only.
            unsafe { SetLastError(ERROR_NOT_SUPPORTED) };
            return std::ptr::null_mut();
        }
        outcome.unwrap_or(std::ptr::null_mut())
    }

    /// The mapped section view containing `at`, as its base and length.
    pub(super) fn view_covering(&self, at: usize) -> Option<(usize, usize)> {
        let state = self.lock_state();
        state
            .entries
            .iter()
            .find(|entry| entry.view.is_some() && entry.base <= at && at < entry.end)
            .map(|entry| (entry.base, entry.end - entry.base))
    }

    /// Whether one placeholder entry covers `[start, end)`, as its recorded base protection.
    ///
    /// Scatter validates every run's coverage with this before mapping any run. A run that no
    /// single placeholder covers, and that does not depend on an earlier zero entry of the same
    /// call, refuses the whole call with nothing mapped; the runs that do depend on an earlier
    /// zero entry are checked by [`TitleMemoryRegistry::map_section`] when they map.
    pub(super) fn placeholder_coverage(&self, start: usize, end: usize) -> Option<u32> {
        let state = self.lock_state();
        state
            .entries
            .iter()
            .find(|entry| entry.placeholder && entry.base <= start && end <= entry.end)
            .map(|entry| entry.console.base_protect)
    }

    /// Maps a view of `section` at the placeholder covering `[at, at + len)`, replacing the
    /// placeholder.
    ///
    /// The placeholder is split so the view's range is a placeholder of exactly `len` bytes,
    /// then `MapViewOfFile3(MEM_REPLACE_PLACEHOLDER)` maps the section there. A failed map
    /// coalesces the split pieces back and leaves the registry describing the native state. Any
    /// live pin overlapping the range refuses the call with `ERROR_BUSY` before a placeholder is
    /// touched, and a range the reservation does not cover is refused with
    /// `ERROR_INVALID_PARAMETER` before any split. A placeholder whose recorded base protection
    /// grants execute access is refused with `ERROR_NOT_SUPPORTED` before any split: the section
    /// is created `PAGE_READWRITE`, so an executable view would fail natively, and executable
    /// physical-page views are deferred with the executable section shape.
    ///
    /// # Safety
    /// As `MapViewOfFile3`: `at` is a 64 KiB-aligned address of a placeholder reservation in this
    /// process, `section` a live section handle, and `offset`/`len` a valid range within it.
    pub(super) unsafe fn map_section(
        &self,
        at: *mut c_void,
        section: BorrowedHandle<'_>,
        offset: u64,
        len: usize,
    ) -> Result<(), u32> {
        let at = at as usize;
        if at == 0 || at & (PLACEHOLDER - 1) != 0 || len == 0 || len & (PLACEHOLDER - 1) != 0 {
            return Err(ERROR_INVALID_PARAMETER.0);
        }
        let Some(end) = at.checked_add(len) else {
            return Err(ERROR_INVALID_PARAMETER.0);
        };
        let Some(handle) = duplicate_section(*section) else {
            return Err(last_error());
        };
        let view = View {
            section: handle,
            offset,
        };
        let section = *section;
        let outcome = RefCell::new(MapOutcome::default());
        let outcome_ref = &outcome;

        let result = self.guarded(
            Some(PageRange { start: at, end }),
            || {
                let coverage = {
                    let state = self.lock_state();
                    state
                        .entries
                        .iter()
                        .find(|entry| entry.placeholder && entry.base <= at && end <= entry.end)
                        .map(|entry| (entry.base, entry.end, entry.console))
                };
                let Some((base, placeholder_end, console)) = coverage else {
                    return Err(ERROR_INVALID_PARAMETER.0);
                };
                if executable_base(console.base_protect) {
                    return Err(ERROR_NOT_SUPPORTED.0);
                }
                outcome_ref.borrow_mut().console = console;

                // Split the prefix, then the suffix, so the target itself is a placeholder of
                // exactly `len` bytes; `MapViewOfFile3` requires a size match.
                let mut split_prefix = false;
                let mut split_suffix = false;
                if at > base {
                    split_placeholder(base, at - base)?;
                    split_prefix = true;
                }
                if end < placeholder_end {
                    if let Err(error) = split_placeholder(at, len) {
                        outcome_ref.borrow_mut().recovered = recover_placeholder(
                            base,
                            at,
                            len,
                            placeholder_end,
                            split_prefix,
                            split_suffix,
                        );
                        return Err(error);
                    }
                    split_suffix = true;
                }

                let protection = if console.base_protect == 0 {
                    PAGE_READWRITE.0
                } else {
                    console.base_protect
                };
                let mapped = map_view(section, at, offset, len, protection);
                if mapped.is_null() {
                    let error = last_error();
                    outcome_ref.borrow_mut().recovered = recover_placeholder(
                        base,
                        at,
                        len,
                        placeholder_end,
                        split_prefix,
                        split_suffix,
                    );
                    return Err(error);
                }
                outcome_ref.borrow_mut().mapped = true;
                Ok(())
            },
            |_| (),
            |state, _| {
                let outcome = outcome_ref.borrow();
                if outcome.mapped {
                    publish_view(state, at, end, view, outcome.console);
                } else if let Some(pieces) = &outcome.recovered {
                    publish_placeholder_pieces(state, at, pieces);
                }
            },
        );
        match result {
            Some(Ok(())) => Ok(()),
            Some(Err(error)) => Err(error),
            None => Err(ERROR_BUSY.0),
        }
    }

    /// Unmaps the section view covering `[at, at + len)` and restores its placeholder.
    ///
    /// The view is unmapped back to a placeholder with `UnmapViewOfFile2(MEM_PRESERVE_
    /// PLACEHOLDER)`, then merged with an adjacent placeholder on either side of its own
    /// reservation. A live pin over the view refuses the call with `ERROR_BUSY`; a range that is
    /// not exactly one registered view is refused with `ERROR_INVALID_PARAMETER`; on a native
    /// failure the view stays registered. The split-failure and coalesce-failure branches are not
    /// covered by a test yet; a native-call failure seam is a follow-up.
    ///
    /// # Safety
    /// As `UnmapViewOfFile2`: `at` is the base of a view this registry mapped and `len` its
    /// length.
    pub(super) unsafe fn unmap_section(&self, at: *mut c_void, len: usize) -> Result<(), u32> {
        let at = at as usize;
        if at == 0 || at & (PLACEHOLDER - 1) != 0 || len == 0 || len & (PLACEHOLDER - 1) != 0 {
            return Err(ERROR_INVALID_PARAMETER.0);
        }
        let Some(end) = at.checked_add(len) else {
            return Err(ERROR_INVALID_PARAMETER.0);
        };
        let outcome = RefCell::new(UnmapOutcome::default());
        let outcome_ref = &outcome;

        let result = self.guarded(
            Some(PageRange { start: at, end }),
            || {
                let (left, right, console, reservation) = {
                    let state = self.lock_state();
                    let Some(entry) = state
                        .entries
                        .iter()
                        .find(|entry| entry.view.is_some() && entry.base == at && entry.end == end)
                    else {
                        return Err(ERROR_INVALID_PARAMETER.0);
                    };
                    let console = entry.console;
                    let reservation = entry.reservation;
                    let left = state
                        .entries
                        .iter()
                        .find(|entry| {
                            entry.placeholder && entry.end == at && entry.reservation == reservation
                        })
                        .map(|entry| (entry.base, entry.end));
                    let right = state
                        .entries
                        .iter()
                        .find(|entry| {
                            entry.placeholder
                                && entry.base == end
                                && entry.reservation == reservation
                        })
                        .map(|entry| (entry.base, entry.end));
                    (left, right, console, reservation)
                };

                unmap_view(at)?;

                // The view is a placeholder again. Merge it with its registered neighbours; a
                // failed merge leaves the pieces as separate placeholders, and the registry is
                // published with whatever the native state actually is.
                let mut merged_start = at;
                let mut merged_end = end;
                let mut pieces = Vec::new();
                if let Some((left_base, left_end)) = left {
                    if coalesce_placeholders(left_base, merged_end - left_base) {
                        merged_start = left_base;
                    } else {
                        pieces.push((left_base, left_end));
                    }
                }
                let mut merged = right.is_none();
                if let Some((right_base, right_end)) = right {
                    if coalesce_placeholders(merged_start, right_end - merged_start) {
                        merged_end = right_end;
                        merged = true;
                    } else {
                        pieces.push((merged_start, merged_end));
                        pieces.push((right_base, right_end));
                    }
                }
                if merged {
                    pieces.push((merged_start, merged_end));
                }

                let mut state = outcome_ref.borrow_mut();
                state.console = console;
                state.reservation = reservation;
                state.pieces = pieces;
                state.unmapped = true;
                Ok(())
            },
            |_| (),
            |state, _| {
                let outcome = outcome_ref.borrow();
                if outcome.unmapped {
                    publish_unmap(
                        state,
                        at,
                        end,
                        outcome.console,
                        outcome.reservation,
                        &outcome.pieces,
                    );
                }
            },
        );
        match result {
            Some(Ok(())) => Ok(()),
            Some(Err(error)) => Err(error),
            None => Err(ERROR_BUSY.0),
        }
    }

    #[cfg(test)]
    pub(super) fn set_before_native(&self, hook: Option<BeforeNative>) {
        *self
            .before_native
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    #[cfg(test)]
    fn run_before_native(&self) {
        let hook = self
            .before_native
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }
}

// SAFETY: `try_pin` validates the requested range and records every pin under the one state
// lock; `guarded` checks for pins and publishes its mutation marker under that same lock before
// its native call. A pin therefore either commits before a mutation sees it (and the mutation
// refuses with `ERROR_BUSY`) or sees the marker and returns `None`. `unpin` only removes a
// recorded pin. A reported `WholeAllocation` is one whole, committed, uniformly read-write
// private allocation `[base, end)`, confirmed by `VirtualQuery` at registration. A reported
// `SectionView` is one registered view whose duplicate section handle the registry holds open
// until the view is unmapped, and an unmap of a pinned view is refused.
unsafe impl TitleMemory for TitleMemoryRegistry {
    fn try_pin(&self, va: TitleVa, len: u64) -> Option<TitleRange> {
        let base = usize::try_from(va.get()).ok()?;
        let len = usize::try_from(len).ok()?;
        if len == 0 {
            return None;
        }
        let end = base.checked_add(len)?;
        let mut state = self.lock_state();
        if let Some(mutation) = state.mutation
            && mutation.overlaps_range(base, end)
        {
            return None;
        }
        let entry = state.entries.iter_mut().find(|entry| {
            entry.base <= base
                && end <= entry.end
                && (entry.view.is_some()
                    || (entry.eligible && entry.base == base && entry.end == end))
        })?;
        let backing = match &entry.view {
            Some(view) => Backing::SectionView {
                section: RawHandle(view.section.raw().0 as isize),
                offset: view
                    .offset
                    .checked_add(u64::try_from(base - entry.base).ok()?)?,
            },
            None => Backing::WholeAllocation,
        };
        entry.pins = entry.pins.checked_add(1)?;
        Some(TitleRange {
            va: TitleVa::new(base as u64),
            len: len as u64,
            backing,
        })
    }

    unsafe fn unpin(&self, range: &TitleRange) {
        let Ok(base) = usize::try_from(range.va.get()) else {
            return;
        };
        let Ok(len) = usize::try_from(range.len) else {
            return;
        };
        let Some(end) = base.checked_add(len) else {
            return;
        };
        let mut state = self.lock_state();
        if let Some(entry) = state.entries.iter_mut().find(|entry| {
            entry.base <= base
                && end <= entry.end
                && (entry.view.is_some()
                    || (entry.eligible && entry.base == base && entry.end == end))
        }) {
            entry.pins = entry.pins.saturating_sub(1);
        }
    }
}

fn refuse() {
    // SAFETY: `SetLastError` writes only this thread's last-error value; `ERROR_BUSY` is the
    // refusal the bound forwards document.
    unsafe { SetLastError(ERROR_BUSY) };
}

/// This thread's last-error code as a plain Win32 error value.
fn last_error() -> u32 {
    // SAFETY: `GetLastError` reads only this thread's last-error value.
    unsafe { GetLastError().0 }
}

/// Duplicates `section` into a handle the registry owns for a view's lifetime.
fn duplicate_section(section: HANDLE) -> Option<SectionHandle> {
    let mut duplicate = HANDLE::default();
    // SAFETY: `GetCurrentProcess` returns this process's pseudo handle and has no preconditions.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: both source and target process handles are this process's pseudo handle, `section`
    // is a live section handle and `duplicate` is a valid out word; `DUPLICATE_SAME_ACCESS`
    // copies the section's access.
    unsafe {
        DuplicateHandle(
            process,
            section,
            process,
            &mut duplicate,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
        .ok()?;
    }
    // SAFETY: the native call returned a new handle this process owns; the token is its only
    // owner and closes it with `CloseHandle` on drop.
    Some(SectionHandle(unsafe { Owned::new(duplicate) }))
}

/// Splits the placeholder starting at `base` after `len` bytes, leaving two adjacent placeholders.
fn split_placeholder(base: usize, len: usize) -> Result<(), u32> {
    // SAFETY: `base`/`len` name a subrange of a live placeholder; the documented release pair
    // keeps the address space reserved as placeholders.
    let split = unsafe {
        native::VirtualFree(
            base as *mut c_void,
            len,
            MEM_RELEASE.0 | MEM_PRESERVE_PLACEHOLDER.0,
        )
    };
    if split != 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

/// Merges the adjacent placeholders covering `[base, base + len)` into one placeholder.
fn coalesce_placeholders(base: usize, len: usize) -> bool {
    // SAFETY: the caller proves `base`/`len` exactly cover adjacent placeholders; the documented
    // release pair merges them and keeps the range reserved.
    let coalesced = unsafe {
        native::VirtualFree(
            base as *mut c_void,
            len,
            MEM_RELEASE.0 | MEM_COALESCE_PLACEHOLDERS,
        )
    };
    coalesced != 0
}

/// Maps `section` into the placeholder at `at` and returns the view address, or null.
fn map_view(section: HANDLE, at: usize, offset: u64, len: usize, protection: u32) -> *mut c_void {
    // SAFETY: `section` is the live duplicate of the section being mapped, `at`/`len` exactly
    // match the placeholder the caller split off, and `MEM_REPLACE_PLACEHOLDER` is the
    // documented replacement flag.
    unsafe {
        MapViewOfFile3(
            section,
            None,
            Some(at as *const c_void),
            offset,
            len,
            VIRTUAL_ALLOCATION_TYPE(MEM_REPLACE_PLACEHOLDER.0),
            protection,
            None,
        )
        .Value
    }
}

/// Unmaps the view at `at`, preserving the address as a placeholder.
fn unmap_view(at: usize) -> Result<(), u32> {
    // SAFETY: `at` is the base of a view this registry mapped in this process, and
    // `MEM_PRESERVE_PLACEHOLDER` restores the address as a placeholder.
    unsafe {
        UnmapViewOfFile2(
            GetCurrentProcess(),
            MEMORY_MAPPED_VIEW_ADDRESS {
                Value: at as *mut c_void,
            },
            MEM_PRESERVE_PLACEHOLDER,
        )
    }
    .map_err(|_| last_error())
}

/// Re-coalesces the pieces a split left after a failed map, returning the placeholder ranges that
/// remain when a merge failed; `None` means the native range is the original placeholder again.
/// The split-failure and coalesce-failure branches are not covered by a test yet; a native-call
/// failure seam is a follow-up.
fn recover_placeholder(
    base: usize,
    at: usize,
    len: usize,
    end: usize,
    split_prefix: bool,
    split_suffix: bool,
) -> Option<Vec<(usize, usize)>> {
    if !split_prefix && !split_suffix {
        return None;
    }
    // The pieces the split actually left: a prefix, the target, and either the suffix after a
    // successful suffix split or the whole remainder when the suffix split never happened.
    let mut pieces = Vec::new();
    if split_prefix {
        pieces.push((base, at));
    }
    if split_suffix {
        pieces.push((at, at + len));
        pieces.push((at + len, end));
    } else {
        pieces.push((at, end));
    }

    if split_prefix && pieces.len() >= 2 {
        let start = pieces[0].0;
        let next_end = pieces[1].1;
        if coalesce_placeholders(start, next_end - start) {
            pieces.remove(1);
            pieces[0].1 = next_end;
        }
    }
    if split_suffix && pieces.len() >= 2 {
        let last = pieces.len() - 1;
        let start = pieces[last - 1].0;
        let end = pieces[last].1;
        if coalesce_placeholders(start, end - start) {
            pieces.truncate(last);
            pieces[last - 1].1 = end;
        }
    }
    if pieces.len() == 1 && pieces[0] == (base, end) {
        None
    } else {
        Some(pieces)
    }
}

/// Replaces the placeholder entry covering `at` with the view entry and the placeholder pieces
/// left around it. The pieces and the view keep the reservation of the placeholder they replace.
fn publish_view(state: &mut State, at: usize, end: usize, view: View, console: ConsoleBits) {
    let mut reservation = at;
    if let Some(index) = state
        .entries
        .iter()
        .position(|entry| entry.placeholder && entry.base <= at && at < entry.end)
    {
        let base = state.entries[index].base;
        let placeholder_end = state.entries[index].end;
        reservation = state.entries[index].reservation;
        state.entries.remove(index);
        if base < at {
            state
                .entries
                .push(placeholder_entry(base, at, reservation, console));
        }
        if end < placeholder_end {
            state.entries.push(placeholder_entry(
                end,
                placeholder_end,
                reservation,
                console,
            ));
        }
    }
    state.entries.push(Entry {
        base: at,
        end,
        pins: 0,
        eligible: false,
        placeholder: false,
        reservation,
        view: Some(view),
        console,
    });
}

/// Replaces the placeholder entry covering `at` with the pieces a failed map's recovery left.
fn publish_placeholder_pieces(state: &mut State, at: usize, pieces: &[(usize, usize)]) {
    if let Some(index) = state
        .entries
        .iter()
        .position(|entry| entry.placeholder && entry.base <= at && at < entry.end)
    {
        let console = state.entries[index].console;
        let reservation = state.entries[index].reservation;
        state.entries.remove(index);
        for &(base, end) in pieces {
            state
                .entries
                .push(placeholder_entry(base, end, reservation, console));
        }
    }
}

/// Removes the unmapped view and the placeholder neighbours it merged with, then registers the
/// merged pieces. `reservation` is the view's own reservation: an adjacent foreign reservation is
/// never removed, even if it sits inside the union bounds, so merging can never absorb it.
fn publish_unmap(
    state: &mut State,
    at: usize,
    end: usize,
    console: ConsoleBits,
    reservation: usize,
    pieces: &[(usize, usize)],
) {
    let Some(union_start) = pieces.first().map(|piece| piece.0) else {
        return;
    };
    let Some(union_end) = pieces.last().map(|piece| piece.1) else {
        return;
    };
    state.entries.retain(|entry| {
        !((entry.placeholder || entry.view.is_some())
            && entry.reservation == reservation
            && entry.base >= union_start
            && entry.end <= union_end)
    });
    // Defensive: the exact view is never left registered after a successful native unmap.
    state
        .entries
        .retain(|entry| !(entry.view.is_some() && entry.base == at && entry.end == end));
    for &(base, piece_end) in pieces {
        state
            .entries
            .push(placeholder_entry(base, piece_end, reservation, console));
    }
}

fn placeholder_entry(base: usize, end: usize, reservation: usize, console: ConsoleBits) -> Entry {
    Entry {
        base,
        end,
        pins: 0,
        eligible: false,
        placeholder: true,
        reservation,
        view: None,
        console,
    }
}

fn eligible_shape(allocation_type: u32, protect: u32) -> bool {
    allocation_type == (MEM_RESERVE.0 | MEM_COMMIT.0) && protect == PAGE_READWRITE.0
}

/// Whether a base protection grants execute access: one of the four `PAGE_EXECUTE*` values in
/// `Memory Protection Constants` (winnt.h). The physical-page sections are created
/// `PAGE_READWRITE`, so `MapViewOfFile3` cannot give a view of one an executable protection: an
/// executable view is deferred with the executable section shape rather than failed natively at
/// map time.
pub(super) fn executable_base(protect: u32) -> bool {
    protect == PAGE_EXECUTE.0
        || protect == PAGE_EXECUTE_READ.0
        || protect == PAGE_EXECUTE_READWRITE.0
        || protect == PAGE_EXECUTE_WRITECOPY.0
}

/// The page-aligned, checked extent of a whole private read-write allocation starting at
/// `address`, or `None` when the allocation is not exactly that shape.
fn eligible_extent(address: *mut c_void) -> Option<(usize, usize)> {
    if address.is_null() {
        return None;
    }
    let base = address as usize;
    if base & (PAGE - 1) != 0 {
        return None;
    }
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `info` is a valid writable `MEMORY_BASIC_INFORMATION` and `VirtualQuery` only
    // reports the virtual-memory layout around `address`.
    let written = unsafe {
        VirtualQuery(
            Some(address.cast_const()),
            &mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if written != size_of::<MEMORY_BASIC_INFORMATION>() {
        return None;
    }
    if info.AllocationBase as usize != base || info.BaseAddress as usize != base {
        return None;
    }
    if info.AllocationProtect != PAGE_READWRITE
        || info.Protect != PAGE_READWRITE
        || info.State != MEM_COMMIT
        || info.Type != MEM_PRIVATE
    {
        return None;
    }
    let len = info.RegionSize;
    if len == 0 || len & (PAGE - 1) != 0 {
        return None;
    }
    let end = base.checked_add(len)?;

    // The query at `base` describes one region; query one page past it to prove this region is
    // the whole allocation rather than a committed prefix of a larger reservation.
    let mut after = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `after` is a valid writable `MEMORY_BASIC_INFORMATION` and `VirtualQuery` only
    // reports the virtual-memory layout around `end` (it returns 0 for an address it cannot map).
    let after_written = unsafe {
        VirtualQuery(
            Some(end as *const c_void),
            &mut after,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if after_written != size_of::<MEMORY_BASIC_INFORMATION>()
        || after.AllocationBase as usize == base
    {
        return None;
    }

    Some((base, end))
}

/// Rounds `value` up to the next multiple of the power-of-two `alignment`.
fn round_up(value: usize, alignment: usize) -> Option<usize> {
    value
        .checked_add(alignment.checked_sub(1)?)
        .map(|last| last & !(alignment - 1))
}

fn register_entry(state: &mut State, base: usize, end: usize, console: ConsoleBits) {
    if let Some(entry) = state.entries.iter_mut().find(|entry| entry.base == base) {
        if entry.pins == 0 {
            entry.end = end;
            entry.eligible = true;
            entry.placeholder = false;
            entry.reservation = base;
            entry.view = None;
            entry.console = console;
        }
    } else {
        state.entries.push(Entry {
            base,
            end,
            pins: 0,
            eligible: true,
            placeholder: false,
            reservation: base,
            view: None,
            console,
        });
    }
}

fn register_placeholder(state: &mut State, base: usize, end: usize, console: ConsoleBits) {
    if let Some(entry) = state.entries.iter_mut().find(|entry| entry.base == base) {
        if entry.pins == 0 {
            entry.end = end;
            entry.eligible = false;
            entry.placeholder = true;
            entry.reservation = base;
            entry.view = None;
            entry.console = console;
        }
    } else {
        state.entries.push(Entry {
            base,
            end,
            pins: 0,
            eligible: false,
            placeholder: true,
            reservation: base,
            view: None,
            console,
        });
    }
}

fn retire_overlapping(state: &mut State, touched: PageRange) {
    for entry in &mut state.entries {
        if touched.overlaps(entry) {
            entry.eligible = false;
        }
    }
}

fn publish_free(state: &mut State, touched: PageRange, free_type: u32, succeeded: bool) {
    if !succeeded {
        return;
    }
    if free_type == MEM_RELEASE.0 {
        state.entries.retain(|entry| !touched.overlaps(entry));
    } else {
        retire_overlapping(state, touched);
    }
}

fn publish_protect(state: &mut State, touched: PageRange, changed: bool) {
    if changed {
        retire_overlapping(state, touched);
    }
}

mod native {
    use std::ffi::c_void;

    windows::core::link!("kernel32.dll" "system" fn VirtualAlloc(
        lpaddress: *const c_void,
        dwsize: usize,
        flallocationtype: u32,
        flprotect: u32,
    ) -> *mut c_void);
    windows::core::link!("kernel32.dll" "system" fn VirtualFree(
        lpaddress: *mut c_void,
        dwsize: usize,
        dwfreetype: u32,
    ) -> i32);
    windows::core::link!("kernel32.dll" "system" fn VirtualProtect(
        lpaddress: *mut c_void,
        dwsize: usize,
        flnewprotect: u32,
        lpfloldprotect: *mut u32,
    ) -> i32);
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::sync::{Arc, Barrier};
    use std::thread;

    use emax_core::TitleVa;
    use emax_gpu::memory::{Backing, TitleMemory};
    use windows::Win32::Foundation::{ERROR_BUSY, GetLastError, SetLastError, WIN32_ERROR};
    use windows::Win32::System::Memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READONLY, PAGE_READWRITE,
    };

    use super::{TitleMemoryRegistry, native};

    fn reserve_commit() -> u32 {
        MEM_RESERVE.0 | MEM_COMMIT.0
    }

    fn va(address: *mut c_void) -> TitleVa {
        TitleVa::new(address as usize as u64)
    }

    fn whole(registry: &TitleMemoryRegistry, size: usize) -> *mut c_void {
        // SAFETY: a null address lets Windows choose a fresh region; the caller releases it.
        unsafe {
            registry.virtual_alloc(
                std::ptr::null_mut(),
                size,
                reserve_commit(),
                PAGE_READWRITE.0,
            )
        }
    }

    fn release(registry: &TitleMemoryRegistry, address: *mut c_void) {
        // SAFETY: `address` is an allocation this test created and no pin holds it.
        let released = unsafe { registry.virtual_free(address, 0, MEM_RELEASE.0) };
        assert_ne!(released, 0, "the test releases its allocation");
    }

    #[test]
    fn title_memory_requires_whole_live_private_allocation() {
        let registry = TitleMemoryRegistry::default();
        let base = whole(&registry, 0x2000);
        assert!(!base.is_null(), "a whole private allocation is created");
        let address = va(base);

        let pinned = registry
            .try_pin(address, 0x2000)
            .expect("the whole allocation pins");
        assert_eq!(pinned.va, address);
        assert_eq!(pinned.len, 0x2000);
        assert_eq!(pinned.backing, Backing::WholeAllocation);
        // SAFETY: `pinned` is the one token the successful call above armed.
        unsafe { registry.unpin(&pinned) };

        assert!(
            registry
                .try_pin(TitleVa::new(address.get() + 0x1_0000), 0x2000)
                .is_none(),
            "an unknown base cannot pin"
        );
        assert!(
            registry.try_pin(address, 0x1000).is_none(),
            "a partial range cannot pin"
        );
        assert!(
            registry
                .try_pin(TitleVa::new(u64::MAX - 0xFFF), 0x2000)
                .is_none(),
            "a range whose end overflows cannot pin"
        );

        // SAFETY: a null address lets Windows choose a fresh reservation; released below.
        let reserved = unsafe {
            registry.virtual_alloc(
                std::ptr::null_mut(),
                0x2000,
                MEM_RESERVE.0,
                PAGE_READWRITE.0,
            )
        };
        assert!(!reserved.is_null(), "a reservation is created");
        assert!(
            registry.try_pin(va(reserved), 0x2000).is_none(),
            "a reservation that is not wholly committed cannot pin"
        );

        // SAFETY: a null address lets Windows choose a fresh allocation; released below.
        let read_only = unsafe {
            registry.virtual_alloc(
                std::ptr::null_mut(),
                0x1000,
                reserve_commit(),
                PAGE_READONLY.0,
            )
        };
        assert!(!read_only.is_null(), "a read-only allocation is created");
        assert!(
            registry.try_pin(va(read_only), 0x1000).is_none(),
            "an allocation that is not uniformly read-write cannot pin"
        );

        release(&registry, reserved);
        release(&registry, read_only);
        release(&registry, base);
    }

    #[test]
    fn title_memory_refuses_pinned_mutations() {
        // SAFETY: a null address lets Windows choose a fresh region; released below.
        let base = unsafe {
            crate::kernelx::VirtualAlloc(
                std::ptr::null_mut(),
                0x2000,
                reserve_commit(),
                PAGE_READWRITE.0,
            )
        };
        assert!(!base.is_null(), "the wrapper creates a whole allocation");
        let provider = crate::kernelx::title_memory();
        assert!(
            Arc::ptr_eq(&provider, &crate::kernelx::title_memory()),
            "every wrapper uses the one process registry"
        );
        let address = va(base);
        let first = provider
            .try_pin(address, 0x2000)
            .expect("the first hold pins");
        let second = provider
            .try_pin(address, 0x2000)
            .expect("the second hold pins");
        let unaligned = base.cast::<u8>().wrapping_add(1).cast::<c_void>();
        let mut old = 0xDEAD_BEEF;

        // SAFETY: every call names this test's allocation; the refused calls must not reach Win32.
        unsafe {
            assert_eq!(
                crate::kernelx::VirtualFree(base, 0, MEM_RELEASE.0),
                0,
                "a zero-size release is refused"
            );
            assert_eq!(GetLastError(), ERROR_BUSY);
            assert_eq!(
                crate::kernelx::VirtualFree(unaligned, 0, MEM_RELEASE.0),
                0,
                "an unaligned release that rounds onto the allocation is refused"
            );
            assert_eq!(GetLastError(), ERROR_BUSY);
            assert_eq!(
                crate::kernelx::VirtualFree(unaligned, 0x1000, MEM_DECOMMIT.0),
                0,
                "an unaligned decommit that rounds onto the allocation is refused"
            );
            assert_eq!(GetLastError(), ERROR_BUSY);
            assert_eq!(
                crate::kernelx::VirtualProtect(unaligned, 0x1000, PAGE_READONLY.0, &mut old),
                0,
                "an unaligned protect that rounds onto the allocation is refused"
            );
            assert_eq!(GetLastError(), ERROR_BUSY);
            assert_eq!(
                old, 0xDEAD_BEEF,
                "a refused protect leaves the caller's output unchanged"
            );
            assert!(
                crate::kernelx::VirtualAlloc(base, 0x2000, reserve_commit(), PAGE_READWRITE.0,)
                    .is_null(),
                "an allocation on a pinned range is refused"
            );
            assert_eq!(GetLastError(), ERROR_BUSY);

            provider.unpin(&first);
            assert_eq!(
                crate::kernelx::VirtualFree(base, 0, MEM_RELEASE.0),
                0,
                "one remaining hold still refuses"
            );
            assert_eq!(GetLastError(), ERROR_BUSY);

            provider.unpin(&second);
            assert_ne!(
                crate::kernelx::VirtualProtect(base, 0x2000, PAGE_READONLY.0, &mut old),
                0,
                "the unreferenced allocation can be reprotected"
            );
            assert_eq!(old, PAGE_READWRITE.0);
            assert_ne!(
                crate::kernelx::VirtualFree(base, 0, MEM_RELEASE.0),
                0,
                "the reprotected allocation can be released"
            );
        }
    }

    #[test]
    fn title_memory_linearizes_pin_and_mutation() {
        let registry = Arc::new(TitleMemoryRegistry::default());
        let base = whole(&registry, 0x2000);
        assert!(!base.is_null(), "a whole private allocation is created");
        let address = va(base);

        let pinned = registry
            .try_pin(address, 0x2000)
            .expect("the allocation pins");
        // SAFETY: `pinned` is the one armed token and the mutation must be refused before Win32.
        assert_eq!(
            unsafe { registry.virtual_free(base, 0, MEM_RELEASE.0) },
            0,
            "a pin-first mutation is refused"
        );
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_BUSY);
        // SAFETY: `pinned` is the one armed token.
        unsafe { registry.unpin(&pinned) };

        // Mutation first, native rejection: a pin cannot be certified while the mutation is in
        // progress, and the failed call leaves the allocation eligible.
        let reached = Arc::new(Barrier::new(2));
        let release_gate = Arc::new(Barrier::new(2));
        registry.set_before_native(Some(Arc::new({
            let reached = Arc::clone(&reached);
            let release_gate = Arc::clone(&release_gate);
            move || {
                reached.wait();
                release_gate.wait();
            }
        })));
        let mutation = {
            let registry = Arc::clone(&registry);
            let base = base as usize;
            thread::spawn(move || {
                // SAFETY: `base` is this test's live allocation; MEM_RELEASE with a nonzero size
                // is rejected by Win32, which is the failure this case needs.
                unsafe { registry.virtual_free(base as *mut c_void, 0x1000, MEM_RELEASE.0) }
            })
        };
        reached.wait();
        assert!(
            registry.try_pin(address, 0x2000).is_none(),
            "a pin cannot be certified while a mutation that may touch it is in progress"
        );
        release_gate.wait();
        let rejected = mutation
            .join()
            .unwrap_or_else(|_| panic!("the mutation thread finishes"));
        assert_eq!(rejected, 0, "Win32 rejects MEM_RELEASE with a nonzero size");
        registry.set_before_native(None);
        let pinned = registry
            .try_pin(address, 0x2000)
            .expect("a failed native mutation preserves eligibility");
        // SAFETY: `pinned` is the one armed token.
        unsafe { registry.unpin(&pinned) };

        // Mutation first, native success: the shape-changing call retires eligibility.
        let reached = Arc::new(Barrier::new(2));
        let release_gate = Arc::new(Barrier::new(2));
        registry.set_before_native(Some(Arc::new({
            let reached = Arc::clone(&reached);
            let release_gate = Arc::clone(&release_gate);
            move || {
                reached.wait();
                release_gate.wait();
            }
        })));
        let mutation = {
            let registry = Arc::clone(&registry);
            let base = base as usize;
            thread::spawn(move || {
                let mut old = 0u32;
                // SAFETY: `base` is this test's live allocation and `old` is a valid
                // out-parameter.
                let protected = unsafe {
                    registry.virtual_protect(base as *mut c_void, 0x2000, PAGE_READONLY.0, &mut old)
                };
                (protected, old)
            })
        };
        reached.wait();
        assert!(
            registry.try_pin(address, 0x2000).is_none(),
            "a pin cannot be certified while a mutation that may touch it is in progress"
        );
        release_gate.wait();
        let (protected, old) = mutation
            .join()
            .unwrap_or_else(|_| panic!("the mutation thread finishes"));
        assert_ne!(protected, 0, "the protection change succeeds natively");
        assert_eq!(old, PAGE_READWRITE.0);
        registry.set_before_native(None);
        assert!(
            registry.try_pin(address, 0x2000).is_none(),
            "a successful shape-changing mutation retires eligibility"
        );

        release(&registry, base);
    }

    #[test]
    fn title_memory_failed_allocation_preserves_eligibility() {
        // SAFETY: a null address lets Windows choose a fresh region; released below.
        let base = unsafe {
            crate::kernelx::VirtualAlloc(
                std::ptr::null_mut(),
                0x2000,
                reserve_commit(),
                PAGE_READWRITE.0,
            )
        };
        assert!(!base.is_null(), "the wrapper creates a whole allocation");
        let address = va(base);

        // SAFETY: `base` is this test's allocation; protection 0 makes Win32 reject the call
        // without changing the allocation.
        let rejected = unsafe { crate::kernelx::VirtualAlloc(base, 0x2000, reserve_commit(), 0) };
        assert!(rejected.is_null(), "Win32 rejects an invalid protection");

        let provider = crate::kernelx::title_memory();
        let pinned = provider
            .try_pin(address, 0x2000)
            .expect("a failed allocation mutation preserves eligibility");
        // SAFETY: `pinned` is the one armed token.
        unsafe { provider.unpin(&pinned) };
        // SAFETY: `base` is this test's unpinned allocation and this is its only release.
        let released = unsafe { crate::kernelx::VirtualFree(base, 0, MEM_RELEASE.0) };
        assert_ne!(released, 0, "the test releases its allocation");
    }

    #[test]
    fn title_memory_tracks_native_failure_and_reuse() {
        let registry = TitleMemoryRegistry::default();
        let base = whole(&registry, 0x2000);
        assert!(!base.is_null(), "a whole private allocation is created");
        let address = va(base);
        let mut old = 0u32;

        // SAFETY: `old` is a valid out-parameter and protection 0 is rejected by Win32.
        let rejected = unsafe { registry.virtual_protect(base, 0x2000, 0, &mut old) };
        assert_eq!(rejected, 0, "an invalid protection is rejected natively");
        let pinned = registry
            .try_pin(address, 0x2000)
            .expect("a failed native mutation preserves eligibility");
        // SAFETY: `pinned` is the one armed token.
        unsafe { registry.unpin(&pinned) };

        // SAFETY: `old` is a valid out-parameter and the range stays inside the allocation.
        let protected =
            unsafe { registry.virtual_protect(base, 0x2000, PAGE_READONLY.0, &mut old) };
        assert_ne!(protected, 0, "the protection change succeeds natively");
        assert_eq!(old, PAGE_READWRITE.0);
        assert!(
            registry.try_pin(address, 0x2000).is_none(),
            "a successful shape-changing mutation retires eligibility"
        );

        // SAFETY: `base` is this test's allocation and the retired entry holds no pin.
        let released = unsafe { registry.virtual_free(base, 0, MEM_RELEASE.0) };
        assert_ne!(released, 0, "a successful release succeeds natively");
        assert!(
            registry.try_pin(address, 0x2000).is_none(),
            "a successful release clears the entry"
        );

        // SAFETY: the released address is free again and the arguments are the documented pair.
        let reused =
            unsafe { registry.virtual_alloc(base, 0x2000, reserve_commit(), PAGE_READWRITE.0) };
        assert_eq!(reused, base, "the previous address is free again");
        let pinned = registry
            .try_pin(address, 0x2000)
            .expect("a new allocation at the old address is a fresh entry");
        // SAFETY: `pinned` is the one armed token.
        unsafe { registry.unpin(&pinned) };
        release(&registry, base);

        // SAFETY: a null address lets Windows choose an untracked allocation; released below.
        let untracked = unsafe {
            native::VirtualAlloc(std::ptr::null(), 0x1000, reserve_commit(), PAGE_READWRITE.0)
        };
        assert!(!untracked.is_null(), "an untracked allocation is created");

        // SAFETY: both calls name a null address, which Win32 rejects; comparing them proves the
        // wrapper preserves the native result and last error across its metadata work.
        unsafe {
            SetLastError(WIN32_ERROR(0));
            let raw = native::VirtualFree(std::ptr::null_mut(), 0, MEM_RELEASE.0);
            let raw_error = GetLastError();
            SetLastError(WIN32_ERROR(0));
            let forwarded = registry.virtual_free(std::ptr::null_mut(), 0, MEM_RELEASE.0);
            assert_eq!(forwarded, raw, "a forwarded call keeps the native result");
            assert_eq!(
                GetLastError(),
                raw_error,
                "a forwarded call keeps the native last error"
            );
        }

        let mut untracked_old = 0u32;
        // SAFETY: `untracked` is the live allocation above and `untracked_old` is a valid
        // out-parameter.
        let protected = unsafe {
            registry.virtual_protect(untracked, 0x1000, PAGE_READONLY.0, &mut untracked_old)
        };
        assert_ne!(protected, 0, "an untracked mutation forwards to Win32");
        assert_eq!(untracked_old, PAGE_READWRITE.0);
        assert!(
            registry.try_pin(va(untracked), 0x1000).is_none(),
            "an untracked allocation cannot pin"
        );
        release(&registry, untracked);
    }

    #[test]
    fn title_memory_protect_eligibility_tracks_native_outcome() {
        let registry = TitleMemoryRegistry::default();
        let base = whole(&registry, 0x2000);
        assert!(!base.is_null(), "a whole private allocation is created");
        let address = va(base);
        let pinned = registry
            .try_pin(address, 0x2000)
            .expect("the whole allocation pins");
        // SAFETY: `pinned` is the one armed token.
        unsafe { registry.unpin(&pinned) };

        let mut old = 0u32;
        // SAFETY: `base` is this test's live allocation and `old` is a valid out-parameter.
        let read_write =
            unsafe { registry.virtual_protect(base, 0x2000, PAGE_READWRITE.0, &mut old) };
        assert_ne!(read_write, 0, "a read-write protect succeeds natively");
        let pinned = registry
            .try_pin(address, 0x2000)
            .expect("a successful read-write protect preserves eligibility");
        // SAFETY: `pinned` is the one armed token.
        unsafe { registry.unpin(&pinned) };

        // SAFETY: `base` is this test's live allocation and `old` is a valid out-parameter.
        let read_only =
            unsafe { registry.virtual_protect(base, 0x2000, PAGE_READONLY.0, &mut old) };
        assert_ne!(read_only, 0, "a read-only protect succeeds natively");
        assert!(
            registry.try_pin(address, 0x2000).is_none(),
            "a successful read-only protect retires eligibility"
        );

        // SAFETY: `base` is this test's allocation, no pin holds it, and this is its only release.
        let released = unsafe { registry.virtual_free(base, 0, MEM_RELEASE.0) };
        assert_ne!(released, 0, "the test releases the reprotected allocation");

        let fresh = whole(&registry, 0x2000);
        assert!(
            !fresh.is_null(),
            "a second whole private allocation is created"
        );
        let mut rejected_old = 0u32;
        // SAFETY: `fresh` is this test's live allocation, `rejected_old` is a valid out-parameter,
        // and protection 0 makes Win32 reject the call without changing the allocation.
        let rejected = unsafe { registry.virtual_protect(fresh, 0x2000, 0, &mut rejected_old) };
        assert_eq!(rejected, 0, "an invalid protection is rejected natively");
        let pinned = registry
            .try_pin(va(fresh), 0x2000)
            .expect("a failed native protect preserves eligibility");
        // SAFETY: `pinned` is the one armed token.
        unsafe { registry.unpin(&pinned) };
        release(&registry, fresh);
    }

    #[test]
    fn placeholder_over_a_pinned_range_is_refused() {
        let registry = TitleMemoryRegistry::default();
        let base = whole(&registry, 0x2000);
        assert!(!base.is_null(), "a whole private allocation is created");
        let address = va(base);
        let pinned = registry
            .try_pin(address, 0x2000)
            .expect("the whole allocation pins");
        let entries = registry.entry_count();

        // SAFETY: `base` is a live allocation and the pin above covers it; the registry must
        // refuse before `VirtualAlloc2` runs, so no placeholder is created.
        let refused = unsafe { registry.reserve_placeholder(base, 0x1_0000) };
        assert!(
            refused.is_null(),
            "a placeholder over a pinned range is refused"
        );
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_BUSY);
        assert!(
            registry.placeholder(base as usize).is_none(),
            "the refused reservation registers no placeholder"
        );
        assert_eq!(
            registry.entry_count(),
            entries,
            "the refused reservation adds no entry"
        );

        let again = registry
            .try_pin(address, 0x2000)
            .expect("the pin still stands after the refusal");
        // SAFETY: `pinned` and `again` are the armed tokens of their successful pins.
        unsafe {
            registry.unpin(&again);
            registry.unpin(&pinned);
        }
        release(&registry, base);
    }

    #[test]
    fn placeholder_native_failure_registers_nothing() {
        let registry = TitleMemoryRegistry::default();
        let entries = registry.entry_count();
        // 4 KiB is below `VirtualAlloc2`'s 64 KiB allocation granularity, so a non-null
        // reservation at this address is rejected natively without creating a range.
        let invalid = 0x1000usize as *mut c_void;
        // SAFETY: the address is never dereferenced; the native call rejects it because it is
        // not allocation-granularity aligned.
        let failed = unsafe { registry.reserve_placeholder(invalid, 0x1_0000) };
        assert!(failed.is_null(), "the native rejection returns null");
        assert!(
            registry.placeholder(invalid as usize).is_none(),
            "the failed reservation registers no placeholder"
        );
        assert_eq!(
            registry.entry_count(),
            entries,
            "the failed reservation adds no entry"
        );
        assert!(
            registry.lock_state().mutation.is_none(),
            "the native failure clears the mutation marker"
        );

        // SAFETY: a null address lets Windows choose the region; released below.
        let reserved = unsafe { registry.reserve_placeholder(std::ptr::null_mut(), 0x1_0000) };
        assert!(
            !reserved.is_null(),
            "a reservation after the failed mutation succeeds"
        );
        assert!(
            registry.placeholder(reserved as usize).is_some(),
            "the following reservation is registered"
        );
        release(&registry, reserved);
    }
}
