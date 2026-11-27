//! The independent oracle (ADR 0005): the C3 subset's instruction semantics, emitted as an
//! HLSL `switch (pc)` dispatcher over basic blocks and compiled with the pinned DXC.
//!
//! `semantics` is written from AMD's RDNA2 ISA text and imports no lowering code; the
//! differential tests are only meaningful because of that.

use std::fmt;

use emax_shader::error::DecodeError;

pub mod disasm;
pub mod hlsl;
pub mod semantics;

/// Why the oracle could not produce a program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleError {
    /// The program did not decode; the oracle interprets instructions, so it needs the same
    /// decoder the compiler uses for its input format.
    Decode(DecodeError),
    /// A reachable path ends at an indirect branch, so the program is partial.
    Incomplete {
        pc: usize,
    },
    /// An instruction or operand the C3 subset does not define.
    UnsupportedInstruction {
        pc: usize,
        mnemonic: &'static str,
    },
    UnsupportedOperand {
        pc: usize,
        mnemonic: &'static str,
    },
    /// The pinned DXC rejected the dispatcher, or could not be loaded.
    Compile(String),
    /// The pinned DXC could not disassemble a container.
    Disassemble(String),
}

impl fmt::Display for OracleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(error) => error.fmt(f),
            Self::Incomplete { pc } => {
                write!(
                    f,
                    "code after the indirect branch at dword {pc} is not decoded"
                )
            }
            Self::UnsupportedInstruction { pc, mnemonic } => {
                write!(
                    f,
                    "the oracle has no semantics for `{mnemonic}` at dword {pc}"
                )
            }
            Self::UnsupportedOperand { pc, mnemonic } => {
                write!(
                    f,
                    "the oracle cannot read an operand of `{mnemonic}` at dword {pc}"
                )
            }
            Self::Compile(log) => write!(f, "the oracle's HLSL did not compile: {log}"),
            Self::Disassemble(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for OracleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            _ => None,
        }
    }
}
