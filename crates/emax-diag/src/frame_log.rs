//! Frame log record types and writer.
//!
//! Records are written as JSON Lines, one object per frame, using the schema in
//! [`SCHEMA_VERSION`].

mod record;
mod writer;

pub use record::{CpuTotals, FrameError, FrameRecord, QueueSet, QueueTotals, SCHEMA_VERSION};
pub use writer::{DEFAULT_CAPACITY, FrameLog, FrameLogSink};
