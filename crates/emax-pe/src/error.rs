use std::fmt;

use crate::headers::MAX_SECTIONS;

/// Why a PE image was rejected. Each variant names the field or structure that failed and, where it has one, its file offset.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeError {
    /// A read or range would extend past the end of the input.
    Truncated { what: &'static str, offset: usize },
    /// The file does not start with `MZ`.
    BadDosMagic,
    /// The NT headers do not start with `PE\0\0`.
    BadNtSignature,
    /// The machine field is not `IMAGE_FILE_MACHINE_AMD64`.
    UnsupportedMachine(u16),
    /// The optional header magic is not `0x20b` (PE32+).
    NotPe32Plus(u16),
    /// The section count exceeds the parser's cap.
    TooManySections(u16),
    /// The input is longer than the bounded prefix parser accepts.
    PrefixTooLarge { size: u64, limit: usize },
    /// `SizeOfImage` exceeds the mapped-image cap.
    ImageTooLarge { size: u64, limit: u64 },
    /// An RVA does not fall inside any mapped range.
    RvaOutOfBounds { rva: u32 },
    /// A table has more entries than the parser accepts.
    TooManyEntries { what: &'static str, limit: usize },
    /// A parse would spend more aggregate work than its budget allows.
    WorkBudgetExceeded { what: &'static str, limit: usize },
    /// A bounded table's fallible allocation was refused.
    Allocate { what: &'static str, bytes: usize },
    /// A structure is internally inconsistent.
    Malformed { what: &'static str, offset: usize },
}

impl fmt::Display for PeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated { what, offset } => {
                write!(f, "truncated {what} at offset {offset:#x}")
            }
            Self::BadDosMagic => f.write_str("missing MZ signature"),
            Self::BadNtSignature => f.write_str("missing PE signature at e_lfanew"),
            Self::UnsupportedMachine(machine) => {
                write!(
                    f,
                    "unsupported machine {machine:#06x}; only AMD64 (0x8664) is supported"
                )
            }
            Self::NotPe32Plus(magic) => {
                write!(
                    f,
                    "optional header magic {magic:#06x} is not PE32+ (0x020b)"
                )
            }
            Self::TooManySections(count) => {
                write!(f, "{count} sections exceeds the limit of {MAX_SECTIONS}")
            }
            Self::PrefixTooLarge { size, limit } => {
                write!(
                    f,
                    "a {size:#x}-byte prefix exceeds the {limit:#x}-byte limit"
                )
            }
            Self::ImageTooLarge { size, limit } => {
                write!(
                    f,
                    "a {size:#x}-byte image exceeds the {limit:#x}-byte limit"
                )
            }
            Self::RvaOutOfBounds { rva } => {
                write!(f, "RVA {rva:#x} is not mapped by any section or header")
            }
            Self::TooManyEntries { what, limit } => write!(f, "more than {limit} {what}"),
            Self::WorkBudgetExceeded { what, limit } => {
                write!(f, "{what} exceeds the {limit} work budget")
            }
            Self::Allocate { what, bytes } => {
                write!(f, "could not allocate {bytes} bytes for {what}")
            }
            Self::Malformed { what, offset } => {
                write!(f, "malformed {what} at offset {offset:#x}")
            }
        }
    }
}

impl std::error::Error for PeError {}
