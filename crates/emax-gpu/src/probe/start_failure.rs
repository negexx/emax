//! How a probe that could not even start (no device) is reported.

use super::outcome::{ProbeName, ProbeOutcome, ProbeStatus};
use crate::error::GpuError;

/// `DXGI_ERROR_SDK_COMPONENT_MISSING`: the debug layer or the Agility runtime a process asked
/// for is not there. An exe that exports `D3D12SDKVersion` gets this, and no fallback to the OS
/// runtime, when `D3D12\` next to it is missing or empty.
const SDK_COMPONENT_MISSING: i32 = 0x887E_0003_u32 as i32;

const NOT_STAGED: &str = "Agility runtime not staged: run cargo xtask fetch-sdks and stage D3D12\\";

const NO_GRAPHICS_TOOLS: &str =
    "D3D12 debug layer unavailable (0x887E0003): install the Graphics Tools optional feature";

/// Which D3D12 runtime the probe binary asked for, as opposed to which one loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeKind {
    /// The inbox runtime (`probe`).
    Os,
    /// The staged Agility runtime (`probe_agility`).
    Agility,
}

fn error_stage(error: &GpuError) -> &'static str {
    match error {
        GpuError::DebugLayerUnavailable(_) => "debug_layer",
        GpuError::NoHardwareAdapter => "adapter",
        GpuError::Dxgi(_) => "dxgi",
        GpuError::CreateDevice(_) => "create_device",
        GpuError::Fence(_) => "fence",
        GpuError::Memory(_) => "memory",
        GpuError::Library(..) => "library",
        GpuError::ShaderCompile(_) => "shader_compile",
        GpuError::Unsupported(_) | GpuError::WindowKindGated(_) => "unsupported",
        GpuError::BadRange { .. } | GpuError::WindowOverlap { .. } => "bad_range",
        GpuError::UnknownWindow { .. } | GpuError::WindowRecordingMismatch => "window",
        GpuError::TooManyWindows | GpuError::CommitHeadroom { .. } => "limits",
        GpuError::OpenHeap(_) => "open_heap",
        GpuError::DeviceRemoved(_) => "device_removed",
        GpuError::SpineThread(_)
        | GpuError::Record(_)
        | GpuError::QueueMismatch { .. }
        | GpuError::RecordingDeviceMismatch
        | GpuError::SubmissionTimedOut { .. }
        | GpuError::SubmissionAbandoned { .. } => "submission",
        GpuError::Busy => "busy",
        GpuError::TimerSetup { .. } => "timers",
    }
}

/// The outcome for a probe whose `run` returned `Err`.
///
/// `DXGI_ERROR_SDK_COMPONENT_MISSING` means different things per runtime, so it is `Unsupported`
/// only where the cause is known: an Agility exe whose `D3D12\` is not staged (at the debug-layer
/// or device-creation stage), or an OS-runtime exe at the debug-layer stage, where it means the
/// Graphics Tools feature is missing. Everything else is `Failed`.
pub fn failed_outcome(name: ProbeName, runtime: RuntimeKind, error: &GpuError) -> ProbeOutcome {
    let stage = error_stage(error);
    let missing = error.hresult() == SDK_COMPONENT_MISSING;
    let status = match (runtime, stage, missing) {
        (RuntimeKind::Agility, "debug_layer" | "create_device", true) => ProbeStatus::Unsupported {
            reason: NOT_STAGED.to_owned(),
        },
        (RuntimeKind::Os, "debug_layer", true) => ProbeStatus::Unsupported {
            reason: NO_GRAPHICS_TOOLS.to_owned(),
        },
        _ => ProbeStatus::Failed {
            stage: stage.to_owned(),
            hresult: error.hresult(),
        },
    };
    ProbeOutcome {
        name,
        status,
        debug_layer: false,
        measurements: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::WindowId;
    use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
    use windows::core::HRESULT;

    fn error_with(code: i32) -> windows::core::Error {
        windows::core::Error::from_hresult(HRESULT(code))
    }

    fn status(runtime: RuntimeKind, error: &GpuError) -> ProbeStatus {
        failed_outcome(ProbeName::GpuUploadHeap, runtime, error).status
    }

    fn unsupported(reason: &str) -> ProbeStatus {
        ProbeStatus::Unsupported {
            reason: reason.to_owned(),
        }
    }

    #[test]
    fn agility_with_a_missing_sdk_component_at_the_debug_layer_is_not_staged() {
        assert_eq!(
            status(
                RuntimeKind::Agility,
                &GpuError::DebugLayerUnavailable(error_with(SDK_COMPONENT_MISSING))
            ),
            unsupported("Agility runtime not staged: run cargo xtask fetch-sdks and stage D3D12\\")
        );
    }

    #[test]
    fn agility_with_a_missing_sdk_component_at_device_creation_is_not_staged() {
        assert_eq!(
            status(
                RuntimeKind::Agility,
                &GpuError::CreateDevice(error_with(SDK_COMPONENT_MISSING))
            ),
            unsupported("Agility runtime not staged: run cargo xtask fetch-sdks and stage D3D12\\")
        );
    }

    #[test]
    fn the_os_runtime_with_a_missing_debug_layer_asks_for_graphics_tools() {
        assert_eq!(
            status(
                RuntimeKind::Os,
                &GpuError::DebugLayerUnavailable(error_with(SDK_COMPONENT_MISSING))
            ),
            unsupported(
                "D3D12 debug layer unavailable (0x887E0003): install the Graphics Tools optional feature"
            )
        );
    }

    #[test]
    fn the_os_runtime_never_reports_an_agility_runtime_as_unstaged() {
        let status = status(
            RuntimeKind::Os,
            &GpuError::CreateDevice(error_with(SDK_COMPONENT_MISSING)),
        );
        assert_eq!(
            status,
            ProbeStatus::Failed {
                stage: "create_device".to_owned(),
                hresult: SDK_COMPONENT_MISSING
            }
        );
    }

    #[test]
    fn other_errors_stay_failed_with_their_stage_on_both_runtimes() {
        for runtime in [RuntimeKind::Os, RuntimeKind::Agility] {
            assert_eq!(
                status(
                    runtime,
                    &GpuError::DebugLayerUnavailable(error_with(E_FAIL.0))
                ),
                ProbeStatus::Failed {
                    stage: "debug_layer".to_owned(),
                    hresult: E_FAIL.0
                }
            );
        }
    }

    #[test]
    fn window_recording_errors_report_a_window_stage() {
        for runtime in [RuntimeKind::Os, RuntimeKind::Agility] {
            assert_eq!(
                status(runtime, &GpuError::UnknownWindow { id: WindowId(3) }),
                ProbeStatus::Failed {
                    stage: "window".to_owned(),
                    hresult: E_INVALIDARG.0,
                }
            );
            assert_eq!(
                status(runtime, &GpuError::WindowRecordingMismatch),
                ProbeStatus::Failed {
                    stage: "window".to_owned(),
                    hresult: E_INVALIDARG.0,
                }
            );
        }
    }

    #[test]
    fn a_cross_device_recording_error_reports_a_submission_stage() {
        for runtime in [RuntimeKind::Os, RuntimeKind::Agility] {
            assert_eq!(
                status(runtime, &GpuError::RecordingDeviceMismatch),
                ProbeStatus::Failed {
                    stage: "submission".to_owned(),
                    hresult: E_INVALIDARG.0,
                }
            );
        }
    }

    #[test]
    fn a_missing_sdk_component_at_another_stage_stays_failed() {
        for runtime in [RuntimeKind::Os, RuntimeKind::Agility] {
            assert_eq!(
                status(runtime, &GpuError::Dxgi(error_with(SDK_COMPONENT_MISSING))),
                ProbeStatus::Failed {
                    stage: "dxgi".to_owned(),
                    hresult: SDK_COMPONENT_MISSING
                }
            );
        }
    }
}
