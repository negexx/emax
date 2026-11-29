//! D3D12 backend: memory ownership, descriptors, submission and pipelines.
#![deny(unsafe_op_in_unsafe_fn)]

mod device;
mod error;
pub mod memory;
pub mod ownership;
#[cfg(test)]
mod presentation;
pub mod probe;
pub mod submit;

pub use device::{AdapterInfo, GpuDevice, create_device, create_device_with_debug};
pub use error::GpuError;
