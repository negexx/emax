//! Typed errors of the shader compiler.
//!
//! Each variant names the failing resource and the instruction's dword program counter,
//! because a title's shader is useless to debug without them.

use std::fmt;

/// A machine-code instruction the decoder could not turn into an [`Instr`](crate::isa::Instr).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeError {
    /// No encoding's identifier matches the instruction's first dword, or the encoding
    /// matches but its conditions and opcode table do not select any instruction.
    UnknownOpcode { pc: usize, word: u32 },
    /// The instruction needs more dwords than the code has left. Also returned when a
    /// reachable path runs off the end without `s_endpgm`.
    Truncated { pc: usize },
    /// A branch target outside the code. `target` is in dwords, relative to the start.
    BranchOutOfRange { pc: usize, target: i64 },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOpcode { pc, word } => {
                write!(f, "unknown RDNA2 opcode {word:#010x} at dword {pc}")
            }
            Self::Truncated { pc } => {
                write!(f, "instruction at dword {pc} runs past the end of the code")
            }
            Self::BranchOutOfRange { pc, target } => {
                write!(f, "branch at dword {pc} targets {target}, outside the code")
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// A program the compiler refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ShaderError {
    /// The program did not decode; carries the instruction's dword pc.
    Decode(DecodeError),
    /// The program decoded, but the requested pass does not handle this instruction.
    Unsupported { pc: usize, mnemonic: &'static str },
    /// Decoding stopped at an indirect branch whose target is not statically known, so the
    /// program is missing code past that pc ([`Program::omitted`](crate::isa::Program)).
    Incomplete { pc: usize },
    /// The decoded program breaks an invariant a pass needs: a branch into the middle of a
    /// block, a fall-through past the code, or a register range past the register file.
    Malformed { pc: usize, what: &'static str },
    /// The compiler broke an invariant of its own writer: a module it built, or a value it
    /// passed to the writer, cannot be encoded. Never a property of the title's program.
    Internal { what: &'static str },
}

impl fmt::Display for ShaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(error) => error.fmt(f),
            Self::Unsupported { pc, mnemonic } => {
                write!(f, "unsupported instruction `{mnemonic}` at dword {pc}")
            }
            Self::Incomplete { pc } => {
                write!(
                    f,
                    "code after the indirect branch at dword {pc} is not decoded"
                )
            }
            Self::Malformed { pc, what } => {
                write!(f, "malformed program at dword {pc}: {what}")
            }
            Self::Internal { what } => {
                write!(f, "internal shader compiler error: {what}")
            }
        }
    }
}

impl std::error::Error for ShaderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            Self::Unsupported { .. }
            | Self::Incomplete { .. }
            | Self::Malformed { .. }
            | Self::Internal { .. } => None,
        }
    }
}

impl ShaderError {
    /// The compiler's writer broke one of its own invariants.
    pub(crate) fn internal(what: &'static str) -> Self {
        Self::Internal { what }
    }
}

impl From<DecodeError> for ShaderError {
    fn from(error: DecodeError) -> Self {
        Self::Decode(error)
    }
}
