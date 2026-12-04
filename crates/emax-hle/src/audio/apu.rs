//! The APU address space the console audio HLE exposes through `acphal`: the SHAPE context region and the cached and
//! non-cached heap parts, with the 32-bit address translation over them.
//!
//! The region layout and the block lists live here; only the `acphal` entry points call into this module.
