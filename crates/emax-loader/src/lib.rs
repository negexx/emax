//! Child-process loader: import binding, TLS carrier and file hooks.
#![deny(unsafe_op_in_unsafe_fn)]

pub mod bind;
mod error;
pub mod events;
pub mod exit;
pub mod map;
pub mod thunks;

pub use bind::bind_imports;
pub use error::{BindError, LoaderError};
pub use events::{Event, EventSink, StdoutSink};
pub use exit::{ExitCode, TITLE_TLS_BROKEN};
pub use map::MappedImage;
pub use thunks::ThunkPage;
