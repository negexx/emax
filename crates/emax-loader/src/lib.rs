//! Child-process loader: import binding, TLS carrier and file hooks.
#![deny(unsafe_op_in_unsafe_fn)]

mod error;
pub mod exit;
pub mod map;

pub use error::LoaderError;
pub use exit::{ExitCode, TITLE_TLS_BROKEN};
pub use map::MappedImage;
