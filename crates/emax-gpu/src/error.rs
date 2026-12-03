use std::error::Error;
use std::fmt;

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_NOT_FOUND;

use crate::memory::{WindowId, WindowKind};
use crate::ownership::QueueKind;
use crate::submit::SubmissionId;

#[derive(Debug, Clone)]
pub enum GpuError {
    DebugLayerUnavailable(windows::core::Error),
    NoHardwareAdapter,
    Dxgi(windows::core::Error),
    CreateDevice(windows::core::Error),
    Fence(windows::core::Error),
    Memory(windows::core::Error),
    /// A probe tool DLL could not be loaded from the exe directory, or an export was missing
    /// from it. Only the `probe-shaders` feature produces it.
    Library(&'static str, windows::core::Error),
    /// A shader failed to compile; carries the compiler's own log.
    ShaderCompile(String),
    /// The device or runtime lacks something the requested operation needs, named by the
    /// payload (for example `ID3D12Device13`).
    Unsupported(&'static str),
    /// The window kind is measured but not yet enabled; its probe has not cleared it.
    WindowKindGated(WindowKind),
    /// A title range is not usable as a window: zero length, overflow, misaligned, too large,
    /// or not one committed range.
    BadRange {
        va: u64,
        len: u64,
        reason: &'static str,
    },
    /// Another open window overlaps this range.
    WindowOverlap {
        va: u64,
    },
    /// No window slot is free.
    TooManyWindows,
    /// The window id is not open in this table: it was never opened, or it has been closed.
    UnknownWindow {
        id: WindowId,
    },
    /// Committing `need` bytes would leave less than the commit margin free.
    CommitHeadroom {
        need: u64,
        available: u64,
    },
    OpenHeap(windows::core::Error),
    /// The GPU device was removed; carries `GetDeviceRemovedReason`.
    DeviceRemoved(i32),
    /// A submission thread panicked or exited with an error, named by the payload.
    SpineThread(&'static str),
    /// A recording job failed; carries the job's own message.
    Record(String),
    /// A command list recorded for one queue was submitted to another.
    QueueMismatch {
        recorded: QueueKind,
        requested: QueueKind,
    },
    /// A managed window recording was made on another device, or submitted through a spine other
    /// than the one whose recorder admitted it.
    WindowRecordingMismatch,
    /// An ordinary recording was made by a recorder created on a different device than the
    /// spine's.
    RecordingDeviceMismatch,
    /// The caller's wait for this submission expired; its accepted work may still be running.
    SubmissionTimedOut {
        id: SubmissionId,
    },
    /// The submission's producer or spine shut down before its outcome was known, without a
    /// recorded fatal cause.
    SubmissionAbandoned {
        id: SubmissionId,
    },
    /// The resource still has work in flight, so it may not move or be released.
    Busy,
    /// A queue's frame-log timestamp timers could not be created at spine start.
    TimerSetup {
        queue: QueueKind,
        reason: String,
    },
}

impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GpuError::DebugLayerUnavailable(_) => f.write_str(
                "D3D12 debug layer or GPU-based validation unavailable (install the Graphics Tools optional feature)",
            ),
            GpuError::NoHardwareAdapter => f.write_str("no hardware DXGI adapter found"),
            GpuError::Dxgi(_) => f.write_str("DXGI call failed"),
            GpuError::CreateDevice(_) => f.write_str("D3D12CreateDevice failed"),
            GpuError::Fence(_) => f.write_str("fence round trip failed"),
            GpuError::Memory(_) => f.write_str("virtual memory or file mapping call failed"),
            GpuError::Library(name, _) => write!(f, "{name} is not usable"),
            GpuError::ShaderCompile(log) => write!(f, "shader compilation failed: {log}"),
            GpuError::Unsupported(what) => write!(f, "not supported on this device: {what}"),
            GpuError::WindowKindGated(kind) => {
                write!(f, "window kind {kind:?} is gated until its probe clears")
            }
            GpuError::BadRange { va, len, reason } => {
                write!(f, "bad title range at {va:#x} (length {len:#x}): {reason}")
            }
            GpuError::WindowOverlap { va } => {
                write!(f, "a window overlaps the one at {va:#x}")
            }
            GpuError::TooManyWindows => f.write_str("too many windows open"),
            GpuError::UnknownWindow { id } => write!(f, "window {} is not open", id.0),
            GpuError::CommitHeadroom { need, available } => write!(
                f,
                "not enough commit headroom: need {need} bytes, {available} available"
            ),
            GpuError::OpenHeap(_) => f.write_str("opening a heap from an address failed"),
            GpuError::DeviceRemoved(hr) => write!(f, "the device was removed ({hr:#010x})"),
            GpuError::SpineThread(what) => write!(f, "a submission thread failed: {what}"),
            GpuError::Record(message) => write!(f, "recording failed: {message}"),
            GpuError::QueueMismatch {
                recorded,
                requested,
            } => write!(
                f,
                "a command list recorded for the {recorded:?} queue cannot run on the \
                 {requested:?} queue"
            ),
            GpuError::WindowRecordingMismatch => f.write_str(
                "a managed window recording must be used with its originating device and spine",
            ),
            GpuError::RecordingDeviceMismatch => {
                f.write_str("an ordinary recording was made on a different device")
            }
            GpuError::SubmissionTimedOut { id } => {
                write!(
                    f,
                    "the {:?} submission at value {} timed out",
                    id.queue, id.value
                )
            }
            GpuError::SubmissionAbandoned { id } => {
                write!(
                    f,
                    "the {:?} submission at value {} was abandoned",
                    id.queue, id.value
                )
            }
            GpuError::Busy => f.write_str("the resource is still in use"),
            GpuError::TimerSetup { queue, reason } => write!(
                f,
                "the {queue:?} queue's timestamp timers could not be set up: {reason}"
            ),
        }
    }
}

impl GpuError {
    /// The HRESULT of the underlying Windows error, `DXGI_ERROR_NOT_FOUND` when no adapter
    /// was eligible, and the device-removed reason when the device was lost.
    pub fn hresult(&self) -> i32 {
        match self {
            GpuError::DebugLayerUnavailable(e)
            | GpuError::Dxgi(e)
            | GpuError::CreateDevice(e)
            | GpuError::Fence(e)
            | GpuError::Memory(e)
            | GpuError::Library(_, e)
            | GpuError::OpenHeap(e) => e.code().0,
            GpuError::NoHardwareAdapter => DXGI_ERROR_NOT_FOUND.0,
            GpuError::DeviceRemoved(hr) => *hr,
            GpuError::Unsupported(_) | GpuError::WindowKindGated(_) => E_NOTIMPL.0,
            GpuError::BadRange { .. }
            | GpuError::WindowOverlap { .. }
            | GpuError::UnknownWindow { .. }
            | GpuError::QueueMismatch { .. }
            | GpuError::WindowRecordingMismatch
            | GpuError::RecordingDeviceMismatch => E_INVALIDARG.0,
            GpuError::CommitHeadroom { .. } => E_OUTOFMEMORY.0,
            GpuError::ShaderCompile(_)
            | GpuError::TooManyWindows
            | GpuError::SpineThread(_)
            | GpuError::Record(_)
            | GpuError::SubmissionTimedOut { .. }
            | GpuError::SubmissionAbandoned { .. }
            | GpuError::Busy
            | GpuError::TimerSetup { .. } => E_FAIL.0,
        }
    }
}

impl Error for GpuError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            GpuError::DebugLayerUnavailable(e)
            | GpuError::Dxgi(e)
            | GpuError::CreateDevice(e)
            | GpuError::Fence(e)
            | GpuError::Memory(e)
            | GpuError::Library(_, e)
            | GpuError::OpenHeap(e) => Some(e),
            GpuError::NoHardwareAdapter
            | GpuError::ShaderCompile(_)
            | GpuError::Unsupported(_)
            | GpuError::WindowKindGated(_)
            | GpuError::BadRange { .. }
            | GpuError::WindowOverlap { .. }
            | GpuError::TooManyWindows
            | GpuError::UnknownWindow { .. }
            | GpuError::CommitHeadroom { .. }
            | GpuError::DeviceRemoved(_)
            | GpuError::SpineThread(_)
            | GpuError::Record(_)
            | GpuError::QueueMismatch { .. }
            | GpuError::WindowRecordingMismatch
            | GpuError::RecordingDeviceMismatch
            | GpuError::SubmissionTimedOut { .. }
            | GpuError::SubmissionAbandoned { .. }
            | GpuError::Busy
            | GpuError::TimerSetup { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED;

    fn inner() -> windows::core::Error {
        windows::core::Error::from_hresult(E_FAIL)
    }

    #[test]
    fn only_variants_without_an_inner_error_have_no_source() {
        let id = SubmissionId {
            queue: QueueKind::Compute,
            value: 7,
        };
        for err in [
            GpuError::NoHardwareAdapter,
            GpuError::ShaderCompile("log".to_owned()),
            GpuError::Unsupported("ID3D12Device13"),
            GpuError::WindowKindGated(WindowKind::Part),
            GpuError::BadRange {
                va: 0x1000,
                len: 4096,
                reason: "unaligned",
            },
            GpuError::WindowOverlap { va: 0x1000 },
            GpuError::TooManyWindows,
            GpuError::UnknownWindow { id: WindowId(3) },
            GpuError::CommitHeadroom {
                need: 3 << 30,
                available: 1 << 30,
            },
            GpuError::DeviceRemoved(0),
            GpuError::SpineThread("emax-gpu-submit"),
            GpuError::Record("the job failed".to_owned()),
            GpuError::QueueMismatch {
                recorded: QueueKind::Compute,
                requested: QueueKind::Direct,
            },
            GpuError::WindowRecordingMismatch,
            GpuError::RecordingDeviceMismatch,
            GpuError::SubmissionTimedOut { id },
            GpuError::SubmissionAbandoned { id },
            GpuError::Busy,
            GpuError::TimerSetup {
                queue: QueueKind::Direct,
                reason: "creating the query heap failed".to_owned(),
            },
        ] {
            assert!(err.source().is_none(), "{err:?} must not expose a source");
        }
        for err in [
            GpuError::DebugLayerUnavailable(inner()),
            GpuError::Dxgi(inner()),
            GpuError::CreateDevice(inner()),
            GpuError::Fence(inner()),
            GpuError::Memory(inner()),
            GpuError::Library("tool.dll", inner()),
            GpuError::OpenHeap(inner()),
        ] {
            assert!(err.source().is_some(), "{err:?} must expose its source");
        }
    }

    #[test]
    fn display_does_not_repeat_the_source() {
        let source = inner().to_string();
        for err in [
            GpuError::DebugLayerUnavailable(inner()),
            GpuError::Dxgi(inner()),
            GpuError::CreateDevice(inner()),
            GpuError::Fence(inner()),
            GpuError::Memory(inner()),
            GpuError::Library("tool.dll", inner()),
            GpuError::OpenHeap(inner()),
        ] {
            assert!(
                !err.to_string().contains(&source),
                "{err:?} repeats its source"
            );
        }
    }

    #[test]
    fn debug_layer_error_keeps_graphics_tools_hint() {
        assert!(
            GpuError::DebugLayerUnavailable(inner())
                .to_string()
                .contains("Graphics Tools")
        );
    }

    #[test]
    fn new_variants_display_what_failed() {
        assert!(
            GpuError::Unsupported("ID3D12Device13")
                .to_string()
                .contains("ID3D12Device13")
        );
        assert!(
            GpuError::WindowKindGated(WindowKind::SectionView)
                .to_string()
                .contains("SectionView")
        );
        assert!(
            GpuError::BadRange {
                va: 0x1000,
                len: 8,
                reason: "unaligned",
            }
            .to_string()
            .contains("unaligned")
        );
        assert!(
            GpuError::WindowOverlap { va: 0x1000 }
                .to_string()
                .contains("0x1000")
        );
        assert!(
            GpuError::CommitHeadroom {
                need: 3 << 30,
                available: 1 << 30,
            }
            .to_string()
            .contains("3221225472")
        );
        assert!(
            GpuError::DeviceRemoved(DXGI_ERROR_DEVICE_REMOVED.0)
                .to_string()
                .contains("887a0005")
        );
        assert!(
            GpuError::SpineThread("emax-gpu-submit")
                .to_string()
                .contains("emax-gpu-submit")
        );
        assert!(
            GpuError::Record("the job failed".to_owned())
                .to_string()
                .contains("the job failed")
        );
        let mismatch = GpuError::QueueMismatch {
            recorded: QueueKind::Compute,
            requested: QueueKind::Direct,
        }
        .to_string();
        assert!(mismatch.contains("Compute"), "{mismatch}");
        assert!(mismatch.contains("Direct"), "{mismatch}");
        let id = SubmissionId {
            queue: QueueKind::Compute,
            value: 7,
        };
        let timeout = GpuError::SubmissionTimedOut { id }.to_string();
        assert!(timeout.contains("Compute"), "{timeout}");
        assert!(timeout.contains('7'), "{timeout}");
        let abandoned = GpuError::SubmissionAbandoned { id }.to_string();
        assert!(abandoned.contains("Compute"), "{abandoned}");
        assert!(abandoned.contains('7'), "{abandoned}");
        let unknown = GpuError::UnknownWindow { id: WindowId(3) }.to_string();
        assert!(unknown.contains('3'), "{unknown}");
        assert!(!GpuError::TooManyWindows.to_string().is_empty());
        assert!(!GpuError::WindowRecordingMismatch.to_string().is_empty());
        assert!(
            GpuError::RecordingDeviceMismatch
                .to_string()
                .contains("different device")
        );
        assert!(!GpuError::Busy.to_string().is_empty());
        let timer = GpuError::TimerSetup {
            queue: QueueKind::Compute,
            reason: "creating the readback buffer failed".to_owned(),
        }
        .to_string();
        assert!(timer.contains("Compute"), "{timer}");
        assert!(
            timer.contains("creating the readback buffer failed"),
            "{timer}"
        );
    }

    #[test]
    fn hresult_reports_the_wrapped_error_code() {
        assert_eq!(GpuError::Memory(inner()).hresult(), E_FAIL.0);
        assert_eq!(GpuError::Library("tool.dll", inner()).hresult(), E_FAIL.0);
        assert_eq!(GpuError::ShaderCompile(String::new()).hresult(), E_FAIL.0);
        assert_eq!(
            GpuError::NoHardwareAdapter.hresult(),
            DXGI_ERROR_NOT_FOUND.0
        );
        assert_eq!(GpuError::OpenHeap(inner()).hresult(), E_FAIL.0);
        assert_eq!(
            GpuError::DeviceRemoved(DXGI_ERROR_DEVICE_REMOVED.0).hresult(),
            DXGI_ERROR_DEVICE_REMOVED.0
        );
        assert_eq!(
            GpuError::BadRange {
                va: 0,
                len: 1,
                reason: "x",
            }
            .hresult(),
            E_INVALIDARG.0
        );
        assert_eq!(GpuError::WindowOverlap { va: 0 }.hresult(), E_INVALIDARG.0);
        assert_eq!(
            GpuError::UnknownWindow { id: WindowId(1) }.hresult(),
            E_INVALIDARG.0
        );
        assert_eq!(
            GpuError::QueueMismatch {
                recorded: QueueKind::Copy,
                requested: QueueKind::Direct,
            }
            .hresult(),
            E_INVALIDARG.0
        );
        assert_eq!(GpuError::WindowRecordingMismatch.hresult(), E_INVALIDARG.0);
        assert_eq!(GpuError::RecordingDeviceMismatch.hresult(), E_INVALIDARG.0);
        assert_eq!(
            GpuError::CommitHeadroom {
                need: 1,
                available: 0,
            }
            .hresult(),
            E_OUTOFMEMORY.0
        );
        assert_eq!(
            GpuError::Unsupported("ID3D12Device13").hresult(),
            E_NOTIMPL.0
        );
        assert_eq!(
            GpuError::WindowKindGated(WindowKind::Whole).hresult(),
            E_NOTIMPL.0
        );
        for err in [
            GpuError::TooManyWindows,
            GpuError::SpineThread("emax-gpu-submit"),
            GpuError::Record(String::new()),
            GpuError::SubmissionTimedOut {
                id: SubmissionId {
                    queue: QueueKind::Direct,
                    value: 1,
                },
            },
            GpuError::SubmissionAbandoned {
                id: SubmissionId {
                    queue: QueueKind::Copy,
                    value: 2,
                },
            },
            GpuError::Busy,
            GpuError::TimerSetup {
                queue: QueueKind::Direct,
                reason: "reading the timestamp frequency failed".to_owned(),
            },
        ] {
            assert_eq!(err.hresult(), E_FAIL.0, "{err:?}");
        }
    }
}
