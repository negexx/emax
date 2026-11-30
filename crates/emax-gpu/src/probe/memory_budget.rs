//! Read-only Windows and DXGI memory counters for the process that owns the device.

use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
    DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter1,
    IDXGIAdapter3,
};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::Interface;

use crate::{GpuDevice, GpuError};

use super::context::{adapter_for, commit_totals, physical_free};

#[cfg(feature = "test-memory")]
mod workload;
#[cfg(feature = "test-memory")]
pub use workload::adapter_selection_failure_report;
#[cfg(feature = "test-memory")]
pub use workload::run_memory_budget;

/// One counter group. A successful read can contain zero values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading<T> {
    Available(T),
    Unavailable(Unavailable),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unavailable {
    pub operation: &'static str,
    pub hresult: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessMemory {
    pub private_commit_bytes: u64,
    pub working_set_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemCommit {
    pub used_bytes: u64,
    pub limit_bytes: u64,
}

impl SystemCommit {
    pub fn headroom_bytes(self) -> u64 {
        self.limit_bytes.saturating_sub(self.used_bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentMemory {
    pub usage_bytes: u64,
    pub budget_bytes: u64,
}

/// A best-effort sample. The groups are taken separately and may overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBudgetSample {
    pub process: Reading<ProcessMemory>,
    pub system_commit: Reading<SystemCommit>,
    pub physical_available_bytes: Reading<u64>,
    pub local: Reading<SegmentMemory>,
    pub non_local: Reading<SegmentMemory>,
}

/// Reads process and system counters plus the budgets for the device's adapter.
pub struct MemoryBudgetSampler {
    adapter: Result<IDXGIAdapter3, Unavailable>,
}

impl MemoryBudgetSampler {
    pub fn new(device: &GpuDevice) -> Self {
        Self::with_adapter(adapter3(adapter_for(device)))
    }

    fn with_adapter(adapter: Result<IDXGIAdapter3, Unavailable>) -> Self {
        Self { adapter }
    }

    pub fn sample(&self) -> MemoryBudgetSample {
        let system_commit = match commit_totals() {
            Ok((used_bytes, limit_bytes)) => Reading::Available(SystemCommit {
                used_bytes,
                limit_bytes,
            }),
            Err(error) => Reading::Unavailable(unavailable("system_commit", error)),
        };
        MemoryBudgetSample {
            process: process_memory(),
            system_commit,
            physical_available_bytes: from_option("physical_available", physical_free()),
            local: self.segment(DXGI_MEMORY_SEGMENT_GROUP_LOCAL, "query_local"),
            non_local: self.segment(DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, "query_non_local"),
        }
    }

    fn segment(
        &self,
        group: DXGI_MEMORY_SEGMENT_GROUP,
        operation: &'static str,
    ) -> Reading<SegmentMemory> {
        let adapter = match &self.adapter {
            Ok(adapter) => adapter,
            Err(cause) => return Reading::Unavailable(*cause),
        };
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: the adapter is live, node zero is used by this single-adapter device,
        // and info is a valid out slot for the entire call.
        let result = unsafe { adapter.QueryVideoMemoryInfo(0, group, &mut info) };
        segment_reading(result, info, operation)
    }
}

fn adapter3(lookup: Result<IDXGIAdapter1, GpuError>) -> Result<IDXGIAdapter3, Unavailable> {
    lookup
        .map_err(|error| Unavailable {
            operation: "adapter_by_luid",
            hresult: Some(error.hresult()),
        })
        .and_then(|adapter| {
            adapter
                .cast()
                .map_err(|error| unavailable("adapter3", error))
        })
}

fn segment_reading(
    result: windows::core::Result<()>,
    info: DXGI_QUERY_VIDEO_MEMORY_INFO,
    operation: &'static str,
) -> Reading<SegmentMemory> {
    match result {
        Ok(()) => Reading::Available(SegmentMemory {
            usage_bytes: info.CurrentUsage,
            budget_bytes: info.Budget,
        }),
        Err(error) => Reading::Unavailable(unavailable(operation, error)),
    }
}

fn process_memory() -> Reading<ProcessMemory> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let size = counters.cb;
    // SAFETY: the extended counter layout begins with PROCESS_MEMORY_COUNTERS.
    // Windows uses the supplied size to fill the extended fields in this live out slot.
    let result = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        )
    };
    match result {
        Ok(()) => Reading::Available(ProcessMemory {
            private_commit_bytes: counters.PrivateUsage as u64,
            working_set_bytes: counters.WorkingSetSize as u64,
        }),
        Err(error) => Reading::Unavailable(unavailable("process_memory", error)),
    }
}

fn unavailable(operation: &'static str, error: windows::core::Error) -> Unavailable {
    Unavailable {
        operation,
        hresult: Some(error.code().0),
    }
}

fn from_option<T>(operation: &'static str, value: Option<T>) -> Reading<T> {
    match value {
        Some(value) => Reading::Available(value),
        None => Reading::Unavailable(Unavailable {
            operation,
            hresult: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use emax_core::switches::TestAdapter;
    use windows::Win32::Foundation::{E_NOINTERFACE, LUID};

    use super::*;
    use crate::create_device;
    use crate::probe::context::adapter_by_luid;

    #[test]
    fn adapter_lookup_failure_reaches_both_segments() {
        let lookup = adapter_by_luid(u64::MAX);
        let expected = match &lookup {
            Ok(_) => panic!("u64::MAX must not resolve to an adapter"),
            Err(error) => error.hresult(),
        };
        let sample = MemoryBudgetSampler::with_adapter(adapter3(lookup)).sample();
        let cause = Unavailable {
            operation: "adapter_by_luid",
            hresult: Some(expected),
        };
        assert_eq!(sample.local, Reading::Unavailable(cause));
        assert_eq!(sample.non_local, Reading::Unavailable(cause));
        assert!(
            matches!(sample.process, Reading::Available(_)),
            "process sampling must not depend on the adapter"
        );
        assert!(
            matches!(sample.system_commit, Reading::Available(_)),
            "system sampling must not depend on the adapter"
        );
    }

    #[test]
    fn adapter3_acquisition_failure_reaches_both_segments() {
        let cause = Unavailable {
            operation: "adapter3",
            hresult: Some(E_NOINTERFACE.0),
        };
        let sample = MemoryBudgetSampler::with_adapter(Err(cause)).sample();
        assert_eq!(sample.local, Reading::Unavailable(cause));
        assert_eq!(sample.non_local, Reading::Unavailable(cause));
        assert!(
            matches!(sample.process, Reading::Available(_)),
            "process sampling must not depend on the adapter"
        );
        assert!(
            matches!(sample.system_commit, Reading::Available(_)),
            "system sampling must not depend on the adapter"
        );
    }

    #[test]
    fn healthy_warp_adapter_resolves_and_samples_windows() -> Result<(), GpuError> {
        let device = create_device(TestAdapter::Warp)?;
        let luid = device.device_luid();
        let adapter = adapter_by_luid(luid)?;
        // SAFETY: `adapter` is a live IDXGIAdapter1; GetDesc1 only writes the returned struct.
        let desc = unsafe { adapter.GetDesc1() }.map_err(GpuError::Dxgi)?;
        assert_eq!(
            desc.AdapterLuid,
            LUID {
                LowPart: luid as u32,
                HighPart: (luid >> 32) as i32,
            },
            "adapter_by_luid must resolve the adapter the device runs on"
        );

        let sample = MemoryBudgetSampler::new(&device).sample();
        assert!(
            matches!(sample.process, Reading::Available(_)),
            "process memory must be available"
        );
        assert!(
            matches!(sample.system_commit, Reading::Available(_)),
            "system commit must be available"
        );
        for (reading, operation) in [
            (sample.local, "query_local"),
            (sample.non_local, "query_non_local"),
        ] {
            if let Reading::Unavailable(cause) = reading {
                assert_eq!(
                    cause.operation, operation,
                    "a failed DXGI query must name the query, not adapter resolution"
                );
            }
        }

        let zero = segment_reading(
            Ok(()),
            DXGI_QUERY_VIDEO_MEMORY_INFO::default(),
            "query_local",
        );
        assert_eq!(
            zero,
            Reading::Available(SegmentMemory {
                usage_bytes: 0,
                budget_bytes: 0,
            }),
            "a successful zero-valued query is a reading, not a failure"
        );
        assert_ne!(
            zero,
            Reading::Unavailable(Unavailable {
                operation: "query_local",
                hresult: Some(E_NOINTERFACE.0),
            }),
            "an available zero must stay distinct from an unavailable counter"
        );
        Ok(())
    }
}
