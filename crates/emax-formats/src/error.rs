use std::fmt;

/// Why an exact-length inflate failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InflateError {
    /// The stream is not valid; `at` is the input offset where `zlib-rs` gave up.
    Corrupt { at: u64 },
    /// The input ran out before the stream ended.
    Truncated,
    /// The stream produced more than the declared length.
    TooLong { expected: usize },
    /// The stream ended before producing the declared length.
    TooShort { expected: usize, got: usize },
}

impl fmt::Display for InflateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Corrupt { at } => write!(f, "corrupt deflate stream at input offset {at:#x}"),
            Self::Truncated => f.write_str("deflate stream ended before the declared length"),
            Self::TooLong { expected } => {
                write!(
                    f,
                    "deflate stream produced more than the declared {expected} bytes"
                )
            }
            Self::TooShort { expected, got } => {
                write!(
                    f,
                    "deflate stream produced {got} bytes, short of the declared {expected}"
                )
            }
        }
    }
}

impl std::error::Error for InflateError {}
