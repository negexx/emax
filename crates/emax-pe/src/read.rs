//! Checked reads over untrusted bytes. A `PeError` offset is relative to the slice passed in: the whole file for
//! top-level reads, or the header slice for field reads inside one.

use crate::error::PeError;

/// Borrows `len` bytes at `offset`. Out-of-range requests return `Truncated`; they never panic.
pub(crate) fn slice_at<'a>(
    bytes: &'a [u8],
    offset: usize,
    len: usize,
    what: &'static str,
) -> Result<&'a [u8], PeError> {
    let end = offset
        .checked_add(len)
        .ok_or(PeError::Truncated { what, offset })?;
    bytes
        .get(offset..end)
        .ok_or(PeError::Truncated { what, offset })
}

pub(crate) fn u16_at(bytes: &[u8], offset: usize, what: &'static str) -> Result<u16, PeError> {
    Ok(u16::from_le_bytes(array_at(bytes, offset, what)?))
}

pub(crate) fn u32_at(bytes: &[u8], offset: usize, what: &'static str) -> Result<u32, PeError> {
    Ok(u32::from_le_bytes(array_at(bytes, offset, what)?))
}

pub(crate) fn u64_at(bytes: &[u8], offset: usize, what: &'static str) -> Result<u64, PeError> {
    Ok(u64::from_le_bytes(array_at(bytes, offset, what)?))
}

/// Total name bytes one directory call may read. Descriptors and tables can alias the same name many times, so
/// per-name and per-list caps alone do not bound the allocation.
pub(crate) const MAX_NAME_BYTES: usize = 16 << 20;

/// Running total of the name bytes one directory call has read.
#[derive(Debug)]
pub(crate) struct NameBudget {
    remaining: usize,
}

impl NameBudget {
    pub(crate) fn new() -> Self {
        Self {
            remaining: MAX_NAME_BYTES,
        }
    }

    pub(crate) fn spend(&mut self, len: usize) -> Result<(), PeError> {
        self.remaining = self
            .remaining
            .checked_sub(len)
            .ok_or(PeError::TooManyEntries {
                what: "name bytes (total)",
                limit: MAX_NAME_BYTES,
            })?;
        Ok(())
    }
}

/// `base + delta`, or `Truncated` when the sum does not fit in `usize`.
pub(crate) fn offset_add(base: usize, delta: usize, what: &'static str) -> Result<usize, PeError> {
    base.checked_add(delta)
        .ok_or(PeError::Truncated { what, offset: base })
}

fn array_at<const N: usize>(
    bytes: &[u8],
    offset: usize,
    what: &'static str,
) -> Result<[u8; N], PeError> {
    slice_at(bytes, offset, N, what)?
        .try_into()
        .map_err(|_| PeError::Truncated { what, offset })
}
