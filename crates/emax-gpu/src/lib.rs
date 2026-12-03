//! D3D12 backend: memory ownership, descriptors, submission and pipelines.
#![deny(unsafe_op_in_unsafe_fn)]

mod device;
mod error;
pub mod memory;
pub mod ownership;
#[cfg(any(test, feature = "presentation-smoke", feature = "synthetic-replay"))]
mod presentation;
pub mod probe;
pub mod submit;
#[cfg(any(test, feature = "synthetic-replay"))]
mod synthetic_replay;

pub use device::{AdapterInfo, GpuDevice, create_device, create_device_with_debug};
pub use error::GpuError;
#[cfg(feature = "presentation-smoke")]
pub use presentation::windowed::{
    FirstFrameCause, FirstFrameFailure, FirstFrameOperation, FirstFrameReport, run_first_frame,
};
#[cfg(feature = "synthetic-replay")]
pub use synthetic_replay::{
    ReplayError, ReplayOptions, ReplayOutput, run_synthetic_replay, run_synthetic_replay_with,
};
