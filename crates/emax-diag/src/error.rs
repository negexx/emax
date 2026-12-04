use std::error::Error;
use std::fmt;

/// Failures from [`init`](crate::init).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiagError {
    /// The filter directive did not parse. `reason` is the parser's message.
    InvalidFilter { filter: String, reason: String },
    /// A global subscriber is already installed in this process.
    AlreadyInitialised,
    /// The frame log file could not be created or its writer thread could not start.
    /// `reason` names the path and the operating system error.
    FrameLogIo { reason: String },
}

impl fmt::Display for DiagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFilter { filter, reason } => {
                write!(f, "invalid log filter `{filter}`: {reason}")
            }
            Self::AlreadyInitialised => {
                f.write_str("a global tracing subscriber is already installed")
            }
            Self::FrameLogIo { reason } => write!(f, "frame log I/O error: {reason}"),
        }
    }
}

impl Error for DiagError {}
