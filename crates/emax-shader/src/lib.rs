//! RDNA2 shader decoder and recompiler to DXIL.
#![deny(unsafe_op_in_unsafe_fn)]

pub mod dxil;
pub mod error;
pub mod generated;
pub mod ir;
pub mod isa;
pub mod lower;
pub mod native;
