// RDNA2 texture layouts, addressing and detiling.

mod address;
mod copy;
mod format;
mod layout;

mod patterns;

pub use copy::LinearRows;
pub use format::{Format, Plane, Texture, TextureDesc, format};
pub use layout::{Desc, Dimension, Layout, Mip, PipeConfig, Swizzle, Tail};

#[cfg(test)]
mod address_tests;

#[cfg(test)]
mod copy_tests;

#[cfg(test)]
mod patterns_tests;

#[cfg(test)]
mod strategies;
