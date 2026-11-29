//! Title memory in place: the ranges the title allocates, what backs them, and the trait
//! slice A2's range registry implements.

mod range;
mod stride;
mod window;

#[cfg(feature = "test-memory")]
#[doc(hidden)]
pub mod measure;

#[cfg(feature = "test-memory")]
mod test_memory;

pub use range::{Backing, RawHandle, TitleMemory, TitleRange, WindowKind};
pub use stride::{STRIDE, Stride, reserve_strides};
pub use window::{
    BufferLease, MAX_WINDOW_BYTES, MAX_WINDOWS, Ticket, WindowId, WindowPolicy, WindowRecordJob,
    WindowTable,
};

#[cfg(feature = "test-memory")]
#[doc(hidden)]
pub use window::{GpuObject, ObjectChange, ReleaseObserver};

#[cfg(feature = "test-memory")]
#[doc(hidden)]
pub use test_memory::{Event, TestTitleMemory};
