use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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
/// One absolute budget covers the queue marker, the ticket, the holder's release notification
/// and the allocator pairs' return, so a stall cannot multiply its wait by stage.
const WORKLOAD_TIMEOUT: Duration = Duration::from_secs(10);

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
    message: Option<String>,
}

impl Failure {
    fn gpu(stage: &'static str, error: GpuError) -> Self {
        Self {
            stage,
            reason: "gpu_operation_failed",
            hresult: Some(error.hresult()),
            message: None,
        }
    }

    fn deadline(stage: &'static str) -> Self {
        Self {
            stage,
            reason: "deadline_exceeded",
            hresult: None,
            message: None,
        }
    }

    /// A failed ticket wait keeps the diagnostic the waiting call produced instead of reporting
    /// every wait failure as a generic GPU operation.
    fn from_submission(error: GpuError) -> Self {
        let hresult = error.hresult();
        match error {
            GpuError::Record(message) => Self {
                stage: "recording",
                reason: "recording_failed",
                hresult: Some(hresult),
                message: Some(message),
            },
            GpuError::SpineThread(thread) => Self {
                stage: "spine_progress",
                reason: "spine_thread_failed",
                hresult: Some(hresult),
                message: Some(thread.to_owned()),
            },
            GpuError::SubmissionTimedOut { .. } => Self::deadline("submission"),
            other => Self::gpu("submission", other),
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
        adapter: Option<TestAdapter>,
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
                "stage": failure.stage,
                "reason": failure.reason,
                "hresult": failure.hresult,
                "message": failure.message,
            })
        });
        let retirement = match self.retirement {
            RetirementState::NoSubmission => "no_submission",
            RetirementState::Unconfirmed => "unconfirmed",
            RetirementState::Confirmed => "confirmed",
        };
        let adapter = adapter.map(|adapter| match adapter {
            TestAdapter::Warp => "warp",
            TestAdapter::Hardware => "hw",
        });
        let mut report = json!({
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
        });
        if !self.samples.is_empty() {
            report["observed_max"] = json!({
                "private_commit_bytes": observed_max(|s| value(s.memory.process).map(|p| p.private_commit_bytes)),
                "working_set_bytes": observed_max(|s| value(s.memory.process).map(|p| p.working_set_bytes)),
                "system_commit_used_bytes": observed_max(|s| value(s.memory.system_commit).map(|p| p.used_bytes)),
                "local_usage_bytes": observed_max(|s| value(s.memory.local).map(|p| p.usage_bytes)),
                "non_local_usage_bytes": observed_max(|s| value(s.memory.non_local).map(|p| p.usage_bytes)),
                "copy_payload_held_bytes": observed_max(|s| Some(s.copy_payload_held_bytes)),
                "idle_direct_pairs": self.samples.iter().map(|s| s.idle_direct_pairs).max(),
            });
        }
        report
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

impl CopyBuffers {
    /// The burst copies only `BUFFER_BYTES` (4 MiB) from the upload buffer into the destination,
    /// but retirement owns both 4 MiB buffers, so both count as held payload.
    const HELD_BYTES: u64 = 2 * BUFFER_BYTES;
}

/// The probe-owned copy buffers, retired as one holder. `Drop` releases the COM references
/// before notifying, so a received notification proves the buffers are released. A fatal spine
/// path keeps the holder without dropping it (`Spine::retire` leaks after removal and
/// `Retirement::leak_all` forgets), so the sender stays alive and the channel connected; any
/// `recv_timeout` error therefore means the release was not observed.
struct RetireBuffers {
    buffers: Option<CopyBuffers>,
    released: Sender<()>,
    /// Test probe: counts the holder's drop, which happens after its COM references are released.
    drop_probe: Option<Arc<AtomicUsize>>,
}

impl Drop for RetireBuffers {
    fn drop(&mut self) {
        drop(self.buffers.take());
        if let Some(probe) = &self.drop_probe {
            probe.fetch_add(1, Ordering::SeqCst);
        }
        let _ = self.released.send(());
    }
}

/// Runs after the held sample while the queue gate is still closed, with the spine, the partial
/// report and the transferred Direct fence value.
type AfterHeld<'a> = Box<dyn FnOnce(&Spine, &Report, u64) + 'a>;

/// Observation hooks the failure-path test arms; production passes the default, unarmed value.
#[derive(Default)]
struct BurstHooks<'a> {
    drop_probe: Option<Arc<AtomicUsize>>,
    after_held: Option<AfterHeld<'a>>,
    /// Returned immediately after the held sample, before the explicit gate release.
    fail_after_held: Option<Failure>,
}

/// Runs the generated copy burst and returns a schema-versioned local report.
/// A partial result retains samples even if GPU submission or retirement failed.
pub fn run_memory_budget(adapter: TestAdapter) -> Value {
    let mut report = Report::default();
    let device = match create_device(adapter) {
        Ok(device) => device,
        Err(error) => {
            return report.finish(Some(adapter), None, Err(Failure::gpu("device", error)));
        }
    };
    let result = run(&device, &mut report);
    report.finish(Some(adapter), Some(&device), result)
}

/// The schema-versioned report for a run whose adapter selection failed. The raw invalid value
/// is never included.
#[allow(
    dead_code,
    reason = "the example reports a failed adapter selection through this"
)]
pub fn adapter_selection_failure_report() -> Value {
    Report::default().finish(
        None,
        None,
        Err(Failure {
            stage: "adapter_selection",
            reason: "invalid_value",
            hresult: None,
            message: None,
        }),
    )
}

fn run(device: &GpuDevice, report: &mut Report) -> Result<(), Failure> {
    let sampler = MemoryBudgetSampler::new(device);
    let spine = Spine::new(device, SpineConfig::default()).map_err(|e| Failure::gpu("spine", e))?;
    device
        .clear_validation_messages()
        .map_err(|e| Failure::gpu("debug_clear", e))?;
    report.sample("baseline", &sampler, &spine, 0);
    run_burst(device, &spine, &sampler, report, BurstHooks::default())?;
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
            message: None,
        });
    }
    Ok(())
}

fn run_burst<'a>(
    device: &GpuDevice,
    spine: &Spine,
    sampler: &MemoryBudgetSampler,
    report: &mut Report,
    hooks: BurstHooks<'a>,
) -> Result<(), Failure> {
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
    let transferred = ticket.id().value;
    let (released, release_observed) = mpsc::channel();
    spine.retire(
        Box::new(RetireBuffers {
            buffers: Some(buffers),
            released,
            drop_probe: hooks.drop_probe,
        }),
        last_use,
    );

    let deadline = Instant::now() + WORKLOAD_TIMEOUT;
    if !marker
        .wait(1, remaining(deadline))
        .map_err(|e| Failure::gpu("queue_marker", e))?
    {
        return Err(Failure::deadline("queue_marker"));
    }
    report.sample("held", sampler, spine, CopyBuffers::HELD_BYTES);
    if let Some(after_held) = hooks.after_held {
        after_held(spine, report, transferred);
    }
    if let Some(failure) = hooks.fail_after_held {
        return Err(failure);
    }
    gate.release()
        .map_err(|e| Failure::gpu("queue_release", e))?;
    if let Err(error) = ticket.wait(remaining(deadline)) {
        return Err(Failure::from_submission(error));
    }
    match release_observed.recv_timeout(remaining(deadline)) {
        Ok(()) => {}
        // The sender is retained across fatal paths and sends only after releasing the buffers,
        // so any error here is an unobserved release, never a confirmed retirement.
        Err(_) => return Err(Failure::deadline("buffer_retirement")),
    }
    while spine.recorder().free_pairs(DIRECT) < PAIRS {
        let delay = remaining(deadline).min(Duration::from_millis(1));
        if delay.is_zero() {
            return Err(Failure::deadline("allocator_retirement"));
        }
        std::thread::sleep(delay);
    }

    report.retirement = RetirementState::Confirmed;
    report.sample("retired", sampler, spine, 0);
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
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::probe::memory_budget::{SegmentMemory, Unavailable};
    use crate::submit::SubmissionId;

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
                copy_payload_held_bytes: CopyBuffers::HELD_BYTES,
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
            Some(TestAdapter::Warp),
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
    fn adapter_selection_failure_report_names_the_stage_without_an_adapter() {
        let json = adapter_selection_failure_report();
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["status"], "partial");
        assert_eq!(json["failure"]["stage"], "adapter_selection");
        assert_eq!(json["retirement"], "no_submission");
        assert_eq!(json["samples"].as_array().map(Vec::len), Some(0));
        assert!(
            json.get("observed_max").is_none(),
            "a report with no samples must not invent an observed maximum"
        );
        for field in ["requested", "name", "luid"] {
            assert!(json["adapter"][field].is_null(), "{field} must be null");
        }
    }

    #[test]
    fn submission_failures_name_their_stage_and_keep_the_local_message() {
        let report = Report::default();
        let recording = report.finish(
            Some(TestAdapter::Warp),
            None,
            Err(Failure::from_submission(GpuError::Record(
                "injected recording failure".to_owned(),
            ))),
        );
        assert_eq!(recording["failure"]["stage"], "recording");
        assert_eq!(recording["failure"]["reason"], "recording_failed");
        assert_eq!(recording["failure"]["hresult"], E_FAIL.0);
        assert_eq!(
            recording["failure"]["message"],
            "injected recording failure"
        );

        let spine = report.finish(
            Some(TestAdapter::Warp),
            None,
            Err(Failure::from_submission(GpuError::SpineThread(
                "emax-gpu-submit",
            ))),
        );
        assert_eq!(spine["failure"]["stage"], "spine_progress");
        assert_eq!(spine["failure"]["reason"], "spine_thread_failed");
        assert_eq!(spine["failure"]["hresult"], E_FAIL.0);
        assert_eq!(spine["failure"]["message"], "emax-gpu-submit");

        let timeout = report.finish(
            Some(TestAdapter::Warp),
            None,
            Err(Failure::from_submission(GpuError::SubmissionTimedOut {
                id: SubmissionId {
                    queue: DIRECT,
                    value: 1,
                },
            })),
        );
        assert_eq!(timeout["failure"]["stage"], "submission");
        assert_eq!(timeout["failure"]["reason"], "deadline_exceeded");
        assert!(timeout["failure"]["hresult"].is_null());
        assert!(timeout["failure"]["message"].is_null());
    }

    #[test]
    fn failure_after_held_retires_the_real_holder_only_after_the_direct_fence()
    -> Result<(), GpuError> {
        let device = create_device(TestAdapter::Warp)?;
        device.clear_validation_messages()?;
        let spine = Spine::new(&device, SpineConfig::default())?;
        let sampler = MemoryBudgetSampler::new(&device);
        let mut report = Report::default();
        report.sample("baseline", &sampler, &spine, 0);

        let drops = Arc::new(AtomicUsize::new(0));
        let ticket = Arc::new(OnceLock::new());
        let hooks = BurstHooks {
            drop_probe: Some(Arc::clone(&drops)),
            after_held: Some(Box::new({
                let drops = Arc::clone(&drops);
                let ticket = Arc::clone(&ticket);
                move |spine: &Spine, report: &Report, ticket_value| {
                    let _ = ticket.set(ticket_value);
                    // Two sentinels guarantee a completion-thread iteration collected the
                    // retirement queued below while the gated Direct copy still owned the
                    // holder, so a premature drop would show here.
                    for _ in 0..2 {
                        let sentinel = spine
                            .submit(QueueKind::Compute, vec![Item::OnComplete(Box::new(|| {}))])
                            .unwrap_or_else(|error| {
                                panic!("the compute queue must accept a sentinel: {error}")
                            });
                        if let Err(error) = sentinel.wait(WORKLOAD_TIMEOUT) {
                            panic!("the compute sentinel must complete: {error}");
                        }
                    }
                    assert_eq!(
                        drops.load(Ordering::SeqCst),
                        0,
                        "the gated Direct copy may still use the buffers, so retirement must \
                         not have dropped the holder"
                    );
                    assert!(
                        spine.completed()[DIRECT as usize] < ticket_value,
                        "the Direct fence must not have reached the transferred value"
                    );
                    let Some(held) = report.samples.last() else {
                        panic!("the held sample must precede the injected failure");
                    };
                    assert_eq!(held.stage, "held");
                    assert_eq!(held.copy_payload_held_bytes, CopyBuffers::HELD_BYTES);
                    assert_eq!(held.idle_direct_pairs, 0);
                }
            })),
            fail_after_held: Some(Failure {
                stage: "injected_failure",
                reason: "test_injected_failure",
                hresult: None,
                message: None,
            }),
        };
        let failure = match run_burst(&device, &spine, &sampler, &mut report, hooks) {
            Err(failure) => failure,
            Ok(()) => panic!("the injected failure must return before the gate release"),
        };

        // The helper's early return dropped the gate, so the queue can move; the report still
        // contains only the measured stages.
        assert_eq!(failure.stage, "injected_failure");
        assert_eq!(report.retirement, RetirementState::Unconfirmed);
        let json = report.finish(Some(TestAdapter::Warp), Some(&device), Err(failure));
        assert_eq!(json["status"], "partial");
        assert_eq!(json["retirement"], "unconfirmed");
        assert_eq!(json["samples"].as_array().map(Vec::len), Some(2));
        assert_eq!(json["samples"][1]["stage"], "held");
        assert!(json["samples"][2].is_null());
        assert!(json.get("observed_max").is_some());

        let Some(ticket_value) = ticket.get().copied() else {
            panic!("the held hook must record the transferred Direct value");
        };
        wait_until("the Direct fence to reach the transferred value", || {
            spine.completed()[DIRECT as usize] >= ticket_value
        });
        wait_until("the retired holder to drop once", || {
            drops.load(Ordering::SeqCst) == 1
        });
        assert_eq!(
            drops.load(Ordering::SeqCst),
            1,
            "the retired holder must drop exactly once after the fence"
        );

        drop(spine);
        let errors = device.validation_errors()?;
        assert!(errors.is_empty(), "validation errors: {errors:#?}");
        Ok(())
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
        ticket.wait(WORKLOAD_TIMEOUT)
    }

    fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
