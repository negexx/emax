//! Per-lane mask evaluation for C4 stage two.
//!
//! Each DXIL invocation carries only its own bit of every RDNA lane mask, so a mask becomes a
//! canonical boolean expression over the entry EXEC and the compare results. [`mask`] holds the
//! ordered BDD, the evaluator that turns a program's mask values into those expressions, and
//! the single-bit query later proof rules use.
//!
//! Tasks 4 and 6 add `prove` and `build` here; until then the evaluator is exercised only by
//! its own tests, so the whole module is allowed to be unreferenced in a non-test build.
#[allow(dead_code)]
mod mask;
mod prove;
