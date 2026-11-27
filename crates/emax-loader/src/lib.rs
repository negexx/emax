//! Child-process loader: import binding, TLS carrier and file hooks.
#![deny(unsafe_op_in_unsafe_fn)]

pub mod bind;
pub mod carrier_writer;
mod error;
pub mod events;
pub mod exit;
pub mod map;
pub mod run;
pub mod thunks;
pub mod tls;

pub use bind::bind_imports;
pub use carrier_writer::write_carrier;
pub use error::{BindError, CarrierError, LoaderError};
pub use events::{Event, EventSink, StdoutSink};
pub use exit::{ExitCode, TITLE_TLS_BROKEN};
pub use map::MappedImage;
pub use thunks::ThunkPage;
pub use tls::{TlsCarrier, install, set_title_callbacks};
