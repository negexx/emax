use std::path::PathBuf;

use emax_core::switches::TestAdapter;
use windows::Win32::Foundation::{LUID, S_OK};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIDevice, IDXGIFactory4,
};
use windows::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::core::{Interface, PCWSTR, w};

use super::outcome::{MachineInfo, MeasuredValue, Measurements, Record, hresult_hex};
use crate::device::{GpuDevice, create_device_with_debug};
use crate::error::GpuError;

/// Name of the directory under the SDKs root that `cargo xtask probe --stage-tests` copies the
/// shader tool DLLs into. xtask keeps its own copy of this name in step (a test there reads this
/// file).
pub const STAGED_DLLS_DIR: &str = "probe-dlls";

/// Where the shader probes find their tools. Both are absolute directories passed in by whoever
/// knows them; nothing is searched for. `None` keeps the default: DLLs next to the running exe
/// and the HLSL include directory by a bounded walk up from it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolDirs {
    /// Directory holding `dxil.dll`, `dxcompiler.dll` and `amd_ags_x64.dll`.
    pub dlls: Option<PathBuf>,
    /// The fetched-SDKs root (`target/sdks`) that holds `ags-<version>/hlsl`.
    pub sdks: Option<PathBuf>,
}

impl ToolDirs {
    /// `sdks` as the SDKs root, with the DLLs in its [`STAGED_DLLS_DIR`] subdirectory.
    pub fn under_sdks(sdks: PathBuf) -> Self {
        Self {
            dlls: Some(sdks.join(STAGED_DLLS_DIR)),
            sdks: Some(sdks),
        }
    }
}

/// The tool directories unit and integration tests use: `target/sdks` of this workspace, from a
/// compile-time path, so it does not depend on where cargo puts the test exe.
#[cfg(all(test, feature = "probe-shaders"))]
pub(crate) fn test_tool_dirs() -> ToolDirs {
    ToolDirs::under_sdks(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/sdks"))
}

/// What a probe needs to run. `stress` unlocks full-size GPU copies; only the example sets it,
/// and only after xtask has checked the user's confirmation flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeContext {
    pub adapter: TestAdapter,
    pub stress: bool,
    /// Ceiling on the heap sizes the heap probes may try. Tests set it so the suite never does
    /// a full-size search; the example sets `None`.
    pub max_search_bytes: Option<u64>,
    /// Debug layer on, as the GPU rules require. Only the commit-leak probe's control runs turn
    /// it off, and its outcome then records `debug_layer: false`.
    pub debug_layer: bool,
    /// Whether the commit-leak probe maps a CPU view of its file mapping. Off is a control run
    /// that opens the heap from the section handle alone and skips the copy.
    pub map_view: bool,
    /// Test hook: makes the heap probes' copy check fail with E_OUTOFMEMORY, as a memory-starved
    /// machine does. Always `Never` outside tests.
    #[doc(hidden)]
    pub injected_oom: InjectedOom,
    /// Where the shader probes look for their DLLs and HLSL includes.
    pub tool_dirs: ToolDirs,
}

/// When [`ProbeContext::injected_oom`] makes a copy check run out of memory.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectedOom {
    Never,
    /// Only when the copy is attempted against a heap bigger than the copy itself.
    WhenLargerThanCopy,
    Always,
}

impl ProbeContext {
    /// Safe defaults: no stress, no search ceiling, debug layer on, CPU view mapped, tools found
    /// from the exe.
    pub fn new(adapter: TestAdapter) -> Self {
        Self {
            adapter,
            stress: false,
            max_search_bytes: None,
            debug_layer: true,
            map_view: true,
            injected_oom: InjectedOom::Never,
            tool_dirs: ToolDirs::default(),
        }
    }

    pub fn device(&self) -> Result<GpuDevice, GpuError> {
        create_device_with_debug(self.adapter, self.debug_layer)
    }
}

/// Why a probe stopped before finishing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Halt {
    Failed { stage: &'static str, hresult: i32 },
    Removed(i32),
}

/// `GetDeviceRemovedReason` check, run after every probe step.
pub(crate) fn alive(dev: &GpuDevice) -> Result<(), Halt> {
    let reason = dev.removed_reason();
    if reason == S_OK {
        Ok(())
    } else {
        Err(Halt::Removed(reason.0))
    }
}

/// Converts one D3D/Win32 result into a probe step result, checking the device afterwards.
/// A failure while the device is gone is reported as removal, not as the call's own error.
pub(crate) fn step<T>(
    dev: &GpuDevice,
    stage: &'static str,
    result: windows::core::Result<T>,
) -> Result<T, Halt> {
    alive(dev)?;
    result.map_err(|e| Halt::Failed {
        stage,
        hresult: e.code().0,
    })
}

pub(crate) fn halt_from_gpu_error(stage: &'static str, error: &GpuError) -> Halt {
    Halt::Failed {
        stage,
        hresult: error.hresult(),
    }
}

/// System-wide commit figures, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitStatus {
    /// Commit still available (`ullAvailPageFile`), what a large `VirtualAlloc` or
    /// `SEC_COMMIT` section draws on.
    pub free_bytes: u64,
    /// Commit charge in use (`CommitTotal` from `GetPerformanceInfo`).
    pub total_bytes: u64,
    /// The commit limit (`CommitLimit` from `GetPerformanceInfo`).
    pub limit_bytes: u64,
}

/// Reads the system commit figures; `None` if either query fails.
pub fn commit_status() -> Option<CommitStatus> {
    let (total_bytes, limit_bytes) = commit_totals().ok()?;
    Some(CommitStatus {
        free_bytes: commit_headroom()?,
        total_bytes,
        limit_bytes,
    })
}

/// System commit charge and limit from one performance snapshot, independent
/// of the process's available commit.
pub(super) fn commit_totals() -> windows::core::Result<(u64, u64)> {
    let mut info = PERFORMANCE_INFORMATION {
        cb: size_of::<PERFORMANCE_INFORMATION>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a valid out slot and `cb` is its size, as the call requires.
    unsafe { GetPerformanceInfo(&mut info, info.cb) }?;
    let page = info.PageSize as u64;
    Ok((
        info.CommitTotal as u64 * page,
        info.CommitLimit as u64 * page,
    ))
}

/// Records the system commit figures under `commit_free_<label>`, `commit_total_<label>` and
/// `commit_limit_<label>`; nothing is recorded if the query fails.
pub(crate) fn record_commit_snapshot(m: &mut Measurements, label: &str) {
    if let Some(status) = commit_status() {
        m.record(
            &format!("commit_free_{label}"),
            MeasuredValue::Bytes(status.free_bytes),
        );
        m.record(
            &format!("commit_total_{label}"),
            MeasuredValue::Bytes(status.total_bytes),
        );
        m.record(
            &format!("commit_limit_{label}"),
            MeasuredValue::Bytes(status.limit_bytes),
        );
    }
}

fn memory_status() -> Option<MEMORYSTATUSEX> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status` is a valid out slot whose `dwLength` is set as the call requires.
    unsafe { GlobalMemoryStatusEx(&mut status) }
        .ok()
        .map(|()| status)
}

/// Bytes the system could still commit (`ullAvailPageFile`). `None` if the query fails.
pub(crate) fn commit_headroom() -> Option<u64> {
    memory_status().map(|status| status.ullAvailPageFile)
}

/// Bytes of physical memory not in use (`ullAvailPhys`). An opened heap pins its pages in
/// physical memory, which commit headroom does not show. `None` if the query fails.
pub(crate) fn physical_free() -> Option<u64> {
    memory_status().map(|status| status.ullAvailPhys)
}

fn luid_from_u64(luid: u64) -> LUID {
    LUID {
        LowPart: luid as u32,
        HighPart: (luid >> 32) as i32,
    }
}

pub(super) fn adapter_by_luid(luid: u64) -> Result<IDXGIAdapter1, GpuError> {
    // SAFETY: plain factory creation with an empty flags value; no pointers are passed.
    let factory: IDXGIFactory4 =
        unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }.map_err(GpuError::Dxgi)?;
    // SAFETY: `factory` is live and the LUID is a plain value.
    unsafe { factory.EnumAdapterByLuid::<IDXGIAdapter1>(luid_from_u64(luid)) }
        .map_err(GpuError::Dxgi)
}

pub(super) fn adapter_for(dev: &GpuDevice) -> Result<IDXGIAdapter1, GpuError> {
    adapter_by_luid(dev.device_luid())
}

fn format_driver_version(raw: i64) -> String {
    let v = raw as u64;
    format!(
        "{}.{}.{}.{}",
        (v >> 48) & 0xFFFF,
        (v >> 32) & 0xFFFF,
        (v >> 16) & 0xFFFF,
        v & 0xFFFF
    )
}

const NT_VERSION_KEY: PCWSTR = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");

fn registry_dword(value: PCWSTR) -> Option<u32> {
    let mut data = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: `data` and `size` are valid out slots for the whole call and `size` is the byte
    // size of `data`; the key and value names are static NUL-terminated wide strings.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            NT_VERSION_KEY,
            value,
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut data).cast()),
            Some(&mut size),
        )
    };
    status.is_ok().then_some(data)
}

fn registry_string(value: PCWSTR) -> Option<String> {
    let mut buffer = [0u16; 64];
    let mut size = size_of_val(&buffer) as u32;
    // SAFETY: `buffer` is `size` bytes of writable memory that outlives the call; the key and
    // value names are static NUL-terminated wide strings.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            NT_VERSION_KEY,
            value,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if !status.is_ok() {
        return None;
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

/// `major.minor.build.revision` from the registry, or `"unknown"`. No user or machine names.
fn os_build() -> String {
    let major = registry_dword(w!("CurrentMajorVersionNumber"));
    let minor = registry_dword(w!("CurrentMinorVersionNumber"));
    let build = registry_string(w!("CurrentBuildNumber"));
    let revision = registry_dword(w!("UBR"));
    match (major, minor, build, revision) {
        (Some(major), Some(minor), Some(build), Some(revision)) => {
            format!("{major}.{minor}.{build}.{revision}")
        }
        _ => "unknown".to_owned(),
    }
}

/// Adapter, driver, VRAM and OS facts for the adapter `dev` runs on.
pub fn machine_info_for(dev: &GpuDevice) -> Result<MachineInfo, GpuError> {
    let adapter = adapter_for(dev)?;
    // SAFETY: `adapter` is a live IDXGIAdapter1; GetDesc1 only writes the returned struct.
    let desc = unsafe { adapter.GetDesc1() }.map_err(GpuError::Dxgi)?;
    // SAFETY: `adapter` is live and the IID pointer comes from a constant that outlives the call.
    let driver_version = match unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) } {
        Ok(raw) => format_driver_version(raw),
        Err(e) => format!("unavailable (hresult {})", hresult_hex(e.code().0)),
    };
    Ok(MachineInfo {
        adapter_name: dev.adapter().name.clone(),
        vendor_id: desc.VendorId,
        device_id: desc.DeviceId,
        driver_version,
        dedicated_vram: desc.DedicatedVideoMemory as u64,
        os_build: os_build(),
        runtime: super::runtime::loaded_runtime(),
    })
}

/// Creates a device on the context's adapter and reads its machine info.
pub fn machine_info(ctx: &ProbeContext) -> Result<MachineInfo, GpuError> {
    machine_info_for(&ctx.device()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_version_splits_into_four_words() {
        let raw = (31i64 << 48) | (1i64 << 32) | (101i64 << 16) | 5555;
        assert_eq!(format_driver_version(raw), "31.1.101.5555");
    }

    #[test]
    fn luid_round_trips_through_u64() {
        let luid = luid_from_u64((0xFFFF_FFFEu64 << 32) | 7);
        assert_eq!(luid.LowPart, 7);
        assert_eq!(luid.HighPart, -2);
    }

    #[test]
    fn default_tool_dirs_name_no_directory() {
        let dirs = ToolDirs::default();
        assert_eq!(dirs.dlls, None);
        assert_eq!(dirs.sdks, None);
        assert_eq!(ProbeContext::new(TestAdapter::Warp).tool_dirs, dirs);
    }

    #[test]
    fn tool_dirs_under_an_sdks_root_stage_the_dlls_in_a_subdirectory() {
        let dirs = ToolDirs::under_sdks(PathBuf::from(r"C:\repo\target\sdks"));
        assert_eq!(dirs.sdks, Some(PathBuf::from(r"C:\repo\target\sdks")));
        assert_eq!(
            dirs.dlls,
            Some(PathBuf::from(r"C:\repo\target\sdks").join(STAGED_DLLS_DIR))
        );
        assert_eq!(STAGED_DLLS_DIR, "probe-dlls");
    }
}
