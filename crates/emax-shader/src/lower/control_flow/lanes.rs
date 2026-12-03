//! Per-lane mask evaluation for C4 stage two.
//!
//! Each DXIL invocation carries only its own bit of every RDNA lane mask, so a mask becomes a
//! canonical boolean expression over the entry EXEC and the compare results. [`mask`] holds the
//! ordered BDD, the evaluator that turns a program's mask values into those expressions, and
//! the single-bit query later proof rules use.
//!
//! [`lower`] is the entry point `control_flow` routes per-lane programs to: it runs the proof
//! first and emits only after it accepts.
use crate::error::ShaderError;
use crate::ir;
use crate::lower::{ComputeInterface, Lowerer};

mod build;
#[allow(dead_code)]
mod mask;
mod prove;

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
