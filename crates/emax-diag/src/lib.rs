//! Tracing setup: Tracy layer and in-memory ring-buffer crash layer.
#![deny(unsafe_op_in_unsafe_fn)]

mod error;
pub mod frame_log;
mod init;
mod ring;

pub use error::DiagError;
pub use init::{DiagConfig, DiagGuard, init};
pub use ring::{MAX_EVENT_BYTES, RecordedEvent, RingBuffer, RingBufferLayer};
