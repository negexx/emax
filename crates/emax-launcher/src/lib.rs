//! Launcher library: `inspect` walks a title folder and describes its PE images.
#![deny(unsafe_op_in_unsafe_fn)]

pub mod cli;
pub mod inspect;
pub mod report;
#[cfg(test)]
mod test_support;
