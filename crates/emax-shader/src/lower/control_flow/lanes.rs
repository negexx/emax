//! Per-lane mask evaluation for C4 stage two.
//!
//! Each DXIL invocation carries only its own bit of every RDNA lane mask, so a mask becomes a
//! canonical boolean expression over the entry EXEC and the compare results. [`mask`] holds the
//! ordered BDD, the evaluator that turns a program's mask values into those expressions, and
//! the single-bit query later proof rules use. [`common`] holds the register/operand helpers the
//! mask, proof, emitter and the hand path's compare check share.
//!
//! [`lower`] is the entry point `control_flow` routes per-lane programs to: it runs the proof
//! first and emits only after it accepts.
use crate::error::ShaderError;
use crate::ir;
use crate::lower::{ComputeInterface, Lowerer};

mod build;
mod common;
mod mask;
mod prove;

#[cfg(test)]
pub(crate) mod test_support;

pub(super) use common::{constant_bits, is_mask_register};

/// Proves a stage two program with rules Q1–Q13, then emits it. A refused proof returns its
/// typed error and nothing is emitted.
pub(super) fn lower(
    function: &ir::Function,
    iface: &ComputeInterface,
) -> Result<Lowerer, ShaderError> {
    let proof = prove::prove(function, iface)?;
    let mut lowerer = Lowerer::new(iface);
    build::build(&mut lowerer, function, &proof)?;
    Ok(lowerer)
}
