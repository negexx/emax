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

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use emax_core::TitleVa;
use emax_gpu::memory::{Backing, TitleMemory, TitleRange};

use windows::Win32::Foundation::{
    ERROR_BUSY, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, GetLastError, SetLastError,
};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_PRIVATE, MEM_RELEASE, MEM_RESERVE, MEM_RESERVE_PLACEHOLDER,
    MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, PAGE_READWRITE, VIRTUAL_ALLOCATION_TYPE,
    VirtualAlloc2, VirtualQuery,
};

/// The page granularity `VirtualAlloc`, `VirtualFree` and `VirtualProtect` round to.
const PAGE: usize = 0x1000;

/// `VirtualAlloc2` placeholder reservations are laid out on the 64 KiB allocation granularity.
const PLACEHOLDER: usize = 0x1_0000;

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
    #[allow(dead_code)]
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
    #[allow(dead_code)]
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
    /// # Safety
    /// As `VirtualAlloc2`: `address` is null or a 64 KiB-aligned free address in this process and
    /// `size` a region size.
    #[allow(dead_code)]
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
                    ..ConsoleBits::default()
                },
            )
        }
    }

    /// [`TitleMemoryRegistry::reserve_placeholder`] with the console-only bits of the request
    /// recorded on the placeholder entry. A native reservation that is not 64 KiB-aligned or
    /// whose extent overflows is released before returning null, so a caller never receives an
    /// address the registry does not know.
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

    #[cfg(test)]
    fn set_before_native(&self, hook: Option<BeforeNative>) {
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
// private allocation `[base, end)`, confirmed by `VirtualQuery` at registration.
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
        let entry = state
            .entries
            .iter_mut()
            .find(|entry| entry.eligible && entry.base == base && entry.end == end)?;
        entry.pins = entry.pins.checked_add(1)?;
        Some(TitleRange {
            va: TitleVa::new(base as u64),
            len: len as u64,
            backing: Backing::WholeAllocation,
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
        if let Some(entry) = state
            .entries
            .iter_mut()
            .find(|entry| entry.base == base && entry.end == end)
        {
            entry.pins = entry.pins.saturating_sub(1);
        }
    }
}

fn refuse() {
    // SAFETY: `SetLastError` writes only this thread's last-error value; `ERROR_BUSY` is the
    // refusal the bound forwards document.
    unsafe { SetLastError(ERROR_BUSY) };
}

fn eligible_shape(allocation_type: u32, protect: u32) -> bool {
    allocation_type == (MEM_RESERVE.0 | MEM_COMMIT.0) && protect == PAGE_READWRITE.0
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
            entry.console = console;
        }
    } else {
        state.entries.push(Entry {
            base,
            end,
            pins: 0,
            eligible: true,
            placeholder: false,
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
            entry.console = console;
        }
    } else {
        state.entries.push(Entry {
            base,
            end,
            pins: 0,
            eligible: false,
            placeholder: true,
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
