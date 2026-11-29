//! Child-process loader: import binding, TLS carrier and file hooks.
//!
//! Preparation is one owned operation. [`boot`] takes a [`BootOptions`] and a sink, opens the title with one handle,
//! reserves its range under the selected [`BasePolicy`], reads and validates the image in two phases, binds imports,
//! installs the TLS carrier, applies the final protections, validates the entry and callbacks against those
//! protections, and only then transfers control to the title. The individual setup steps are crate-private and the
//! mapping is read-only metadata, so an external caller cannot mix a PE with a foreign mapping, forge an image, or
//! change final protections.
//!
//! ```compile_fail,E0451
//! // A mapped image cannot be forged: its fields are private.
//! let _ = emax_loader::MappedImage {
//!     base: Default::default(),
//!     preferred_base: Default::default(),
//!     size: 0,
//!     relocated: false,
//! };
//! ```
//!
//! ```compile_fail,E0603
//! // Binding and TLS installation are not independently callable from outside the crate.
//! let _ = emax_loader::bind::bind_imports;
//! let _ = emax_loader::tls::install;
//! ```
//!
//! ```compile_fail,E0133
//! // Entering native title code is unsafe; the caller must be the dedicated disposable host.
//! let options = emax_loader::BootOptions {
//!     image: std::path::Path::new("title.exe"),
//!     scratch: std::path::Path::new("scratch"),
//!     base_policy: emax_loader::BasePolicy::AllowRelocate,
//! };
//! let _ = emax_loader::boot(options, &emax_loader::StdoutSink);
//! ```
#![deny(unsafe_op_in_unsafe_fn)]

pub mod bind;
pub mod carrier_writer;
mod error;
pub mod events;
pub mod exit;
#[cfg(test)] // Consumed by boot activation before this gate is removed.
mod file_hooks;
pub mod map;
pub mod overlay;
pub mod run;
pub mod thunks;
pub mod tls;
mod unwind;

pub use carrier_writer::write_carrier;
pub use error::{BindError, CarrierError, LoaderError};
pub use events::{Event, EventSink, StdoutSink};
pub use exit::{ExitCode, TITLE_TLS_BROKEN};
pub use map::{BasePolicy, MappedImage};
pub use run::{BootOptions, boot};
pub use tls::forward_tls_callback;
