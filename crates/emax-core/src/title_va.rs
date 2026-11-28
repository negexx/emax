//! A virtual address in the title's image, as the title addresses it.

/// A title virtual address. Construction never validates:
///
/// A `TitleVa` is only meaningful together with a validated image layout, so the loader wraps an address here once that
/// layout places it, and unwraps it only at an OS call site or a wire format that takes a plain integer.
///
/// ```
/// use emax_core::TitleVa;
///
/// let base = TitleVa::new(0x1_4000_0000);
/// assert_eq!(base.get(), 0x1_4000_0000);
/// assert_eq!(base.checked_add(0x1000), Some(TitleVa::new(0x1_4000_1000)));
/// assert_eq!(base.checked_add(u64::MAX), None);
/// ```
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TitleVa(u64);

impl TitleVa {
    /// Wraps `address` as a title address.
    pub const fn new(address: u64) -> Self {
        Self(address)
    }

    /// The address as a plain integer, for an OS call site or a wire format.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// `self + len`, or `None` when the sum leaves the 64-bit address space.
    pub const fn checked_add(self, len: u64) -> Option<Self> {
        match self.0.checked_add(len) {
            Some(sum) => Some(Self(sum)),
            None => None,
        }
    }

    /// `self - other` as a byte length, or `None` when `other` is above `self`. The result is a length, not an address.
    pub const fn checked_sub(self, other: Self) -> Option<u64> {
        self.0.checked_sub(other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::TitleVa;

    #[test]
    fn title_va_round_trips_its_address() {
        for address in [0, 0x1_4000_0000, u64::MAX] {
            assert_eq!(TitleVa::new(address).get(), address);
        }
    }

    #[test]
    fn title_va_checked_addition_reports_overflow() {
        let base = TitleVa::new(0x1_4000_0000);

        assert_eq!(base.checked_add(0x1000), Some(TitleVa::new(0x1_4000_1000)));
        assert_eq!(TitleVa::new(u64::MAX).checked_add(1), None);
        assert_eq!(base.checked_add(u64::MAX), None);
    }

    #[test]
    fn title_va_checked_subtraction_is_a_byte_length() {
        let base = TitleVa::new(0x1_4000_0000);

        assert_eq!(TitleVa::new(0x1_4000_1000).checked_sub(base), Some(0x1000));
        assert_eq!(base.checked_sub(TitleVa::new(0x1_4000_1000)), None);
    }
}
