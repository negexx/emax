//! Title memory in place: the ranges the title allocates, what backs them, and the trait
//! slice A2's range registry implements.

mod range;

#[cfg(feature = "test-memory")]
mod test_memory;

pub use range::{Backing, RawHandle, TitleMemory, TitleRange, WindowKind};

#[cfg(feature = "test-memory")]
#[doc(hidden)]
pub use test_memory::{Event, TestTitleMemory};
