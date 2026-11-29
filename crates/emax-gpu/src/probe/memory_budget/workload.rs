use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use emax_core::switches::TestAdapter;
use serde_json::{Value, json};
use windows::Win32::Foundation::{E_FAIL, E_POINTER, S_OK};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_DEFAULT,
    D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATES,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use crate::ownership::{QUEUES, QueueKind};
use crate::submit::{Item, Spine, SpineConfig, TitleFence};
use crate::{GpuDevice, GpuError, create_device};

use super::{MemoryBudgetSample, MemoryBudgetSampler, Reading};

const DIRECT: QueueKind = QueueKind::Direct;
const PAIRS: usize = 8;
const BUFFER_BYTES: u64 = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

struct Sample {
    stage: &'static str,
    memory: MemoryBudgetSample,
    copy_payload_held_bytes: u64,
    idle_direct_pairs: usize,
}

#[derive(Default)]
struct Report {
    samples: Vec<Sample>,
    retirement: RetirementState,
}

#[derive(Clone, Copy, Default)]
enum RetirementState {
    #[default]
    NoSubmission,
    Unconfirmed,
    Confirmed,
}

struct Failure {
    stage: &'static str,
    reason: &'static str,
    hresult: Option<i32>,
}

impl Failure {
    fn gpu(stage: &'static str, error: GpuError) -> Self {
        Self {
            stage,
            reason: "gpu_operation_failed",
            hresult: Some(error.hresult()),
        }
    }

    fn deadline(stage: &'static str) -> Self {
        Self {
            stage,
            reason: "deadline_exceeded",
            hresult: None,
        }
    }
}

impl Report {
    fn sample(
        &mut self,
        stage: &'static str,
        sampler: &MemoryBudgetSampler,
        spine: &Spine,
        copy_payload_held_bytes: u64,
    ) {
        self.samples.push(Sample {
            stage,
            memory: sampler.sample(),
            copy_payload_held_bytes,
            idle_direct_pairs: spine.recorder().free_pairs(DIRECT),
        });
    }

    fn finish(
        &self,
        adapter: TestAdapter,
        device: Option<&GpuDevice>,
        result: Result<(), Failure>,
    ) -> Value {
        let observed_max =
            |value: fn(&Sample) -> Option<u64>| self.samples.iter().filter_map(value).max();
        let status = if result.is_ok() {
            "complete"
        } else {
            "partial"
        };
        let failure = result.err().map(|failure| {
            json!({
                "stage": failure.stage, "reason": failure.reason, "hresult": failure.hresult,
            })
        });
        let retirement = match self.retirement {
            RetirementState::NoSubmission => "no_submission",
            RetirementState::Unconfirmed => "unconfirmed",
            RetirementState::Confirmed => "confirmed",
        };
        let adapter = match adapter {
            TestAdapter::Warp => "warp",
            TestAdapter::Hardware => "hw",
        };
        json!({
            "schema_version": 1,
            "adapter": {
                "requested": adapter,
                "name": device.map(|dev| &dev.adapter().name),
                "luid": device.map(GpuDevice::device_luid),
            },
            "status": status,
            "failure": failure,
            "retirement": retirement,
            "samples": self.samples.iter().map(sample_json).collect::<Vec<_>>(),
            "observed_max": {
                "private_commit_bytes": observed_max(|s| value(s.memory.process).map(|p| p.private_commit_bytes)),
                "working_set_bytes": observed_max(|s| value(s.memory.process).map(|p| p.working_set_bytes)),
                "system_commit_used_bytes": observed_max(|s| value(s.memory.system_commit).map(|p| p.used_bytes)),
                "local_usage_bytes": observed_max(|s| value(s.memory.local).map(|p| p.usage_bytes)),
                "non_local_usage_bytes": observed_max(|s| value(s.memory.non_local).map(|p| p.usage_bytes)),
                "copy_payload_held_bytes": observed_max(|s| Some(s.copy_payload_held_bytes)),
                "idle_direct_pairs": self.samples.iter().map(|s| s.idle_direct_pairs).max(),
            }
        })
    }
}

fn value<T>(reading: Reading<T>) -> Option<T> {
    match reading {
        Reading::Available(value) => Some(value),
        Reading::Unavailable(_) => None,
    }
}

fn reading_json<T>(reading: Reading<T>, fields: impl FnOnce(T) -> Value) -> Value {
    match reading {
        Reading::Available(value) => {
            let mut result = fields(value);
            result["status"] = json!("available");
            result
        }
        Reading::Unavailable(cause) => json!({
            "status": "unavailable",
            "operation": cause.operation,
            "hresult": cause.hresult,
        }),
    }
}

fn sample_json(sample: &Sample) -> Value {
    let memory = sample.memory;
    let segment = |reading| {
        reading_json(
            reading,
            |group: super::SegmentMemory| json!({"usage_bytes": group.usage_bytes, "budget_bytes": group.budget_bytes}),
        )
    };
    json!({
        "stage": sample.stage,
        "copy_payload_held_bytes": sample.copy_payload_held_bytes,
        "idle_direct_pairs": sample.idle_direct_pairs,
        "memory": {
            "process": reading_json(memory.process, |p| json!({
                "private_commit_bytes": p.private_commit_bytes, "working_set_bytes": p.working_set_bytes
            })),
            "system_commit": reading_json(memory.system_commit, |s| json!({
                "used_bytes": s.used_bytes, "limit_bytes": s.limit_bytes, "headroom_bytes": s.headroom_bytes()
            })),
            "physical_available": reading_json(memory.physical_available_bytes, |bytes| json!({"bytes": bytes})),
            "local": segment(memory.local),
            "non_local": segment(memory.non_local),
        },
    })
}

struct Gate {
    fence: TitleFence,
    released: bool,
}

impl Gate {
    fn release(&mut self) -> Result<(), GpuError> {
        // SAFETY: the private fence is live, starts at zero, and its only signal is
        // this CPU release to one. The GPU merely waits for this value.
        unsafe { self.fence.raw().Signal(1) }.map_err(GpuError::Fence)?;
        self.released = true;
        Ok(())
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.release();
        }
    }
}

struct CopyBuffers {
    upload: ID3D12Resource,
    destination: ID3D12Resource,
}

struct RetireBuffers {
    buffers: Option<CopyBuffers>,
    released: Sender<()>,
}

impl Drop for RetireBuffers {
    fn drop(&mut self) {
        drop(self.buffers.take());
        let _ = self.released.send(());
    }
}

/// Runs the generated copy burst and returns a schema-versioned local report.
/// A partial result retains samples even if GPU submission or retirement failed.
pub fn run_memory_budget(adapter: TestAdapter) -> Value {
    let mut report = Report::default();
    let device = match create_device(adapter) {
        Ok(device) => device,
        Err(error) => return report.finish(adapter, None, Err(Failure::gpu("device", error))),
    };
    let result = run(&device, &mut report);
    report.finish(adapter, Some(&device), result)
}

fn run(device: &GpuDevice, report: &mut Report) -> Result<(), Failure> {
    let sampler = MemoryBudgetSampler::new(device);
    let spine = Spine::new(device, SpineConfig::default()).map_err(|e| Failure::gpu("spine", e))?;
    device
        .clear_validation_messages()
        .map_err(|e| Failure::gpu("debug_clear", e))?;
    report.sample("baseline", &sampler, &spine, 0);

    let buffers = CopyBuffers {
        upload: buffer(
            device,
            D3D12_HEAP_TYPE_UPLOAD,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )
        .map_err(|e| Failure::gpu("upload_buffer", e))?,
        destination: buffer(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )
        .map_err(|e| Failure::gpu("destination_buffer", e))?,
    };
    let marker = TitleFence::new(device).map_err(|e| Failure::gpu("queue_marker", e))?;
    let mut gate = Gate {
        fence: TitleFence::new(device).map_err(|e| Failure::gpu("queue_gate", e))?,
        released: false,
    };
    let lists = (0..PAIRS)
        .map(|index| {
            let upload = buffers.upload.clone();
            let destination = buffers.destination.clone();
            let bytes = BUFFER_BYTES / PAIRS as u64;
            let offset = index as u64 * bytes;
            spine.recorder().record(
                DIRECT,
                Box::new(move |list| {
                    // SAFETY: both buffers cover this disjoint range and have valid copy states.
                    // The closure owns both while recording and retirement owns them while in flight.
                    unsafe { list.CopyBufferRegion(&destination, offset, &upload, offset, bytes) };
                    Ok(())
                }),
            )
        })
        .collect();
    let ticket = spine
        .submit(
            DIRECT,
            vec![
                Item::Signal(marker.clone(), 1),
                Item::Wait(gate.fence.clone(), 1),
                Item::Lists(lists),
            ],
        )
        .map_err(|e| Failure::gpu("submit", e))?;

    report.retirement = RetirementState::Unconfirmed;
    let mut last_use = [0; QUEUES];
    last_use[DIRECT as usize] = ticket.id().value;
    let (released, release_observed) = mpsc::channel();
    spine.retire(
        Box::new(RetireBuffers {
            buffers: Some(buffers),
            released,
        }),
        last_use,
    );

    let deadline = Instant::now() + TIMEOUT;
    if !marker
        .wait(1, remaining(deadline))
        .map_err(|e| Failure::gpu("queue_marker", e))?
    {
        return Err(Failure::deadline("queue_marker"));
    }
    report.sample("held", &sampler, &spine, 2 * BUFFER_BYTES);
    gate.release()
        .map_err(|e| Failure::gpu("queue_release", e))?;
    match ticket.wait(remaining(deadline)) {
        Ok(()) => {}
        Err(GpuError::SubmissionTimedOut { .. }) => return Err(Failure::deadline("submission")),
        Err(error) => return Err(Failure::gpu("submission", error)),
    }
    match release_observed.recv_timeout(remaining(deadline)) {
        Ok(()) => {}
        Err(mpsc::RecvTimeoutError::Timeout) => return Err(Failure::deadline("buffer_retirement")),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err(Failure {
                stage: "buffer_retirement",
                reason: "retirement_notifier_disconnected",
                hresult: None,
            });
        }
    }
    while spine.recorder().free_pairs(DIRECT) < PAIRS {
        let delay = remaining(deadline).min(Duration::from_millis(1));
        if delay.is_zero() {
            return Err(Failure::deadline("allocator_retirement"));
        }
        std::thread::sleep(delay);
    }

    report.retirement = RetirementState::Confirmed;
    report.sample("retired", &sampler, &spine, 0);
    let reason = device.removed_reason();
    if reason != S_OK {
        return Err(Failure::gpu(
            "device_health",
            GpuError::DeviceRemoved(reason.0),
        ));
    }
    if !device
        .validation_errors()
        .map_err(|e| Failure::gpu("debug_read", e))?
        .is_empty()
    {
        return Err(Failure {
            stage: "debug_validation",
            reason: "gpu_debug_errors",
            hresult: Some(E_FAIL.0),
        });
    }
    Ok(())
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn buffer(
    device: &GpuDevice,
    heap_type: D3D12_HEAP_TYPE,
    state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource, GpuError> {
    let properties = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: BUFFER_BYTES,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut resource = None;
    // SAFETY: the device, matching heap properties and buffer description are live, and
    // the output slot belongs to this call.
    unsafe {
        device.device.CreateCommittedResource(
            &properties,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            state,
            None,
            &mut resource,
        )
    }
    .map_err(GpuError::Memory)?;
    resource.ok_or_else(|| GpuError::Memory(windows::core::Error::from_hresult(E_POINTER)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::memory_budget::{SegmentMemory, Unavailable};

    #[test]
    fn a_zero_counter_and_an_unavailable_counter_are_distinct() {
        let zero = Reading::Available(SegmentMemory {
            usage_bytes: 0,
            budget_bytes: 0,
        });
        let missing = Reading::<SegmentMemory>::Unavailable(Unavailable {
            operation: "query_non_local",
            hresult: Some(E_FAIL.0),
        });
        let json_for = |reading| {
            reading_json(reading, |s: SegmentMemory| {
                json!({
                    "usage_bytes": s.usage_bytes, "budget_bytes": s.budget_bytes,
                })
            })
        };
        assert_eq!(json_for(zero)["usage_bytes"], 0);
        assert_eq!(json_for(zero)["status"], "available");
        assert_eq!(json_for(missing)["status"], "unavailable");
        assert!(json_for(missing)["usage_bytes"].is_null());
    }

    #[test]
    fn unconfirmed_retirement_preserves_the_held_sample() {
        let missing = Unavailable {
            operation: "test",
            hresult: None,
        };
        let report = Report {
            retirement: RetirementState::Unconfirmed,
            samples: vec![Sample {
                stage: "held",
                copy_payload_held_bytes: 2 * BUFFER_BYTES,
                idle_direct_pairs: 0,
                memory: MemoryBudgetSample {
                    process: Reading::Unavailable(missing),
                    system_commit: Reading::Unavailable(missing),
                    physical_available_bytes: Reading::Unavailable(missing),
                    local: Reading::Available(SegmentMemory {
                        usage_bytes: 0,
                        budget_bytes: 0,
                    }),
                    non_local: Reading::Unavailable(missing),
                },
            }],
        };
        let json = report.finish(
            TestAdapter::Warp,
            None,
            Err(Failure::deadline("submission")),
        );
        assert_eq!(json["status"], "partial");
        assert_eq!(json["failure"]["stage"], "submission");
        assert_eq!(json["retirement"], "unconfirmed");
        assert_eq!(json["samples"][0]["stage"], "held");
        assert!(json["samples"][1].is_null());
        assert_eq!(
            json["observed_max"]["copy_payload_held_bytes"],
            2 * BUFFER_BYTES
        );
        assert_eq!(json["observed_max"]["local_usage_bytes"], 0);
        assert!(json["observed_max"]["non_local_usage_bytes"].is_null());
    }

    #[test]
    fn dropping_the_gate_releases_pending_work() -> Result<(), GpuError> {
        let device = create_device(TestAdapter::Warp)?;
        let fence = TitleFence::new(&device)?;
        let spine = Spine::new(&device, SpineConfig::default())?;
        let gate = Gate {
            fence: fence.clone(),
            released: false,
        };
        let ticket = spine.submit(DIRECT, vec![Item::Wait(fence, 1)])?;
        drop(gate);
        ticket.wait(TIMEOUT)
    }
}
