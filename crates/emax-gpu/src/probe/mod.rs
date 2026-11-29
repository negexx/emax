//! Hardware probes: each measures one driver fact and returns a typed [`ProbeOutcome`].
//!
//! Probes run one per process (see `examples/probe.rs`), so a leaked allocation, a hang or a
//! device removal in one never reaches the next.

#[cfg(feature = "probe-shaders")]
mod ags;
#[cfg(feature = "probe-shaders")]
mod ags_load_dword;
mod bisect;
#[cfg(feature = "probe-shaders")]
mod compute;
pub(crate) mod context;
#[cfg(feature = "probe-shaders")]
mod dll;
#[cfg(feature = "probe-shaders")]
mod dxc;
mod feature_matrix;
mod file_mapping_commit_leak;
mod gpu_upload_heap;
pub(crate) mod heap_common;
mod heap_from_address;
mod heap_from_file_mapping;
mod memory;
pub mod memory_budget;
mod outcome;
mod runtime;
mod start_failure;
mod stress_copy;
#[cfg(feature = "probe-shaders")]
mod wave_size_64;

use windows::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetErrorMode, THREAD_ERROR_MODE,
};

#[doc(hidden)]
pub use context::InjectedOom;
pub use context::{
    CommitStatus, ProbeContext, STAGED_DLLS_DIR, ToolDirs, commit_status, machine_info,
    machine_info_for,
};
pub use outcome::{
    MachineInfo, MeasuredValue, ParseProbeNameError, ProbeName, ProbeOutcome, ProbeStatus,
    hresult_hex,
};
pub use runtime::{AGILITY_PACKAGE_VERSION, AGILITY_SDK_VERSION, AGILITY_SUBDIR, loaded_runtime};
pub use start_failure::{RuntimeKind, failed_outcome};

use crate::error::GpuError;
#[cfg(not(feature = "probe-shaders"))]
use outcome::Record;

/// Largest GPU copy a probe makes unless the context asks for stress.
pub const MAX_SAFE_COPY_BYTES: u64 = 64 << 20;

/// Stops Windows from showing a dialog box when a DLL is missing or a file can't be opened.
pub fn suppress_error_dialogs() {
    // SAFETY: SetErrorMode takes a plain flags value and only changes this process's error
    // mode; the previous mode it returns is not needed.
    let _ = unsafe {
        SetErrorMode(THREAD_ERROR_MODE(
            SEM_FAILCRITICALERRORS.0 | SEM_NOOPENFILEERRORBOX.0,
        ))
    };
}

/// Runs one probe. Device removal and failed steps are recorded in the outcome; `Err` is only
/// for problems before any probing could start, such as device creation.
pub fn run(name: ProbeName, ctx: &ProbeContext) -> Result<ProbeOutcome, GpuError> {
    match name {
        ProbeName::HeapFromAddress => heap_from_address::run(ctx),
        ProbeName::HeapFromFileMapping => heap_from_file_mapping::run(ctx),
        ProbeName::FeatureMatrix => feature_matrix::run(ctx),
        ProbeName::FileMappingCommitLeak => file_mapping_commit_leak::run(ctx),
        ProbeName::GpuUploadHeap => gpu_upload_heap::run(ctx),
        #[cfg(feature = "probe-shaders")]
        ProbeName::AgsLoadDwordAtAddr => ags_load_dword::run(ctx),
        #[cfg(feature = "probe-shaders")]
        ProbeName::WaveSize64 => wave_size_64::run(ctx),
        #[cfg(not(feature = "probe-shaders"))]
        ProbeName::AgsLoadDwordAtAddr | ProbeName::WaveSize64 => Ok(not_built(name)),
    }
}

#[cfg(not(feature = "probe-shaders"))]
fn not_built(name: ProbeName) -> ProbeOutcome {
    let mut measurements = Vec::new();
    measurements.record("built", MeasuredValue::Bool(false));
    ProbeOutcome {
        name,
        status: ProbeStatus::Unsupported {
            reason: "built without probe-shaders".to_owned(),
        },
        debug_layer: true,
        measurements,
    }
}
