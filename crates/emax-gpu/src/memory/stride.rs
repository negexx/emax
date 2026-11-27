//! 4 GiB-aligned strides: memory emax places itself, and the commit-headroom check every
//! commit G1 makes runs first.

use std::ffi::c_void;

use windows::Win32::Foundation::{ERROR_INVALID_ADDRESS, ERROR_NOT_ENOUGH_MEMORY};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VIRTUAL_ALLOCATION_TYPE,
    VirtualAlloc, VirtualFree,
};
use windows::core::{Error, HRESULT};

use crate::error::GpuError;
use crate::probe::context::commit_headroom;
use crate::probe::heap_common::COMMIT_MARGIN;

/// The title address space is laid out in strides of this size: one window per stride, and
/// the window's number is the address's high 32 bits (ADR 0003).
pub const STRIDE: u64 = 1 << 32;

/// The last bytes of a full stride stay reserved and are never handed out (ADR 0003).
const TAIL_BYTES: u64 = 65_536;

/// The first stride may start here: below is the title's 32-bit address space.
const MIN_STRIDE_BASE: u64 = 16 << 30;

/// The end of the x64 user-mode address space; no stride may extend past it.
const USER_SPACE_END: u64 = 1 << 47;

/// One committed window placed at a 4 GiB-aligned address, plus the reserved tail of its
/// stride when the window fills all but the last 64 KiB.
///
/// Dropping it frees the window allocation and the tail reservation, in that order.
pub struct Stride {
    pub base: u64,
    pub window_bytes: u64,
}

impl Drop for Stride {
    fn drop(&mut self) {
        release(self.base);
        if self.window_bytes == STRIDE - TAIL_BYTES {
            release(self.base + self.window_bytes);
        }
    }
}

/// Fails when committing `need` bytes would leave less than [`COMMIT_MARGIN`] free, and when
/// the headroom is unknown. An overflowing `need` is refused the same way, never wrapped.
pub(crate) fn check_headroom(need: u64, headroom: Option<u64>) -> Result<(), GpuError> {
    let Some(headroom) = headroom else {
        return Err(GpuError::CommitHeadroom { need, available: 0 });
    };
    match need.checked_add(COMMIT_MARGIN) {
        Some(required) if required <= headroom => Ok(()),
        _ => Err(GpuError::CommitHeadroom {
            need,
            available: headroom,
        }),
    }
}

/// Commits `count` consecutive strides of `window_bytes`, each at its 4 GiB-aligned address,
/// starting at the first free base at or above 16 GiB.
///
/// The commit headroom is checked once, for the whole set, before any allocation. On any
/// failure every allocation made for this call is released, so a refusal leaves no commit
/// behind.
pub fn reserve_strides(count: usize, window_bytes: u64) -> Result<Vec<Stride>, GpuError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let count = u64::try_from(count).map_err(|_| GpuError::CommitHeadroom {
        need: u64::MAX,
        available: 0,
    })?;
    let headroom = commit_headroom();
    let need = match window_bytes.checked_mul(count) {
        Some(need) => need,
        None => {
            return Err(GpuError::CommitHeadroom {
                need: u64::MAX,
                available: headroom.unwrap_or(0),
            });
        }
    };
    check_headroom(need, headroom)?;

    let mut base = MIN_STRIDE_BASE;
    loop {
        let fits = (0..count)
            .try_fold(base, |address, _| address.checked_add(STRIDE))
            .is_some_and(|end| end <= USER_SPACE_END);
        if !fits {
            return Err(GpuError::Memory(Error::from_hresult(HRESULT::from_win32(
                ERROR_NOT_ENOUGH_MEMORY.0,
            ))));
        }
        match reserve_at(base, count, window_bytes)? {
            Some(strides) => return Ok(strides),
            None => base += STRIDE,
        }
    }
}

/// Tries every stride of one candidate base. `None` means a stride there was already taken
/// by someone else; the strides made for this candidate are released before returning.
fn reserve_at(base: u64, count: u64, window_bytes: u64) -> Result<Option<Vec<Stride>>, GpuError> {
    let mut strides = Vec::new();
    for index in 0..count {
        let address = base + index * STRIDE;
        match allocate_stride(address, window_bytes) {
            Ok(stride) => strides.push(stride),
            Err(AllocError::Occupied) => return Ok(None),
            Err(AllocError::Failed(error)) => return Err(GpuError::Memory(error)),
        }
    }
    Ok(Some(strides))
}

enum AllocError {
    /// The exact address is not free; another base may be.
    Occupied,
    Failed(Error),
}

fn allocate_stride(base: u64, window_bytes: u64) -> Result<Stride, AllocError> {
    // SAFETY: `base` is a 4 GiB-aligned address inside the user address space and
    // `window_bytes` is one adapter window; a non-null base asks the system for exactly that
    // address, and a null return is the failure case handled below.
    let window = unsafe {
        VirtualAlloc(
            Some(base as usize as *const c_void),
            window_bytes as usize,
            VIRTUAL_ALLOCATION_TYPE(MEM_RESERVE.0 | MEM_COMMIT.0),
            PAGE_READWRITE,
        )
    };
    if window.is_null() {
        return Err(classify(Error::from_thread()));
    }
    let stride = Stride { base, window_bytes };
    if window_bytes == STRIDE - TAIL_BYTES {
        // SAFETY: the window just made covers `[base, base + window_bytes)`, so the tail
        // begins exactly at its end; a reserve-only allocation of that size at that address
        // keeps anything else out. A null return is the failure case handled below.
        let tail = unsafe {
            VirtualAlloc(
                Some((base + window_bytes) as usize as *const c_void),
                TAIL_BYTES as usize,
                MEM_RESERVE,
                PAGE_NOACCESS,
            )
        };
        if tail.is_null() {
            let error = Error::from_thread();
            // The stride owns the window allocation just made; dropping it frees it.
            drop(stride);
            return Err(classify(error));
        }
    }
    Ok(stride)
}

fn classify(error: Error) -> AllocError {
    if error.code() == HRESULT::from_win32(ERROR_INVALID_ADDRESS.0) {
        AllocError::Occupied
    } else {
        AllocError::Failed(error)
    }
}

fn release(base: u64) {
    // SAFETY: `base` is the start of an allocation made by `allocate_stride` and is released
    // exactly once from the `Stride` that owns it; `MEM_RELEASE` requires a size of 0.
    let _ = unsafe { VirtualFree(base as usize as *mut c_void, 0, MEM_RELEASE) };
}

#[cfg(test)]
mod tests {
    use crate::error::GpuError;

    use super::check_headroom;

    #[test]
    fn strides_refuse_without_headroom() {
        let gib = 1 << 30;
        assert!(
            matches!(
                check_headroom(gib, Some(2 * gib + gib - 1)),
                Err(GpuError::CommitHeadroom { need, available })
                    if need == gib && available == 2 * gib + gib - 1
            ),
            "one byte short of the margin must refuse"
        );
        assert!(
            check_headroom(gib, Some(3 * gib)).is_ok(),
            "exactly the size plus the margin must pass"
        );
        assert!(
            matches!(
                check_headroom(gib, None),
                Err(GpuError::CommitHeadroom {
                    need,
                    available: 0
                }) if need == gib
            ),
            "an unknown headroom must refuse with zero available"
        );
        assert!(
            matches!(
                check_headroom(u64::MAX, Some(u64::MAX)),
                Err(GpuError::CommitHeadroom { .. })
            ),
            "an overflowing need must refuse without panicking"
        );
    }
}
