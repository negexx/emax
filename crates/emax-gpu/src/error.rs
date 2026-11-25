use std::error::Error;
use std::fmt;

#[derive(Debug, Clone)]
pub enum GpuError {
    DebugLayerUnavailable(windows::core::Error),
    NoHardwareAdapter,
    Dxgi(windows::core::Error),
    CreateDevice(windows::core::Error),
    Fence(windows::core::Error),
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
        }
    }
}

impl Error for GpuError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            GpuError::DebugLayerUnavailable(e)
            | GpuError::Dxgi(e)
            | GpuError::CreateDevice(e)
            | GpuError::Fence(e) => Some(e),
            GpuError::NoHardwareAdapter => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::E_FAIL;

    fn inner() -> windows::core::Error {
        windows::core::Error::from_hresult(E_FAIL)
    }

    #[test]
    fn only_no_hardware_adapter_has_no_source() {
        assert!(GpuError::NoHardwareAdapter.source().is_none());
        for err in [
            GpuError::DebugLayerUnavailable(inner()),
            GpuError::Dxgi(inner()),
            GpuError::CreateDevice(inner()),
            GpuError::Fence(inner()),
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
}
