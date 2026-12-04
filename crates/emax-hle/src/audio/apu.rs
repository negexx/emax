//! The APU address space the console audio HLE exposes through `acphal`: the SHAPE context region and the cached and
//! non-cached heap parts, with the 32-bit address translation over them.
//!
//! The region layout and the block lists live here. The `acphal` entry points and xapu's connection buffers call into
//! this module; nothing outside `audio` does. A `Region` is a plain descriptor over one `VirtualAlloc` and has no
//! `Drop`: its owner releases it through `Region::free`, and the ones held by `State` live for the whole process.

use std::ffi::c_void;
use std::ptr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use windows::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE};

use super::{E_FAIL, E_OUTOFMEMORY, S_OK};

/// Where the SHAPE context region starts in the 32-bit APU address space.
pub(super) const SHAPE_APU: u32 = 0x1000_0000;

/// The SHAPE context region's size: one 16 MiB `VirtualAlloc` reserved and committed up front.
pub(super) const SHAPE_LEN: usize = 16 * 1024 * 1024;

/// Where the cached heap part starts in the 32-bit APU address space.
const CACHED_APU: u32 = 0x4000_0000;

/// The boundary the non-cached heap part starts on, past the cached part.
const PAGE_SIZE: u64 = 0x1_0000;

/// The alignment every SHAPE context array is bumped to.
const SLOT_ALIGN: usize = 256;

/// The element sizes of the six SHAPE context arrays; XMA is index 4 with 64-byte contexts.
const ELEMENT_SIZES: [usize; 6] = [256, 256, 256, 256, 64, 256];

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
}

/// One committed `VirtualAlloc` region and the 32-bit APU base it answers at.
///
/// The descriptor owns nothing: whoever allocated it calls `Region::free` when the region is no longer needed.
pub(super) struct Region {
    pub(super) va: usize,
    pub(super) apu: u32,
    pub(super) len: usize,
}

impl Region {
    /// Reserves and commits `len` zeroed, read-write bytes, reporting the region at APU address `apu`.
    pub(super) fn allocate(len: usize, apu: u32) -> Option<Region> {
        // SAFETY: a null address asks Windows to choose the region and the flags request one private read-write
        // reserve-and-commit. The block is released by `Region::free` or lives for the process.
        let va = unsafe {
            native::VirtualAlloc(
                ptr::null(),
                len.max(1),
                MEM_RESERVE.0 | MEM_COMMIT.0,
                PAGE_READWRITE.0,
            )
        };
        if va.is_null() {
            return None;
        }
        Some(Region {
            va: va as usize,
            apu,
            len,
        })
    }

    /// Releases the region. A second call is a no-op, because the descriptor is zeroed after the release.
    pub(super) fn free(&mut self) {
        if self.va == 0 {
            return;
        }
        // SAFETY: `va` came from `Region::allocate` and has not been freed since; `MEM_RELEASE` requires a zero size.
        unsafe { native::VirtualFree(self.va as *mut c_void, 0, MEM_RELEASE.0) };
        self.va = 0;
        self.len = 0;
    }

    fn translate_va(&self, va: usize) -> Option<u32> {
        let offset = va.checked_sub(self.va)?;
        if offset >= self.len {
            return None;
        }
        self.apu.checked_add(u32::try_from(offset).ok()?)
    }

    fn translate_apu(&self, apu: u32) -> Option<usize> {
        let offset = apu.checked_sub(self.apu)?;
        if usize::try_from(offset).ok()? >= self.len {
            return None;
        }
        self.va.checked_add(usize::try_from(offset).ok()?)
    }
}

/// One live block of a heap part, at a byte offset from the part's start.
struct Block {
    offset: usize,
    len: usize,
}

/// One heap part: its region and the live blocks in it, sorted by offset.
struct Part {
    region: Region,
    blocks: Vec<Block>,
}

impl Part {
    fn new(region: Region) -> Part {
        Part {
            region,
            blocks: Vec::new(),
        }
    }

    /// First-fit allocates a zeroed block of `size` bytes at `align` and returns its virtual and APU addresses.
    fn allocate(&mut self, size: usize, align: usize) -> Option<(usize, u32)> {
        let size = size.max(1);
        let mut cursor = 0usize;
        let mut slot = None;
        for (index, block) in self.blocks.iter().enumerate() {
            let offset = align_up(cursor, align)?;
            if offset.checked_add(size)? <= block.offset {
                slot = Some((index, offset));
                break;
            }
            cursor = block.offset.checked_add(block.len)?;
        }
        let (index, offset) = match slot {
            Some(slot) => slot,
            None => {
                let offset = align_up(cursor, align)?;
                if offset.checked_add(size)? > self.region.len {
                    return None;
                }
                (self.blocks.len(), offset)
            }
        };
        let start = self.region.va.checked_add(offset)?;
        let apu = self.region.apu.checked_add(u32::try_from(offset).ok()?)?;
        self.blocks.insert(index, Block { offset, len: size });
        // SAFETY: `start` is inside the region this descriptor committed read-write for `region.len` bytes, and
        // `offset + size` was checked against that length. The region is emax-owned, not title memory.
        unsafe { ptr::write_bytes(start as *mut u8, 0, size) };
        Some((start, apu))
    }

    /// Returns the live block starting at `va`, if this part has one.
    fn free(&mut self, va: usize) -> bool {
        let Some(offset) = va.checked_sub(self.region.va) else {
            return false;
        };
        let Some(index) = self.blocks.iter().position(|block| block.offset == offset) else {
            return false;
        };
        self.blocks.remove(index);
        true
    }

    /// Reports whether `va` lies inside one of this part's live blocks.
    fn live(&self, va: usize) -> bool {
        let Some(offset) = va.checked_sub(self.region.va) else {
            return false;
        };
        self.blocks
            .iter()
            .any(|block| offset >= block.offset && offset - block.offset < block.len)
    }
}

/// The SHAPE context region and the bump pointer over it.
struct Shape {
    region: Option<Region>,
    next: usize,
    live: bool,
}

impl Shape {
    const fn new() -> Shape {
        Shape {
            region: None,
            next: 0,
            live: false,
        }
    }
}

/// Both parts of the APU heap. The parts live for the whole process once created.
struct Heap {
    cached: Part,
    noncached: Part,
}

impl Heap {
    fn translate_va(&self, va: usize) -> Option<u32> {
        self.cached
            .region
            .translate_va(va)
            .or_else(|| self.noncached.region.translate_va(va))
    }

    fn translate_apu(&self, apu: u32) -> Option<usize> {
        self.cached
            .region
            .translate_apu(apu)
            .or_else(|| self.noncached.region.translate_apu(apu))
    }
}

struct State {
    shape: Shape,
    heap: Option<Heap>,
}

impl State {
    const fn new() -> State {
        State {
            shape: Shape::new(),
            heap: None,
        }
    }

    fn translate_va(&self, va: usize) -> Option<u32> {
        let shape = self
            .shape
            .region
            .as_ref()
            .and_then(|region| region.translate_va(va));
        shape.or_else(|| self.heap.as_ref().and_then(|heap| heap.translate_va(va)))
    }

    fn translate_apu(&self, apu: u32) -> Option<usize> {
        let shape = self
            .shape
            .region
            .as_ref()
            .and_then(|region| region.translate_apu(apu));
        shape.or_else(|| self.heap.as_ref().and_then(|heap| heap.translate_apu(apu)))
    }
}

/// The process-wide APU address space.
static STATE: Mutex<State> = Mutex::new(State::new());

fn lock() -> MutexGuard<'static, State> {
    // Recovering a poisoned lock is sound: every field is a plain descriptor or allocation ledger, and each entry
    // point revalidates what it touches instead of trusting an interrupted update.
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn align_up(value: usize, align: usize) -> Option<usize> {
    let mask = align.checked_sub(1)?;
    value.checked_add(mask).map(|value| value & !mask)
}

fn noncached_start(cached: u32) -> Option<u32> {
    let end = u64::from(CACHED_APU).checked_add(u64::from(cached))?;
    let aligned = end.checked_add(PAGE_SIZE - 1)? & !(PAGE_SIZE - 1);
    u32::try_from(aligned).ok()
}

/// Creates both heap parts. A second call fails and leaves the first heap alone.
pub(super) fn create_heap(cached: u32, noncached: u32) -> i32 {
    let mut state = lock();
    if state.heap.is_some() {
        return E_FAIL;
    }
    let Some(noncached_apu) = noncached_start(cached) else {
        return E_OUTOFMEMORY;
    };
    let Some(cached_region) = Region::allocate(cached as usize, CACHED_APU) else {
        return E_OUTOFMEMORY;
    };
    let Some(noncached_region) = Region::allocate(noncached as usize, noncached_apu) else {
        let mut cached_region = cached_region;
        cached_region.free();
        return E_OUTOFMEMORY;
    };
    state.heap = Some(Heap {
        cached: Part::new(cached_region),
        noncached: Part::new(noncached_region),
    });
    S_OK
}

/// First-fit allocates a zeroed block, trying the cached part before the non-cached one.
pub(super) fn alloc(size: u32, align: u32) -> Result<(usize, u32), i32> {
    let mut state = lock();
    let Some(heap) = state.heap.as_mut() else {
        return Err(E_FAIL);
    };
    let size = size as usize;
    let align = align as usize;
    if let Some(block) = heap.cached.allocate(size, align) {
        return Ok(block);
    }
    if let Some(block) = heap.noncached.allocate(size, align) {
        return Ok(block);
    }
    Err(E_OUTOFMEMORY)
}

/// Returns the block starting at `va`, reporting whether the pointer named one.
pub(super) fn free(va: usize) -> bool {
    let mut state = lock();
    let Some(heap) = state.heap.as_mut() else {
        return false;
    };
    if heap.cached.free(va) {
        return true;
    }
    heap.noncached.free(va)
}

/// Reports whether `va` lies inside a live block and is aligned to a non-zero power of two.
pub(super) fn is_valid(va: usize, align: u32) -> bool {
    if va == 0 || align == 0 || !align.is_power_of_two() {
        return false;
    }
    if !va.is_multiple_of(align as usize) {
        return false;
    }
    let state = lock();
    let Some(heap) = state.heap.as_ref() else {
        return false;
    };
    heap.cached.live(va) || heap.noncached.live(va)
}

/// Translates a virtual address inside the SHAPE region or either heap part to its APU address.
pub(super) fn translate_va(va: usize) -> Option<u32> {
    lock().translate_va(va)
}

/// Translates an APU address back to the virtual address that maps it.
pub(super) fn translate_apu(apu: u32) -> Option<usize> {
    lock().translate_apu(apu)
}

/// Bump-allocates one zeroed array per non-zero count and writes each pointer and APU address into `contexts`.
///
/// # Safety
/// The caller guarantees `contexts` points to a writable 0x60-byte SHAPE contexts struct whose counts at +0x00 are
/// readable.
pub(super) unsafe fn allocate_shape_contexts(contexts: *mut c_void) -> i32 {
    let mut state = lock();
    if state.shape.live {
        return E_FAIL;
    }

    // SAFETY: the caller guarantees the 0x60-byte contexts struct is readable and writable, and the six counts live
    // at +0x00..+0x18.
    let counts: [u32; 6] =
        std::array::from_fn(|index| unsafe { contexts.cast::<u32>().add(index).read_unaligned() });

    let mut lengths = [0usize; 6];
    let mut total = 0usize;
    for ((length, &count), &element) in lengths.iter_mut().zip(&counts).zip(&ELEMENT_SIZES) {
        let Some(bytes) = (count as usize).checked_mul(element) else {
            return E_OUTOFMEMORY;
        };
        let Some(bytes) = align_up(bytes, SLOT_ALIGN) else {
            return E_OUTOFMEMORY;
        };
        *length = bytes;
        let Some(next) = total.checked_add(bytes) else {
            return E_OUTOFMEMORY;
        };
        total = next;
    }
    if total > SHAPE_LEN {
        return E_OUTOFMEMORY;
    }

    if state.shape.region.is_none() {
        let Some(region) = Region::allocate(SHAPE_LEN, SHAPE_APU) else {
            return E_OUTOFMEMORY;
        };
        state.shape.region = Some(region);
    }
    let Some(region) = state.shape.region.as_ref() else {
        return E_OUTOFMEMORY;
    };

    let mut cursor = state.shape.next;
    let mut pointer_offset = 0x18usize;
    let mut apu_offset = 0x48usize;
    for (length, &count) in lengths.iter().zip(&counts) {
        if count != 0 {
            let Some(start) = region.va.checked_add(cursor) else {
                return E_OUTOFMEMORY;
            };
            let Ok(offset) = u32::try_from(cursor) else {
                return E_OUTOFMEMORY;
            };
            let Some(apu) = region.apu.checked_add(offset) else {
                return E_OUTOFMEMORY;
            };
            // SAFETY: `start` is inside the SHAPE region committed read-write for `SHAPE_LEN` bytes, and the cursor
            // never passes the total checked against that length. On a reused region the bytes may hold a released
            // array, hence the explicit zeroing.
            unsafe { ptr::write_bytes(start as *mut u8, 0, *length) };
            // SAFETY: the caller guarantees `contexts` is writable for 0x60 bytes, and both fields are inside it.
            unsafe {
                contexts
                    .cast::<u8>()
                    .add(pointer_offset)
                    .cast::<usize>()
                    .write_unaligned(start);
                contexts
                    .cast::<u8>()
                    .add(apu_offset)
                    .cast::<u32>()
                    .write_unaligned(apu);
            }
        }
        let Some(next) = cursor.checked_add(*length) else {
            return E_OUTOFMEMORY;
        };
        cursor = next;
        pointer_offset += 8;
        apu_offset += 4;
    }
    state.shape.next = cursor;
    state.shape.live = true;
    S_OK
}

/// Frees the SHAPE arrays. A call with no live contexts fails.
pub(super) fn release_shape_contexts() -> i32 {
    let mut state = lock();
    if !state.shape.live {
        return E_FAIL;
    }
    state.shape.live = false;
    state.shape.next = 0;
    S_OK
}
