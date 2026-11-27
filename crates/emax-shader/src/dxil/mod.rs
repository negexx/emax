//! DXIL bitcode and the container D3D12 consumes.
//!
//! [`bitcode`] writes LLVM 3.7-style bitcode directly and [`container`] wraps it in the DXBC
//! container (feature flags, signatures, `PSV0` v2 and the container hash D3D12 checks). Both
//! are ported from VIctory's `crates/victory-shader/src/emit/` @ 4c60466140f4; each file
//! carries the credit line and the list of changes.
//!
//! Nothing here loads DXC or `dxil.dll`: shipping DXIL is unsigned, with the container hash
//! computed locally. Validation with the pinned `dxil.dll` lives in the test-only crate
//! `emax-shader-tests` (ADR 0005).

pub mod bitcode;
pub mod census;
pub mod container;
pub mod opt;

pub use bitcode::{Attr, Bin, Cast, Md, Module, Rmw, Term, Ty, V, pred, write_bitcode};
pub use census::instruction_count;
pub use container::{Binding, ContainerMeta, Mesh, SigElement, container};
pub use opt::{OptProfile, Usage, optimise, usage};
