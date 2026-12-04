//! The twelve `xmem.dll` imports, bound as HLE.
//!
//! The console allocator pair `XMemAllocDefault`/`XMemFreeDefault` is implemented over a private Win32 heap and the
//! process title-memory registry; `XMemAlloc`/`XMemFree` call the default pair because the title installs no
//! allocation hooks. The physical-page calls are backed by page-file sections mapped as aliased views. The queries
//! answer from the public contract: tools memory is unavailable on the host, and working-set statistics refuse
//! because their structure is not publicly documented. `XMemTransferMemory` is the one counted stub that remains,
//! because its page is authorization-restricted.
//!
//! Every entry point records a `tracing` event: a successful allocation or map is `debug`, and every refusal is a
//! `warn` carrying fixed text and numbers only. The counters a test uses to prove a refusal path ran are
//! `cfg(test)`, so under the default `info` filter only the `warn` events are visible — the refusals and the
//! tools-memory answer — while a successful allocation or map leaves no trace. The `Rule::Hle` rows bind these
//! entry points directly, so the loader-side `report.json` never sees these calls: cross-slice observability of a
//! bound HLE call is still a gap.
//!
//! Entry-point signatures follow Microsoft's public GDK reference for the XMem API (docs.xbox.com, the current home
//! of the GDK documentation that learn.microsoft.com redirects to). The allocation-attributes layout is the
//! documented 64-bit `XALLOC_ATTRIBUTES` word; the alignment field is the log2 of the byte alignment, with ordinary
//! allocations asking for at least 16 bytes.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard, OnceLock};

use super::title_memory::ConsoleBits;

use windows::Win32::Foundation::{
    ERROR_BUSY, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED,
    GetLastError, HANDLE, INVALID_HANDLE_VALUE, SetLastError, WIN32_ERROR,
};
use windows::Win32::System::Memory::{
    HEAP_FLAGS, HeapAlloc, HeapCreate, HeapFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
    PAGE_NOACCESS, PAGE_READWRITE, PAGE_WRITECOMBINE, SEC_COMMIT, SECTION_MAP_EXECUTE,
    SECTION_MAP_READ, SECTION_MAP_WRITE,
};
use windows::core::Owned;

/// `XALLOC_ATTRIBUTES` alignment field: the field is the log2 of the requested byte alignment.
const ALIGNMENT_SHIFT: u32 = 24;
/// `XALLOC_ATTRIBUTES` alignment field width: five bits.
const ALIGNMENT_MASK: u64 = 0x1f;
/// `XALLOC_ATTRIBUTES` page-size field: two bits starting at bit 14.
const PAGE_SIZE_SHIFT: u32 = 14;
const PAGE_SIZE_MASK: u64 = 0x3;
/// `XALLOC_ATTRIBUTES` allocator-id field: eight bits starting at bit 16.
const ALLOCATOR_ID_SHIFT: u32 = 16;
const ALLOCATOR_ID_MASK: u64 = 0xff;
/// `XALLOC_ATTRIBUTES` memory-type field: four bits starting at bit 29.
const MEMORY_TYPE_SHIFT: u32 = 29;
const MEMORY_TYPE_MASK: u64 = 0xf;
/// Everything from bit 33 up is reserved in the documented word and must be zero.
const RESERVED_SHIFT: u32 = 33;

/// The smallest alignment the default allocator promises, whatever the field says.
const MIN_ALIGNMENT: usize = 16;
/// The default heap path is used only below this size; 64 KiB and above are a page allocation.
const PAGE_ALLOCATION_FLOOR: usize = 0x1_0000;
/// `XALLOC_PAGESIZE_4KB`, the ordinary host page.
const PAGE_SIZE_4KB: usize = 0x1000;
/// `XALLOC_PAGESIZE_64KB`, the console's physical-page size.
const PAGE_SIZE_64KB: usize = 0x1_0000;
/// `XALLOC_PAGESIZE_4MB`.
const PAGE_SIZE_4MB: usize = 0x40_0000;
/// The highest documented `XALLOC_MEMTYPE`: `XALLOC_MEMTYPE_PHYSICAL_3`.
const MAX_DOCUMENTED_MEMORY_TYPE: u64 = 9;

/// The console page-size mode in `XMemVirtualAlloc`'s allocation type. The public
/// `XMemMapPhysicalPages` page names `MEM_64K_PAGES` and `MEM_2MB_PAGES`; the values are the
/// ones `VirtualAlloc2` documents for the same names, which is also how the public call table
/// records the retail title asking for 64 KiB reservations (`0x2040_0000`).
const MEM_64K_PAGES: u32 = 0x2040_0000;
const MEM_2MB_PAGES: u32 = 0x2000_0000;
const PAGE_MODE_BITS: u32 = MEM_64K_PAGES | MEM_2MB_PAGES;
const HOST_ALLOCATION_MASK: u32 = MEM_COMMIT.0 | MEM_RESERVE.0;

/// A 2 MiB console page.
const PAGE_SIZE_2MB: usize = 0x20_0000;

/// The public `XMemFlags` word of `XMemAllocatePhysicalPages`: `0` and `MEM_64K_PAGES` request
/// 64 KiB pages (one page number each), while `XMEM_2MB_CLUSTERS` requests 2 MiB clusters (one
/// page number per 32 × 64 KiB cluster). `XMemMakeTag` tags are OR'd into this same word, but no
/// public page gives their numeric mask, so a word that is not exactly one of these requests is
/// refused rather than guessed at.
const MEM_64K_PAGES_FLAGS: u64 = 0x2040_0000;
const XMEM_2MB_CLUSTERS: u64 = 0x2000_0000;

/// The page-number layout: a four-bit tag, then sixteen bits of slot generation, twenty bits of
/// slot id and twenty bits of page index. The low four bits stay zero so the number reads as a
/// 4 KiB frame number, the form the public `XMemMapPhysicalPages` page calls its page array.
const PAGE_NUMBER_TAG: u64 = 0xa;
const PAGE_NUMBER_TAG_SHIFT: u32 = 60;
const PAGE_NUMBER_LOW_BITS: u32 = 4;
const PAGE_INDEX_BITS: u32 = 20;
const PAGE_INDEX_SHIFT: u32 = PAGE_NUMBER_LOW_BITS;
const PAGE_INDEX_MASK: u64 = (1 << PAGE_INDEX_BITS) - 1;
const PAGE_ID_BITS: u32 = 20;
const PAGE_ID_SHIFT: u32 = PAGE_INDEX_SHIFT + PAGE_INDEX_BITS;
const PAGE_ID_MASK: u64 = (1 << PAGE_ID_BITS) - 1;
/// Sixteen bits of slot generation. This is a diagnostic stale-number check, not a safety
/// boundary: a stale number only reaches it through a title use-after-free, which aliases on the
/// console too. The horizon is 65,536 reuses of one slot; first-in, first-out reuse spreads reuses
/// across every freed slot instead of hammering one. If a number wraps onto the matching earlier
/// generation it maps or frees the current owner's page; it never touches host memory unsafely,
/// because the section handle stays valid and a mapped page cannot be freed.
const PAGE_GENERATION_BITS: u32 = 16;
const PAGE_GENERATION_SHIFT: u32 = PAGE_ID_SHIFT + PAGE_ID_BITS;
const PAGE_GENERATION_MASK: u64 = (1 << PAGE_GENERATION_BITS) - 1;
/// One allocation can encode at most this many page indices.
const MAX_PAGES_PER_ALLOCATION: usize = 1 << PAGE_INDEX_BITS;

/// The documented host protection bits: the eight base protections (`0xff`) and the guard,
/// nocache and write-combine modifiers (`Memory Protection Constants`, winnt.h).
const HOST_PROTECTION_MASK: u32 = 0x7ff;
const BASE_PROTECTION_MASK: u32 = 0xff;

/// The console-only graphics protections (`Memory Protection Constants`, winnt.h).
const PAGE_GRAPHICS_NOACCESS: u32 = 0x0000_0800;
const PAGE_GRAPHICS_READONLY: u32 = 0x0000_1000;
const PAGE_GRAPHICS_READWRITE: u32 = 0x0000_2000;
const PAGE_GRAPHICS_EXECUTE: u32 = 0x0000_4000;
const PAGE_GRAPHICS_EXECUTE_READ: u32 = 0x0000_8000;
const PAGE_GRAPHICS_EXECUTE_READWRITE: u32 = 0x0001_0000;
const PAGE_GRAPHICS_COHERENT: u32 = 0x0002_0000;
const PAGE_GRAPHICS_NOCACHE: u32 = 0x0004_0000;
const GRAPHICS_PROTECTION_MASK: u32 = PAGE_GRAPHICS_NOACCESS
    | PAGE_GRAPHICS_READONLY
    | PAGE_GRAPHICS_READWRITE
    | PAGE_GRAPHICS_EXECUTE
    | PAGE_GRAPHICS_EXECUTE_READ
    | PAGE_GRAPHICS_EXECUTE_READWRITE
    | PAGE_GRAPHICS_COHERENT
    | PAGE_GRAPHICS_NOCACHE;

/// The allocation table, keyed by the address the title received.
static ALLOCATIONS: OnceLock<Mutex<HashMap<usize, AllocRecord>>> = OnceLock::new();

/// The private heap the small allocations come from, created on first use.
static HEAP: OnceLock<Option<usize>> = OnceLock::new();

/// A test-only count of frees this allocator refused, so a test can prove the refusal path ran.
///
/// The `REFUSED_*` and `TOOLS_MEMORY_*` counters below are process-global: the tests that read
/// them rely on nextest's process-per-test isolation, and plain `cargo test` can interleave them.
#[cfg(test)]
static REFUSED_FREES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A test-only count of 2 MiB page-mode refusals, so a test can prove the refusal path ran.
#[cfg(test)]
static REFUSED_2MB_PAGES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A test-only count of working-set statistic refusals, so a test can prove the refusal path ran.
#[cfg(test)]
static REFUSED_WORKING_SET: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A test-only count of `XMemTransferMemory` stub calls, so a test can prove the counted path ran.
#[cfg(test)]
static REFUSED_TRANSFER_MEMORY: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// A test-only count of `XMemIsToolsMemAvailable` answers, so a test can prove the counted path ran.
#[cfg(test)]
static TOOLS_MEMORY_CHECKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A section handle owned by the physical-page table. The `windows` crate at this version names
/// its owner `Owned<HANDLE>` rather than `OwnedHandle`; the token closes the section on drop.
type OwnedHandle = Owned<HANDLE>;

/// One `XMemAllocatePhysicalPages` allocation: one page-file-backed section, its page size and
/// the number of its pages a title currently has mapped.
struct PhysicalAlloc {
    /// The section that backs every page of this allocation.
    section: OwnedHandle,
    /// The number of pages the allocation contains.
    pages: usize,
    /// The size of one page (one 2 MiB cluster when the request names `XMEM_2MB_CLUSTERS`),
    /// from the public `XMemFlags` word.
    page_size: usize,
    /// How many pages are currently mapped. This total is bookkeeping across every view of the
    /// allocation; the free decision reads the per-page `mapped_pages` count, because one page
    /// may be aliased into several views.
    mapped: usize,
    /// The slot generation this allocation was issued at; a freed and reused slot increments it.
    generation: u32,
}

// SAFETY: a section handle is a process-wide kernel object identifier, not an address, and
// `CloseHandle` is valid on any thread. The table's mutex is the only thing that moves or releases
// the token, so sending the owner to another thread is sound.
unsafe impl Send for PhysicalAlloc {}

/// One mapped view of a physical-page section, recorded so an unmap can clear the exact pages it
/// held. `start` is the first page index within the allocation's section.
struct MappedView {
    base: usize,
    id: u32,
    generation: u32,
    start: u32,
    pages: usize,
}

/// The process-wide physical-page slab: a free list, the slot generations, and one live flag per
/// page so a freed page number is refused even while its section still backs other pages.
#[derive(Default)]
struct PhysicalTable {
    slots: Vec<Option<PhysicalAlloc>>,
    live: Vec<Vec<bool>>,
    /// How many live views currently map each page. A page is free to release only at zero, and
    /// one page may be aliased into several views.
    mapped_pages: Vec<Vec<u32>>,
    remaining: Vec<usize>,
    generations: Vec<u32>,
    free: std::collections::VecDeque<u32>,
    /// The views this layer mapped, keyed by their base address. A title that releases a mapped
    /// view with `VirtualFree(MEM_RELEASE)` bypasses this table: the view entry and its
    /// `mapped_pages` counts stay over-counted, refusing a later free of those pages, until a
    /// unifying cleanup exists. Over-counting is the safe direction; the cross-table contract is
    /// unchanged in this fix.
    views: Vec<MappedView>,
}

/// The physical-page table, keyed by slot id.
///
/// Lock order: this table's mutex is taken before the title-memory registry's locks, because a
/// map or unmap updates the per-page state only after the registry accepts the call; the
/// registry never calls back into this table, so the two cannot deadlock.
static PHYSICAL_PAGES: OnceLock<Mutex<PhysicalTable>> = OnceLock::new();

/// A test-only count of physical-page calls this layer refused, so a test can prove the refusal
/// path ran.
#[cfg(test)]
static REFUSED_PHYSICAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn physical_pages() -> &'static Mutex<PhysicalTable> {
    PHYSICAL_PAGES.get_or_init(|| Mutex::new(PhysicalTable::default()))
}

fn lock_physical_pages() -> MutexGuard<'static, PhysicalTable> {
    physical_pages()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Encodes one `(id, generation, index)` page number. Fields wider than their slot are masked;
/// the allocator keeps every value in range.
fn encode(id: u32, generation: u32, index: u32) -> u64 {
    (PAGE_NUMBER_TAG << PAGE_NUMBER_TAG_SHIFT)
        | ((u64::from(generation) & PAGE_GENERATION_MASK) << PAGE_GENERATION_SHIFT)
        | ((u64::from(id) & PAGE_ID_MASK) << PAGE_ID_SHIFT)
        | ((u64::from(index) & PAGE_INDEX_MASK) << PAGE_INDEX_SHIFT)
}

/// Decodes a page number this layer issued, or `None` for a number that is not in its layout.
fn decode(page: u64) -> Option<(u32, u32, u32)> {
    if page & ((1 << PAGE_NUMBER_LOW_BITS) - 1) != 0
        || page >> PAGE_NUMBER_TAG_SHIFT != PAGE_NUMBER_TAG
    {
        return None;
    }
    Some((
        ((page >> PAGE_ID_SHIFT) & PAGE_ID_MASK) as u32,
        ((page >> PAGE_GENERATION_SHIFT) & PAGE_GENERATION_MASK) as u32,
        ((page >> PAGE_INDEX_SHIFT) & PAGE_INDEX_MASK) as u32,
    ))
}

/// Reserves one table slot, reusing freed ids first-in, first-out.
///
/// First-in, first-out spreads an allocate/free cycle across every slot that has ever been freed,
/// instead of repeatedly reusing the most recently freed one and exhausting its generation counter
/// far sooner.
fn take_slot(table: &mut PhysicalTable) -> Option<u32> {
    if let Some(id) = table.free.pop_front() {
        return Some(id);
    }
    let id = u32::try_from(table.slots.len()).ok()?;
    if u64::from(id) > PAGE_ID_MASK {
        return None;
    }
    table.slots.push(None);
    table.live.push(Vec::new());
    table.mapped_pages.push(Vec::new());
    table.remaining.push(0);
    table.generations.push(0);
    Some(id)
}

/// What one page number names in the table.
enum PageCheck {
    Live { id: u32, index: u32 },
    Mapped,
    Refused,
}

fn check_page(table: &PhysicalTable, page: u64) -> PageCheck {
    let Some((id, generation, index)) = decode(page) else {
        return PageCheck::Refused;
    };
    let Some(allocation) = table.slots.get(id as usize).and_then(|slot| slot.as_ref()) else {
        return PageCheck::Refused;
    };
    if allocation.generation != generation {
        return PageCheck::Refused;
    }
    let Some(&live) = table
        .live
        .get(id as usize)
        .and_then(|live| live.get(index as usize))
    else {
        return PageCheck::Refused;
    };
    if !live {
        return PageCheck::Refused;
    }
    if table
        .mapped_pages
        .get(id as usize)
        .and_then(|mapped| mapped.get(index as usize))
        .is_some_and(|mapped| *mapped > 0)
    {
        return PageCheck::Mapped;
    }
    PageCheck::Live { id, index }
}

/// One page number decoded against the table and still live.
#[derive(Clone, Copy)]
struct LivePage {
    id: u32,
    generation: u32,
    index: u32,
    section: HANDLE,
    page_size: usize,
}

/// Validates a page number for mapping. A page already mapped elsewhere is allowed: aliasing the
/// same physical page into several views is the point of the API.
fn live_page(table: &PhysicalTable, page: u64) -> Option<LivePage> {
    let (id, generation, index) = decode(page)?;
    let allocation = table.slots.get(id as usize)?.as_ref()?;
    if allocation.generation != generation {
        return None;
    }
    if !table
        .live
        .get(id as usize)
        .and_then(|live| live.get(index as usize))
        .copied()?
    {
        return None;
    }
    Some(LivePage {
        id,
        generation,
        index,
        section: *allocation.section,
        page_size: allocation.page_size,
    })
}

/// Maps one run of consecutive pages of one allocation as one section view and records the
/// per-page mapped state only after the registry accepted the map.
fn map_run_locked(
    table: &mut PhysicalTable,
    base: usize,
    first: LivePage,
    pages: usize,
) -> Result<(), u32> {
    if first.page_size != PAGE_SIZE_64KB {
        return Err(ERROR_NOT_SUPPORTED.0);
    }
    let Some(len) = pages.checked_mul(first.page_size) else {
        return Err(ERROR_INVALID_PARAMETER.0);
    };
    let Some(offset) = u64::from(first.index).checked_mul(first.page_size as u64) else {
        return Err(ERROR_INVALID_PARAMETER.0);
    };
    // SAFETY: `base` is a live 64 KiB-aligned placeholder the caller validated, the table lock
    // keeps the section handle open for the call, and `offset`/`len` lie within the section.
    match unsafe {
        super::title_memory::registry().map_section(
            base as *mut c_void,
            &first.section,
            offset,
            len,
        )
    } {
        Ok(()) => {
            table.views.push(MappedView {
                base,
                id: first.id,
                generation: first.generation,
                start: first.index,
                pages,
            });
            for index in first.index..first.index + pages as u32 {
                if let Some(count) = table
                    .mapped_pages
                    .get_mut(first.id as usize)
                    .and_then(|mapped| mapped.get_mut(index as usize))
                {
                    *count += 1;
                }
            }
            if let Some(allocation) = table.slots[first.id as usize].as_mut() {
                allocation.mapped += pages;
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Unmaps the view at `base` through the registry and clears the pages it held, only after the
/// registry accepted the unmap.
fn unmap_view_locked(table: &mut PhysicalTable, base: usize, len: usize) -> Result<(), u32> {
    // SAFETY: `base`/`len` name a view this layer mapped; the table lock keeps its section open
    // until the registry has unmapped it.
    match unsafe { super::title_memory::registry().unmap_section(base as *mut c_void, len) } {
        Ok(()) => {
            if let Some(position) = table.views.iter().position(|view| view.base == base) {
                let view = table.views.swap_remove(position);
                for index in view.start..view.start + view.pages as u32 {
                    if let Some(count) = table
                        .mapped_pages
                        .get_mut(view.id as usize)
                        .and_then(|mapped| mapped.get_mut(index as usize))
                    {
                        *count = count.saturating_sub(1);
                    }
                }
                if let Some(allocation) = table
                    .slots
                    .get_mut(view.id as usize)
                    .and_then(|slot| slot.as_mut())
                    && allocation.generation == view.generation
                {
                    allocation.mapped = allocation.mapped.saturating_sub(view.pages);
                }
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Records one physical-page refusal with fixed text and numbers only: no title strings, paths or
/// handles.
fn record_refusal(function: &'static str, reason: &'static str) {
    tracing::warn!(function, reason, "xmem physical-page call refused");
    #[cfg(test)]
    REFUSED_PHYSICAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Refuses one physical-page call with the documented last error and a counted event.
fn refuse_physical(function: &'static str, reason: &'static str, error: WIN32_ERROR) {
    record_refusal(function, reason);
    // SAFETY: `SetLastError` writes this thread's last-error value only.
    unsafe { SetLastError(error) };
}

/// Refuses one physical-page call whose `XMemFlags` word is not publicly documented, counting it
/// and carrying the refused word in the event so no tag or flag is guessed at.
fn refuse_physical_flags(function: &'static str, flags: u64) {
    tracing::warn!(
        function,
        flags,
        "xmem physical-page call refused an undocumented XMemFlags word"
    );
    #[cfg(test)]
    REFUSED_PHYSICAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: `SetLastError` writes this thread's last-error value only.
    unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
}

/// The fields of the 64-bit `XALLOC_ATTRIBUTES` word the default allocator acts on.
///
/// The word is documented as `ObjectType:14, PageSize:2, AllocatorId:8, Alignment:5, MemoryType:4, reserved:31`
/// in the GDK XMem reference (`XALLOC_ATTRIBUTES`). Only the alignment and page size change how memory is
/// allocated; the object type, allocator id and memory type are carried through and recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Attributes {
    alignment: usize,
    page_size: usize,
    raw: u64,
}

impl Attributes {
    /// Decodes the documented attributes word, or returns the word when a field is not documented.
    fn decode(raw: u64) -> Result<Attributes, u64> {
        // The reserved bits are documented as such; a set bit there is not a value this layer may act on.
        if raw >> RESERVED_SHIFT != 0 {
            return Err(raw);
        }
        let page_size = match (raw >> PAGE_SIZE_SHIFT) & PAGE_SIZE_MASK {
            0 => PAGE_SIZE_4KB,
            1 => PAGE_SIZE_64KB,
            2 => PAGE_SIZE_4MB,
            _ => return Err(raw),
        };
        if (raw >> MEMORY_TYPE_SHIFT) & MEMORY_TYPE_MASK > MAX_DOCUMENTED_MEMORY_TYPE {
            return Err(raw);
        }
        // The field is the log2 of the byte alignment; field 0 is the documented default.
        let alignment_field = ((raw >> ALIGNMENT_SHIFT) & ALIGNMENT_MASK) as u32;
        let alignment = if alignment_field == 0 {
            MIN_ALIGNMENT
        } else {
            1usize.checked_shl(alignment_field).ok_or(raw)?
        };
        Ok(Attributes {
            alignment,
            page_size,
            raw,
        })
    }

    /// The alignment the allocation must actually be placed at: a 64 KiB or 4 MiB page size implies its own
    /// boundary, and the explicit alignment field can ask for more.
    fn required_alignment(&self) -> usize {
        match self.page_size {
            PAGE_SIZE_64KB | PAGE_SIZE_4MB => self.alignment.max(self.page_size),
            _ => self.alignment,
        }
    }
}

/// Where one allocation actually came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Native {
    /// A block from the private heap: the padding between the block base and the returned address, so the block
    /// base is recovered as `base - padding`.
    Heap { padding: usize },
    /// A whole read-write private allocation made through the registry's `virtual_alloc`.
    Virtual { base: usize },
}

/// One live allocation, keyed in [`ALLOCATIONS`] by the address handed to the title.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AllocRecord {
    /// The address the title received.
    base: usize,
    /// The requested size, before any alignment or page rounding.
    requested: usize,
    /// The alignment the allocation was placed at.
    alignment: usize,
    /// The attributes word the allocation was made with; a free must repeat it.
    attributes: u64,
    /// The native source, needed to release the allocation correctly.
    native: Native,
}

fn allocations() -> &'static Mutex<HashMap<usize, AllocRecord>> {
    ALLOCATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_allocations() -> MutexGuard<'static, HashMap<usize, AllocRecord>> {
    allocations()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The private heap handle, created once for the process, as an integer so the process-wide cell stays `Sync`.
fn private_heap() -> Option<usize> {
    *HEAP.get_or_init(|| {
        // SAFETY: no heap options, a zero initial size and a zero maximum size are the documented "growable
        // private heap" request; the handle belongs to this process for its lifetime.
        let heap = unsafe { HeapCreate(HEAP_FLAGS(0), 0, 0) };
        heap.ok().map(|handle| handle.0 as usize)
    })
}

fn handle(value: usize) -> HANDLE {
    HANDLE(value as *mut c_void)
}

/// `align_up` for the power-of-two alignments the attributes word can request.
fn align_up(value: usize, alignment: usize) -> Option<usize> {
    if !alignment.is_power_of_two() {
        return None;
    }
    value
        .checked_add(alignment.checked_sub(1)?)
        .map(|last| last & !(alignment - 1))
}

/// Allocates one block through the private heap and records the padding needed to recover the block base.
///
/// The heap path is entered only with `alignment <= MIN_ALIGNMENT` (see [`allocate`]), and `HeapAlloc`
/// returns a block on at least the platform's 16-byte boundary. The extra `alignment - 1` bytes keep
/// the invariant structural anyway: a future caller with a larger alignment still gets a block large
/// enough for the aligned address, and the padding recorded below covers it.
fn heap_allocation(requested: usize, alignment: usize) -> Option<(usize, Native)> {
    let heap = private_heap()?;
    let padding = alignment.checked_sub(1)?;
    let bytes = requested.checked_add(padding)?;
    // SAFETY: `heap` is this process's live private heap and a zero flags word with `bytes` bytes is the
    // documented `HeapAlloc` request.
    let block = unsafe { HeapAlloc(handle(heap), HEAP_FLAGS(0), bytes) };
    if block.is_null() {
        return None;
    }
    let block_base = block as usize;
    let Some(base) = align_up(block_base, alignment) else {
        // SAFETY: `block` is the heap block just allocated and this is its only release.
        unsafe {
            let _ = HeapFree(handle(heap), HEAP_FLAGS(0), Some(block.cast_const()));
        }
        return None;
    };
    Some((
        base,
        Native::Heap {
            padding: base - block_base,
        },
    ))
}

/// Allocates one whole read-write region through the registry's `virtual_alloc` and places the returned address on
/// the requested boundary.
fn page_allocation(requested: usize, alignment: usize) -> Option<(usize, Native)> {
    // VirtualAlloc already returns 64 KiB-aligned addresses; a larger alignment needs room to reach the next
    // boundary inside the same allocation.
    let extra = if alignment > PAGE_SIZE_64KB {
        alignment - 1
    } else {
        0
    };
    let len = requested.checked_add(extra)?;
    // SAFETY: a null address asks Windows to choose a fresh region; the flags are the documented reserve-and-commit
    // pair and the registry forwards them to VirtualAlloc and records the whole allocation on success.
    let native_base = unsafe {
        super::title_memory::registry().virtual_alloc(
            std::ptr::null_mut(),
            len,
            MEM_RESERVE.0 | MEM_COMMIT.0,
            PAGE_READWRITE.0,
        )
    };
    if native_base.is_null() {
        return None;
    }
    let Some(base) = align_up(native_base as usize, alignment) else {
        // SAFETY: `native_base` is the whole allocation just created; no pin can hold a range that was never
        // returned, so this release cannot be refused by the registry.
        unsafe { super::title_memory::registry().virtual_free(native_base, 0, MEM_RELEASE.0) };
        return None;
    };
    Some((
        base,
        Native::Virtual {
            base: native_base as usize,
        },
    ))
}

/// Places one allocation from the native source the attributes and size select.
fn allocate(requested: usize, attributes: u64, decoded: &Attributes) -> Option<AllocRecord> {
    // The default allocator promises the platform minimum whatever the field asks for.
    let alignment = decoded.required_alignment().max(MIN_ALIGNMENT);
    let (base, native) = if alignment > MIN_ALIGNMENT || requested >= PAGE_ALLOCATION_FLOOR {
        page_allocation(requested, alignment)?
    } else {
        heap_allocation(requested, alignment)?
    };
    Some(AllocRecord {
        base,
        requested,
        alignment,
        attributes,
        native,
    })
}

/// Records one refused call with fixed text and numbers only: no title strings, paths or handles.
fn refuse(function: &'static str, reason: &'static str) {
    tracing::warn!(function, reason, "xmem call refused");
}

/// Refuses a free, counts it for the tests, and reports the documented invalid-parameter error.
/// `function` names the entry point the title actually called, so the trace is accurate.
fn refuse_free(function: &'static str, reason: &'static str) {
    refuse(function, reason);
    #[cfg(test)]
    REFUSED_FREES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: `SetLastError` writes this thread's last-error value only.
    unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
}

/// Records one entry point that is still a counted stub.
fn stub(function: &'static str) {
    tracing::warn!(function, "xmem entry point is a counted stub");
    // SAFETY: `SetLastError` writes this thread's last-error value only.
    unsafe { SetLastError(ERROR_NOT_SUPPORTED) };
}

/// Refuses one working-set statistics call: a counted event with fixed text and numbers only, and
/// the documented failure code. No caller memory is read or written.
fn refuse_working_set(reason: &'static str, error: WIN32_ERROR) -> i32 {
    tracing::warn!(
        function = "XMemGetWorkingSetStatistics",
        reason,
        "xmem working-set statistics call refused"
    );
    #[cfg(test)]
    REFUSED_WORKING_SET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: `SetLastError` writes this thread's last-error value only.
    unsafe { SetLastError(error) };
    0
}

/// The lowest set bit of `value`, or 0 when `value` is 0. A refusal reports the bit the public
/// documentation does not describe, never the whole word.
fn first_bit(value: u32) -> u32 {
    value & value.wrapping_neg()
}

/// Translates `XMemVirtualAlloc`'s allocation type and protection into the host's values and the
/// console-only bits of the request.
///
/// The public `XMemMapPhysicalPages` page names the page modes and `Memory Protection Constants`
/// names the graphics protections. An undocumented bit is refused with that bit, never ignored:
/// the layer does not guess at console flag semantics. The `XMemVirtualAlloc` attribute word is
/// not a parameter here: its numeric values are not publicly documented, so the caller records
/// the word opaquely in [`ConsoleBits`] and this translation never inspects it.
pub(super) fn translate_flags(
    allocation_type: u32,
    protect: u32,
) -> Result<(u32, u32, ConsoleBits), u32> {
    let page_bits = allocation_type & !HOST_ALLOCATION_MASK;
    let page_size = match page_bits {
        0 => None,
        MEM_64K_PAGES => Some(PAGE_SIZE_64KB),
        MEM_2MB_PAGES => Some(PAGE_SIZE_2MB),
        unknown => return Err(first_bit(unknown & !PAGE_MODE_BITS)),
    };

    let unknown = protect & !(HOST_PROTECTION_MASK | GRAPHICS_PROTECTION_MASK);
    if unknown != 0 {
        return Err(first_bit(unknown));
    }
    // A base protection is one value, not a mask: 0x14 sets PAGE_READONLY and PAGE_READWRITE at
    // once and names no single protection `VirtualAlloc` or `MapViewOfFile3` accepts.
    let base = protect & BASE_PROTECTION_MASK;
    if base != 0 && base & base.wrapping_sub(1) != 0 {
        return Err(first_bit(base));
    }
    let graphics = protect & GRAPHICS_PROTECTION_MASK;
    // Write-combine is a cache modifier, not a protection: it is stripped so the title's base
    // access survives (read-only stays read-only, execute stays executable). With no other
    // access asked for, the range is ordinary read-write.
    let cpu = protect & HOST_PROTECTION_MASK & !PAGE_WRITECOMBINE.0;
    let host_protect = if base != 0 {
        cpu
    } else if protect & PAGE_WRITECOMBINE.0 != 0 {
        PAGE_READWRITE.0
    } else if graphics != 0 {
        // The title asked only for GPU access; the CPU may not touch the range.
        PAGE_NOACCESS.0
    } else {
        return Err(first_bit(cpu));
    };

    Ok((
        allocation_type & HOST_ALLOCATION_MASK,
        host_protect,
        ConsoleBits {
            attributes: 0,
            page_size,
            graphics_protect: graphics,
            base_protect: host_protect & BASE_PROTECTION_MASK,
        },
    ))
}

/// The GDK XMem allocation callback, page `XMemAlloc`: `PVOID XMemAlloc(SIZE_T Size, ULONGLONG Attributes)`.
///
/// The title imports no `XMemSetAllocationHooks`, so the callback is the default allocator.
///
/// # Safety
/// As `XMEMALLOC_ROUTINE`: `size` is a request size and `attributes` an `XALLOC_ATTRIBUTES` word.
pub unsafe extern "system" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    // SAFETY: the same contract the default allocator documents.
    unsafe { XMemAllocDefault(size, attributes) }
}

/// The default allocation routine, page `XMemAllocDefault`: `PVOID XMemAllocDefault(SIZE_T, ULONGLONG)`.
///
/// # Safety
/// As `XMEMALLOC_ROUTINE`: `size` is a request size and `attributes` an `XALLOC_ATTRIBUTES` word.
pub unsafe extern "system" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    let decoded = match Attributes::decode(attributes) {
        Ok(decoded) => decoded,
        Err(raw) => {
            tracing::warn!(
                attributes = raw,
                "XMemAllocDefault refused an attributes word with an undocumented field"
            );
            // SAFETY: `SetLastError` writes this thread's last-error value only.
            unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
            return std::ptr::null_mut();
        }
    };

    let requested = size.max(1);
    tracing::debug!(
        size = requested,
        attributes = decoded.raw,
        memory_type = (attributes >> MEMORY_TYPE_SHIFT) & MEMORY_TYPE_MASK,
        allocator_id = (attributes >> ALLOCATOR_ID_SHIFT) & ALLOCATOR_ID_MASK,
        alignment = decoded.alignment,
        page_size = decoded.page_size,
        "XMemAllocDefault"
    );

    let Some(record) = allocate(requested, attributes, &decoded) else {
        refuse("XMemAllocDefault", "the native allocation failed");
        // SAFETY: `SetLastError` writes this thread's last-error value only.
        unsafe { SetLastError(ERROR_NOT_ENOUGH_MEMORY) };
        return std::ptr::null_mut();
    };
    let base = record.base;
    lock_allocations().insert(base, record);
    base as *mut c_void
}

/// The GDK XMem deallocation callback, page `XMemFree`: `VOID XMemFree(PVOID Address, ULONGLONG Attributes)`.
///
/// # Safety
/// As `XMEMFREE_ROUTINE`: `address` is either null or a block this allocator returned with `attributes`. The
/// function validates `address` against the allocation table before it dereferences anything, so an unknown
/// pointer is refused without being read.
pub unsafe extern "system" fn XMemFree(address: *mut c_void, attributes: u64) {
    // SAFETY: the same contract the default deallocator documents.
    unsafe { free_tracked("XMemFree", address, attributes) }
}

/// The default deallocation routine, page `XMemFreeDefault`: `VOID XMemFreeDefault(PVOID, ULONGLONG)`.
///
/// The public page says the address must have been returned by `XMemAllocDefault`; it does not define a free whose
/// attributes differ from the allocation's, so such a free is refused rather than guessed at.
///
/// # Safety
/// As `XMEMFREE_ROUTINE`: `address` is either null or a block this allocator returned with `attributes`. The
/// function validates `address` against the allocation table before it dereferences anything, so an unknown
/// pointer is refused without being read.
pub unsafe extern "system" fn XMemFreeDefault(address: *mut c_void, attributes: u64) {
    // SAFETY: the same contract.
    unsafe { free_tracked("XMemFreeDefault", address, attributes) }
}

/// The shared body of `XMemFree` and `XMemFreeDefault`. `function` names the entry point the
/// title called, so a refusal event does not misreport a call through the GDK alias.
///
/// # Safety
/// As `XMEMFREE_ROUTINE`: `address` is either null or a block this allocator returned with
/// `attributes`. Nothing is read through `address`; it is only a table key.
unsafe fn free_tracked(function: &'static str, address: *mut c_void, attributes: u64) {
    if address.is_null() {
        // A null free is the C no-op; the allocator never returned it.
        return;
    }
    let key = address as usize;
    let mut table = lock_allocations();
    let stored = table.get(&key).map(|record| record.attributes);
    match stored {
        None => {
            drop(table);
            refuse_free(function, "the address was not returned by this allocator");
            return;
        }
        Some(stored) if stored != attributes => {
            drop(table);
            refuse_free(function, "the attributes do not match the allocation");
            return;
        }
        Some(_) => {}
    }
    let Some(record) = table.remove(&key) else {
        drop(table);
        refuse_free(function, "the address was not returned by this allocator");
        return;
    };
    drop(table);

    let released = match record.native {
        Native::Heap { padding } => match (private_heap(), record.base.checked_sub(padding)) {
            (Some(heap), Some(block)) => {
                // SAFETY: the recovered block base is the live block this record was made from, in this process's
                // private heap.
                unsafe {
                    HeapFree(handle(heap), HEAP_FLAGS(0), Some(block as *const c_void)).is_ok()
                }
            }
            _ => false,
        },
        Native::Virtual { base } => {
            // SAFETY: `base` is the whole allocation the registry made for this record; MEM_RELEASE with a zero
            // size releases it, and the registry refuses while a pin holds it.
            unsafe {
                super::title_memory::registry().virtual_free(base as *mut c_void, 0, MEM_RELEASE.0)
                    != 0
            }
        }
    };

    if released {
        tracing::debug!(
            function,
            requested = record.requested,
            alignment = record.alignment,
            native = match record.native {
                Native::Heap { .. } => "heap",
                Native::Virtual { .. } => "virtual",
            },
            "xmem allocation released"
        );
    } else {
        // The native free did not happen, so the allocation is still live: keep it tracked for a later attempt.
        lock_allocations().insert(key, record);
        refuse(function, "the native free failed");
    }
}

/// The public `XMemFlags` word of one `XMemAllocatePhysicalPages` call.
///
/// The word is not the `XALLOC_ATTRIBUTES` layout: the public contract names whole-word requests.
/// `0` and `MEM_64K_PAGES` allocate 64 KiB pages; `XMEM_2MB_CLUSTERS` allocates 2 MiB clusters
/// of 32 such pages. No public page gives the numeric mask `XMemMakeTag` tags use, so any other
/// word is refused instead of guessed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct XMemFlags {
    page_size: usize,
}

impl XMemFlags {
    /// Decodes a physical-page flags word, or returns the undocumented word.
    fn decode(raw: u64) -> Result<XMemFlags, u64> {
        match raw {
            0 | MEM_64K_PAGES_FLAGS => Ok(XMemFlags {
                page_size: PAGE_SIZE_64KB,
            }),
            XMEM_2MB_CLUSTERS => Ok(XMemFlags {
                page_size: PAGE_SIZE_2MB,
            }),
            undocumented => Err(undocumented),
        }
    }
}

/// Creates one page-file-backed section of `bytes`, committed at once, so its pages can be mapped
/// as section views.
fn create_section(bytes: u64) -> Option<OwnedHandle> {
    // SAFETY: `INVALID_HANDLE_VALUE` asks for a page-file-backed section; there are no security
    // attributes, the handle asks for the read, write and execute section access its views need,
    // and `PAGE_READWRITE` with `SEC_COMMIT` is the documented committed read-write shape. The
    // section is unnamed and has no extended parameters.
    let handle = unsafe {
        native::CreateFileMapping2(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            (SECTION_MAP_READ | SECTION_MAP_WRITE | SECTION_MAP_EXECUTE).0,
            PAGE_READWRITE.0,
            SEC_COMMIT.0,
            bytes,
            std::ptr::null(),
            std::ptr::null(),
            0,
        )
    };
    if handle.is_invalid() {
        return None;
    }
    // SAFETY: the native call returned a new section handle this process owns; the returned token
    // is its only owner and closes it with `CloseHandle` on drop.
    Some(unsafe { Owned::new(handle) })
}

/// Allocates contiguous physical pages, page `XMemAllocatePhysicalPages`:
/// `BOOL XMemAllocatePhysicalPages(ULONGLONG XMemFlags, PULONG_PTR NumberOfPages, PULONG_PTR PageArray)`.
///
/// The first parameter is the public `XMemFlags` word, not the `XALLOC_ATTRIBUTES` layout: `0`
/// and `MEM_64K_PAGES` (0x2040_0000) request 64 KiB pages, and `XMEM_2MB_CLUSTERS`
/// (0x2000_0000) requests 2 MiB clusters, one page number per 32 × 64 KiB cluster. The public
/// pages give no numeric mask for `XMemMakeTag` tags, which are OR'd into the same word, so an
/// undocumented word is refused with `ERROR_INVALID_PARAMETER` and a counted event rather than
/// guessed at. One page-file-backed section backs the whole call, sized `NumberOfPages × page
/// size`. `NumberOfPages` is in/out: it is replaced by the number of page numbers written, which
/// can be smaller than the request when the table cannot encode more, and zero on failure.
///
/// Each returned number is opaque, nonzero and unique to this allocation and page index; it
/// carries the table slot and generation, so a forged, freed or reused number is refused.
///
/// # Safety
/// As the public contract: `count` points to a writable page count and `pages` to room for that
/// many numbers.
pub unsafe extern "system" fn XMemAllocatePhysicalPages(
    flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> i32 {
    const FUNCTION: &str = "XMemAllocatePhysicalPages";
    if count.is_null() {
        refuse_physical(FUNCTION, "the page count is null", ERROR_INVALID_PARAMETER);
        return 0;
    }
    // SAFETY: the public contract makes `count` a writable in/out page count.
    let requested = unsafe { count.read() };
    let refuse = |reason: &'static str, error: WIN32_ERROR| {
        // SAFETY: `count` is non-null and writable per the public contract.
        unsafe { count.write(0) };
        refuse_physical(FUNCTION, reason, error);
        0
    };
    if requested == 0 {
        return 1;
    }
    if pages.is_null() {
        return refuse("the page array is null", ERROR_INVALID_PARAMETER);
    }
    let flags = match XMemFlags::decode(flags) {
        Ok(flags) => flags,
        Err(undocumented) => {
            // SAFETY: `count` is non-null and writable per the public contract.
            unsafe { count.write(0) };
            refuse_physical_flags(FUNCTION, undocumented);
            return 0;
        }
    };
    let requested = requested.min(MAX_PAGES_PER_ALLOCATION);
    let bytes = match u64::try_from(requested)
        .ok()
        .and_then(|requested| requested.checked_mul(flags.page_size as u64))
    {
        Some(bytes) if bytes != 0 => bytes,
        _ => {
            return refuse(
                "the physical-page allocation size overflows",
                ERROR_INVALID_PARAMETER,
            );
        }
    };
    let Some(section) = create_section(bytes) else {
        // Capture the native error before the refusal logging and the count write can change it.
        // SAFETY: reading this thread's last-error code.
        let native = unsafe { GetLastError() };
        record_refusal(FUNCTION, "the native section creation failed");
        // SAFETY: `count` is non-null and writable per the public contract.
        unsafe { count.write(0) };
        // SAFETY: `SetLastError` writes this thread's last-error value only; the caller sees the
        // error `CreateFileMapping2` reported, not whatever tracing or the write left behind.
        unsafe { SetLastError(native) };
        return 0;
    };
    let mut table = lock_physical_pages();
    let Some(id) = take_slot(&mut table) else {
        drop(table);
        drop(section);
        return refuse("the physical-page table is full", ERROR_NOT_ENOUGH_MEMORY);
    };
    let generation = table.generations[id as usize] & (PAGE_GENERATION_MASK as u32);
    table.slots[id as usize] = Some(PhysicalAlloc {
        section,
        pages: requested,
        page_size: flags.page_size,
        mapped: 0,
        generation,
    });
    table.live[id as usize] = vec![true; requested];
    table.mapped_pages[id as usize] = vec![0; requested];
    table.remaining[id as usize] = requested;
    // SAFETY: the public contract makes `pages` writable for the requested count, and `requested`
    // is at most the count read above.
    unsafe {
        for (index, page) in std::slice::from_raw_parts_mut(pages, requested)
            .iter_mut()
            .enumerate()
        {
            *page = encode(id, generation, index as u32) as usize;
        }
        count.write(requested);
    }
    drop(table);
    tracing::debug!(
        id,
        generation,
        pages = requested,
        page_size = flags.page_size,
        "XMemAllocatePhysicalPages"
    );
    1
}

/// Releases physical pages, page `XMemFreePhysicalPages`:
/// `BOOL XMemFreePhysicalPages(ULONG_PTR NumberOfPages, PULONG_PTR PageArray)`.
///
/// The call frees pages by number and is all-or-nothing on this ABI: a named page that is still
/// mapped refuses the whole call with `ERROR_BUSY`, and a forged, stale, already-freed or
/// repeated number refuses it with `ERROR_INVALID_PARAMETER`, in both cases without freeing any
/// page. The section stays open until its last page is freed; that free removes the table entry
/// and increments the slot generation, so every page number of the old allocation is stale. The
/// public page's in/out `NumberOfPages` cannot be updated through this by-value signature, so a
/// refusal frees nothing and reports `FALSE`.
///
/// # Safety
/// As the public contract: `pages` points to `count` page numbers previously returned by
/// [`XMemAllocatePhysicalPages`].
pub unsafe extern "system" fn XMemFreePhysicalPages(count: usize, pages: *mut usize) -> i32 {
    const FUNCTION: &str = "XMemFreePhysicalPages";
    if count == 0 {
        return 1;
    }
    if pages.is_null() {
        refuse_physical(FUNCTION, "the page array is null", ERROR_INVALID_PARAMETER);
        return 0;
    }
    // SAFETY: the public contract makes `pages` a readable array of `count` page numbers.
    let numbers = unsafe { std::slice::from_raw_parts(pages, count) };
    let mut sorted = Vec::with_capacity(count);
    sorted.extend_from_slice(numbers);
    sorted.sort_unstable();
    if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
        refuse_physical(
            FUNCTION,
            "a page number is repeated",
            ERROR_INVALID_PARAMETER,
        );
        return 0;
    }
    let mut table = lock_physical_pages();
    let mut found = Vec::with_capacity(count);
    for &page in &sorted {
        match check_page(&table, page as u64) {
            PageCheck::Live { id, index } => found.push((id, index)),
            PageCheck::Mapped => {
                drop(table);
                refuse_physical(FUNCTION, "a named page is still mapped", ERROR_BUSY);
                return 0;
            }
            PageCheck::Refused => {
                drop(table);
                refuse_physical(
                    FUNCTION,
                    "a page number is forged, stale or already freed",
                    ERROR_INVALID_PARAMETER,
                );
                return 0;
            }
        }
    }
    // Every page was validated under this lock, so this pass cannot fail.
    let mut touched = Vec::with_capacity(found.len());
    for (id, index) in found {
        table.live[id as usize][index as usize] = false;
        table.remaining[id as usize] = table.remaining[id as usize].saturating_sub(1);
        touched.push(id);
    }
    touched.sort_unstable();
    touched.dedup();
    let mut closed = Vec::new();
    for id in touched {
        let index = id as usize;
        if table.remaining[index] == 0
            && let Some(allocation) = table.slots[index].take()
        {
            table.generations[index] =
                allocation.generation.wrapping_add(1) & (PAGE_GENERATION_MASK as u32);
            table.live[index].clear();
            table.remaining[index] = 0;
            table.free.push_back(id);
            closed.push(allocation);
        }
    }
    drop(table);
    for allocation in &closed {
        tracing::debug!(
            generation = allocation.generation,
            pages = allocation.pages,
            page_size = allocation.page_size,
            "XMemFreePhysicalPages released a section"
        );
    }
    // The removed `PhysicalAlloc` owners drop here, after the table lock, closing their sections.
    1
}

/// Reports working-set statistics, page `XMemGetWorkingSetStatistics`:
/// `BOOL XMemGetWorkingSetStatistics(DWORD WorkingSetFlags, PXMEM_WORKING_SET_STATISTICS Statistics)`.
///
/// The public page documents the call and the `XMEM_WORKING_SET_*` flag names, but the linked
/// `XMEM_WORKING_SET_STATISTICS` structure page is authorization-restricted on both
/// learn.microsoft.com and docs.xbox.com: no public page gives the structure's fields, their
/// order or its size. Writing a guessed layout into the title's buffer would hand it invented
/// numbers, so the function refuses instead of guessing. A null `statistics` is the documented
/// invalid-parameter refusal; any other call reports `ERROR_NOT_SUPPORTED` and leaves the
/// caller's buffer provably untouched, since it never writes through `statistics`.
///
/// # Safety
/// As the public contract: `statistics` is null or points to writable storage for the structure.
/// The call never dereferences it.
pub unsafe extern "system" fn XMemGetWorkingSetStatistics(
    _flags: u32,
    statistics: *mut c_void,
) -> i32 {
    if statistics.is_null() {
        return refuse_working_set("the statistics pointer is null", ERROR_INVALID_PARAMETER);
    }
    refuse_working_set(
        "the XMEM_WORKING_SET_STATISTICS structure is not publicly documented",
        ERROR_NOT_SUPPORTED,
    )
}

/// Reports whether tools memory is available, page `XMemIsToolsMemAvailable`: `BOOL XMemIsToolsMemAvailable(void)`.
///
/// The public page says the answer is `TRUE` only in profiling mode with tools memory present;
/// a PC host has no tools partition, so the documented retail answer is `FALSE`.
///
/// # Safety
/// The function takes no arguments and touches no caller memory.
pub unsafe extern "system" fn XMemIsToolsMemAvailable() -> i32 {
    tracing::warn!(
        function = "XMemIsToolsMemAvailable",
        "xmem tools memory is unavailable on the host"
    );
    #[cfg(test)]
    TOOLS_MEMORY_CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    0
}

/// Maps physical pages into a reservation, page `XMemMapPhysicalPages`:
/// `PVOID XMemMapPhysicalPages(PVOID VirtualAddress, ULONG_PTR NumberOfPages, PULONG_PTR PageArray)`.
///
/// The address must be a 64 KiB placeholder reserved through `XMemVirtualAlloc` with
/// `MEM_RESERVE` and `MEM_64K_PAGES`. A non-null page array names live page numbers from one
/// physical-page allocation; they must be one contiguous run, which maps as one section view,
/// so several calls over the same pages alias. The mapped range must be an unmapped placeholder:
/// a range a view already covers is refused with `ERROR_INVALID_PARAMETER` instead of being
/// replaced. The public page says already-mapped pages are unmapped first; this layer refuses
/// so two concurrent maps of one placeholder cannot both succeed (Review Focus 1's
/// exactly-one-winner rule), and the first title observation must confirm the title never
/// remaps without unmapping. A placeholder reserved with an executable base protection is
/// refused with `ERROR_NOT_SUPPORTED` before it is split: the section is created
/// `PAGE_READWRITE`, so such a view would fail natively, and executable physical-page views are
/// deferred with the executable section shape. A null page array unmaps the view at `address`:
/// `address` must be the exact view base and `NumberOfPages × 64 KiB` must equal the view's
/// length, or the call is refused with `ERROR_INVALID_PARAMETER`. The return value is the
/// mapped address, or null with the native error on failure.
///
/// # Safety
/// As the public contract: `address` is null or a range reserved through `XMemVirtualAlloc`, and
/// `pages` points to `count` page numbers or is null to unmap.
pub unsafe extern "system" fn XMemMapPhysicalPages(
    address: *mut c_void,
    count: usize,
    pages: *mut usize,
) -> *mut c_void {
    const FUNCTION: &str = "XMemMapPhysicalPages";
    let base = address as usize;
    if address.is_null() || base & (PAGE_SIZE_64KB - 1) != 0 {
        refuse_physical(
            FUNCTION,
            "the virtual address is null or not 64 KiB-aligned",
            ERROR_INVALID_PARAMETER,
        );
        return std::ptr::null_mut();
    }

    let mut table = lock_physical_pages();
    if pages.is_null() {
        let registry = super::title_memory::registry();
        let Some((view_base, view_len)) = registry.view_covering(base) else {
            drop(table);
            refuse_physical(
                FUNCTION,
                "the address has no mapped view to unmap",
                ERROR_INVALID_PARAMETER,
            );
            return std::ptr::null_mut();
        };
        let Some(requested) = count.checked_mul(PAGE_SIZE_64KB) else {
            drop(table);
            refuse_physical(
                FUNCTION,
                "the unmap size overflows",
                ERROR_INVALID_PARAMETER,
            );
            return std::ptr::null_mut();
        };
        if view_base != base || requested != view_len {
            drop(table);
            refuse_physical(
                FUNCTION,
                "the page count does not match the mapped view",
                ERROR_INVALID_PARAMETER,
            );
            return std::ptr::null_mut();
        }
        return match unmap_view_locked(&mut table, base, view_len) {
            Ok(()) => {
                drop(table);
                tracing::debug!(address = base, "XMemMapPhysicalPages unmapped a view");
                address
            }
            Err(error) => {
                drop(table);
                refuse_physical(FUNCTION, "the native unmap failed", WIN32_ERROR(error));
                std::ptr::null_mut()
            }
        };
    }

    if count == 0 {
        drop(table);
        return address;
    }
    // SAFETY: the public contract makes `pages` a readable array of `count` page numbers.
    let numbers = unsafe { std::slice::from_raw_parts(pages, count) };
    let Some(first) = live_page(&table, numbers[0] as u64) else {
        drop(table);
        refuse_physical(
            FUNCTION,
            "a page number is forged, stale or already freed",
            ERROR_INVALID_PARAMETER,
        );
        return std::ptr::null_mut();
    };
    if first.page_size != PAGE_SIZE_64KB {
        drop(table);
        refuse_physical(
            FUNCTION,
            "2 MiB clusters need a 2 MiB reservation, which this layer does not create",
            ERROR_NOT_SUPPORTED,
        );
        return std::ptr::null_mut();
    }
    for (index, &page) in numbers.iter().enumerate() {
        let Some(live) = live_page(&table, page as u64) else {
            drop(table);
            refuse_physical(
                FUNCTION,
                "a page number is forged, stale or already freed",
                ERROR_INVALID_PARAMETER,
            );
            return std::ptr::null_mut();
        };
        if live.id != first.id
            || live.generation != first.generation
            || live.page_size != first.page_size
            || live.index != first.index.wrapping_add(index as u32)
        {
            drop(table);
            refuse_physical(
                FUNCTION,
                "the page array is not one contiguous run of one allocation",
                ERROR_INVALID_PARAMETER,
            );
            return std::ptr::null_mut();
        }
    }
    match map_run_locked(&mut table, base, first, count) {
        Ok(()) => {
            drop(table);
            tracing::debug!(
                address = base,
                pages = count,
                offset = u64::from(first.index) * PAGE_SIZE_64KB as u64,
                "XMemMapPhysicalPages"
            );
            address
        }
        Err(error) => {
            drop(table);
            refuse_physical(
                FUNCTION,
                "the section view was not mapped",
                WIN32_ERROR(error),
            );
            std::ptr::null_mut()
        }
    }
}

/// Validates one scatter run's placeholder coverage before any run is mapped: the range must sit
/// in one placeholder whose base protection is not executable. Returns the refusal and its reason
/// for the caller's counted event.
fn check_run(address: usize, pages: usize) -> Result<(), (u32, &'static str)> {
    let Some(len) = pages.checked_mul(PAGE_SIZE_64KB) else {
        return Err((ERROR_INVALID_PARAMETER.0, "the run size overflows"));
    };
    let Some(end) = address.checked_add(len) else {
        return Err((ERROR_INVALID_PARAMETER.0, "the run size overflows"));
    };
    let Some(protect) = super::title_memory::registry().placeholder_coverage(address, end) else {
        return Err((
            ERROR_INVALID_PARAMETER.0,
            "a run does not sit in one placeholder reservation",
        ));
    };
    if super::title_memory::executable_base(protect) {
        return Err((
            ERROR_NOT_SUPPORTED.0,
            "an executable placeholder cannot be mapped",
        ));
    }
    Ok(())
}

/// Maps one physical page per address, page `XMemMapPhysicalPagesScatter`:
/// `BOOL XMemMapPhysicalPagesScatter(PVOID *VirtualAddressArray, ULONG_PTR NumberOfPages, PULONG_PTR PageArray)`.
///
/// The arrays are parallel. A non-null page array maps each address to its page; consecutive
/// pages landing on consecutive addresses map as one section view, so `[0, 1, 4, 5]` becomes two
/// views. Every non-zero page number is validated before any mapping. A map run that no
/// placeholder covers, and that no earlier zero entry of this call unmaps, is refused before any
/// native call. A run that depends on an earlier zero entry of the same call is validated when it
/// maps, and a refusal there leaves the earlier runs of the call mapped; so can a native map
/// failure, which is the partial-failure shape of the underlying `MapViewOfFile3` call.
/// Overlapping runs in one call are invalid title input and fail the second run's coverage check.
/// A zero entry unmaps the whole view containing that address, and a null page array unmaps every
/// address's view; a multi-page view is never split to unmap one page of it. That whole-view
/// behaviour is a known deviation from a partial unmap, flagged for the first title observation. A
/// placeholder whose recorded base protection grants execute access is refused with
/// `ERROR_NOT_SUPPORTED`, as in `XMemMapPhysicalPages`. The function returns `TRUE` on success and
/// `FALSE` with the native error on failure.
///
/// # Safety
/// As the public contract: `addresses` points to `count` reserved addresses and `pages` to
/// `count` page numbers or is null to unmap them all.
pub unsafe extern "system" fn XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    count: usize,
    pages: *mut usize,
) -> i32 {
    const FUNCTION: &str = "XMemMapPhysicalPagesScatter";
    if addresses.is_null() {
        refuse_physical(
            FUNCTION,
            "the address array is null",
            ERROR_INVALID_PARAMETER,
        );
        return 0;
    }
    if count == 0 {
        return 1;
    }
    // SAFETY: the public contract makes `addresses` a readable array of `count` addresses.
    let addresses = unsafe { std::slice::from_raw_parts(addresses, count) };
    let mut table = lock_physical_pages();
    if pages.is_null() {
        for &address in addresses {
            let Some(address) = aligned_address(address) else {
                drop(table);
                refuse_physical(
                    FUNCTION,
                    "an address is null or not 64 KiB-aligned",
                    ERROR_INVALID_PARAMETER,
                );
                return 0;
            };
            if let Some((view_base, view_len)) =
                super::title_memory::registry().view_covering(address)
                && let Err(error) = unmap_view_locked(&mut table, view_base, view_len)
            {
                drop(table);
                refuse_physical(FUNCTION, "the native unmap failed", WIN32_ERROR(error));
                return 0;
            }
        }
        drop(table);
        tracing::debug!(count, "XMemMapPhysicalPagesScatter unmapped");
        return 1;
    }

    // SAFETY: the public contract makes `pages` a readable array of `count` page numbers.
    let pages = unsafe { std::slice::from_raw_parts(pages, count) };
    let mut live: Vec<Option<LivePage>> = Vec::with_capacity(count);
    for (address, &page) in addresses.iter().zip(pages) {
        if aligned_address(*address).is_none() {
            drop(table);
            refuse_physical(
                FUNCTION,
                "an address is null or not 64 KiB-aligned",
                ERROR_INVALID_PARAMETER,
            );
            return 0;
        }
        if page == 0 {
            live.push(None);
            continue;
        }
        let Some(page) = live_page(&table, page as u64) else {
            drop(table);
            refuse_physical(
                FUNCTION,
                "a page number is forged, stale or already freed",
                ERROR_INVALID_PARAMETER,
            );
            return 0;
        };
        if page.page_size != PAGE_SIZE_64KB {
            drop(table);
            refuse_physical(
                FUNCTION,
                "2 MiB clusters need a 2 MiB reservation, which this layer does not create",
                ERROR_NOT_SUPPORTED,
            );
            return 0;
        }
        live.push(Some(page));
    }

    // The runs are computed first and every map run is validated before any native call. A run
    // that no placeholder covers, and that no earlier zero entry of this call unmaps, is refused
    // before any native call. A run that depends on an earlier zero entry is validated when it
    // maps, which `map_section` re-checks under the mutations lock; a refusal there leaves the
    // earlier runs of the call mapped. Overlapping runs in one call (for example the same address
    // twice with two pages) are invalid title input: the second run fails `map_section`'s
    // coverage check and the call returns `FALSE` with the first run left mapped.
    let mut runs: Vec<(usize, usize, LivePage)> = Vec::new();
    let mut run_firsts: Vec<usize> = Vec::new();
    let mut index = 0;
    while index < count {
        let Some(first) = live[index] else {
            index += 1;
            continue;
        };
        let mut run_end = index + 1;
        while run_end < count {
            let Some(next) = live[run_end] else { break };
            let Some(previous) = live[run_end - 1] else {
                break;
            };
            let consecutive_pages = previous.index.checked_add(1) == Some(next.index);
            let consecutive_addresses = (addresses[run_end - 1] as usize)
                .checked_add(PAGE_SIZE_64KB)
                == Some(addresses[run_end] as usize);
            if next.id != first.id
                || next.generation != first.generation
                || next.page_size != first.page_size
                || !consecutive_pages
                || !consecutive_addresses
            {
                break;
            }
            run_end += 1;
        }
        run_firsts.push(index);
        runs.push((addresses[index] as usize, run_end - index, first));
        index = run_end;
    }
    // The views the zero entries before each run will unmap, so a run that maps into one of them
    // is validated against the state the call itself leaves rather than the state it found.
    let mut earlier_views: Vec<(usize, usize)> = Vec::new();
    let mut zero_index = 0;
    for (run_number, &(address, run_pages, _)) in runs.iter().enumerate() {
        let first_index = run_firsts[run_number];
        while zero_index < first_index {
            if live[zero_index].is_none()
                && let Some(view) =
                    super::title_memory::registry().view_covering(addresses[zero_index] as usize)
            {
                earlier_views.push(view);
            }
            zero_index += 1;
        }
        let refusal = match check_run(address, run_pages) {
            Ok(()) => continue,
            Err(refusal) => refusal,
        };
        let Some(len) = run_pages.checked_mul(PAGE_SIZE_64KB) else {
            drop(table);
            refuse_physical(FUNCTION, refusal.1, WIN32_ERROR(refusal.0));
            return 0;
        };
        // An overflowing run is one of `check_run`'s refusals, so the fallback below must not
        // compute `address + len` unchecked: this code runs precisely when validation failed.
        let Some(run_end) = address.checked_add(len) else {
            drop(table);
            refuse_physical(FUNCTION, refusal.1, WIN32_ERROR(refusal.0));
            return 0;
        };
        // `view_base + view_len` cannot overflow: both come from a registered view entry, whose
        // extent was itself checked when it was mapped.
        let inside_an_unmapped_view = earlier_views
            .iter()
            .any(|&(view_base, view_len)| view_base <= address && run_end <= view_base + view_len);
        if !inside_an_unmapped_view {
            drop(table);
            refuse_physical(FUNCTION, refusal.1, WIN32_ERROR(refusal.0));
            return 0;
        }
    }

    // Zero entries and map runs execute in array order. A run that depends on an earlier zero
    // entry was accepted in phase 1 because it lies in that entry's view, and `map_section` checks
    // it again when it maps.
    let mut next_run = 0;
    index = 0;
    while index < count {
        let address = addresses[index] as usize;
        if live[index].is_none() {
            if let Some((view_base, view_len)) =
                super::title_memory::registry().view_covering(address)
                && let Err(error) = unmap_view_locked(&mut table, view_base, view_len)
            {
                drop(table);
                refuse_physical(FUNCTION, "the native unmap failed", WIN32_ERROR(error));
                return 0;
            }
            index += 1;
            continue;
        }

        let &(run_address, run_pages, first) = &runs[next_run];
        next_run += 1;
        if let Err(error) = map_run_locked(&mut table, run_address, first, run_pages) {
            drop(table);
            refuse_physical(
                FUNCTION,
                "the section view was not mapped",
                WIN32_ERROR(error),
            );
            return 0;
        }
        index += run_pages;
    }
    drop(table);
    tracing::debug!(count, "XMemMapPhysicalPagesScatter");
    1
}

/// The address as a `usize` when it is non-null and 64 KiB-aligned.
fn aligned_address(address: *mut c_void) -> Option<usize> {
    let address = address as usize;
    (address != 0 && address & (PAGE_SIZE_64KB - 1) == 0).then_some(address)
}

/// Moves memory between title and system, page `XMemTransferMemory`. The public page is
/// authorization-restricted, so neither its parameter layout nor its success conditions are
/// publicly specified; the function refuses rather than guessing. Both arguments are scalars the
/// stub never reads, and the parameter names are placeholders.
///
/// # Safety
/// The function takes only scalar arguments and touches no caller memory.
pub unsafe extern "system" fn XMemTransferMemory(_direction: u32, _size: usize) -> i32 {
    stub("XMemTransferMemory");
    #[cfg(test)]
    REFUSED_TRANSFER_MEMORY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    0
}

/// The GDK virtual-allocation entry, page `XMemVirtualAlloc`:
/// `PVOID XMemVirtualAlloc(PVOID Address, SIZE_T Size, DWORD AllocationType, ULONGLONG XMemFlags, DWORD Protect)`.
///
/// The five-argument shape is the one the public `XMemMapPhysicalPages` page uses in its example.
/// The 64-bit attribute word is recorded opaquely: the public pages name the `XMEM_*` attributes
/// but not their numeric values, so no bit of the word is interpreted, used to reject the call or
/// used to change the host allocation. A physical-page reservation is selected by the documented
/// structure alone: `MEM_RESERVE` without `MEM_COMMIT` under the 64 KiB page mode, the shape the
/// public `XMemMapPhysicalPages` page requires for a mappable reservation.
///
/// # Safety
/// As `XMemVirtualAlloc`: `address` is null or a free/committed range, `size` a region size, and the type,
/// flags and protection are documented console values.
pub unsafe extern "system" fn XMemVirtualAlloc(
    address: *mut c_void,
    size: usize,
    allocation_type: u32,
    attributes: u64,
    protect: u32,
) -> *mut c_void {
    let (host_type, host_protect, mut console) = match translate_flags(allocation_type, protect) {
        Ok(flags) => flags,
        Err(bit) => {
            tracing::warn!(
                allocation_type,
                protect,
                bit,
                "XMemVirtualAlloc refused an undocumented flag bit or an invalid protection combination"
            );
            // SAFETY: `SetLastError` writes this thread's last-error value only.
            unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
            return std::ptr::null_mut();
        }
    };
    // The attribute word is opaque: recorded verbatim, never interpreted.
    console.attributes = attributes;

    // The host cannot promise a 2 MiB-aligned reservation through this path, and a misaligned
    // one would silently break the physical-page contract.
    if console.page_size == Some(PAGE_SIZE_2MB) {
        #[cfg(test)]
        REFUSED_2MB_PAGES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!(
            size,
            allocation_type,
            "XMemVirtualAlloc refused the 2 MiB page mode"
        );
        // SAFETY: `SetLastError` writes this thread's last-error value only.
        unsafe { SetLastError(ERROR_NOT_SUPPORTED) };
        return std::ptr::null_mut();
    }

    // `XMemMapPhysicalPages` documents that a mappable reservation is reserved without being
    // committed, at the 64 KiB page size. No attribute bit selects or refuses it.
    if host_type == MEM_RESERVE.0 && console.page_size == Some(PAGE_SIZE_64KB) {
        // SAFETY: the caller upholds `XMemVirtualAlloc`'s contract; the registry validates the
        // placeholder shape against a live pin before its native call and frees a native
        // reservation it cannot register.
        let reserved = unsafe {
            super::title_memory::registry().reserve_placeholder_with_console(address, size, console)
        };
        if !reserved.is_null() {
            tracing::debug!(
                size,
                page_size = PAGE_SIZE_64KB,
                "XMemVirtualAlloc reserved a physical-page placeholder"
            );
        }
        return reserved;
    }

    // SAFETY: the caller upholds `XMemVirtualAlloc`'s contract; the registry forwards the host
    // values to `VirtualAlloc` and records the whole allocation and its console metadata.
    let allocated = unsafe {
        super::title_memory::registry().virtual_alloc_with_console(
            address,
            size,
            host_type,
            host_protect,
            console,
        )
    };
    if !allocated.is_null()
        && console.page_size == Some(PAGE_SIZE_64KB)
        && allocated as usize & (PAGE_SIZE_64KB - 1) != 0
    {
        // SAFETY: `allocated` is the allocation just created and no pin can hold it yet.
        unsafe { super::title_memory::registry().virtual_free(allocated, 0, MEM_RELEASE.0) };
        tracing::warn!(
            size,
            "XMemVirtualAlloc refused an allocation the host did not 64 KiB-align"
        );
        // SAFETY: `SetLastError` writes this thread's last-error value only.
        unsafe { SetLastError(ERROR_NOT_SUPPORTED) };
        return std::ptr::null_mut();
    }
    allocated
}

mod native {
    use std::ffi::c_void;

    use windows::Win32::Foundation::HANDLE;

    // `CreateFileMapping2` is not bound by the `windows` features this crate enables (its
    // `SECURITY_ATTRIBUTES` parameter would need `Win32_Security`), so the call is declared here
    // with the same kernelbase.dll export and x64 signature.
    windows::core::link!("kernelbase.dll" "system" fn CreateFileMapping2(
        file: HANDLE,
        security_attributes: *const c_void,
        desired_access: u32,
        page_protection: u32,
        allocation_attributes: u32,
        maximum_size: u64,
        name: *const u16,
        extended_parameters: *const c_void,
        parameter_count: u32,
    ) -> HANDLE);
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;
    use std::sync::mpsc;
    use std::sync::{Arc, Barrier, Mutex};
    use std::thread;
    use std::time::Duration;

    use emax_core::TitleVa;
    use emax_gpu::memory::Backing;
    use windows::Win32::Foundation::{
        ERROR_BUSY, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
        GetHandleInformation, GetLastError,
    };
    use windows::Win32::System::Memory::{
        MEMORY_BASIC_INFORMATION, PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_GUARD, PAGE_NOCACHE, PAGE_READONLY, VIRTUAL_ALLOCATION_TYPE, VirtualAlloc,
        VirtualFree, VirtualQuery,
    };

    use super::*;

    /// Ordinary `XMemAllocDefault` attributes: no object type, default alignment, heap memory, allocator id 0.
    fn plain() -> u64 {
        attributes(0, 0, 0, 0, 0)
    }

    /// Builds a documented `XALLOC_ATTRIBUTES` word from its field values.
    fn attributes(
        object_type: u64,
        page_size: u64,
        allocator_id: u64,
        alignment: u64,
        memory_type: u64,
    ) -> u64 {
        (object_type & 0x3fff)
            | (page_size & PAGE_SIZE_MASK) << PAGE_SIZE_SHIFT
            | (allocator_id & ALLOCATOR_ID_MASK) << ALLOCATOR_ID_SHIFT
            | (alignment & ALIGNMENT_MASK) << ALIGNMENT_SHIFT
            | (memory_type & MEMORY_TYPE_MASK) << MEMORY_TYPE_SHIFT
    }

    fn tracked(address: *mut c_void) -> bool {
        lock_allocations().contains_key(&(address as usize))
    }

    fn live_allocations() -> usize {
        lock_allocations().len()
    }

    fn refused_frees() -> usize {
        REFUSED_FREES.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn refused_2mb_pages() -> usize {
        REFUSED_2MB_PAGES.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[test]
    fn attributes_decode_documented_fields() {
        // The documented alignment values: the default field and the named powers of two from 4 B to 64 KiB.
        for (field, expected) in [
            (0u64, 16usize),
            (2, 4),
            (3, 8),
            (4, 16),
            (5, 32),
            (6, 64),
            (7, 128),
            (8, 256),
            (9, 512),
            (10, 1024),
            (11, 2048),
            (12, 4096),
            (13, 8192),
            (14, 16_384),
            (15, 32_768),
            (16, 65_536),
        ] {
            let raw = attributes(0, 0, 0, field, 0);
            let decoded = Attributes::decode(raw).expect("a documented alignment decodes");
            assert_eq!(decoded.alignment, expected, "alignment field {field}");
            assert_eq!(decoded.page_size, PAGE_SIZE_4KB, "alignment field {field}");
            assert_eq!(decoded.raw, raw, "the word is preserved");
        }

        for (field, expected) in [
            (0u64, PAGE_SIZE_4KB),
            (1, PAGE_SIZE_64KB),
            (2, PAGE_SIZE_4MB),
        ] {
            let raw = attributes(0, field, 0xa5, 4, 0);
            let decoded = Attributes::decode(raw).expect("a documented page size decodes");
            assert_eq!(decoded.page_size, expected, "page-size field {field}");
            assert_eq!(
                decoded.alignment, 16,
                "alignment is independent of page size"
            );
        }

        // Documented memory types and every allocator id are carried through, not acted on.
        for memory_type in 0..=9 {
            let raw = attributes(0x1234, 1, 0xee, 6, memory_type);
            let decoded = Attributes::decode(raw).expect("a documented memory type decodes");
            assert_eq!(decoded.raw, raw, "memory type {memory_type}");
        }

        // A page-size field of 3, a memory type past the documented set, or a reserved bit is refused with the
        // whole word so the event carries it.
        for raw in [
            attributes(0, 3, 0, 4, 0),
            attributes(0, 0, 0, 4, 10),
            attributes(0, 0, 0, 4, 15),
            1u64 << RESERVED_SHIFT,
            u64::MAX,
        ] {
            assert_eq!(Attributes::decode(raw), Err(raw), "{raw:#x} is refused");
        }
    }

    #[test]
    fn alloc_default_honours_alignment() {
        for (field, alignment) in [
            (2u64, 4usize),
            (3, 8),
            (4, 16),
            (5, 32),
            (6, 64),
            (7, 128),
            (8, 256),
            (9, 512),
            (10, 1024),
            (11, 2048),
            (12, 4096),
            (13, 8192),
            (14, 16_384),
            (15, 32_768),
            (16, 65_536),
        ] {
            let raw = attributes(0, 0, 0, field, 0);
            // SAFETY: a plain allocation request with a documented attributes word.
            let address = unsafe { XMemAllocDefault(64, raw) };
            assert!(
                !address.is_null(),
                "a 64-byte allocation with alignment {alignment} succeeds"
            );
            assert_eq!(
                address as usize % alignment,
                0,
                "the address honours alignment {alignment}"
            );
            // SAFETY: the allocation is 64 bytes and writable.
            unsafe {
                address.cast::<u8>().write(0x5a);
                address.cast::<u8>().add(63).write(0xa5);
                assert_eq!(address.cast::<u8>().read(), 0x5a);
                assert_eq!(address.cast::<u8>().add(63).read(), 0xa5);
            }
            assert!(tracked(address), "the allocation is recorded");
            // SAFETY: the same block and the same attributes.
            unsafe { XMemFreeDefault(address, raw) };
            assert!(!tracked(address), "the allocation is freed");
        }

        // The page-size field is honoured too: a 64 KiB page allocation lands on a 64 KiB boundary even when the
        // alignment field only asks for 16 bytes.
        let raw = attributes(0, 1, 0, 4, 0);
        // SAFETY: a plain allocation request with a documented attributes word.
        let address = unsafe { XMemAllocDefault(64, raw) };
        assert!(!address.is_null(), "a 64 KiB page allocation succeeds");
        assert_eq!(address as usize % PAGE_SIZE_64KB, 0);
        // SAFETY: the same block and the same attributes.
        unsafe { XMemFreeDefault(address, raw) };
    }

    #[test]
    fn free_default_refuses_unknown_pointers() {
        let local = 0u64;
        let before = refused_frees();
        // SAFETY: `local` is a live stack address; the call must refuse without touching it.
        unsafe { XMemFreeDefault((&local as *const u64).cast_mut().cast(), plain()) };
        assert_eq!(
            refused_frees(),
            before + 1,
            "a stack address is refused with a counted event"
        );
        assert_eq!(local, 0, "the stack word is untouched");

        // SAFETY: a plain allocation request with a documented attributes word.
        let address = unsafe { XMemAllocDefault(64, plain()) };
        assert!(!address.is_null(), "the control allocation succeeds");
        assert!(tracked(address));

        // A pointer 16 bytes past the returned address is a different address the allocator never returned.
        // SAFETY: the offset stays inside the 64-byte allocation; the free must refuse and keep the block.
        let offset = unsafe { address.cast::<u8>().add(16).cast::<c_void>() };
        let before = refused_frees();
        // SAFETY: `offset` names no returned block, so the call only records a refusal.
        unsafe { XMemFreeDefault(offset, plain()) };
        assert_eq!(refused_frees(), before + 1, "the offset pointer is refused");
        assert!(tracked(address), "the real allocation is still live");

        // The block is still freeable with its own address and attributes.
        // SAFETY: the block and attributes are the ones the allocation was made with.
        unsafe { XMemFreeDefault(address, plain()) };
        assert!(!tracked(address), "the real allocation frees");

        let before = refused_frees();
        // SAFETY: the block was already freed, so this is an unknown pointer and is refused.
        unsafe { XMemFreeDefault(address, plain()) };
        assert_eq!(refused_frees(), before + 1, "a second free is refused");
    }

    #[test]
    fn alloc_and_free_roundtrip() {
        // A small allocation records its native source and attributes and frees through the default pair.
        let small_attributes = attributes(0, 0, 0x42, 4, 0);
        // SAFETY: a plain allocation request with a documented attributes word.
        let small = unsafe { XMemAllocDefault(100, small_attributes) };
        assert!(!small.is_null());
        assert!(tracked(small));
        // SAFETY: the allocation is writable for 100 bytes.
        unsafe {
            small.cast::<u8>().write(0x11);
            small.cast::<u8>().add(99).write(0x22);
        }
        // A free whose attributes differ from the allocation's is refused and leaves the allocation live.
        let mismatched = attributes(0, 0, 0x42, 4, 1);
        let before = refused_frees();
        // SAFETY: the pointer is live; the attributes deliberately differ.
        unsafe { XMemFreeDefault(small, mismatched) };
        assert_eq!(refused_frees(), before + 1, "a mismatched free is refused");
        assert!(tracked(small), "the mismatched free does not release");
        // SAFETY: the matching attributes and the live block.
        unsafe { XMemFreeDefault(small, small_attributes) };
        assert!(!tracked(small));

        // An allocation of 64 KiB or more is a page allocation and frees through the GDK pair.
        // SAFETY: a plain allocation request with a documented attributes word.
        let large = unsafe { XMemAlloc(PAGE_ALLOCATION_FLOOR, plain()) };
        assert!(!large.is_null(), "a 64 KiB allocation succeeds");
        assert!(tracked(large));
        // SAFETY: the allocation is writable for 64 KiB.
        unsafe {
            large.cast::<u8>().write(0x33);
            large
                .cast::<u8>()
                .add(PAGE_ALLOCATION_FLOOR - 1)
                .write(0x44);
        }
        // SAFETY: the same block and attributes, through the GDK free.
        unsafe { XMemFree(large, plain()) };
        assert!(!tracked(large), "the page allocation frees");

        // Alignment above 16 bytes uses the registry's page allocation, and zero-sized requests are supported.
        let aligned_attributes = attributes(0, 0, 0, 8, 0);
        // SAFETY: a documented attributes word; the size is zero, which the allocator rounds up.
        let aligned = unsafe { XMemAllocDefault(0, aligned_attributes) };
        assert!(!aligned.is_null(), "a zero-sized request succeeds");
        assert_eq!(aligned as usize % 256, 0);
        // SAFETY: the same block and attributes.
        unsafe { XMemFreeDefault(aligned, aligned_attributes) };
        assert!(!tracked(aligned));
        assert_eq!(
            live_allocations(),
            0,
            "the test leaked no allocation record"
        );
    }

    #[test]
    fn translate_flags_table() {
        // Ordinary reserve-and-commit read-write keeps its host bits and records no console bits
        // beyond the translated base protection.
        let (allocation_type, protect, console) =
            translate_flags(MEM_RESERVE.0 | MEM_COMMIT.0, PAGE_READWRITE.0)
                .expect("ordinary Win32 flags translate");
        assert_eq!(allocation_type, MEM_RESERVE.0 | MEM_COMMIT.0);
        assert_eq!(protect, PAGE_READWRITE.0);
        assert_eq!(
            console,
            ConsoleBits {
                attributes: 0,
                page_size: None,
                graphics_protect: 0,
                base_protect: PAGE_READWRITE.0,
            }
        );

        // The two documented console page modes are stripped and recorded.
        for (asked, page_size) in [
            (MEM_RESERVE.0 | MEM_COMMIT.0 | MEM_64K_PAGES, PAGE_SIZE_64KB),
            (MEM_RESERVE.0 | MEM_2MB_PAGES, PAGE_SIZE_2MB),
        ] {
            let (host_type, _, console) = translate_flags(asked, PAGE_READWRITE.0)
                .expect("a documented page mode translates");
            assert_eq!(host_type, asked & HOST_ALLOCATION_MASK);
            assert_eq!(console.page_size, Some(page_size));
            assert_eq!(console.base_protect, PAGE_READWRITE.0);
        }

        // Every documented graphics protection is stripped from the host call and recorded.
        for (graphics, host) in [
            (PAGE_GRAPHICS_NOACCESS, PAGE_NOACCESS.0),
            (PAGE_GRAPHICS_READONLY, PAGE_READONLY.0),
            (PAGE_GRAPHICS_READWRITE, PAGE_READWRITE.0),
            (PAGE_GRAPHICS_EXECUTE, PAGE_EXECUTE.0),
            (PAGE_GRAPHICS_EXECUTE_READ, PAGE_EXECUTE_READ.0),
            (PAGE_GRAPHICS_EXECUTE_READWRITE, PAGE_EXECUTE_READWRITE.0),
            (PAGE_GRAPHICS_COHERENT, PAGE_READWRITE.0),
            (PAGE_GRAPHICS_NOCACHE, PAGE_READWRITE.0),
        ] {
            let (_, host_protect, console) =
                translate_flags(MEM_RESERVE.0 | MEM_COMMIT.0, host | graphics)
                    .expect("a documented graphics protection translates");
            assert_eq!(host_protect, host, "graphics protection {graphics:#x}");
            assert_eq!(console.graphics_protect, graphics);
            assert_eq!(console.base_protect, host & BASE_PROTECTION_MASK);
        }

        // A graphics-only base still names a host page the CPU cannot reach, and the base
        // protection records that for a later view.
        let (_, host_protect, console) =
            translate_flags(MEM_RESERVE.0, PAGE_GRAPHICS_READONLY).expect("graphics-only works");
        assert_eq!(host_protect, PAGE_NOACCESS.0);
        assert_eq!(console.base_protect, PAGE_NOACCESS.0);

        // Write-combine becomes PAGE_READWRITE, with or without a CPU base and with a graphics bit.
        for protect in [
            PAGE_WRITECOMBINE.0,
            PAGE_WRITECOMBINE.0 | PAGE_READWRITE.0,
            PAGE_GRAPHICS_READWRITE | PAGE_WRITECOMBINE.0 | PAGE_READWRITE.0,
        ] {
            let (_, host_protect, console) =
                translate_flags(MEM_RESERVE.0, protect).expect("write-combine translates");
            assert_eq!(host_protect, PAGE_READWRITE.0, "protect {protect:#x}");
            assert_eq!(console.base_protect, PAGE_READWRITE.0);
        }

        // The host's own modifiers stay beside the base protection, which drops them.
        for (protect, expected, expected_base) in [
            (
                PAGE_READONLY.0 | PAGE_GUARD.0,
                PAGE_READONLY.0 | PAGE_GUARD.0,
                PAGE_READONLY.0,
            ),
            (
                PAGE_READWRITE.0 | PAGE_NOCACHE.0,
                PAGE_READWRITE.0 | PAGE_NOCACHE.0,
                PAGE_READWRITE.0,
            ),
        ] {
            let (_, host_protect, console) =
                translate_flags(MEM_RESERVE.0, protect).expect("a host modifier translates");
            assert_eq!(host_protect, expected);
            assert_eq!(console.base_protect, expected_base);
        }

        // The XMem attribute word is opaque: no public page gives its numeric values, so any
        // 64-bit word is recorded verbatim and never changes the host translation.
        const ATTRIBUTES: u64 = 0xA5A5_A5A5_A5A5_A5A5;
        let (_, host_protect, console) =
            translate_flags(MEM_RESERVE.0 | MEM_COMMIT.0, PAGE_READWRITE.0)
                .expect("documented flags translate");
        assert_eq!(host_protect, PAGE_READWRITE.0);
        assert_eq!(
            console.attributes, 0,
            "the translation never sees the attribute word"
        );
        // SAFETY: a null address lets Windows choose the region; the test releases it below.
        let address = unsafe {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                0x2000,
                MEM_RESERVE.0 | MEM_COMMIT.0,
                ATTRIBUTES,
                PAGE_READWRITE.0,
            )
        };
        assert!(
            !address.is_null(),
            "an arbitrary attribute word is accepted"
        );
        assert_eq!(
            crate::kernelx::title_memory::registry().console_bits(address as usize),
            Some(ConsoleBits {
                attributes: ATTRIBUTES,
                page_size: None,
                graphics_protect: 0,
                base_protect: PAGE_READWRITE.0,
            }),
            "the attribute word is recorded verbatim"
        );
        // SAFETY: the allocation just created, unpinned, and this is its only release.
        let released = unsafe { crate::kernelx::VirtualFree(address, 0, MEM_RELEASE.0) };
        assert_ne!(released, 0, "the test releases its allocation");

        // Undocumented allocation and protection bits are refused with that bit.
        assert_eq!(
            translate_flags(MEM_RESERVE.0 | 0x4000, PAGE_READWRITE.0),
            Err(0x4000)
        );
        assert_eq!(
            translate_flags(MEM_RESERVE.0 | MEM_64K_PAGES | 0x4000, PAGE_READWRITE.0),
            Err(0x4000),
            "the refusal names the undocumented bit, not the known page-mode bit"
        );
        assert_eq!(translate_flags(0, 0x0008_0000), Err(0x0008_0000));
        assert_eq!(translate_flags(MEM_RESERVE.0, 0), Err(0));
    }

    #[test]
    fn translate_flags_strips_write_combine() {
        // Write-combine is a cache modifier, not a protection: it is stripped and the base
        // protection that remains is kept, so read-only stays read-only and execute survives.
        for (protect, expected) in [
            (PAGE_READONLY.0 | PAGE_WRITECOMBINE.0, PAGE_READONLY.0),
            (PAGE_READWRITE.0 | PAGE_WRITECOMBINE.0, PAGE_READWRITE.0),
            (
                PAGE_EXECUTE_READWRITE.0 | PAGE_WRITECOMBINE.0,
                PAGE_EXECUTE_READWRITE.0,
            ),
            (PAGE_WRITECOMBINE.0, PAGE_READWRITE.0),
            (
                PAGE_GRAPHICS_READWRITE | PAGE_WRITECOMBINE.0,
                PAGE_READWRITE.0,
            ),
        ] {
            let (_, host_protect, console) =
                translate_flags(MEM_RESERVE.0 | MEM_64K_PAGES, protect)
                    .unwrap_or_else(|bit| panic!("protect {protect:#x} refused at {bit:#x}"));
            assert_eq!(host_protect, expected, "protect {protect:#x}");
            assert_eq!(console.base_protect, expected & BASE_PROTECTION_MASK);
        }

        // Two base protection bits at once name no single protection.
        assert_eq!(
            translate_flags(MEM_RESERVE.0 | MEM_64K_PAGES, 0x14),
            Err(first_bit(0x14))
        );
    }

    #[test]
    fn map_into_readonly_and_graphics_only_placeholders() {
        let registry = crate::kernelx::title_memory::registry();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");

        // A read-only placeholder.
        let read_only = reserve_with_protect(PAGE_SIZE_64KB, PAGE_READONLY.0);
        assert!(!read_only.is_null(), "the read-only reservation succeeds");
        assert_eq!(map(read_only, &mut pages), read_only, "the view maps");
        assert_eq!(unmap(read_only, 1), read_only, "the view unmaps");
        release(read_only);

        // A graphics-only protection records host PAGE_NOACCESS.
        let graphics_only = reserve_with_protect(PAGE_SIZE_64KB, PAGE_GRAPHICS_READONLY);
        assert!(
            !graphics_only.is_null(),
            "the graphics-only reservation succeeds"
        );
        assert_eq!(
            registry
                .placeholder(graphics_only as usize)
                .map(|(_, console)| console.base_protect),
            Some(PAGE_NOACCESS.0),
            "the recording is PAGE_NOACCESS"
        );
        assert_eq!(
            map(graphics_only, &mut pages),
            graphics_only,
            "a view maps into a graphics-only placeholder"
        );
        assert_eq!(unmap(graphics_only, 1), graphics_only, "the view unmaps");
        release(graphics_only);

        assert_ne!(free_physical(&mut pages), 0, "the page frees");
    }

    #[test]
    fn virtual_alloc_registers_through_the_registry() {
        const ATTRIBUTES: u64 = 0x1234_5678_9abc_def0;
        // SAFETY: a null address lets Windows choose the region; the test releases it below.
        let address = unsafe {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                0x2000,
                MEM_RESERVE.0 | MEM_COMMIT.0,
                ATTRIBUTES,
                PAGE_READWRITE.0,
            )
        };
        assert!(
            !address.is_null(),
            "an ordinary virtual allocation succeeds"
        );

        let provider = crate::kernelx::title_memory();
        let pinned = provider
            .try_pin(TitleVa::new(address as usize as u64), 0x2000)
            .expect("the allocation pins as a whole allocation");
        assert_eq!(pinned.backing, Backing::WholeAllocation);
        assert_eq!(
            crate::kernelx::title_memory::registry().console_bits(address as usize),
            Some(ConsoleBits {
                attributes: ATTRIBUTES,
                page_size: None,
                graphics_protect: 0,
                base_protect: PAGE_READWRITE.0,
            }),
            "the opaque attribute word is recorded"
        );

        // SAFETY: `pinned` is the one token the successful call armed.
        unsafe { provider.unpin(&pinned) };
        // SAFETY: the allocation just created, now unpinned, and this is its only release.
        let released = unsafe { crate::kernelx::VirtualFree(address, 0, MEM_RELEASE.0) };
        assert_ne!(released, 0, "the test releases its allocation");
    }

    #[test]
    fn physical_reservation_is_a_placeholder() {
        const SIZE: usize = 0x1_0000;
        let registry = crate::kernelx::title_memory::registry();
        // The attribute word is opaque and never selects the placeholder. Both a retail-shaped
        // word and a word with none of the low bits are placeholders because the shape is
        // `MEM_RESERVE` without `MEM_COMMIT` under the 64 KiB page mode, which is what the
        // public `XMemMapPhysicalPages` page requires for a mappable reservation.
        for attributes in [0x21u64, 0x1_0000_0000] {
            // SAFETY: a null address lets Windows choose the region; released below.
            let address = unsafe {
                XMemVirtualAlloc(
                    std::ptr::null_mut(),
                    SIZE,
                    MEM_RESERVE.0 | MEM_64K_PAGES,
                    attributes,
                    PAGE_READWRITE.0,
                )
            };
            assert!(
                !address.is_null(),
                "a 64 KiB reservation succeeds with attribute word {attributes:#x}"
            );

            let mut info = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: `info` is a valid out structure and `address` is the live reservation.
            let written = unsafe {
                VirtualQuery(
                    Some(address.cast_const()),
                    &mut info,
                    size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            assert_eq!(written, size_of::<MEMORY_BASIC_INFORMATION>());
            assert_eq!(info.State, MEM_RESERVE, "the reservation is not committed");

            assert_eq!(
                registry.placeholder(address as usize),
                Some((
                    address as usize + SIZE,
                    ConsoleBits {
                        attributes,
                        page_size: Some(PAGE_SIZE_64KB),
                        graphics_protect: 0,
                        base_protect: PAGE_READWRITE.0,
                    },
                )),
                "the registry lists the reservation as a placeholder"
            );
            assert!(
                crate::kernelx::title_memory()
                    .try_pin(TitleVa::new(address as usize as u64), SIZE as u64)
                    .is_none(),
                "a placeholder is not a whole allocation"
            );

            // SAFETY: `address` is the placeholder just created, unpinned, and this is its only release.
            let released = unsafe { crate::kernelx::VirtualFree(address, 0, MEM_RELEASE.0) };
            assert_ne!(released, 0, "the test releases the placeholder");
            assert!(
                registry.placeholder(address as usize).is_none(),
                "the released placeholder leaves the registry"
            );
        }
    }

    #[test]
    fn virtual_alloc_64k_page_is_aligned() {
        const SIZE: usize = 0x2000;
        const ATTRIBUTES: u64 = 0xA5A5_0000_0000_0021;
        // SAFETY: a null address lets Windows choose the region; the test releases it below.
        let address = unsafe {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                SIZE,
                MEM_RESERVE.0 | MEM_COMMIT.0 | MEM_64K_PAGES,
                ATTRIBUTES,
                PAGE_READWRITE.0,
            )
        };
        assert!(!address.is_null(), "a 64 KiB-page allocation succeeds");
        assert_eq!(
            address as usize & (PAGE_SIZE_64KB - 1),
            0,
            "the allocation is 64 KiB-aligned"
        );

        let provider = crate::kernelx::title_memory();
        let pinned = provider
            .try_pin(TitleVa::new(address as usize as u64), SIZE as u64)
            .expect("the allocation pins as a whole allocation");
        assert_eq!(pinned.backing, Backing::WholeAllocation);
        assert_eq!(
            crate::kernelx::title_memory::registry().console_bits(address as usize),
            Some(ConsoleBits {
                attributes: ATTRIBUTES,
                page_size: Some(PAGE_SIZE_64KB),
                graphics_protect: 0,
                base_protect: PAGE_READWRITE.0,
            }),
            "the page mode and opaque attribute word are recorded"
        );

        // SAFETY: `pinned` is the one token the successful call armed.
        unsafe { provider.unpin(&pinned) };
        // SAFETY: the allocation just created, now unpinned, and this is its only release.
        let released = unsafe { crate::kernelx::VirtualFree(address, 0, MEM_RELEASE.0) };
        assert_ne!(released, 0, "the test releases its allocation");
    }

    #[test]
    fn two_megabyte_page_mode_is_refused() {
        let registry = crate::kernelx::title_memory::registry();
        let entries = registry.entry_count();
        let before = refused_2mb_pages();
        // SAFETY: the request must be refused before any native call; the null address is unused.
        let address = unsafe {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                PAGE_SIZE_2MB,
                MEM_RESERVE.0 | MEM_2MB_PAGES,
                0x21,
                PAGE_READWRITE.0,
            )
        };
        assert!(address.is_null(), "the 2 MiB page mode is refused");
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_NOT_SUPPORTED);
        assert_eq!(
            refused_2mb_pages(),
            before + 1,
            "the refusal is recorded as a counted event"
        );
        assert_eq!(
            registry.entry_count(),
            entries,
            "the refusal registers nothing"
        );
    }

    fn refused_physical() -> usize {
        REFUSED_PHYSICAL.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn refused_working_set() -> usize {
        REFUSED_WORKING_SET.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn refused_transfer_memory() -> usize {
        REFUSED_TRANSFER_MEMORY.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn tools_memory_checks() -> usize {
        TOOLS_MEMORY_CHECKS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Allocates `count` pages through the public entry point and returns the page array.
    fn allocate_physical(flags: u64, count: usize) -> Option<Vec<usize>> {
        let mut length = count;
        let mut pages = vec![0usize; count];
        // SAFETY: `length` and `pages` are a valid in/out count and a writable array of that
        // length, which is what the public call requires.
        let allocated =
            unsafe { XMemAllocatePhysicalPages(flags, &mut length, pages.as_mut_ptr()) };
        (allocated != 0 && length == count).then_some(pages)
    }

    /// Frees a page array through the public entry point.
    fn free_physical(pages: &mut [usize]) -> i32 {
        // SAFETY: `pages` holds the page numbers this layer returned for its whole length.
        unsafe { XMemFreePhysicalPages(pages.len(), pages.as_mut_ptr()) }
    }

    #[test]
    fn freed_slots_are_reused_in_free_order() {
        let mut first = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("the first allocation");
        let mut second = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("the second allocation");
        let mut third = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("the third allocation");
        let (first_id, _, _) = decode(first[0] as u64).expect("the first page decodes");
        let (second_id, _, _) = decode(second[0] as u64).expect("the second page decodes");
        let (third_id, _, _) = decode(third[0] as u64).expect("the third page decodes");
        assert_ne!(first_id, second_id);
        assert_ne!(second_id, third_id);

        assert_ne!(free_physical(&mut first), 0, "the first allocation frees");
        assert_ne!(free_physical(&mut second), 0, "the second allocation frees");

        let mut fourth = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("the fourth allocation");
        let mut fifth = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("the fifth allocation");
        let (fourth_id, _, _) = decode(fourth[0] as u64).expect("the fourth page decodes");
        let (fifth_id, _, _) = decode(fifth[0] as u64).expect("the fifth page decodes");
        assert_eq!(
            fourth_id, first_id,
            "the earliest freed slot is reused first"
        );
        assert_eq!(fifth_id, second_id, "the later freed slot is reused second");

        assert_ne!(free_physical(&mut third), 0, "the third allocation frees");
        assert_ne!(free_physical(&mut fourth), 0, "the fourth allocation frees");
        assert_ne!(free_physical(&mut fifth), 0, "the fifth allocation frees");
    }

    #[test]
    fn page_numbers_encode_and_decode() {
        for (id, generation, index) in [(0u32, 0u32, 0u32), (1, 2, 3), (0x3ff, 0xff, 0xf_ffff)] {
            let page = encode(id, generation, index);
            assert_ne!(page, 0, "a page number is never the unmap value");
            assert_eq!(decode(page), Some((id, generation, index)));
        }
        for forged in [
            0u64,
            1,
            0x1000,
            u64::MAX,
            0x1234_5678_9abc_def0,
            encode(1, 1, 1) + 1,
        ] {
            assert_eq!(decode(forged), None, "{forged:#x} is not a page number");
        }
    }

    #[test]
    fn allocate_fills_distinct_page_numbers() {
        const COUNT: usize = 8;
        // Both the default word and `MEM_64K_PAGES` request 64 KiB pages.
        for flags in [0u64, MEM_64K_PAGES_FLAGS] {
            let mut pages = allocate_physical(flags, COUNT).expect("a 64 KiB page allocation");
            let (id, generation, _) =
                decode(pages[0] as u64).expect("the first page number decodes");
            let unique: std::collections::HashSet<_> = pages.iter().copied().collect();
            assert_eq!(unique.len(), COUNT, "every page number is distinct");
            for (index, &page) in pages.iter().enumerate() {
                assert_eq!(decode(page as u64), Some((id, generation, index as u32)));
            }
            {
                let table = lock_physical_pages();
                let allocation = table.slots[id as usize]
                    .as_ref()
                    .expect("the allocation is tabled");
                assert_eq!(allocation.pages, COUNT);
                assert_eq!(allocation.page_size, PAGE_SIZE_64KB);
                assert_eq!(allocation.mapped, 0);
                assert_eq!(allocation.generation, generation);
                assert_eq!(
                    table.live[id as usize].iter().filter(|live| **live).count(),
                    COUNT,
                    "every page starts live"
                );
            }
            assert_ne!(free_physical(&mut pages), 0, "the allocation is released");
            assert!(
                lock_physical_pages().slots[id as usize].is_none(),
                "the table entry is removed after the last page"
            );
        }
    }

    #[test]
    fn free_while_mapped_is_refused() {
        const COUNT: usize = 2;
        let mut pages =
            allocate_physical(MEM_64K_PAGES_FLAGS, COUNT).expect("a 64 KiB page allocation");
        let (id, _, _) = decode(pages[0] as u64).expect("the page number decodes");
        {
            let mut table = lock_physical_pages();
            table.mapped_pages[id as usize][0] += 1;
            table.slots[id as usize]
                .as_mut()
                .expect("the allocation is tabled")
                .mapped = 1;
        }
        let before = refused_physical();
        assert_eq!(
            free_physical(&mut pages),
            0,
            "a mapped page refuses the free"
        );
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_BUSY);
        assert_eq!(refused_physical(), before + 1, "the refusal is counted");
        {
            let table = lock_physical_pages();
            assert!(
                table.slots[id as usize].is_some(),
                "the section is still open"
            );
            assert!(
                table.live[id as usize].iter().all(|live| *live),
                "no page was freed"
            );
            assert_eq!(table.remaining[id as usize], COUNT);
        }
        {
            let mut table = lock_physical_pages();
            table.mapped_pages[id as usize][0] -= 1;
            table.slots[id as usize]
                .as_mut()
                .expect("the allocation is tabled")
                .mapped = 0;
        }
        assert_ne!(free_physical(&mut pages), 0, "the clean-up free succeeds");
    }

    #[test]
    fn stale_page_numbers_are_refused() {
        let mut first = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("the first allocation");
        let (first_id, first_generation, _) =
            decode(first[0] as u64).expect("the page number decodes");
        assert_ne!(free_physical(&mut first), 0, "the first allocation frees");

        let mut second = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("the second allocation");
        let (second_id, second_generation, _) =
            decode(second[0] as u64).expect("the page number decodes");
        assert_eq!(second_id, first_id, "the freed id slot is reused");
        assert_ne!(
            second_generation, first_generation,
            "the reused slot increments its generation"
        );

        let before = refused_physical();
        assert_eq!(
            free_physical(&mut first),
            0,
            "a stale page number is refused"
        );
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
        assert_eq!(refused_physical(), before + 1, "the refusal is counted");
        {
            let table = lock_physical_pages();
            assert!(
                table.slots[second_id as usize].is_some(),
                "the new allocation is untouched"
            );
            assert!(
                table.live[second_id as usize][0],
                "the new page is still live"
            );
        }
        assert_ne!(free_physical(&mut second), 0, "the new allocation frees");
    }

    #[test]
    fn stale_map_page_number_is_refused() {
        let mut first = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("the first allocation");
        let stale = first[0];
        assert_ne!(free_physical(&mut first), 0, "the first allocation frees");
        let mut second = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("the second allocation");
        let (first_id, first_generation, _) =
            decode(stale as u64).expect("the stale page number decodes");
        let (second_id, second_generation, _) =
            decode(second[0] as u64).expect("the new page number decodes");
        assert_eq!(second_id, first_id, "the freed id slot is reused");
        assert_ne!(
            second_generation, first_generation,
            "the reused slot increments its generation"
        );

        let registry = crate::kernelx::title_memory::registry();
        let placeholder = reserve(PAGE_SIZE_64KB);
        assert!(!placeholder.is_null(), "the reservation succeeds");
        let base = placeholder as usize;
        let entries = registry.entry_count();
        let section = {
            let table = lock_physical_pages();
            *table.slots[second_id as usize]
                .as_ref()
                .expect("the new allocation is tabled")
                .section
        };

        let before = refused_physical();
        let mut stale_array = [stale];
        let mapped = map(placeholder, &mut stale_array);
        assert!(
            mapped.is_null(),
            "a page number from the freed allocation is not mapped"
        );
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
        assert_eq!(refused_physical(), before + 1, "the refusal is counted");
        assert_eq!(
            state_at(placeholder),
            MEM_RESERVE,
            "the placeholder was not replaced"
        );
        assert_eq!(
            registry.placeholder(base).map(|(end, _)| end),
            Some(base + PAGE_SIZE_64KB),
            "the placeholder extent is intact"
        );
        assert_eq!(
            registry.entry_count(),
            entries,
            "the refusal registers nothing"
        );
        assert_eq!(registry.view_covering(base), None, "no view is registered");
        {
            let table = lock_physical_pages();
            let allocation = table.slots[second_id as usize]
                .as_ref()
                .expect("the live allocation is untouched");
            assert_eq!(allocation.mapped, 0, "the live allocation has no view");
            assert_eq!(
                table.mapped_pages[second_id as usize],
                vec![0],
                "no page is counted as mapped"
            );
        }
        // SAFETY: `section` is the live section handle and `flags` is a valid out word.
        let mut flags = 0u32;
        assert!(
            unsafe { GetHandleInformation(section, &mut flags) }.is_ok(),
            "the stale refusal touches no section"
        );

        assert_ne!(free_physical(&mut second), 0, "the new allocation frees");
        release(placeholder);
    }

    #[test]
    fn forged_map_page_number_is_refused() {
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");
        let registry = crate::kernelx::title_memory::registry();
        let placeholder = reserve(PAGE_SIZE_64KB);
        assert!(!placeholder.is_null(), "the reservation succeeds");
        let base = placeholder as usize;
        let entries = registry.entry_count();

        for forged in [0usize, 0xdead_beef] {
            let before = refused_physical();
            let mut array = [forged];
            let mapped = map(placeholder, &mut array);
            assert!(mapped.is_null(), "{forged:#x} is not a page number");
            // SAFETY: reading this thread's last-error code.
            assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
            assert_eq!(refused_physical(), before + 1, "the refusal is counted");
            assert_eq!(
                state_at(placeholder),
                MEM_RESERVE,
                "{forged:#x} leaves the placeholder a placeholder"
            );
            assert_eq!(
                registry.placeholder(base).map(|(end, _)| end),
                Some(base + PAGE_SIZE_64KB),
                "{forged:#x} leaves the placeholder extent intact"
            );
            assert_eq!(
                registry.entry_count(),
                entries,
                "{forged:#x} registers nothing"
            );
            assert_eq!(
                registry.view_covering(base),
                None,
                "{forged:#x} registers no view"
            );
        }

        assert_ne!(free_physical(&mut pages), 0, "the page frees");
        release(placeholder);
    }

    #[test]
    fn executable_placeholder_map_is_refused() {
        let registry = crate::kernelx::title_memory::registry();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");
        let placeholder = reserve_with_protect(PAGE_SIZE_64KB, PAGE_EXECUTE_READ.0);
        assert!(
            !placeholder.is_null(),
            "an executable placeholder is reserved"
        );
        let base = placeholder as usize;
        let entries = registry.entry_count();

        let before = refused_physical();
        let mapped = map(placeholder, &mut pages);
        assert!(mapped.is_null(), "an executable view is refused");
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_NOT_SUPPORTED);
        assert_eq!(refused_physical(), before + 1, "the refusal is counted");
        assert_eq!(
            state_at(placeholder),
            MEM_RESERVE,
            "the placeholder was not split or replaced"
        );
        assert_eq!(
            registry.placeholder(base).map(|(end, _)| end),
            Some(base + PAGE_SIZE_64KB),
            "the placeholder extent is intact"
        );
        assert_eq!(
            registry.entry_count(),
            entries,
            "the refusal registers nothing"
        );
        assert_eq!(registry.view_covering(base), None, "no view is registered");

        assert_ne!(free_physical(&mut pages), 0, "the page frees");
        release(placeholder);
    }

    #[test]
    fn scatter_zero_entry_then_remap_in_one_call() {
        let registry = crate::kernelx::title_memory::registry();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 2).expect("two physical pages");
        let (first_id, _, _) = decode(pages[0] as u64).expect("the first page decodes");
        let (second_id, _, second_index) =
            decode(pages[1] as u64).expect("the second page decodes");
        assert_eq!(second_id, first_id, "the pages share one allocation");
        assert_eq!(second_index, 1, "the second page is index 1");
        let placeholder = reserve(PAGE_SIZE_64KB);
        assert!(!placeholder.is_null(), "the reservation succeeds");
        let base = placeholder as usize;

        // SAFETY: `placeholder` is a live placeholder and the page number is live and unmapped.
        let mut first = [pages[0]];
        let mapped = unsafe { XMemMapPhysicalPagesScatter(&placeholder, 1, first.as_mut_ptr()) };
        assert_ne!(mapped, 0, "the first page maps");
        assert_eq!(
            registry.view_covering(base),
            Some((base, PAGE_SIZE_64KB)),
            "the view is registered"
        );

        // One call unmaps the view and maps the second page into the same address.
        let addresses = [placeholder, placeholder];
        let mut pages_array = [0usize, pages[1]];
        // SAFETY: both addresses are the same live placeholder and the second page is live; the
        // first entry is the documented zero "unmap" value.
        let remapped =
            unsafe { XMemMapPhysicalPagesScatter(addresses.as_ptr(), 2, pages_array.as_mut_ptr()) };
        assert_ne!(remapped, 0, "the zero entry then remap succeeds");
        assert_eq!(
            registry.view_covering(base),
            Some((base, PAGE_SIZE_64KB)),
            "the view is registered again"
        );
        {
            let table = lock_physical_pages();
            assert_eq!(
                table.mapped_pages[first_id as usize][0], 0,
                "the first page's count returned to zero"
            );
            assert_eq!(
                table.mapped_pages[second_id as usize][1], 1,
                "the second page is mapped once"
            );
        }

        assert_eq!(unmap(placeholder, 1), placeholder, "the view unmaps");
        assert_ne!(free_physical(&mut pages), 0, "the pages free");
        release(placeholder);
    }

    #[test]
    fn scatter_overflowing_run_after_a_zero_entry_is_refused() {
        let registry = crate::kernelx::title_memory::registry();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");
        let placeholder = reserve(PAGE_SIZE_64KB);
        assert!(!placeholder.is_null(), "the reservation succeeds");
        let base = placeholder as usize;

        // SAFETY: `placeholder` is a live placeholder and the page number is live and unmapped.
        let mut first = [pages[0]];
        let mapped = unsafe { XMemMapPhysicalPagesScatter(&placeholder, 1, first.as_mut_ptr()) };
        assert_ne!(mapped, 0, "the page maps");

        // The second address is 64 KiB-aligned but its run length overflows the address space, so
        // the run must be refused before any native call — including the zero entry's unmap.
        let addresses = [placeholder, 0xFFFF_FFFF_FFFF_0000usize as *mut c_void];
        let mut pages_array = [0usize, pages[0]];
        // SAFETY: the first address is the live view and the second is scalar-only input the
        // validation must refuse; both page numbers are valid scalars.
        let refused =
            unsafe { XMemMapPhysicalPagesScatter(addresses.as_ptr(), 2, pages_array.as_mut_ptr()) };
        assert_eq!(refused, 0, "an overflowing run is refused");
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
        assert_eq!(
            registry.view_covering(base),
            Some((base, PAGE_SIZE_64KB)),
            "nothing was unmapped"
        );

        assert_eq!(unmap(placeholder, 1), placeholder, "the view unmaps");
        assert_ne!(free_physical(&mut pages), 0, "the page frees");
        release(placeholder);
    }

    #[test]
    fn scatter_refuses_uncovered_run_before_mapping() {
        let registry = crate::kernelx::title_memory::registry();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 2).expect("two physical pages");
        let (id, _, _) = decode(pages[0] as u64).expect("the page number decodes");
        let placeholder = reserve(PAGE_SIZE_64KB);
        assert!(
            !placeholder.is_null(),
            "the first run's reservation succeeds"
        );
        let base = placeholder as usize;
        let entries = registry.entry_count();
        let uncovered = (base + 4 * PAGE_SIZE_64KB) as *mut c_void;
        let addresses = [placeholder, uncovered];
        let mut array = [pages[0], pages[1]];

        // SAFETY: the first address is a live placeholder and both page numbers are live; the
        // second address names no reservation, which must refuse the whole call.
        let mapped =
            unsafe { XMemMapPhysicalPagesScatter(addresses.as_ptr(), 2, array.as_mut_ptr()) };
        assert_eq!(mapped, 0, "the uncovered run refuses the scatter");
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
        assert_eq!(
            registry.view_covering(base),
            None,
            "the covered first run was not mapped"
        );
        assert_eq!(
            registry.placeholder(base).map(|(end, _)| end),
            Some(base + PAGE_SIZE_64KB),
            "the first run's placeholder is untouched"
        );
        assert_eq!(
            registry.entry_count(),
            entries,
            "the refusal registers nothing"
        );
        assert!(
            !lock_physical_pages().views.iter().any(|view| view.id == id),
            "no view of this allocation is recorded"
        );

        assert_ne!(free_physical(&mut pages), 0, "the pages free");
        release(placeholder);
    }

    #[test]
    fn page_below_floor_is_refused() {
        // The public `XMemFlags` word has no 4 KiB physical-page request: `0` and
        // `MEM_64K_PAGES` are 64 KiB pages and `XMEM_2MB_CLUSTERS` is 2 MiB. This test drives
        // the below-floor path with an undocumented word the decoder must refuse, rather than
        // mapping it onto a page size the public contract does not define.
        const UNDOCUMENTED_BELOW_FLOOR: u64 = 0x1;
        let live_before = lock_physical_pages()
            .slots
            .iter()
            .filter(|slot| slot.is_some())
            .count();
        let mut count = 1usize;
        let mut pages = [0usize; 1];
        let before = refused_physical();
        // SAFETY: the count and the array are valid for the call; the undocumented word must be
        // refused before any section is created.
        let allocated = unsafe {
            XMemAllocatePhysicalPages(UNDOCUMENTED_BELOW_FLOOR, &mut count, pages.as_mut_ptr())
        };
        assert_eq!(allocated, 0, "a page below the floor is refused");
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
        assert_eq!(
            refused_physical(),
            before + 1,
            "the floor refusal is counted"
        );
        assert_eq!(count, 0, "the reported count is zero");
        assert_eq!(pages, [0], "the page array is untouched");
        let live_after = lock_physical_pages()
            .slots
            .iter()
            .filter(|slot| slot.is_some())
            .count();
        assert_eq!(live_after, live_before, "no allocation is tabled");
    }

    #[test]
    fn forged_page_number_free_is_refused() {
        const COUNT: usize = 2;
        let mut pages =
            allocate_physical(MEM_64K_PAGES_FLAGS, COUNT).expect("a 64 KiB page allocation");
        let (id, _, _) = decode(pages[0] as u64).expect("the page number decodes");
        let section = {
            let table = lock_physical_pages();
            *table.slots[id as usize]
                .as_ref()
                .expect("the allocation is tabled")
                .section
        };
        let mut flags = 0u32;
        // SAFETY: `section` is the live section handle and `flags` is a valid out word.
        assert!(
            unsafe { GetHandleInformation(section, &mut flags) }.is_ok(),
            "the live section is open"
        );

        for forged in [0usize, 0xdead_beef] {
            let mut array = [forged];
            let before = refused_physical();
            assert_eq!(
                free_physical(&mut array),
                0,
                "{forged:#x} is not a page number this layer issued"
            );
            // SAFETY: reading this thread's last-error code.
            assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
            assert_eq!(refused_physical(), before + 1, "the refusal is counted");
            // SAFETY: `section` is the live section handle and `flags` is a valid out word.
            assert!(
                unsafe { GetHandleInformation(section, &mut flags) }.is_ok(),
                "{forged:#x} frees no section"
            );
        }

        {
            let table = lock_physical_pages();
            let allocation = table.slots[id as usize]
                .as_ref()
                .expect("the live allocation is untouched");
            assert_eq!(allocation.pages, COUNT);
            assert_eq!(allocation.mapped, 0);
            assert_eq!(table.remaining[id as usize], COUNT);
            assert!(
                table.live[id as usize].iter().all(|live| *live),
                "no live page changed"
            );
        }
        assert_ne!(free_physical(&mut pages), 0, "the clean-up free succeeds");
    }

    #[test]
    fn two_megabyte_clusters_select_two_megabyte_pages() {
        const CLUSTERS: usize = 2;
        let mut pages =
            allocate_physical(XMEM_2MB_CLUSTERS, CLUSTERS).expect("a 2 MiB cluster allocation");
        let (id, generation, _) = decode(pages[0] as u64).expect("the page number decodes");
        let unique: std::collections::HashSet<_> = pages.iter().copied().collect();
        assert_eq!(unique.len(), CLUSTERS, "one page number per cluster");
        for (index, &page) in pages.iter().enumerate() {
            assert_eq!(decode(page as u64), Some((id, generation, index as u32)));
        }
        {
            let table = lock_physical_pages();
            let allocation = table.slots[id as usize]
                .as_ref()
                .expect("the allocation is tabled");
            assert_eq!(allocation.pages, CLUSTERS);
            assert_eq!(
                allocation.page_size, PAGE_SIZE_2MB,
                "XMEM_2MB_CLUSTERS selects 2 MiB pages"
            );
        }
        assert_ne!(free_physical(&mut pages), 0, "the allocation is released");
    }

    #[test]
    fn free_closes_the_section_after_the_last_page() {
        const COUNT: usize = 3;
        let mut pages =
            allocate_physical(MEM_64K_PAGES_FLAGS, COUNT).expect("a 64 KiB page allocation");
        let (id, _, _) = decode(pages[0] as u64).expect("the page number decodes");
        let section = {
            let table = lock_physical_pages();
            *table.slots[id as usize]
                .as_ref()
                .expect("the allocation is tabled")
                .section
        };
        let mut flags = 0u32;
        // SAFETY: `section` is the live section handle and `flags` is a valid out word.
        assert!(
            unsafe { GetHandleInformation(section, &mut flags) }.is_ok(),
            "the section is open"
        );

        assert_ne!(
            free_physical(&mut pages[..1]),
            0,
            "one page frees while the rest stay live"
        );
        {
            let table = lock_physical_pages();
            assert!(
                table.slots[id as usize].is_some(),
                "the section stays tabled while pages remain"
            );
            assert_eq!(table.remaining[id as usize], COUNT - 1);
        }
        // SAFETY: `section` is still open and `flags` is a valid out word.
        assert!(
            unsafe { GetHandleInformation(section, &mut flags) }.is_ok(),
            "the section is still open"
        );

        let mut freed_page = [pages[0]];
        let before = refused_physical();
        assert_eq!(
            free_physical(&mut freed_page),
            0,
            "a page cannot be freed twice"
        );
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
        assert_eq!(refused_physical(), before + 1, "the refusal is counted");

        assert_ne!(free_physical(&mut pages[1..]), 0, "the last pages free");
        {
            let table = lock_physical_pages();
            assert!(
                table.slots[id as usize].is_none(),
                "the table entry is removed"
            );
            assert!(table.free.contains(&id), "the id slot is reusable");
        }
        // SAFETY: `section` was closed by the last free; the query only inspects the handle value.
        assert!(
            unsafe { GetHandleInformation(section, &mut flags) }.is_err(),
            "the section handle is closed"
        );
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_HANDLE);
    }

    /// Reserves `size` bytes with `protect`, as the 64 KiB placeholder the public mapping
    /// contract requires.
    fn reserve_with_protect(size: usize, protect: u32) -> *mut c_void {
        // SAFETY: a null address lets Windows choose the region; the test releases it.
        unsafe {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                size,
                MEM_RESERVE.0 | MEM_64K_PAGES,
                0x23,
                protect,
            )
        }
    }

    /// Reserves `size` bytes as the 64 KiB placeholder the public mapping contract requires.
    fn reserve(size: usize) -> *mut c_void {
        reserve_with_protect(size, PAGE_READWRITE.0)
    }

    /// Maps `pages` at `address` through the public entry point.
    fn map(address: *mut c_void, pages: &mut [usize]) -> *mut c_void {
        // SAFETY: `address` is a live placeholder and `pages` holds page numbers this layer
        // issued for its whole length.
        unsafe { XMemMapPhysicalPages(address, pages.len(), pages.as_mut_ptr()) }
    }

    /// Unmaps `count` pages at `address` through the public entry point.
    fn unmap(address: *mut c_void, count: usize) -> *mut c_void {
        // SAFETY: `address` names a live placeholder range and the null page array is the
        // documented unmap.
        unsafe { XMemMapPhysicalPages(address, count, std::ptr::null_mut()) }
    }

    /// Releases a whole allocation or placeholder this test created.
    fn release(address: *mut c_void) {
        // SAFETY: `address` is a full range the test created and holds no mapped view.
        let released = unsafe { crate::kernelx::VirtualFree(address, 0, MEM_RELEASE.0) };
        assert_ne!(released, 0, "the test releases its address space");
    }

    /// The page state Win32 reports at `address`.
    fn state_at(address: *mut c_void) -> VIRTUAL_ALLOCATION_TYPE {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `info` is a valid out structure and `address` is a live range in this process.
        let written = unsafe {
            VirtualQuery(
                Some(address.cast_const()),
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_eq!(written, size_of::<MEMORY_BASIC_INFORMATION>());
        info.State
    }

    #[test]
    fn two_views_alias() {
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");
        let (id, _, _) = decode(pages[0] as u64).expect("the page number decodes");
        let placeholder = reserve(2 * PAGE_SIZE_64KB) as usize;
        let first = placeholder as *mut c_void;
        let second = (placeholder + PAGE_SIZE_64KB) as *mut c_void;
        assert_eq!(map(first, &mut pages), first, "the first view maps");
        assert_eq!(map(second, &mut pages), second, "the second view maps");

        // SAFETY: both placeholders are writable views of the same live page for their whole
        // extent.
        unsafe {
            first.cast::<u8>().write(0x5a);
            assert_eq!(
                second.cast::<u8>().read(),
                0x5a,
                "a write through the first view is visible through the second"
            );
            second.cast::<u8>().write(0xa5);
            assert_eq!(
                first.cast::<u8>().read(),
                0xa5,
                "the aliasing is bidirectional"
            );
        }

        assert_eq!(unmap(first, 1), first);
        assert_eq!(unmap(second, 1), second);
        {
            let table = lock_physical_pages();
            assert!(
                table.mapped_pages[id as usize]
                    .iter()
                    .all(|count| *count == 0),
                "both aliased views decrement the per-page count"
            );
            assert_eq!(
                table.slots[id as usize]
                    .as_ref()
                    .expect("the allocation is tabled")
                    .mapped,
                0,
                "the allocation has no live mapping"
            );
            assert!(
                table
                    .views
                    .iter()
                    .all(|view| view.base != first as usize && view.base != second as usize),
                "both views are removed from the table"
            );
        }
        assert_ne!(
            free_physical(&mut pages),
            0,
            "the page frees after both aliased views are unmapped"
        );
        release(placeholder as *mut c_void);
    }

    #[test]
    fn unmap_restores_the_placeholder() {
        let registry = crate::kernelx::title_memory::registry();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");
        let (id, _, _) = decode(pages[0] as u64).expect("the page number decodes");
        let placeholder = reserve(PAGE_SIZE_64KB);
        assert!(!placeholder.is_null(), "the reservation succeeds");
        let base = placeholder as usize;

        assert_eq!(map(placeholder, &mut pages), placeholder, "the view maps");
        assert_eq!(
            state_at(placeholder),
            MEM_COMMIT,
            "the range is committed by the view"
        );
        assert!(
            registry.placeholder(base).is_none(),
            "the placeholder became a view"
        );
        assert_eq!(
            registry.view_covering(base),
            Some((base, PAGE_SIZE_64KB)),
            "the view is registered"
        );

        assert_eq!(unmap(placeholder, 1), placeholder, "the unmap succeeds");
        assert_eq!(
            state_at(placeholder),
            MEM_RESERVE,
            "the reservation is a placeholder again"
        );
        assert_eq!(
            registry.placeholder(base).map(|(end, _)| end),
            Some(base + PAGE_SIZE_64KB),
            "the registry lists the placeholder again"
        );
        assert_eq!(
            registry.view_covering(base),
            None,
            "the view is gone from the registry"
        );

        assert_eq!(
            map(placeholder, &mut pages),
            placeholder,
            "the restored placeholder maps again"
        );
        assert_eq!(unmap(placeholder, 1), placeholder);
        {
            let table = lock_physical_pages();
            assert_eq!(
                table.mapped_pages[id as usize],
                vec![0],
                "the per-page count returned to zero"
            );
            assert!(
                !table.views.iter().any(|view| view.base == base),
                "the view is removed from the physical table"
            );
        }
        assert_ne!(
            free_physical(&mut pages),
            0,
            "the page frees once its view is gone"
        );
        release(placeholder);
    }

    #[test]
    fn failed_map_restores_the_placeholder() {
        const PAGES: usize = 3;
        let registry = crate::kernelx::title_memory::registry();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");
        let (id, _, _) = decode(pages[0] as u64).expect("the page number decodes");
        let placeholder = reserve(PAGES * PAGE_SIZE_64KB);
        assert!(!placeholder.is_null(), "the reservation succeeds");
        let base = placeholder as usize;
        let target = base + PAGE_SIZE_64KB;
        let entries = registry.entry_count();
        assert_eq!(
            registry.placeholder(base).map(|(end, _)| end),
            Some(base + PAGES * PAGE_SIZE_64KB),
            "the placeholder covers the target before the map is attempted"
        );

        // A view of the 64 KiB section one page past its end fails in `MapViewOfFile3`, after
        // the placeholder has been split into the prefix, the target and the suffix.
        {
            let table = lock_physical_pages();
            let section = &*table.slots[id as usize]
                .as_ref()
                .expect("the allocation is tabled")
                .section;
            // SAFETY: `target` is the middle page of the live placeholder and `section` is the
            // live section the page belongs to; the offset deliberately runs past the section so
            // the native map fails.
            let failed = unsafe {
                registry.map_section(
                    target as *mut c_void,
                    section,
                    PAGE_SIZE_64KB as u64,
                    PAGE_SIZE_64KB,
                )
            };
            assert!(
                failed.is_err(),
                "the native map past the section is refused"
            );
        }
        assert_eq!(
            registry.placeholder(base).map(|(end, _)| end),
            Some(base + PAGES * PAGE_SIZE_64KB),
            "the failed map coalesced the split pieces back"
        );
        assert_eq!(
            registry.view_covering(target),
            None,
            "the failed map registers no view"
        );
        assert_eq!(
            registry.entry_count(),
            entries,
            "the failed map leaves the registry unchanged"
        );
        assert_eq!(
            state_at(placeholder),
            MEM_RESERVE,
            "the range is a placeholder again"
        );

        assert_eq!(
            map(target as *mut c_void, &mut pages),
            target as *mut c_void,
            "the restored placeholder maps again"
        );
        assert_eq!(unmap(target as *mut c_void, 1), target as *mut c_void);
        assert_ne!(
            free_physical(&mut pages),
            0,
            "the page frees after the unmap"
        );
        release(placeholder);
    }

    /// A free 128 KiB, 64 KiB-aligned range, found by reserving and releasing it at once.
    ///
    /// Windows coalesces adjacent placeholders that came from separate `VirtualAlloc2` calls, so a
    /// test that must have two reservations next to each other has to pin the address down
    /// instead of hoping two null-address reservations land together.
    fn free_aligned_range(size: usize) -> Option<*mut c_void> {
        // SAFETY: a null base lets Windows choose the region; a plain reservation is released
        // again before the caller reserves it as a placeholder.
        let reservation = unsafe { VirtualAlloc(None, size, MEM_RESERVE, PAGE_READWRITE) };
        if reservation.is_null() {
            return None;
        }
        // SAFETY: `reservation` is the reservation just created and this is its only release.
        let released = unsafe { VirtualFree(reservation, 0, MEM_RELEASE) };
        released.is_ok().then_some(reservation)
    }

    /// Two adjacent 64 KiB placeholder reservations, forced rather than hoped for.
    ///
    /// Back-to-back null-address reservations are only sometimes adjacent, so this reserves and
    /// releases 128 KiB to pin the address down, then reserves each half explicitly, retrying if
    /// another thread takes one. Returns `None` after 8 attempts.
    fn adjacent_placeholders() -> Option<(*mut c_void, *mut c_void)> {
        const PAGE: usize = PAGE_SIZE_64KB;
        let registry = crate::kernelx::title_memory::registry();
        for _ in 0..8 {
            let range = free_aligned_range(2 * PAGE)?;
            let base = range as usize;
            // SAFETY: `base` was just free and 64 KiB-aligned; each call reserves 64 KiB there.
            let first = unsafe { registry.reserve_placeholder(range, PAGE) };
            if first.is_null() {
                continue;
            }
            // SAFETY: `base + PAGE` is the second half of the free range and 64 KiB-aligned.
            let second =
                unsafe { registry.reserve_placeholder((base + PAGE) as *mut c_void, PAGE) };
            if second.is_null() {
                // Another thread took the second half; give the first back and try again.
                // SAFETY: `first` is the placeholder just reserved and no view holds it.
                unsafe { crate::kernelx::VirtualFree(first, 0, MEM_RELEASE.0) };
                continue;
            }
            assert_eq!(second as usize, base + PAGE, "the two reservations abut");
            return Some((first, second));
        }
        None
    }

    #[test]
    fn unmap_never_merges_a_left_adjacent_reservation() {
        const PAGE: usize = PAGE_SIZE_64KB;
        let registry = crate::kernelx::title_memory::registry();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");
        let Some((first, second)) = adjacent_placeholders() else {
            assert_ne!(
                free_physical(&mut pages),
                0,
                "the page frees when no adjacent pair was found"
            );
            panic!("could not force two adjacent 64 KiB placeholder reservations in 8 tries");
        };
        let first_base = first as usize;
        let second_base = second as usize;

        // The view sits in the right-hand reservation, so its left neighbour is the other one.
        assert_eq!(
            map(second, &mut pages),
            second,
            "the second reservation maps"
        );
        assert_eq!(unmap(second, 1), second, "the second reservation unmaps");

        assert_eq!(
            registry.placeholder(first_base).map(|(end, _)| end),
            Some(first_base + PAGE),
            "the left reservation keeps its own extent"
        );
        assert_eq!(
            registry.placeholder(second_base).map(|(end, _)| end),
            Some(second_base + PAGE),
            "the unmapped reservation is not merged into its left neighbour"
        );

        // SAFETY: `first` is the placeholder this test reserved, never mapped.
        let released = unsafe { crate::kernelx::VirtualFree(first, 0, MEM_RELEASE.0) };
        assert_ne!(released, 0, "the left reservation releases on its own");
        assert_eq!(
            state_at(second),
            MEM_RESERVE,
            "releasing the left neighbour leaves the second reservation reserved"
        );

        assert_ne!(free_physical(&mut pages), 0, "the page frees");
        release(second);
    }

    #[test]
    fn unmap_never_merges_an_adjacent_reservation() {
        const PAGE: usize = PAGE_SIZE_64KB;
        let registry = crate::kernelx::title_memory::registry();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");

        let Some((first, second)) = adjacent_placeholders() else {
            assert_ne!(
                free_physical(&mut pages),
                0,
                "the page frees when no adjacent pair was found"
            );
            panic!("could not force two adjacent 64 KiB placeholder reservations in 8 tries");
        };
        let first_base = first as usize;
        let second_base = second as usize;

        assert_eq!(map(first, &mut pages), first, "the first reservation maps");
        assert_eq!(unmap(first, 1), first, "the first reservation unmaps");

        assert_eq!(
            registry.placeholder(first_base).map(|(end, _)| end),
            Some(first_base + PAGE),
            "the first reservation's placeholder keeps its own extent"
        );
        assert_eq!(
            registry.placeholder(second_base).map(|(end, _)| end),
            Some(second_base + PAGE),
            "the adjacent reservation is not merged into the first"
        );

        let mut two = allocate_physical(MEM_64K_PAGES_FLAGS, 2).expect("two physical pages");
        let before = refused_physical();
        assert!(
            map(first, &mut two).is_null(),
            "a map spanning the two reservations is refused"
        );
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
        assert_eq!(refused_physical(), before + 1, "the refusal is counted");

        // SAFETY: `second` is the placeholder this test reserved, never mapped.
        let released = unsafe { crate::kernelx::VirtualFree(second, 0, MEM_RELEASE.0) };
        assert_ne!(released, 0, "the second reservation releases on its own");
        assert_eq!(
            state_at(first),
            MEM_RESERVE,
            "releasing the neighbour leaves the first reservation reserved"
        );

        assert_ne!(free_physical(&mut two), 0, "the two pages free");
        assert_ne!(free_physical(&mut pages), 0, "the page frees");
        release(first);
    }

    #[test]
    fn scatter_maps_runs_as_views() {
        let registry = crate::kernelx::title_memory::registry();
        let provider = crate::kernelx::title_memory();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 6).expect("six physical pages");
        let (id, _, _) = decode(pages[0] as u64).expect("the page number decodes");
        let base = reserve(4 * PAGE_SIZE_64KB) as usize;
        let addresses = [
            base as *mut c_void,
            (base + PAGE_SIZE_64KB) as *mut c_void,
            (base + 2 * PAGE_SIZE_64KB) as *mut c_void,
            (base + 3 * PAGE_SIZE_64KB) as *mut c_void,
        ];
        let mut array = [pages[0], pages[1], pages[4], pages[5]];
        // SAFETY: the addresses are a live placeholder range in ascending order and every page
        // number is live and unmapped.
        let mapped = unsafe {
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), addresses.len(), array.as_mut_ptr())
        };
        assert_ne!(mapped, 0, "the scatter maps");
        assert_eq!(
            registry.view_covering(base),
            Some((base, 2 * PAGE_SIZE_64KB)),
            "pages [0,1] map as one view"
        );
        assert_eq!(
            registry.view_covering(base + PAGE_SIZE_64KB),
            Some((base, 2 * PAGE_SIZE_64KB)),
            "the second page is inside that view"
        );
        assert_eq!(
            registry.view_covering(base + 2 * PAGE_SIZE_64KB),
            Some((base + 2 * PAGE_SIZE_64KB, 2 * PAGE_SIZE_64KB)),
            "pages [4,5] map as a second view"
        );
        assert_eq!(
            registry.view_covering(base + 3 * PAGE_SIZE_64KB),
            Some((base + 2 * PAGE_SIZE_64KB, 2 * PAGE_SIZE_64KB)),
            "the fourth page is inside the second view"
        );

        let first = provider
            .try_pin(TitleVa::new(base as u64), (2 * PAGE_SIZE_64KB) as u64)
            .expect("the first run pins");
        match &first.backing {
            Backing::SectionView { offset, .. } => {
                assert_eq!(*offset, 0, "the first run starts at offset zero")
            }
            other => panic!("expected a section view, got {other:?}"),
        }
        let second = provider
            .try_pin(
                TitleVa::new((base + 2 * PAGE_SIZE_64KB) as u64),
                (2 * PAGE_SIZE_64KB) as u64,
            )
            .expect("the second run pins");
        match &second.backing {
            Backing::SectionView { offset, .. } => assert_eq!(
                *offset,
                (4 * PAGE_SIZE_64KB) as u64,
                "the second run starts at its first page index"
            ),
            other => panic!("expected a section view, got {other:?}"),
        }
        // SAFETY: both tokens are the armed tokens of their successful pins.
        unsafe {
            provider.unpin(&first);
            provider.unpin(&second);
        }

        // SAFETY: every address is a page of the live range and the null array is the unmap.
        let unmapped = unsafe {
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), addresses.len(), std::ptr::null_mut())
        };
        assert_ne!(unmapped, 0, "the scatter unmaps");
        assert_eq!(
            registry.placeholder(base).map(|(end, _)| end),
            Some(base + 4 * PAGE_SIZE_64KB),
            "the reservation is one placeholder again"
        );
        {
            let table = lock_physical_pages();
            assert!(
                table.mapped_pages[id as usize]
                    .iter()
                    .all(|count| *count == 0),
                "every scattered view decremented its pages"
            );
            assert!(
                !table.views.iter().any(|view| view.id == id),
                "no view of the allocation stays in the table"
            );
        }
        assert_ne!(
            free_physical(&mut pages),
            0,
            "the pages free once every view is gone"
        );
        release(base as *mut c_void);
    }

    #[test]
    fn map_past_reservation_is_refused() {
        let registry = crate::kernelx::title_memory::registry();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 2).expect("two physical pages");
        let placeholder = reserve(PAGE_SIZE_64KB);
        let base = placeholder as usize;
        let entries = registry.entry_count();

        // SAFETY: the request names the live one-page placeholder, so its second page runs past
        // the reservation and must be refused before any split.
        let refused = unsafe { XMemMapPhysicalPages(placeholder, 2, pages.as_mut_ptr()) };
        assert!(refused.is_null(), "a map past the reservation is refused");
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
        assert_eq!(
            state_at(placeholder),
            MEM_RESERVE,
            "the placeholder was not split"
        );
        assert_eq!(
            registry.placeholder(base).map(|(end, _)| end),
            Some(base + PAGE_SIZE_64KB),
            "the placeholder extent is intact"
        );
        assert_eq!(
            registry.entry_count(),
            entries,
            "the refusal registers nothing"
        );
        assert_eq!(registry.view_covering(base), None, "no view is registered");

        assert_eq!(
            map(placeholder, &mut pages[..1]),
            placeholder,
            "the intact placeholder still maps its own extent"
        );
        assert_eq!(unmap(placeholder, 1), placeholder);
        assert_ne!(
            free_physical(&mut pages),
            0,
            "the pages free after the unmap"
        );
        release(placeholder);
    }

    #[test]
    fn pinned_view_refuses_unmap() {
        let registry = crate::kernelx::title_memory::registry();
        let provider = crate::kernelx::title_memory();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");
        let placeholder = reserve(PAGE_SIZE_64KB);
        assert_eq!(map(placeholder, &mut pages), placeholder);
        let base = placeholder as usize;
        let pinned = provider
            .try_pin(TitleVa::new(base as u64), PAGE_SIZE_64KB as u64)
            .expect("the mapped view pins");

        let refused = unmap(placeholder, 1);
        assert!(refused.is_null(), "a pinned view refuses the unmap");
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_BUSY);
        assert_eq!(
            registry.view_covering(base),
            Some((base, PAGE_SIZE_64KB)),
            "the view stays registered"
        );

        // SAFETY: `pinned` is the armed token of the successful pin.
        unsafe { provider.unpin(&pinned) };
        assert_eq!(
            unmap(placeholder, 1),
            placeholder,
            "the unpinned view unmaps"
        );
        assert_ne!(
            free_physical(&mut pages),
            0,
            "the page frees once the view is gone"
        );
        release(placeholder);
    }

    #[test]
    fn pin_and_unmap_linearise() {
        let registry = crate::kernelx::title_memory::registry();
        let provider = crate::kernelx::title_memory();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");
        let placeholder = reserve(PAGE_SIZE_64KB);
        let base = placeholder as usize;
        assert_eq!(map(placeholder, &mut pages), placeholder);

        // Pin first: the unmap is refused with ERROR_BUSY.
        let pinned = provider
            .try_pin(TitleVa::new(base as u64), PAGE_SIZE_64KB as u64)
            .expect("the view pins");
        {
            let mut table = lock_physical_pages();
            assert_eq!(
                unmap_view_locked(&mut table, base, PAGE_SIZE_64KB),
                Err(ERROR_BUSY.0),
                "a pin-first unmap is refused"
            );
        }
        // SAFETY: `pinned` is the armed token.
        unsafe { provider.unpin(&pinned) };

        // Mutation first, native call paused: a pin cannot be certified while the unmap may run.
        // The unmap drives the physical table exactly as the public entry point does, so the
        // view and its per-page count are cleared when the call commits.
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        registry.set_before_native(Some(Arc::new(move || {
            let _ = reached_tx.send(());
            let _ = release_rx
                .lock()
                .expect("the release gate is not poisoned")
                .recv();
        })));
        let mutation = {
            thread::spawn(move || {
                let mut table = lock_physical_pages();
                unmap_view_locked(&mut table, base, PAGE_SIZE_64KB)
            })
        };
        reached_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the unmap reaches its native call");
        assert!(
            provider
                .try_pin(TitleVa::new(base as u64), PAGE_SIZE_64KB as u64)
                .is_none(),
            "a pin cannot be certified while the unmap is in progress"
        );
        release_tx.send(()).expect("the paused unmap resumes");
        assert_eq!(
            mutation.join().expect("the mutation thread finishes"),
            Ok(()),
            "the unmap succeeds"
        );
        registry.set_before_native(None);
        assert!(
            provider
                .try_pin(TitleVa::new(base as u64), PAGE_SIZE_64KB as u64)
                .is_none(),
            "the view is gone"
        );

        // The restored placeholder maps again and its view pins.
        assert_eq!(map(placeholder, &mut pages), placeholder);
        let pinned = provider
            .try_pin(TitleVa::new(base as u64), PAGE_SIZE_64KB as u64)
            .expect("the remapped view pins");
        // SAFETY: `pinned` is the armed token.
        unsafe { provider.unpin(&pinned) };
        assert_eq!(unmap(placeholder, 1), placeholder);
        assert_ne!(
            free_physical(&mut pages),
            0,
            "the page frees after the table saw the unmap"
        );
        release(placeholder);
    }

    #[test]
    fn concurrent_map_unmap() {
        const ROUNDS: u32 = 1_000;
        const PAGES: usize = 3;
        let registry = crate::kernelx::title_memory::registry();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 1).expect("a physical page");
        let page = pages[0];
        let placeholder = reserve(PAGES * PAGE_SIZE_64KB);
        assert!(!placeholder.is_null(), "the reservation succeeds");
        let base = placeholder as usize;
        // The middle page, so every winning map splits a prefix and a suffix and every winning
        // unmap coalesces both back into the whole reservation.
        let target = base + PAGE_SIZE_64KB;
        let results: Arc<Mutex<Vec<(usize, WIN32_ERROR)>>> =
            Arc::new(Mutex::new(Vec::with_capacity(2)));
        let gate = Arc::new(Barrier::new(3));
        let done = Arc::new(Barrier::new(3));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let results = Arc::clone(&results);
                let gate = Arc::clone(&gate);
                let done = Arc::clone(&done);
                thread::spawn(move || {
                    for round in 0..ROUNDS {
                        gate.wait();
                        let mut array = [page];
                        // SAFETY: `target` is the live middle page of the placeholder and
                        // `page` is its live page number; the null array at odd rounds is the
                        // documented unmap.
                        let (result, error) = unsafe {
                            if round % 2 == 0 {
                                let mapped = XMemMapPhysicalPages(
                                    target as *mut c_void,
                                    1,
                                    array.as_mut_ptr(),
                                );
                                (mapped as usize, GetLastError())
                            } else {
                                let unmapped = XMemMapPhysicalPages(
                                    target as *mut c_void,
                                    1,
                                    std::ptr::null_mut(),
                                );
                                (unmapped as usize, GetLastError())
                            }
                        };
                        results
                            .lock()
                            .expect("the result list is not poisoned")
                            .push((result, error));
                        done.wait();
                    }
                })
            })
            .collect();

        for round in 0..ROUNDS {
            results
                .lock()
                .expect("the result list is not poisoned")
                .clear();
            gate.wait();
            done.wait();
            let observed: Vec<(usize, WIN32_ERROR)> = results
                .lock()
                .expect("the result list is not poisoned")
                .drain(..)
                .collect();
            assert_eq!(observed.len(), 2, "both threads report round {round}");
            let successes = observed.iter().filter(|(result, _)| *result != 0).count();
            assert_eq!(successes, 1, "round {round}: exactly one call succeeds");
            for (result, error) in &observed {
                if *result == 0 {
                    assert!(
                        *error == ERROR_BUSY || *error == ERROR_INVALID_PARAMETER,
                        "round {round}: a losing call reports ERROR_BUSY or ERROR_INVALID_PARAMETER, got {error:?}"
                    );
                }
            }
            if round % 2 == 0 {
                assert_eq!(
                    registry.view_covering(target),
                    Some((target, PAGE_SIZE_64KB)),
                    "round {round}: the winning map leaves the middle view"
                );
                assert_eq!(
                    registry.placeholder(base).map(|(end, _)| end),
                    Some(target),
                    "round {round}: the split prefix is still registered"
                );
                assert_eq!(
                    registry
                        .placeholder(target + PAGE_SIZE_64KB)
                        .map(|(end, _)| end),
                    Some(base + PAGES * PAGE_SIZE_64KB),
                    "round {round}: the split suffix is still registered"
                );
                assert_eq!(
                    registry.entry_count(),
                    3,
                    "round {round}: the registry holds the two pieces and the view, nothing else"
                );
            } else {
                assert_eq!(
                    registry.view_covering(target),
                    None,
                    "round {round}: the winning unmap leaves no view"
                );
                assert_eq!(
                    registry.placeholder(base).map(|(end, _)| end),
                    Some(base + PAGES * PAGE_SIZE_64KB),
                    "round {round}: the split and coalesced placeholder covers the whole reservation"
                );
                assert_eq!(
                    registry.entry_count(),
                    1,
                    "round {round}: the unmap leaves one placeholder entry, nothing else"
                );
            }
        }
        for worker in workers {
            worker.join().expect("the worker finishes");
        }

        // The loop ends on an unmap, so the registry reports the whole reservation again and a
        // fresh map of the same page still succeeds.
        assert_eq!(
            registry.placeholder(base).map(|(end, _)| end),
            Some(base + PAGES * PAGE_SIZE_64KB),
            "the reservation is whole after the last unmap"
        );
        assert_eq!(
            map(target as *mut c_void, &mut pages),
            target as *mut c_void,
            "the restored reservation maps again"
        );
        assert_eq!(unmap(target as *mut c_void, 1), target as *mut c_void);
        assert_ne!(
            free_physical(&mut pages),
            0,
            "the page frees once every view is gone"
        );
        release(placeholder);
    }

    #[test]
    fn pin_across_views_is_none() {
        let registry = crate::kernelx::title_memory::registry();
        let provider = crate::kernelx::title_memory();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 3).expect("three physical pages");
        let base = reserve(2 * PAGE_SIZE_64KB) as usize;
        let addresses = [base as *mut c_void, (base + PAGE_SIZE_64KB) as *mut c_void];
        let mut array = [pages[0], pages[2]];
        // SAFETY: two reserved addresses and two live, non-consecutive page numbers force two
        // single-page views.
        let mapped =
            unsafe { XMemMapPhysicalPagesScatter(addresses.as_ptr(), 2, array.as_mut_ptr()) };
        assert_ne!(mapped, 0, "the two views map");
        assert_eq!(
            registry.view_covering(base),
            Some((base, PAGE_SIZE_64KB)),
            "the left view is one page"
        );
        assert_eq!(
            registry.view_covering(base + PAGE_SIZE_64KB),
            Some((base + PAGE_SIZE_64KB, PAGE_SIZE_64KB)),
            "the right view is one page"
        );

        assert!(
            provider
                .try_pin(TitleVa::new(base as u64), (2 * PAGE_SIZE_64KB) as u64)
                .is_none(),
            "a pin across two adjacent views returns None"
        );
        let left = provider
            .try_pin(TitleVa::new(base as u64), PAGE_SIZE_64KB as u64)
            .expect("the left view pins alone");
        let right = provider
            .try_pin(
                TitleVa::new((base + PAGE_SIZE_64KB) as u64),
                PAGE_SIZE_64KB as u64,
            )
            .expect("the right view pins alone");
        // SAFETY: both tokens are the armed tokens of their successful pins.
        unsafe {
            provider.unpin(&left);
            provider.unpin(&right);
        }
        // SAFETY: the two reserved addresses and the null page array request the unmap.
        assert_ne!(
            unsafe { XMemMapPhysicalPagesScatter(addresses.as_ptr(), 2, std::ptr::null_mut()) },
            0
        );
        free_physical(&mut pages);
        release(base as *mut c_void);
    }

    #[test]
    fn pin_returns_section_view_offset() {
        let provider = crate::kernelx::title_memory();
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 4).expect("four physical pages");
        let base = reserve(2 * PAGE_SIZE_64KB) as usize;
        let mut array = [pages[2], pages[3]];
        assert_eq!(
            map(base as *mut c_void, &mut array),
            base as *mut c_void,
            "the pages map"
        );

        let pinned = provider
            .try_pin(TitleVa::new(base as u64), (2 * PAGE_SIZE_64KB) as u64)
            .expect("the view pins");
        match &pinned.backing {
            Backing::SectionView { section, offset } => {
                assert_eq!(
                    *offset,
                    (2 * PAGE_SIZE_64KB) as u64,
                    "the offset is the first page index times the page size"
                );
                let mut flags = 0u32;
                // SAFETY: the pinned section handle is open for the pin's lifetime and `flags`
                // is a valid out word.
                assert!(
                    unsafe { GetHandleInformation(HANDLE(section.0 as *mut c_void), &mut flags) }
                        .is_ok(),
                    "the pinned section handle is open"
                );
            }
            other => panic!("expected a section view, got {other:?}"),
        }

        let tail = provider
            .try_pin(
                TitleVa::new((base + PAGE_SIZE_64KB) as u64),
                PAGE_SIZE_64KB as u64,
            )
            .expect("a sub-range of the view pins");
        match &tail.backing {
            Backing::SectionView { offset, .. } => assert_eq!(
                *offset,
                (3 * PAGE_SIZE_64KB) as u64,
                "the sub-range offset is its page index times the page size"
            ),
            other => panic!("expected a section view, got {other:?}"),
        }

        // SAFETY: both tokens are the armed tokens of their successful pins.
        unsafe {
            provider.unpin(&pinned);
            provider.unpin(&tail);
        }
        assert_eq!(unmap(base as *mut c_void, 2), base as *mut c_void);
        assert_ne!(
            free_physical(&mut pages),
            0,
            "the pages free once the view is gone"
        );
        release(base as *mut c_void);
    }

    #[test]
    fn free_unmapped_sibling_while_mapped() {
        let mut pages = allocate_physical(MEM_64K_PAGES_FLAGS, 2).expect("two physical pages");
        let placeholder = reserve(PAGE_SIZE_64KB);
        assert_eq!(
            map(placeholder, &mut pages[..1]),
            placeholder,
            "the first page maps"
        );

        let mut sibling = [pages[1]];
        assert_ne!(
            free_physical(&mut sibling),
            0,
            "an unmapped sibling page frees while the other is mapped"
        );
        let mut mapped = [pages[0]];
        let before = refused_physical();
        assert_eq!(
            free_physical(&mut mapped),
            0,
            "the mapped page refuses its free"
        );
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_BUSY);
        assert_eq!(refused_physical(), before + 1, "the refusal is counted");

        assert_eq!(unmap(placeholder, 1), placeholder);
        assert_ne!(free_physical(&mut mapped), 0, "the unmapped page frees");
        release(placeholder);
    }

    #[test]
    fn tools_memory_is_unavailable() {
        let before = tools_memory_checks();
        // SAFETY: the call takes no arguments and touches no caller memory.
        let available = unsafe { XMemIsToolsMemAvailable() };
        assert_eq!(
            available, 0,
            "a PC host has no tools partition, which the public page documents as FALSE"
        );
        assert_eq!(
            tools_memory_checks(),
            before + 1,
            "the answer is recorded as a counted event"
        );
    }

    #[test]
    fn working_set_refuses_null_out() {
        let before = refused_working_set();
        // SAFETY: the null out-pointer is exactly the refusal this call documents; the function
        // must not dereference it.
        let result = unsafe { XMemGetWorkingSetStatistics(0, std::ptr::null_mut()) };
        assert_eq!(result, 0, "a null statistics pointer is refused");
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
        assert_eq!(
            refused_working_set(),
            before + 1,
            "the null-pointer refusal is counted"
        );
    }

    #[test]
    fn working_set_does_not_touch_the_caller_buffer() {
        const SIZE: usize = 256;
        const PATTERN: u8 = 0xA7;
        let mut buffer = [PATTERN; SIZE];
        let before = refused_working_set();
        // SAFETY: `buffer` is a live writable array of `SIZE` bytes and the call must leave every
        // byte alone; that is the property under test.
        let result =
            unsafe { XMemGetWorkingSetStatistics(0, buffer.as_mut_ptr().cast::<c_void>()) };
        assert_eq!(result, 0, "the call refuses");
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_NOT_SUPPORTED);
        assert_eq!(
            buffer, [PATTERN; SIZE],
            "the caller's buffer is provably untouched"
        );
        assert_eq!(
            refused_working_set(),
            before + 1,
            "the refusal is recorded as a counted event"
        );
    }

    #[test]
    fn working_set_refuses_every_flag_set() {
        // The public `XMemGetWorkingSetStatistics` page names the `XMEM_WORKING_SET_*` partitions
        // but gives no numeric values; a refusal must not depend on the word. The named
        // all-partitions flag is exercised through arbitrary words too.
        for flags in [0u32, 1, 0x1f, 0x8000_0000, u32::MAX] {
            let mut buffer = [0u8; 64];
            let before = refused_working_set();
            // SAFETY: `buffer` is a live writable array the call must not write; that is the
            // property under test.
            let result =
                unsafe { XMemGetWorkingSetStatistics(flags, buffer.as_mut_ptr().cast::<c_void>()) };
            assert_eq!(result, 0, "flag word {flags:#x} is refused");
            // SAFETY: reading this thread's last-error code.
            assert_eq!(unsafe { GetLastError() }, ERROR_NOT_SUPPORTED);
            assert_eq!(buffer, [0u8; 64], "flag word {flags:#x} writes nothing");
            assert_eq!(
                refused_working_set(),
                before + 1,
                "flag word {flags:#x} is counted"
            );
        }
    }

    #[test]
    fn transfer_memory_is_a_counted_stub() {
        let before = refused_transfer_memory();
        // SAFETY: the call takes only scalar arguments and touches no caller memory.
        let result = unsafe { XMemTransferMemory(0, 4096) };
        assert_eq!(result, 0, "the authorization-restricted call refuses");
        // SAFETY: reading this thread's last-error code.
        assert_eq!(unsafe { GetLastError() }, ERROR_NOT_SUPPORTED);
        assert_eq!(
            refused_transfer_memory(),
            before + 1,
            "the stub call is counted"
        );
    }
}
