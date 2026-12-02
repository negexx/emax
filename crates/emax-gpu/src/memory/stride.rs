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

/// Windows are D3D12 resources, which are 64 KiB aligned.
const WINDOW_ALIGNMENT: u64 = 65_536;

/// The first stride may start here: below is the title's 32-bit address space.
const MIN_STRIDE_BASE: u64 = 16 << 30;

/// The end of the x64 user-mode address space; no stride may extend past it.
const USER_SPACE_END: u64 = 1 << 47;

/// One committed window placed at a 4 GiB-aligned address, plus the reserved tail of its
/// stride when the window fills all but the last 64 KiB.
///
/// The fields are private because dropping a `Stride` frees the allocations it owns: a value
/// may only come from this module's constructor, never from copying or editing another
/// stride's. Read it through [`Stride::base`] and [`Stride::window_bytes`].
pub struct Stride {
    base: u64,
    window_bytes: u64,
    /// Whether the stride's last 64 KiB are reserved and must be released with the window.
    tail: bool,
}

impl Stride {
    /// Commits a `window_bytes` window at `base` and, when the window fills all but the last
    /// 64 KiB of the stride, reserves the tail as well.
    fn new(base: u64, window_bytes: u64) -> Result<Self, AllocError> {
        validate_window(base, window_bytes)?;
        // SAFETY: `base` is a 4 GiB-aligned address inside the user address space and
        // `window_bytes` is one validated adapter window; a non-null base asks the system for
        // exactly that address, and a null return is the failure case handled below.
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
        let tail = window_bytes == STRIDE - TAIL_BYTES;
        if tail {
            // SAFETY: the window just made covers `[base, base + window_bytes)`, so the tail
            // begins exactly at its end; a reserve-only allocation of that size at that address
            // keeps anything else out. A null return is the failure case handled below.
            let reserved = unsafe {
                VirtualAlloc(
                    Some((base + window_bytes) as usize as *const c_void),
                    TAIL_BYTES as usize,
                    MEM_RESERVE,
                    PAGE_NOACCESS,
                )
            };
            if reserved.is_null() {
                let error = Error::from_thread();
                // No `Stride` owns the window yet, so release exactly the window this call made.
                // The tail was never reserved, and freeing its address would free whoever owns it.
                release(base);
                return Err(classify(error));
            }
        }
        Ok(Self {
            base,
            window_bytes,
            tail,
        })
    }

    /// The 4 GiB-aligned address of this stride's window.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// The committed size of this stride's window.
    pub fn window_bytes(&self) -> u64 {
        self.window_bytes
    }
}

impl Drop for Stride {
    fn drop(&mut self) {
        release(self.base);
        if self.tail {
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
/// `window_bytes` must be nonzero, 64 KiB aligned and at most [`STRIDE`]` - 65_536`; anything
/// else is a [`GpuError::BadRange`] and commits nothing. The commit headroom is checked once,
/// for the whole set, before any allocation. On any failure every allocation made for this
/// call is released, so a refusal leaves no commit behind.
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
        match Stride::new(address, window_bytes) {
            Ok(stride) => strides.push(stride),
            Err(AllocError::Occupied) => return Ok(None),
            Err(AllocError::Failed(error)) => return Err(GpuError::Memory(error)),
            Err(AllocError::Refused(error)) => return Err(error),
        }
    }
    Ok(Some(strides))
}

enum AllocError {
    /// The exact address is not free; another base may be.
    Occupied,
    Failed(Error),
    /// `window_bytes` is not a size a stride can hold.
    Refused(GpuError),
}

/// Refuses a window size a stride cannot hold: empty, not 64 KiB aligned, or large enough to
/// reach into the stride's last 64 KiB, which is never reserved for such a window.
fn validate_window(base: u64, window_bytes: u64) -> Result<(), AllocError> {
    let reason = if window_bytes == 0 {
        "a stride window is empty"
    } else if !window_bytes.is_multiple_of(WINDOW_ALIGNMENT) {
        "a stride window is not 64 KiB aligned"
    } else if window_bytes > STRIDE - TAIL_BYTES {
        "a stride window leaves no room for the stride's 64 KiB tail"
    } else {
        return Ok(());
    };
    Err(AllocError::Refused(GpuError::BadRange {
        va: base,
        len: window_bytes,
        reason,
    }))
}

fn classify(error: Error) -> AllocError {
    if error.code() == HRESULT::from_win32(ERROR_INVALID_ADDRESS.0) {
        AllocError::Occupied
    } else {
        AllocError::Failed(error)
    }
}

fn release(base: u64) {
    // SAFETY: `base` is the start of a whole `VirtualAlloc` allocation this module made and has
    // not released: either a live `Stride`'s window or tail, freed once from its `Drop`, or the
    // window `Stride::new` abandoned when its tail could not be reserved, freed once there.
    // `MEM_RELEASE` requires a size of 0.
    let _ = unsafe { VirtualFree(base as usize as *mut c_void, 0, MEM_RELEASE) };
}

#[cfg(test)]
mod tests {
    use crate::error::GpuError;

    use super::{
        AllocError, MIN_STRIDE_BASE, STRIDE, Stride, TAIL_BYTES, check_headroom, reserve_strides,
        validate_window,
    };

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

    #[test]
    fn reserve_strides_refuses_before_committing_without_headroom() {
        assert!(
            matches!(
                reserve_strides(1, 1 << 62),
                Err(GpuError::CommitHeadroom { need, .. }) if need == 1 << 62
            ),
            "a window no machine can commit must be refused for headroom, before any allocation"
        );
    }

    #[test]
    fn reserve_strides_refuses_an_overflowing_total_as_commit_headroom() {
        assert!(
            matches!(
                reserve_strides(2, u64::MAX),
                Err(GpuError::CommitHeadroom { need, .. }) if need == u64::MAX
            ),
            "a total that overflows must be refused, not wrapped"
        );
    }

    #[test]
    fn a_stride_window_must_fit_inside_its_stride() {
        for window_bytes in [0, 4096, 65_536 + 1, STRIDE] {
            assert!(
                matches!(
                    Stride::new(MIN_STRIDE_BASE, window_bytes),
                    Err(AllocError::Refused(GpuError::BadRange { len, .. }))
                        if len == window_bytes
                ),
                "{window_bytes} bytes must be refused as a window"
            );
        }
        assert!(
            validate_window(MIN_STRIDE_BASE, STRIDE - TAIL_BYTES).is_ok(),
            "a window that leaves exactly the 64 KiB tail must be allowed"
        );
        assert!(
            validate_window(MIN_STRIDE_BASE, TAIL_BYTES).is_ok(),
            "a single 64 KiB window must be allowed"
        );
    }
}
