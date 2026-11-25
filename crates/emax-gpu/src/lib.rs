//! D3D12 backend: memory ownership, descriptors, submission and pipelines.
#![deny(unsafe_op_in_unsafe_fn)]

mod device;
mod error;

pub use device::{AdapterInfo, GpuDevice, create_device};
pub use error::GpuError;
