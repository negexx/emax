//! One command queue per queue kind, each with its own fence, and the title's own fence.

use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE, D3D12_COMMAND_LIST_TYPE_COMPUTE, D3D12_COMMAND_LIST_TYPE_COPY,
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_FENCE_FLAG_NONE,
    ID3D12CommandQueue, ID3D12Fence,
};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED;

use crate::device::GpuDevice;
use crate::error::GpuError;
use crate::ownership::{QUEUES, QueueKind, Values};

/// How long a poll of the title fence sleeps before reading the fence again.
const WAIT_POLL_SLICE: Duration = Duration::from_millis(1);

/// The direct, compute and copy queues the spine submits on, each with the fence its submissions
/// signal.
pub(crate) struct Queues {
    queues: [ID3D12CommandQueue; QUEUES],
    fences: [ID3D12Fence; QUEUES],
}

impl Queues {
    pub(crate) fn new(dev: &GpuDevice) -> Result<Self, GpuError> {
        let (direct, direct_fence) = create(dev, QueueKind::Direct)?;
        let (compute, compute_fence) = create(dev, QueueKind::Compute)?;
        let (copy, copy_fence) = create(dev, QueueKind::Copy)?;
        Ok(Self {
            queues: [direct, compute, copy],
            fences: [direct_fence, compute_fence, copy_fence],
        })
    }

    pub(crate) fn queue(&self, kind: QueueKind) -> &ID3D12CommandQueue {
        &self.queues[kind as usize]
    }

    pub(crate) fn fence(&self, kind: QueueKind) -> &ID3D12Fence {
        &self.fences[kind as usize]
    }

    /// What every queue's fence has completed, in [`QueueKind`] order.
    pub(crate) fn completed(&self) -> Values {
        std::array::from_fn(|index| {
            // SAFETY: `index` is below `QUEUES`, every fence in the array is live, and the call
            // only reads the fence's value.
            unsafe { self.fences[index].GetCompletedValue() }
        })
    }
}

/// Wraps an `ID3D12Fence` of the title's own, separate from the queues' fences, so its completed
/// value is the GPU's and it is signalled only once the card has run the work.
///
/// Clone shares the same fence through its COM pointer; a clone may be signalled and waited on
/// from any queue and any thread.
#[derive(Clone)]
pub struct TitleFence {
    fence: ID3D12Fence,
}

impl TitleFence {
    pub fn new(dev: &GpuDevice) -> Result<Self, GpuError> {
        // SAFETY: the device is live and the arguments are plain values.
        let fence: ID3D12Fence =
            unsafe { dev.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.map_err(GpuError::Fence)?;
        Ok(Self { fence })
    }

    /// The value the GPU has reached on this fence.
    pub fn completed(&self) -> u64 {
        // SAFETY: the fence is live and the call only reads its value.
        unsafe { self.fence.GetCompletedValue() }
    }

    /// Waits for the GPU to reach `value`, and returns whether it did within `timeout`.
    ///
    /// A timeout is `Ok(false)`, and a lost device is the only error. The wait polls
    /// `GetCompletedValue` instead of arming an event: `SetEventOnCompletion` cannot be
    /// disarmed, so a timed-out wait would have to leak its event handle, and a title that
    /// times out regularly would exhaust handles. `value` already passed returns `Ok(true)`
    /// without sleeping.
    pub fn wait(&self, value: u64, timeout: Duration) -> Result<bool, GpuError> {
        let start = Instant::now();
        loop {
            let completed = self.completed();
            if completed == u64::MAX {
                // D3D12 reports a removed device as the fence's completed value.
                return Err(GpuError::DeviceRemoved(DXGI_ERROR_DEVICE_REMOVED.0));
            }
            if completed >= value {
                return Ok(true);
            }
            let elapsed = start.elapsed();
            if elapsed >= timeout {
                return Ok(false);
            }
            std::thread::sleep((timeout - elapsed).min(WAIT_POLL_SLICE));
        }
    }

    pub(crate) fn raw(&self) -> &ID3D12Fence {
        &self.fence
    }
}

fn create(dev: &GpuDevice, kind: QueueKind) -> Result<(ID3D12CommandQueue, ID3D12Fence), GpuError> {
    let desc = D3D12_COMMAND_QUEUE_DESC {
        Type: list_type(kind),
        ..Default::default()
    };
    // SAFETY: `desc` outlives the call and the device is live.
    let queue: ID3D12CommandQueue =
        unsafe { dev.device.CreateCommandQueue(&desc) }.map_err(GpuError::Fence)?;
    // SAFETY: the device is live, and both arguments are plain values.
    let fence: ID3D12Fence =
        unsafe { dev.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.map_err(GpuError::Fence)?;
    Ok((queue, fence))
}

pub(crate) fn list_type(kind: QueueKind) -> D3D12_COMMAND_LIST_TYPE {
    match kind {
        QueueKind::Direct => D3D12_COMMAND_LIST_TYPE_DIRECT,
        QueueKind::Compute => D3D12_COMMAND_LIST_TYPE_COMPUTE,
        QueueKind::Copy => D3D12_COMMAND_LIST_TYPE_COPY,
    }
}
