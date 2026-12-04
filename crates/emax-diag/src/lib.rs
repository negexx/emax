//! Tracing setup: Tracy layer and in-memory ring-buffer crash layer.
#![deny(unsafe_op_in_unsafe_fn)]

mod bounded;
mod error;
pub mod frame_log;
mod init;
mod ring;

pub use bounded::MAX_EVENT_BYTES;
/// Public only for the launcher's dev-only escaping agreement test.
#[doc(hidden)]
pub use bounded::escape_control;
pub use error::DiagError;
pub use init::{DiagConfig, DiagGuard, init};
pub use ring::{RecordedEvent, RingBuffer, RingBufferLayer};
