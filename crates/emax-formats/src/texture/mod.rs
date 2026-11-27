// RDNA2 texture layouts, addressing and detiling.

mod format;
mod layout;

#[allow(dead_code)] // `CONFIGS` joins the layout now; `pattern` joins the address core in Task 3
mod patterns;

pub use format::{Format, Plane, Texture, TextureDesc, format};
pub use layout::{Desc, Dimension, Layout, Mip, PipeConfig, Swizzle, Tail};

#[cfg(test)]
mod patterns_tests;
