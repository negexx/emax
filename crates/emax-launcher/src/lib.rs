//! Launcher library: `inspect` walks a title folder and describes its PE images; `run` boots one through `emax-host`;
//! `census` resolves one root image's imports through the default rule table; `summarize` folds a persisted run report
//! into fixed, shareable buckets.
#![deny(unsafe_op_in_unsafe_fn)]

pub mod boot;
pub mod census;
pub mod cli;
pub mod inspect;
pub mod protocol;
pub mod report;
pub mod run;
pub mod spawn;
pub mod summary;
#[cfg(test)]
mod test_support;
