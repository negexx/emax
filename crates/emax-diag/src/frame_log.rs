//! Frame log record types and writer.
//!
//! Records are written as JSON Lines, one object per frame, using the schema in
//! [`SCHEMA_VERSION`].

mod record;

pub use record::{CpuTotals, FrameError, FrameRecord, QueueSet, QueueTotals, SCHEMA_VERSION};
