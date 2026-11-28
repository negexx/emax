//! Launcher library: `inspect` walks a title folder and describes its PE images; `run` boots one through `emax-host`.
#![deny(unsafe_op_in_unsafe_fn)]

pub mod boot;
pub mod cli;
pub mod inspect;
pub mod protocol;
pub mod report;
pub mod run;
pub mod spawn;
#[cfg(test)]
mod test_support;
