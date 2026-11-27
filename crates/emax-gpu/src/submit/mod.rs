//! The submission spine: one command queue per queue kind with its own fence, the record
//! workers that close command lists off the title's threads, and the title's own fences.
//!
//! Task 6 builds the submit and completion threads on these pieces: a submission hands a
//! [`Recorded`] list to a [`Queues`] queue and retires the allocator from
//! [`record::Allocator`] only after every queue has passed the fence that covers it.

// The spine (G1 Task 6) is what constructs the queues, retires the allocators and waits on a
// `Recorded`, so a build without `test-memory` has no caller for these pieces yet.
#[cfg_attr(
    not(feature = "test-memory"),
    allow(
        dead_code,
        reason = "the spine (G1 Task 6) drives the queues and their fences"
    )
)]
mod queues;
#[cfg_attr(
    not(feature = "test-memory"),
    allow(
        dead_code,
        reason = "the spine (G1 Task 6) waits on recordings and retires allocators"
    )
)]
mod record;

pub use queues::TitleFence;
pub use record::{Recorded, Recorder};

/// How many record workers a recorder starts when the profile does not say otherwise.
const DEFAULT_RECORD_WORKERS: usize = 4;

/// The spine's knobs. `Default` is the shipping profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpineConfig {
    /// How many threads close command lists. A zero becomes one worker.
    pub record_workers: usize,
}

impl Default for SpineConfig {
    fn default() -> Self {
        Self {
            record_workers: DEFAULT_RECORD_WORKERS,
        }
    }
}

/// The crate-private spine pieces this crate's integration tests drive directly. Task 6's
/// `Spine` is their only shipping owner, so nothing here is reachable in a build without
/// `test-memory`.
#[cfg(feature = "test-memory")]
#[doc(hidden)]
pub mod test_support {
    use windows::Win32::Graphics::Direct3D12::{
        ID3D12CommandQueue, ID3D12Fence, ID3D12GraphicsCommandList,
    };

    use super::TitleFence;
    use super::queues::Queues;
    use super::record::{Allocator, Recorded};
    use crate::device::GpuDevice;
    use crate::error::GpuError;
    use crate::ownership::{QueueKind, Values};

    /// A [`Queues`] the tests can create, drive and inspect.
    pub struct TestQueues(Queues);

    impl TestQueues {
        pub fn new(dev: &GpuDevice) -> Result<Self, GpuError> {
            Queues::new(dev).map(Self)
        }

        pub fn queue(&self, kind: QueueKind) -> &ID3D12CommandQueue {
            self.0.queue(kind)
        }

        pub fn fence(&self, kind: QueueKind) -> &ID3D12Fence {
            self.0.fence(kind)
        }

        pub fn completed(&self) -> Values {
            self.0.completed()
        }
    }

    /// A closed recording and the allocator that must stay alive until its queue has passed the
    /// fence covering it.
    pub struct TestRecording {
        pub list: ID3D12GraphicsCommandList,
        #[expect(
            dead_code,
            reason = "the field is never read; dropping it returns the pair to its pool"
        )]
        allocator: Allocator,
    }

    /// Waits for a recording, keeping its allocator alive alongside the list.
    pub fn wait_recording(recorded: Recorded) -> Result<TestRecording, GpuError> {
        let (list, allocator) = recorded.wait()?;
        Ok(TestRecording { list, allocator })
    }

    /// The COM fence inside a [`TitleFence`], so a test can signal it from a queue.
    pub fn raw(fence: &TitleFence) -> &ID3D12Fence {
        fence.raw()
    }
}
