//! Title memory in place: the ranges the title allocates, what backs them, and the trait
//! slice A2's range registry implements.

mod range;
mod window;

#[cfg(feature = "test-memory")]
mod test_memory;

pub use range::{Backing, RawHandle, TitleMemory, TitleRange, WindowKind};
pub use window::{MAX_WINDOW_BYTES, MAX_WINDOWS, WindowId, WindowPolicy, WindowTable};

#[cfg(feature = "test-memory")]
#[doc(hidden)]
pub use test_memory::{Event, TestTitleMemory};
