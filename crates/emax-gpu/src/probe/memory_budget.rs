//! Read-only Windows and DXGI memory counters for the process that owns the device.

use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
    DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3,
};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::Interface;

use crate::GpuDevice;

use super::context::{adapter_for, commit_totals, physical_free};

#[cfg(feature = "test-memory")]
mod workload;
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
        let adapter = adapter_for(device)
            .map_err(|error| Unavailable {
                operation: "adapter_by_luid",
                hresult: Some(error.hresult()),
            })
            .and_then(|adapter| {
                adapter
                    .cast()
                    .map_err(|error| unavailable("adapter3", error))
            });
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
        match result {
            Ok(()) => Reading::Available(SegmentMemory {
                usage_bytes: info.CurrentUsage,
                budget_bytes: info.Budget,
            }),
            Err(error) => Reading::Unavailable(unavailable(operation, error)),
        }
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
