//! The guarded artifact's own load-config check, run from the entry point before the happy path.
//!
//! The plain control has no load config directory, so [`probe`] returns `None` and its behavior is unchanged. The
//! guarded artifacts carry one: the probe parses its own mapped headers from the process-attach callback's module
//! handle, requires `GuardFlags == 0`, and compares the CFG, XFG and CastGuard fields and the nonzero slot contents
//! with `actual base + expected RVA`. The CFG group is either the table profile (a sentinel table field and count 1)
//! or the verified zero-table profile (both zero); any other mix is a distinct failure. The expected RVAs are
//! generator-patched sentinels, so the fixture and `cargo xtask gen-test-title` cannot silently disagree. The slots
//! are read, never called through.

use core::ptr::{addr_of, read_unaligned, read_volatile};

/// The sentinel seed and step. Each expected RVA's initial value is derived, so the fixture carries no table of
/// key-like literals; `cargo xtask gen-test-title` derives the same values.
const GUARD_SENTINEL_SEED: u64 = 0x8F1D_2C4A_6B3E_5A71;
const GUARD_SENTINEL_STEP: u64 = 0x9E37_79B9_7F4A_7C15;

const fn guard_sentinel(index: usize) -> u64 {
    let mixed = GUARD_SENTINEL_SEED.wrapping_add(
        (index as u64)
            .wrapping_add(1)
            .wrapping_mul(GUARD_SENTINEL_STEP),
    );
    let mixed = mixed ^ (mixed >> 30);
    let mixed = mixed.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed ^ (mixed >> 27)
}

/// The generator's expected RVAs, in patch order: load config, CF check slot, CF dispatch slot, CF table, CF check
/// target, CF dispatch target, XFG check slot, XFG dispatch slot, XFG table-dispatch slot, XFG check target, XFG
/// dispatch target, CastGuard slot. `cargo xtask gen-test-title` replaces this block's file bytes; a run that still
/// sees a sentinel has an unpatched image and reports [`UNPATCHED`].
pub(crate) const SENTINELS: [u64; 12] = [
    guard_sentinel(0),
    guard_sentinel(1),
    guard_sentinel(2),
    guard_sentinel(3),
    guard_sentinel(4),
    guard_sentinel(5),
    guard_sentinel(6),
    guard_sentinel(7),
    guard_sentinel(8),
    guard_sentinel(9),
    guard_sentinel(10),
    guard_sentinel(11),
];

/// The block's leading and trailing tag, so the generator names this one object even when the compiler materialises a
/// second copy of the bare constants for [`all_patched`]'s comparisons.
const GUARD_TAG: u64 = 0x0E5A_F17E_D00D_5EED;

#[repr(C)]
struct Expected {
    tag: u64,
    values: [u64; 12],
    end: u64,
}

#[used]
static EXPECTED: Expected = Expected {
    tag: GUARD_TAG,
    values: SENTINELS,
    end: GUARD_TAG,
};

/// The mapped image's first page, where every header read below stays.
const HEADER_PAGE: usize = 0x1000;
const DOS_HEADER_LEN: usize = 0x40;
const NT_SIGNATURE: u32 = 0x0000_4550;
const PE32_PLUS_MAGIC: u16 = 0x20b;
/// `IMAGE_LOAD_CONFIG_DIRECTORY64`'s proven size and data-directory index.
const LOAD_CONFIG_LEN: u32 = 0x140;
const LOAD_CONFIG_DIRECTORY: usize = 10;

/// The load-config offsets the probe reads.
const CF_CHECK_AT: usize = 0x70;
const CF_DISPATCH_AT: usize = 0x78;
const CF_TABLE_AT: usize = 0x80;
const CF_COUNT_AT: usize = 0x88;
const GUARD_FLAGS_AT: usize = 0x90;
const XFG_CHECK_AT: usize = 0x118;
const XFG_DISPATCH_AT: usize = 0x120;
const XFG_TABLE_DISPATCH_AT: usize = 0x128;
const CAST_GUARD_AT: usize = 0x130;

/// The failure codes. Each check names its own, so a failing launcher run says which invariant broke. None is `0x45`.
const HEADERS_UNREADABLE: u32 = 0x51;
const ACTIVE_GUARD_FLAGS: u32 = 0x52;
const CF_CHECK_FIELD: u32 = 0x53;
const CF_DISPATCH_FIELD: u32 = 0x54;
const CF_TABLE_FIELD: u32 = 0x55;
const CF_TABLE_COUNT: u32 = 0x56;
const CF_TABLE_SHAPE: u32 = 0x61;
const CF_CHECK_SLOT: u32 = 0x57;
const CF_DISPATCH_SLOT: u32 = 0x58;
const XFG_CHECK_FIELD: u32 = 0x59;
const XFG_DISPATCH_FIELD: u32 = 0x5a;
const XFG_TABLE_DISPATCH_FIELD: u32 = 0x5b;
const XFG_CHECK_SLOT: u32 = 0x5c;
const XFG_DISPATCH_SLOT: u32 = 0x5d;
const CAST_GUARD_FIELD: u32 = 0x5e;
const UNPATCHED: u32 = 0x5f;
const XFG_TABLE_DISPATCH_SLOT: u32 = 0x60;

/// Checks the guarded artifact's own load config. `None` means the image has no load config directory (the plain
/// control) or every check passed, so the caller continues to the happy path. `Some(code)` is the first failed check.
pub(crate) fn probe() -> Option<u32> {
    let base = crate::title_base();
    if base == 0 {
        return Some(HEADERS_UNREADABLE);
    }
    let Some((image_size, directory_rva, directory_size)) = headers(base) else {
        return Some(HEADERS_UNREADABLE);
    };
    if directory_rva == 0 {
        return None;
    }
    if directory_size < LOAD_CONFIG_LEN || !all_patched() {
        return Some(if directory_size < LOAD_CONFIG_LEN {
            HEADERS_UNREADABLE
        } else {
            UNPATCHED
        });
    }
    if u64::from(directory_rva) != expected(0) {
        return Some(HEADERS_UNREADABLE);
    }
    if u64::from(directory_rva) + u64::from(LOAD_CONFIG_LEN) > u64::from(image_size) {
        return Some(HEADERS_UNREADABLE);
    }
    let Some(config_offset) = usize::try_from(directory_rva).ok() else {
        return Some(HEADERS_UNREADABLE);
    };
    let config = base.wrapping_add(config_offset);
    if read_u32(config, 0) != LOAD_CONFIG_LEN {
        return Some(HEADERS_UNREADABLE);
    }
    if read_u32(config, GUARD_FLAGS_AT) != 0 {
        return Some(ACTIVE_GUARD_FLAGS);
    }

    let actual_base = base as u64;
    let field = |index: usize, offset: usize, code: u32| -> Option<u32> {
        (read_u64(config, offset) != actual_base.wrapping_add(expected(index))).then_some(code)
    };
    if let Some(code) = field(1, CF_CHECK_AT, CF_CHECK_FIELD) {
        return Some(code);
    }
    if let Some(code) = field(2, CF_DISPATCH_AT, CF_DISPATCH_FIELD) {
        return Some(code);
    }
    let table = read_u64(config, CF_TABLE_AT);
    let count = read_u64(config, CF_COUNT_AT);
    if table == 0 && count == 0 {
        // The verified zero-table profile: the backed check/dispatch pair is the whole CFG group.
    } else if table == 0 || count == 0 {
        return Some(CF_TABLE_SHAPE);
    } else {
        if let Some(code) = field(3, CF_TABLE_AT, CF_TABLE_FIELD) {
            return Some(code);
        }
        if count != 1 {
            return Some(CF_TABLE_COUNT);
        }
    }
    if let Some(code) = slot(base, image_size, 1, 4, CF_CHECK_SLOT) {
        return Some(code);
    }
    if let Some(code) = slot(base, image_size, 2, 5, CF_DISPATCH_SLOT) {
        return Some(code);
    }
    if let Some(code) = field(6, XFG_CHECK_AT, XFG_CHECK_FIELD) {
        return Some(code);
    }
    if let Some(code) = field(7, XFG_DISPATCH_AT, XFG_DISPATCH_FIELD) {
        return Some(code);
    }
    if let Some(code) = field(8, XFG_TABLE_DISPATCH_AT, XFG_TABLE_DISPATCH_FIELD) {
        return Some(code);
    }
    if let Some(code) = slot(base, image_size, 6, 9, XFG_CHECK_SLOT) {
        return Some(code);
    }
    if let Some(code) = slot(base, image_size, 7, 10, XFG_DISPATCH_SLOT) {
        return Some(code);
    }
    if let Some(code) = slot(base, image_size, 8, 10, XFG_TABLE_DISPATCH_SLOT) {
        return Some(code);
    }
    if let Some(code) = field(11, CAST_GUARD_AT, CAST_GUARD_FIELD) {
        return Some(code);
    }
    None
}

/// The mapped image's `SizeOfImage` and load-config directory, when the headers are structurally readable.
fn headers(base: usize) -> Option<(u32, u32, u32)> {
    let nt = read_u32(base, 0x3c) as usize;
    if nt < DOS_HEADER_LEN || nt.checked_add(24)?.checked_add(0x100)? > HEADER_PAGE {
        return None;
    }
    if read_u32(base, nt) != NT_SIGNATURE {
        return None;
    }
    let optional = nt + 24;
    if read_u16(base, optional) != PE32_PLUS_MAGIC {
        return None;
    }
    let image_size = read_u32(base, optional + 56);
    if image_size < HEADER_PAGE as u32 || !image_size.is_multiple_of(HEADER_PAGE as u32) {
        return None;
    }
    let directory = optional + 112 + 8 * LOAD_CONFIG_DIRECTORY;
    if directory + 8 > HEADER_PAGE {
        return None;
    }
    Some((
        image_size,
        read_u32(base, directory),
        read_u32(base, directory + 4),
    ))
}

/// Reads the `slot`th expected slot and compares its content with `actual base + expected target RVA`. The slot's
/// eight bytes must lie inside `SizeOfImage`.
fn slot(base: usize, image_size: u32, slot: usize, target: usize, code: u32) -> Option<u32> {
    let slot_rva = expected(slot);
    let Some(end) = slot_rva.checked_add(8) else {
        return Some(HEADERS_UNREADABLE);
    };
    if end > u64::from(image_size) {
        return Some(HEADERS_UNREADABLE);
    }
    let Ok(offset) = usize::try_from(slot_rva) else {
        return Some(HEADERS_UNREADABLE);
    };
    let content = read_u64(base.wrapping_add(offset), 0);
    (content != (base as u64).wrapping_add(expected(target))).then_some(code)
}

/// True when every sentinel was replaced by the generator.
fn all_patched() -> bool {
    let mut index = 0usize;
    while index < SENTINELS.len() {
        if expected(index) == SENTINELS[index] {
            return false;
        }
        index += 1;
    }
    true
}

/// One patched expected RVA. The volatile read keeps the compiler from folding the initializer in; the generator
/// rewrote the file before the image was loaded and nothing else writes it.
fn expected(index: usize) -> u64 {
    // SAFETY: `EXPECTED` is this process's own static, live for the whole process, and `index` is below the array's
    // length at every call site. The read takes a copy and has no side effects.
    unsafe { read_volatile(addr_of!(EXPECTED.values[index])) }
}

/// Two bytes at `base + offset`.
fn read_u16(base: usize, offset: usize) -> u16 {
    // SAFETY: every caller checks that the range lies inside the mapped image before calling; the pointer is aligned
    // down to a byte and `read_unaligned` accepts that.
    unsafe { read_unaligned(base.wrapping_add(offset) as *const u16) }
}

/// Four bytes at `base + offset`.
fn read_u32(base: usize, offset: usize) -> u32 {
    // SAFETY: as [`read_u16`]: the caller checks the range against the mapped image.
    unsafe { read_unaligned(base.wrapping_add(offset) as *const u32) }
}

/// Eight bytes at `base + offset`.
fn read_u64(base: usize, offset: usize) -> u64 {
    // SAFETY: as [`read_u16`]: the caller checks the range against the mapped image.
    unsafe { read_unaligned(base.wrapping_add(offset) as *const u64) }
}
