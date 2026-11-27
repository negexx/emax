//! Test-only shader oracle, `dxil.dll` validation and the WARP differential harness.
//!
//! Nothing here ships. No workspace crate depends on this crate, and the DXC-backed oracle
//! lives behind the `shader-oracle` feature (ADR 0005). Tasks 7 and 10 fill in the validator,
//! the independent oracle and the differential harness.
#![deny(unsafe_op_in_unsafe_fn)]
