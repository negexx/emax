//! Mapping a parsed PE image into this process: reserve, commit, copy, relocate, protect.
//!
//! A reservation is owned by [`ReservedImage`] until the full image has been validated and committed, so a failed
//! setup releases the range. The commit leaves every section writable because import binding writes the import address
//! tables afterwards; the loader's staged preparation sets the per-section protections once binding has finished. A
//! successful mapping is never released in production, because the host's process ends with the title; a stage that
//! fails after the commit releases it explicitly.

use std::ffi::c_void;

use emax_pe::{ImageLayout, PeError, PeImage, Relocation, TitleVa};

use windows::Win32::Foundation::GetLastError;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_NOACCESS,
    PAGE_PROTECTION_FLAGS, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    VirtualProtect,
};

use crate::LoaderError;

/// `IMAGE_SCN_MEM_EXECUTE` (`winnt.h`): the section can be executed.
const MEM_EXECUTE: u32 = 0x2000_0000;
/// `IMAGE_SCN_MEM_WRITE` (`winnt.h`): the section can be written.
const MEM_WRITE: u32 = 0x8000_0000;

/// `IMAGE_REL_BASED_ABSOLUTE`: padding, applied by doing nothing.
const KIND_ABSOLUTE: u8 = 0;
/// `IMAGE_REL_BASED_DIR64`: a 64-bit absolute address, shifted by the load delta.
const KIND_DIR64: u8 = 10;

/// `VirtualAlloc` places a reservation on a 64 KiB boundary; a base that is not one cannot be honoured exactly.
const ALLOCATION_GRANULARITY: u64 = 0x1_0000;
/// The kernel half of the address space starts here; no image may be mapped at or above it.
const USER_SPACE_END: u128 = 0x8000_0000_0000;

/// Where the loader may place the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BasePolicy {
    /// Use the preferred base when it is available; move the image when its relocations allow it.
    AllowRelocate,
    /// Refuse the launch unless the image can be placed at its preferred base.
    RequirePreferred,
    /// Place the image somewhere other than its preferred base, holding the preferred range during the choice.
    ForceRelocate,
}

/// An image in this process's address space. Its fields are read-only: the mapping is created, filled and protected
/// only by the loader's staged preparation, and nothing outside the crate can mutate or fabricate one.
#[derive(Debug)]
pub struct MappedImage {
    base: TitleVa,
    preferred_base: TitleVa,
    size: usize,
    relocated: bool,
}

impl MappedImage {
    /// Where the image actually is.
    pub fn base(&self) -> TitleVa {
        self.base
    }

    /// The base the image was linked for (`Headers::preferred_base`).
    pub fn preferred_base(&self) -> TitleVa {
        self.preferred_base
    }

    /// `SizeOfImage`: the span that was reserved and committed.
    pub fn size(&self) -> usize {
        self.size
    }

    /// True when the image was placed somewhere other than its preferred base, so base relocations were applied.
    pub fn relocated(&self) -> bool {
        self.relocated
    }

    /// Releases a committed mapping that failed preparation after the commit. Never called for an image that may have
    /// received title callbacks.
    pub(crate) fn release(self) {
        // SAFETY: `self.base` is the base of a committed allocation this value owns and has not released; MEM_RELEASE
        // takes the base of the reservation and a size of 0.
        let _ = unsafe { VirtualFree(self.base.get() as usize as *mut c_void, 0, MEM_RELEASE) };
    }
}

/// A range reserved for the image, owned until the image is committed or preparation fails.
///
/// Reservation is deliberately separate from commit: `boot` reserves here, before it reads the rest of the file, then
/// validates the full image and only then commits. Dropping an uncommitted or committed-but-unfinished range releases
/// it, so every setup error returns the address space.
pub(crate) struct ReservedImage {
    reservation: Reservation,
    base: TitleVa,
    preferred: TitleVa,
    size: u32,
}

impl ReservedImage {
    /// Reserves the image's range under `policy`. No allocation larger than the fixed prefix happens before this.
    pub(crate) fn reserve(layout: &ImageLayout, policy: BasePolicy) -> Result<Self, LoaderError> {
        let preferred = layout.preferred_base;
        let size = layout.image_len;
        let usable = preferred_is_usable(preferred.get(), size);
        let reservation = match policy {
            BasePolicy::RequirePreferred => {
                if !usable {
                    return Err(LoaderError::PreferredBaseUnavailable {
                        base: preferred.get(),
                    });
                }
                Reservation::reserve(Some(preferred.get()), size).ok_or(
                    LoaderError::PreferredBaseUnavailable {
                        base: preferred.get(),
                    },
                )?
            }
            BasePolicy::AllowRelocate => {
                let at_preferred = usable
                    .then(|| Reservation::reserve(Some(preferred.get()), size))
                    .flatten();
                match at_preferred {
                    Some(reserved) => reserved,
                    None => {
                        Reservation::reserve(None, size).ok_or_else(|| LoaderError::Reserve {
                            base: 0,
                            size,
                            code: last_error(),
                        })?
                    }
                }
            }
            BasePolicy::ForceRelocate => {
                let held = if usable {
                    Reservation::reserve(Some(preferred.get()), size)
                } else {
                    None
                };
                let reserved =
                    Reservation::reserve(None, size).ok_or_else(|| LoaderError::Reserve {
                        base: 0,
                        size,
                        code: last_error(),
                    })?;
                // Released before the commit, so only the base choice depended on the held range.
                drop(held);
                reserved
            }
        };
        let base = TitleVa::new(reservation.base());
        Ok(Self {
            reservation,
            base,
            preferred,
            size,
        })
    }

    /// Commits, fills and relocates the image. Every error before the mapping is disarmed releases the range.
    pub(crate) fn commit(self, pe: &PeImage<'_>) -> Result<MappedImage, LoaderError> {
        let entries = pe.relocation_entries().map_err(LoaderError::Parse)?;
        let relocated = self.base != self.preferred;
        if relocated && !entries.iter().any(|entry| entry.kind != KIND_ABSOLUTE) {
            return Err(LoaderError::PreferredBaseUnavailable {
                base: self.preferred.get(),
            });
        }
        let Self {
            reservation,
            base,
            preferred,
            size,
        } = self;
        let base_value = base.get();

        // SAFETY: `reservation` is the region reserved above; committing all of it read-write is what lets the headers
        // and sections be copied in. A null return is the failure case; `reservation` is released on return.
        let committed = unsafe {
            VirtualAlloc(
                Some(base_value as usize as *const _),
                size as usize,
                MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        if committed.is_null() {
            return Err(LoaderError::Reserve {
                base: base_value,
                size,
                code: last_error(),
            });
        }

        // SAFETY: the whole `size` span is committed read-write and owned by this call; nothing else references it.
        let image =
            unsafe { std::slice::from_raw_parts_mut(committed.cast::<u8>(), size as usize) };
        copy_image(pe, image)?;
        apply_relocations(
            image,
            &entries,
            base_value.wrapping_sub(preferred.get()) as i64,
        )?;

        // The mapping is the image now: it outlives this call, and the stages above own the transition to protected.
        reservation.disarm();
        Ok(MappedImage {
            base,
            preferred_base: preferred,
            size: size as usize,
            relocated,
        })
    }
}

/// The mapping entry point for the loader's colocated tests. Production reaches the mapping only through `boot`.
///
/// It deliberately skips `PeImage::layout`: these tests exercise mapping, binding and TLS against fixtures that are
/// hostile by construction, and `boot` is what refuses a hostile layout.
#[cfg(test)]
pub(crate) fn map(pe: &PeImage<'_>, force_relocate: bool) -> Result<MappedImage, LoaderError> {
    let layout = ImageLayout {
        preferred_base: pe.headers().preferred_base,
        image_len: pe.headers().size_of_image,
        headers_len: pe.headers().size_of_headers,
        stack_reserve: pe.headers().size_of_stack_reserve,
        stack_commit: pe.headers().size_of_stack_commit,
        heap_reserve: pe.headers().size_of_heap_reserve,
        heap_commit: pe.headers().size_of_heap_commit,
        sections: Vec::new(),
    };
    let policy = if force_relocate {
        BasePolicy::ForceRelocate
    } else {
        BasePolicy::AllowRelocate
    };
    ReservedImage::reserve(&layout, policy)?.commit(pe)
}

/// Applies base relocations to a mapped image: every `DIR64` entry at `rva` becomes `value + delta`, and `ABSOLUTE`
/// entries are skipped.
///
/// A kind other than those two, or an entry whose 8 bytes are not inside `image`, is an error and leaves `image`
/// untouched: all entries are validated before the first is applied.
pub fn apply_relocations(
    image: &mut [u8],
    entries: &[Relocation],
    delta: i64,
) -> Result<(), LoaderError> {
    for entry in entries {
        match entry.kind {
            KIND_ABSOLUTE => {}
            KIND_DIR64 => {
                let at = entry.rva.0 as usize;
                if at.checked_add(8).is_none_or(|end| end > image.len()) {
                    return Err(LoaderError::Parse(PeError::RvaOutOfBounds {
                        rva: entry.rva.0,
                    }));
                }
            }
            kind => {
                return Err(LoaderError::UnsupportedRelocation {
                    rva: entry.rva.0,
                    kind,
                });
            }
        }
    }
    for entry in entries.iter().filter(|entry| entry.kind == KIND_DIR64) {
        let at = entry.rva.0 as usize;
        let slot = &mut image[at..at + 8];
        let mut raw = [0u8; 8];
        raw.copy_from_slice(slot);
        slot.copy_from_slice(
            &u64::from_le_bytes(raw)
                .wrapping_add(delta as u64)
                .to_le_bytes(),
        );
    }
    Ok(())
}

impl MappedImage {
    /// Sets each section's protection from its characteristics (`R`, `RW`, `RX`, `RWX`), covering the section's
    /// virtual span so its zero-filled tail is protected like its file bytes. Called after binding, once nothing
    /// writes the image any more; only the loader's staged preparation may call it.
    pub(crate) fn protect_sections(&self, pe: &PeImage<'_>) -> Result<(), LoaderError> {
        for section in pe.sections() {
            let length = protection_length(section.virtual_size, section.raw_size) as usize;
            if length == 0 {
                continue;
            }
            let rva = section.virtual_address.0;
            let offset = rva as usize;
            if offset.checked_add(length).is_none_or(|end| end > self.size) {
                return Err(LoaderError::Parse(PeError::RvaOutOfBounds { rva }));
            }
            let address = self.base.get() + u64::from(rva);
            let mut previous = PAGE_PROTECTION_FLAGS(0);
            // SAFETY: `[address, address + length)` lies inside the mapping, whose whole span is committed;
            // `previous` is a valid out slot.
            let result = unsafe {
                VirtualProtect(
                    address as usize as *const _,
                    length,
                    section_protection(section.characteristics),
                    &mut previous,
                )
            };
            if result.is_err() {
                return Err(LoaderError::Protect {
                    rva,
                    code: last_error(),
                });
            }
        }
        Ok(())
    }
}

/// True when `VirtualAlloc` can place a `size`-byte image at exactly `base`: on an allocation granularity boundary,
/// non-zero, and entirely below the kernel half.
fn preferred_is_usable(base: u64, size: u32) -> bool {
    base != 0
        && base.is_multiple_of(ALLOCATION_GRANULARITY)
        && u128::from(base) + u128::from(size) <= USER_SPACE_END
}

/// A reserved range that is released when dropped unless it is armed into a mapping. Every reservation
/// [`ReservedImage`] makes goes through it, so no `?` or early return can leak one.
struct Reservation(*mut c_void);

impl Reservation {
    /// Reserves `size` bytes at `at` (or anywhere when `at` is `None`). `None` when the reservation failed, or when an
    /// explicit address came back rounded down to a different base.
    fn reserve(at: Option<u64>, size: u32) -> Option<Self> {
        let address: Option<*const c_void> = at.map(|base| base as usize as *const _);
        // SAFETY: a requested base must be free (or `None`, which lets Windows choose); the size and flags are plain
        // values. A null return is the failure case.
        let reserved = unsafe { VirtualAlloc(address, size as usize, MEM_RESERVE, PAGE_NOACCESS) };
        if reserved.is_null() {
            return None;
        }
        if at.is_some_and(|wanted| reserved as usize as u64 != wanted) {
            // Windows rounded the base down to its allocation granularity; that address is not the image's.
            // SAFETY: `reserved` is the reservation just made, released only here; MEM_RELEASE needs size 0.
            let _ = unsafe { VirtualFree(reserved, 0, MEM_RELEASE) };
            return None;
        }
        Some(Self(reserved))
    }

    fn base(&self) -> u64 {
        self.0 as usize as u64
    }

    /// Gives the range up to the mapping: dropping no longer releases it.
    fn disarm(self) {
        std::mem::forget(self);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the base of a reservation this value owns and has not released; MEM_RELEASE takes the
        // base of the reservation and a size of 0.
        let _ = unsafe { VirtualFree(self.0, 0, MEM_RELEASE) };
    }
}

/// Copies the headers and each section's mapped file bytes into `image`, whose commit zero-filled it.
///
/// `SizeOfHeaders` and `SizeOfImage` are read but not validated by `emax-pe`, so neither is trusted: a header span
/// ending past `SizeOfImage` is out of bounds, while headers running past the end of the file (Windows tolerates a
/// `SizeOfHeaders` rounded up past it) copy what the file has and leave the rest zero. A section whose span does not
/// fit `SizeOfImage` is out of bounds too.
fn copy_image(pe: &PeImage<'_>, image: &mut [u8]) -> Result<(), LoaderError> {
    let file = pe.bytes();
    let headers = pe.headers().size_of_headers as usize;
    if headers > image.len() {
        return Err(LoaderError::Parse(PeError::RvaOutOfBounds { rva: 0 }));
    }
    let headers = headers.min(file.len());
    image[..headers].copy_from_slice(&file[..headers]);

    for section in pe.sections() {
        let rva = section.virtual_address.0;
        let start = rva as usize;
        let span = protection_length(section.virtual_size, section.raw_size) as usize;
        if start.checked_add(span).is_none_or(|end| end > image.len()) {
            return Err(LoaderError::Parse(PeError::RvaOutOfBounds { rva }));
        }
        let raw = section.raw_offset as usize;
        let length = section.mapped_size() as usize;
        if length > 0 {
            let Some(source) = file.get(raw..raw + length) else {
                return Err(LoaderError::Parse(PeError::Truncated {
                    what: "section raw data",
                    offset: raw,
                }));
            };
            image[start..start + length].copy_from_slice(source);
        }
    }
    Ok(())
}

/// The span a section occupies in the image: `VirtualSize`, or `SizeOfRawData` when the virtual size is zero.
///
/// `map` copies and `protect_sections` protects this span; `run` validates the entry and the TLS callbacks against it.
/// All three share this function so the executed span can never exceed the protected one.
pub(crate) fn protection_length(virtual_size: u32, raw_size: u32) -> u32 {
    if virtual_size == 0 {
        raw_size
    } else {
        virtual_size
    }
}

/// `PAGE_*` for a section's `Characteristics`: execute selects a `PAGE_EXECUTE*` flag, write selects `*WRITE`, and a
/// section that is neither is read-only. `PAGE_EXECUTE` alone is not a valid protection on x64 (Windows reports it as
/// read and execute), so an executable section is always at least readable.
fn section_protection(characteristics: u32) -> PAGE_PROTECTION_FLAGS {
    let execute = characteristics & MEM_EXECUTE != 0;
    let writable = characteristics & MEM_WRITE != 0;
    match (execute, writable) {
        (true, true) => PAGE_EXECUTE_READWRITE,
        (true, false) => PAGE_EXECUTE_READ,
        (false, true) => PAGE_READWRITE,
        (false, false) => PAGE_READONLY,
    }
}

/// The Win32 error code of the last failed call on this thread.
fn last_error() -> i32 {
    // SAFETY: GetLastError only reads the calling thread's last-error value.
    unsafe { GetLastError() }.0 as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    use emax_pe::Rva;

    use windows::Win32::System::Memory::{
        MEM_FREE, MEMORY_BASIC_INFORMATION, VIRTUAL_ALLOCATION_TYPE, VirtualQuery,
    };

    fn relocation(rva: u32, kind: u8) -> Relocation {
        Relocation {
            rva: Rva(rva),
            kind,
        }
    }

    fn buffer_with_pointer(at: usize, value: u64) -> Vec<u8> {
        let mut buffer = vec![0u8; 0x40];
        buffer[at..at + 8].copy_from_slice(&value.to_le_bytes());
        buffer
    }

    fn u64_at(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
    }

    /// The mapping's bytes, read while its pages are still committed read-write (`map` leaves them so).
    fn mapped_bytes(mapped: &MappedImage) -> &[u8] {
        // SAFETY: `base` is the start of `size` committed bytes that are never released; the returned borrow is tied
        // to `mapped`, and the tests that read a section's bytes do not call `protect_sections` first.
        unsafe {
            std::slice::from_raw_parts(mapped.base().get() as usize as *const u8, mapped.size())
        }
    }

    #[test]
    fn dir64_entries_shift_by_a_positive_delta() {
        let mut buffer = buffer_with_pointer(0x10, 0x1_4000_1000);

        apply_relocations(&mut buffer, &[relocation(0x10, KIND_DIR64)], 0x2000)
            .expect("a DIR64 entry applies");

        assert_eq!(u64_at(&buffer, 0x10), 0x1_4000_3000);
    }

    #[test]
    fn dir64_entries_shift_by_a_negative_delta() {
        let mut buffer = buffer_with_pointer(0x10, 0x1_4000_1000);

        apply_relocations(&mut buffer, &[relocation(0x10, KIND_DIR64)], -0x2000)
            .expect("a DIR64 entry applies");

        assert_eq!(u64_at(&buffer, 0x10), 0x1_3FFF_F000);
    }

    #[test]
    fn absolute_entries_are_padding() {
        let mut buffer = buffer_with_pointer(0x10, 0xDEAD_BEEF);

        for delta in [0x2000i64, -0x2000] {
            apply_relocations(&mut buffer, &[relocation(0x10, KIND_ABSOLUTE)], delta)
                .expect("padding is skipped");
            assert_eq!(u64_at(&buffer, 0x10), 0xDEAD_BEEF);
        }
    }

    #[test]
    fn an_unsupported_relocation_type_is_rejected() {
        let mut buffer = buffer_with_pointer(0x10, 0x1122_3344);

        let error = apply_relocations(
            &mut buffer,
            &[relocation(0x08, KIND_DIR64), relocation(0x10, 3)],
            0x2000,
        )
        .expect_err("type 3 is not supported");

        assert!(
            matches!(
                error,
                LoaderError::UnsupportedRelocation { rva: 0x10, kind: 3 }
            ),
            "{error:?}"
        );
        assert_eq!(
            u64_at(&buffer, 0x08),
            0,
            "nothing is written, not even the entry before"
        );
    }

    #[test]
    fn a_relocation_past_the_image_is_rejected() {
        let mut buffer = buffer_with_pointer(0x10, 0x1122_3344);

        let error = apply_relocations(&mut buffer, &[relocation(0x40, KIND_DIR64)], 0x2000)
            .expect_err("an entry past the buffer cannot apply");

        assert!(
            matches!(
                error,
                LoaderError::Parse(PeError::RvaOutOfBounds { rva: 0x40 })
            ),
            "{error:?}"
        );
    }

    #[test]
    fn section_protection_follows_section_characteristics() {
        for (characteristics, expected) in [
            (0x4000_0040u32, PAGE_READONLY),
            (0xC000_0040, PAGE_READWRITE),
            (0x6000_0020, PAGE_EXECUTE_READ),
            (0xE000_0020, PAGE_EXECUTE_READWRITE),
            // x64 has no execute-without-read: an executable section is read and execute.
            (0x2000_0020, PAGE_EXECUTE_READ),
        ] {
            assert_eq!(
                section_protection(characteristics),
                expected,
                "{characteristics:#010x}"
            );
        }
    }

    const OPTIONAL: usize = 0x58;
    const OPTIONAL_LEN: u16 = 0xF0;
    const SECTION_TABLE: usize = OPTIONAL + OPTIONAL_LEN as usize;
    /// Optional header, past the 112 fixed bytes, slot 5 of the data directory table: `BaseReloc`.
    const BASE_RELOC_DIRECTORY: usize = OPTIONAL + 112 + 5 * 8;

    /// A minimal PE32+ image: one 0x10-byte `.text` section at RVA 0x1000, `SizeOfImage` 0x2000, no data directories.
    /// Hand-built because `emax-pe`'s builder is crate-private.
    fn minimal_image(image_base: u64) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x400];
        put(&mut bytes, 0, b"MZ");
        put(&mut bytes, 0x3C, &0x40u32.to_le_bytes());
        put(&mut bytes, 0x40, b"PE\0\0");
        put(&mut bytes, 0x44, &0x8664u16.to_le_bytes());
        put(&mut bytes, 0x46, &1u16.to_le_bytes());
        put(&mut bytes, 0x54, &OPTIONAL_LEN.to_le_bytes());
        put(&mut bytes, 0x56, &0x0022u16.to_le_bytes());
        put(&mut bytes, OPTIONAL, &0x020Bu16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 24, &image_base.to_le_bytes());
        put(&mut bytes, OPTIONAL + 32, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 36, &0x200u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 56, &0x2000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 60, &0x200u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 68, &2u16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 108, &16u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE, b".text\0\0\0");
        put(&mut bytes, SECTION_TABLE + 8, &0x10u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 12, &0x1000u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 16, &0x10u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 20, &0x200u32.to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 36,
            &0x6000_0020u32.to_le_bytes(),
        );
        bytes[0x200] = 0xC3;
        bytes
    }

    fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    }

    /// The minimal image with a one-block relocation directory holding `entries`, and a 64-bit absolute value
    /// `pointer` at RVA 0x1008 (inside `.text`) for a DIR64 entry at offset 0x008 to move.
    ///
    /// The block lives in the headers at RVA 0x180 (file 0x180, below `SizeOfHeaders` 0x200), so it never overlaps the
    /// section bytes a test inspects.
    fn image_with_relocations(image_base: u64, entries: &[u16], pointer: Option<u64>) -> Vec<u8> {
        const BLOCK: usize = 0x180;
        let mut bytes = minimal_image(image_base);
        let block_len = (8 + 2 * entries.len()) as u32;
        put(
            &mut bytes,
            BASE_RELOC_DIRECTORY,
            &(BLOCK as u32).to_le_bytes(),
        );
        put(
            &mut bytes,
            BASE_RELOC_DIRECTORY + 4,
            &block_len.to_le_bytes(),
        );
        put(&mut bytes, BLOCK, &0x1000u32.to_le_bytes());
        put(&mut bytes, BLOCK + 4, &block_len.to_le_bytes());
        for (index, entry) in entries.iter().enumerate() {
            put(&mut bytes, BLOCK + 8 + 2 * index, &entry.to_le_bytes());
        }
        if let Some(pointer) = pointer {
            put(&mut bytes, 0x208, &pointer.to_le_bytes());
        }
        bytes
    }

    fn state_at(address: u64) -> VIRTUAL_ALLOCATION_TYPE {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `info` is a valid out slot of the size passed; VirtualQuery only reads address-space metadata, so
        // any address may be queried.
        let written = unsafe {
            VirtualQuery(
                Some(address as usize as *const _),
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_ne!(written, 0, "VirtualQuery failed");
        info.State
    }

    /// A range that is free now: reserved, then released as late as possible so little else can take it in between.
    /// Callers must hold it until the image whose base it is has been parsed.
    fn spare_range(size: usize) -> *mut std::ffi::c_void {
        // SAFETY: a null base lets Windows choose; the caller releases the reservation with `release`.
        let spare = unsafe { VirtualAlloc(None, size, MEM_RESERVE, PAGE_NOACCESS) };
        assert!(!spare.is_null(), "the test needs a free range");
        spare
    }

    /// Releases a reservation made by the test.
    fn release(reservation: *mut std::ffi::c_void) {
        // SAFETY: `reservation` is the base of a region this test reserved and has not released; MEM_RELEASE takes
        // the base of the reservation and a size of 0.
        let _ = unsafe { VirtualFree(reservation, 0, MEM_RELEASE) };
    }

    #[test]
    fn headers_past_size_of_image_are_an_error_not_a_panic() {
        let mut bytes = image_with_relocations(0x1_4000_0000, &[0xA008], None);
        // Both fields are read but not validated by `emax-pe`, so the loader must not trust them: a file bigger than
        // the image whose headers are bigger still.
        bytes.resize(0x4000, 0);
        put(&mut bytes, OPTIONAL + 60, &0x4000u32.to_le_bytes());
        let pe = PeImage::parse(&bytes).expect("the image parses; only SizeOfHeaders is wrong");

        let error = map(&pe, true).expect_err("headers larger than SizeOfImage cannot be mapped");

        assert!(
            matches!(
                error,
                LoaderError::Parse(PeError::RvaOutOfBounds { rva: 0 })
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_malformed_relocation_directory_releases_the_preferred_reservation() {
        let spare = spare_range(0x2000);
        let image_base = spare as usize as u64;
        let mut bytes = minimal_image(image_base);
        put(
            &mut bytes,
            BASE_RELOC_DIRECTORY,
            &0x10_0000u32.to_le_bytes(),
        );
        put(&mut bytes, BASE_RELOC_DIRECTORY + 4, &16u32.to_le_bytes());
        let pe =
            PeImage::parse(&bytes).expect("the image parses; only its relocation directory is bad");
        release(spare);

        let error = map(&pe, false).expect_err("a malformed relocation directory is an error");

        assert!(
            matches!(error, LoaderError::Parse(PeError::RvaOutOfBounds { .. })),
            "{error:?}"
        );
        assert_eq!(
            state_at(image_base),
            MEM_FREE,
            "the failed map released the reservation it took"
        );
    }

    #[test]
    fn a_relocation_directory_of_only_absolute_padding_is_unrelocatable() {
        let bytes = image_with_relocations(0x1_4000_0000, &[0x0008], None);
        let pe = PeImage::parse(&bytes).expect("the image parses");
        assert_eq!(
            pe.relocation_entries()
                .expect("entries parse")
                .iter()
                .map(|entry| entry.kind)
                .collect::<Vec<_>>(),
            [KIND_ABSOLUTE],
            "the directory holds padding and nothing else"
        );

        let error = map(&pe, true).expect_err("padding cannot move an image");

        assert!(
            matches!(
                error,
                LoaderError::PreferredBaseUnavailable {
                    base: 0x1_4000_0000
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn map_reports_an_unsupported_relocation_and_releases_the_range() {
        let spare = spare_range(0x2000);
        let image_base = spare as usize as u64;
        let bytes = image_with_relocations(image_base, &[0x3010], None);
        let pe = PeImage::parse(&bytes).expect("the image parses");
        release(spare);

        let error = map(&pe, false).expect_err("a kind-3 entry cannot be applied");

        assert!(
            matches!(
                error,
                LoaderError::UnsupportedRelocation {
                    rva: 0x1010,
                    kind: 3
                }
            ),
            "{error:?}"
        );
        assert_eq!(
            state_at(image_base),
            MEM_FREE,
            "the failed map released the reservation it took"
        );
    }

    #[test]
    fn force_relocate_never_returns_the_preferred_base() {
        let spare = spare_range(0x2000);
        let image_base = spare as usize as u64;
        // A DIR64 entry whose value is an absolute address at the preferred base, so moving the image is visible.
        let bytes = image_with_relocations(image_base, &[0xA008], Some(image_base + 0x30));
        let pe = PeImage::parse(&bytes).expect("the image parses");
        release(spare);

        let mapped = map(&pe, true).expect("the image maps elsewhere");

        assert!(
            mapped.relocated(),
            "force_relocate means the preferred base"
        );
        assert_ne!(mapped.base().get(), image_base);
        let delta = mapped.base().get() as i128 - image_base as i128;
        assert_eq!(
            u64_at(mapped_bytes(&mapped), 0x1008) as i128,
            image_base as i128 + 0x30 + delta,
            "the absolute address moved with the image"
        );
    }

    #[test]
    fn an_unrelocatable_image_at_a_taken_base_is_an_error() {
        // SAFETY: a null base lets Windows choose; the region is released below.
        let taken = unsafe { VirtualAlloc(None, 0x4000, MEM_RESERVE, PAGE_NOACCESS) };
        assert!(!taken.is_null(), "the test needs a range of its own");
        let image_base = taken as usize as u64;
        let bytes = minimal_image(image_base);
        let pe = PeImage::parse(&bytes).expect("the minimal image parses");

        let error =
            map(&pe, false).expect_err("a taken preferred base with no relocations must fail");

        // SAFETY: `taken` is the reservation made above, released only here; MEM_RELEASE needs size 0.
        let _ = unsafe { VirtualFree(taken, 0, MEM_RELEASE) };
        assert!(
            matches!(error, LoaderError::PreferredBaseUnavailable { base } if base == image_base),
            "{error:?}"
        );
    }

    fn test_title_bytes() -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-titles/basic/basic.exe");
        std::fs::read(&path).unwrap_or_else(|error| {
            panic!(
                "cannot read {}: {error}; run `cargo xtask gen-test-title`",
                path.display()
            )
        })
    }

    /// Every byte of the headers and of each section's mapped raw data equals the file's, except inside a relocation
    /// slot, which the relocation moved.
    fn assert_file_bytes_are_mapped(mapped: &MappedImage, pe: &PeImage<'_>) {
        let file = pe.bytes();
        let image = mapped_bytes(mapped);
        let headers = (pe.headers().size_of_headers as usize).min(file.len());
        assert_eq!(
            &image[..headers],
            &file[..headers],
            "the headers are copied"
        );
        let slots: Vec<(usize, usize)> = pe
            .relocation_entries()
            .expect("relocations parse")
            .into_iter()
            .map(|entry| {
                let at = entry.rva.0 as usize;
                (at, at + 8)
            })
            .collect();
        for section in pe.sections() {
            let start = section.virtual_address.0 as usize;
            let raw = section.raw_offset as usize;
            for offset in 0..section.mapped_size() as usize {
                let at = start + offset;
                if slots.iter().any(|&(from, to)| (from..to).contains(&at)) {
                    continue;
                }
                assert_eq!(
                    image[at],
                    file[raw + offset],
                    "{} byte {offset:#x} at RVA {at:#x}",
                    section.name
                );
            }
        }
    }

    fn protection_at(address: u64) -> PAGE_PROTECTION_FLAGS {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `info` is a valid out slot of the size passed; VirtualQuery only reads address-space metadata, so
        // any address may be queried.
        let written = unsafe {
            VirtualQuery(
                Some(address as usize as *const _),
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_ne!(written, 0, "VirtualQuery failed");
        info.Protect
    }

    #[test]
    #[ignore = "needs cargo xtask gen-test-title"]
    fn mapping_the_test_title_at_its_preferred_base() {
        let bytes = test_title_bytes();
        let pe = PeImage::parse(&bytes).expect("the test title parses");

        let mapped = map(&pe, false).expect("the test title maps at its preferred base");

        assert!(!mapped.relocated(), "the preferred base was free");
        assert_eq!(mapped.base(), mapped.preferred_base());
        assert_eq!(mapped.base(), pe.headers().preferred_base);
        assert_eq!(mapped.size(), pe.headers().size_of_image as usize);
        assert_file_bytes_are_mapped(&mapped, &pe);

        mapped
            .protect_sections(&pe)
            .expect("the section protections are set");
        // Locate the sections by name: the generated title's layout is the fixture's, and its RVAs may move when the
        // fixture gains imports or code. What this proves is that the loader protects the page each section names with
        // the protection its characteristics call for.
        let section_rva = |name: &str| {
            pe.sections()
                .iter()
                .find(|section| section.name == name)
                .unwrap_or_else(|| panic!("the test title has a {name} section"))
                .virtual_address
                .0
        };
        assert_eq!(
            protection_at(mapped.base().get() + u64::from(section_rva(".text"))),
            PAGE_EXECUTE_READ,
            ".text is executable and read-only"
        );
        assert_eq!(
            protection_at(mapped.base().get() + u64::from(section_rva(".rdata"))),
            PAGE_READONLY,
            ".rdata is read-only"
        );
    }

    #[test]
    #[ignore = "needs cargo xtask gen-test-title"]
    fn mapping_the_test_title_relocated() {
        let bytes = test_title_bytes();
        let pe = PeImage::parse(&bytes).expect("the test title parses");

        let mapped = map(&pe, true).expect("the test title maps elsewhere");

        // `map` reports a different base by construction, not by ASLR luck: with the preferred range held during the
        // free-range allocation, the image cannot land back on it.
        assert!(mapped.relocated(), "force_relocate maps elsewhere");
        assert_ne!(mapped.base(), mapped.preferred_base());
        assert_eq!(mapped.base().get() % ALLOCATION_GRANULARITY, 0);
        assert_file_bytes_are_mapped(&mapped, &pe);
        let delta = mapped.base().get() as i128 - mapped.preferred_base().get() as i128;
        for entry in pe
            .relocation_entries()
            .expect("relocations parse")
            .iter()
            .filter(|entry| entry.kind == KIND_DIR64)
        {
            let offset = pe
                .rva_to_offset(entry.rva, 8)
                .expect("a DIR64 entry is file-backed");
            let before = u64_at(&bytes, offset) as i128;
            let after = u64_at(mapped_bytes(&mapped), entry.rva.0 as usize) as i128;
            assert_eq!(after, before + delta, "entry at RVA {:#x}", entry.rva.0);
        }
    }
}
