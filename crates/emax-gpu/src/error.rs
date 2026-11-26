use std::error::Error;
use std::fmt;

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_NOT_FOUND;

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
        }
    }
}

impl GpuError {
    /// The HRESULT of the underlying Windows error, or `DXGI_ERROR_NOT_FOUND` when no adapter
    /// was eligible.
    pub fn hresult(&self) -> i32 {
        match self {
            GpuError::DebugLayerUnavailable(e)
            | GpuError::Dxgi(e)
            | GpuError::CreateDevice(e)
            | GpuError::Fence(e)
            | GpuError::Memory(e)
            | GpuError::Library(_, e) => e.code().0,
            GpuError::NoHardwareAdapter => DXGI_ERROR_NOT_FOUND.0,
            GpuError::ShaderCompile(_) => E_FAIL.0,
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
            | GpuError::Library(_, e) => Some(e),
            GpuError::NoHardwareAdapter | GpuError::ShaderCompile(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inner() -> windows::core::Error {
        windows::core::Error::from_hresult(E_FAIL)
    }

    #[test]
    fn only_variants_without_an_inner_error_have_no_source() {
        assert!(GpuError::NoHardwareAdapter.source().is_none());
        assert!(GpuError::ShaderCompile("log".to_owned()).source().is_none());
        for err in [
            GpuError::DebugLayerUnavailable(inner()),
            GpuError::Dxgi(inner()),
            GpuError::CreateDevice(inner()),
            GpuError::Fence(inner()),
            GpuError::Memory(inner()),
            GpuError::Library("tool.dll", inner()),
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
    fn hresult_reports_the_wrapped_error_code() {
        assert_eq!(GpuError::Memory(inner()).hresult(), E_FAIL.0);
        assert_eq!(GpuError::Library("tool.dll", inner()).hresult(), E_FAIL.0);
        assert_eq!(GpuError::ShaderCompile(String::new()).hresult(), E_FAIL.0);
        assert_eq!(
            GpuError::NoHardwareAdapter.hresult(),
            DXGI_ERROR_NOT_FOUND.0
        );
    }
}
