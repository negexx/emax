//! Hand-written FFI for the few AMD GPU Services (AGS) calls the probe needs.
//!
//! Layouts are mirrored from `amd_ags.h` of AGS **6.3.1** (the version pinned in
//! `xtask/sdk-pins.txt`), x64 only; header line numbers are cited on each item. The header is
//! fetched, never committed. `agsInitialize` rejects a caller whose `AGS_CURRENT_VERSION` does
//! not match the DLL, so the version here and the pin move together.
//!
//! AGS creates the D3D12 device itself, which is how the driver enables the shader intrinsics.
//! A shader that uses them must declare the dummy UAV `u0` in register space
//! [`INTRINSICS_SPACE_ID`] and the root signature must bind a descriptor for it (header lines
//! 556-573); the UAV is never actually accessed, only used to encode the instructions.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::mem::{ManuallyDrop, align_of, offset_of, size_of};
use std::path::Path;

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::Win32::Graphics::Dxgi::IDXGIAdapter1;
use windows::core::{GUID, Interface, PCWSTR, w};

use super::dll::Library;
use crate::error::GpuError;

const AGS_DLL: &str = "amd_ags_x64.dll";

/// `AMD_AGS_VERSION_MAJOR/MINOR/PATCH` (header lines 129-131).
pub(crate) const AGS_VERSION: (u32, u32, u32) = (6, 3, 1);

/// `AGS_MAKE_VERSION(major, minor, patch)` (header line 145).
pub(crate) const fn make_version(major: u32, minor: u32, patch: u32) -> u32 {
    (major << 22) | (minor << 12) | patch
}

/// `AGS_CURRENT_VERSION` (header line 147).
const CURRENT_VERSION: u32 = make_version(AGS_VERSION.0, AGS_VERSION.1, AGS_VERSION.2);

/// `AGS_UNSPECIFIED_VERSION` (header line 146): "no version".
const UNSPECIFIED_VERSION: u32 = 0xFFFF_AD00;

/// `AGS_DX12_SHADER_INTRINSICS_SPACE_ID` (header line 552): the register space of the dummy
/// intrinsics UAV `u0`, equal to `AmdExtD3DShaderIntrinsicsSpaceId` in the HLSL include.
pub(crate) const INTRINSICS_SPACE_ID: u32 = 0x7FFF_0ADE;

/// `AGSReturnCode` (header lines 187-200).
const AGS_SUCCESS: c_int = 0;

/// The name of an `AGSReturnCode` value, for outcome reasons.
pub(crate) fn return_code_name(code: i32) -> &'static str {
    match code {
        0 => "AGS_SUCCESS",
        1 => "AGS_FAILURE",
        2 => "AGS_INVALID_ARGS",
        3 => "AGS_OUT_OF_MEMORY",
        4 => "AGS_MISSING_D3D_DLL",
        5 => "AGS_LEGACY_DRIVER",
        6 => "AGS_NO_AMD_DRIVER_INSTALLED",
        7 => "AGS_EXTENSION_NOT_SUPPORTED",
        8 => "AGS_ADL_FAILURE",
        9 => "AGS_DX_FAILURE",
        10 => "AGS_D3DDEVICE_NOT_CREATED",
        _ => "unknown AGSReturnCode",
    }
}

/// `AGSContext` is opaque (header line 204).
#[repr(C)]
struct AgsContext {
    _opaque: [u8; 0],
}

/// `AGSDeviceInfo` (header lines 286-324). Only some fields are read; the rest keep the layout
/// honest.
#[repr(C)]
#[allow(
    dead_code,
    reason = "mirrors the header layout; only some fields are read"
)]
struct DeviceInfo {
    adapter_string: *const c_char,
    asic_family: c_int,
    /// `isAPU : 1`, `isPrimaryDevice : 1`, `isExternal : 1`, `reservedPadding : 29`.
    flags: c_uint,
    vendor_id: c_int,
    device_id: c_int,
    revision_id: c_int,
    num_cus: c_int,
    num_wgps: c_int,
    num_rops: c_int,
    core_clock: c_int,
    memory_clock: c_int,
    memory_bandwidth: c_int,
    tera_flops: f32,
    local_memory_in_bytes: u64,
    shared_memory_in_bytes: u64,
    num_displays: c_int,
    displays: *mut c_void,
    eyefinity_enabled: c_int,
    eyefinity_grid_width: c_int,
    eyefinity_grid_height: c_int,
    eyefinity_resolution_x: c_int,
    eyefinity_resolution_y: c_int,
    eyefinity_bezel_compensated: c_int,
    adl_adapter_index: c_int,
    reserved: c_int,
}

/// `AGSGPUInfo` (header lines 341-348).
#[repr(C)]
struct GpuInfo {
    driver_version: *const c_char,
    radeon_software_version: *const c_char,
    num_devices: c_int,
    devices: *mut DeviceInfo,
}

/// `AGSDX12DeviceCreationParams` (header lines 508-513).
#[repr(C)]
struct Dx12DeviceCreationParams {
    adapter: *mut c_void,
    iid: GUID,
    feature_level: c_int,
}

/// `AGSDX12ExtensionParams` (header lines 516-524).
#[repr(C)]
struct Dx12ExtensionParams {
    app_name: PCWSTR,
    engine_name: PCWSTR,
    app_version: c_uint,
    engine_version: c_uint,
    uav_slot: c_uint,
}

/// `AGSDX12ReturnedParams` (header lines 545-549); `extensionsSupported` is the 32-bit
/// bitfield struct of lines 526-542.
#[repr(C)]
struct Dx12ReturnedParams {
    device: *mut c_void,
    extensions_supported: c_uint,
}

// Sizes and offsets of the x64 MSVC layout of the structs above, checked against the real
// header by compiling it with `static_assert(sizeof/offsetof)` (see the report for Task 4).
const _: () = {
    assert!(size_of::<DeviceInfo>() == 120 && align_of::<DeviceInfo>() == 8);
    assert!(offset_of!(DeviceInfo, asic_family) == 8);
    assert!(offset_of!(DeviceInfo, vendor_id) == 16);
    assert!(offset_of!(DeviceInfo, tera_flops) == 52);
    assert!(offset_of!(DeviceInfo, local_memory_in_bytes) == 56);
    assert!(offset_of!(DeviceInfo, displays) == 80);
    assert!(offset_of!(DeviceInfo, reserved) == 116);
    assert!(size_of::<GpuInfo>() == 32);
    assert!(offset_of!(GpuInfo, num_devices) == 16);
    assert!(offset_of!(GpuInfo, devices) == 24);
    assert!(size_of::<Dx12DeviceCreationParams>() == 32);
    assert!(offset_of!(Dx12DeviceCreationParams, iid) == 8);
    assert!(offset_of!(Dx12DeviceCreationParams, feature_level) == 24);
    assert!(size_of::<Dx12ExtensionParams>() == 32);
    assert!(offset_of!(Dx12ExtensionParams, uav_slot) == 24);
    assert!(size_of::<Dx12ReturnedParams>() == 16);
    assert!(offset_of!(Dx12ReturnedParams, extensions_supported) == 8);
};

type InitializeFn =
    unsafe extern "C" fn(c_int, *const c_void, *mut *mut AgsContext, *mut GpuInfo) -> c_int;
type DeInitializeFn = unsafe extern "C" fn(*mut AgsContext) -> c_int;
type CreateDeviceFn = unsafe extern "C" fn(
    *mut AgsContext,
    *const Dx12DeviceCreationParams,
    *const Dx12ExtensionParams,
    *mut Dx12ReturnedParams,
) -> c_int;
type DestroyDeviceFn = unsafe extern "C" fn(*mut AgsContext, *mut c_void, *mut c_uint) -> c_int;

/// The bits of `AGSDX12ExtensionsSupported` (header lines 526-542), lowest bit first.
const EXTENSION_NAMES: [&str; 13] = [
    "intrinsics16",
    "intrinsics17",
    "userMarkers",
    "appRegistration",
    "UAVBindSlot",
    "intrinsics19",
    "baseVertex",
    "baseInstance",
    "getWaveSize",
    "floatConversion",
    "readLaneAt",
    "rayHitToken",
    "shaderClock",
];

/// Which driver extensions AGS reported for the device it created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AgsExtensions(pub u32);

impl AgsExtensions {
    pub(crate) fn bits(self) -> u32 {
        self.0
    }

    fn bit(self, index: usize) -> bool {
        self.0 >> index & 1 == 1
    }

    pub(crate) fn intrinsics16(self) -> bool {
        self.bit(0)
    }

    /// Names of the set bits, in header order, comma-separated; `"none"` if no bit is set.
    pub(crate) fn names(self) -> String {
        let names: Vec<&str> = EXTENSION_NAMES
            .iter()
            .enumerate()
            .filter(|(index, _)| self.bit(*index))
            .map(|(_, name)| *name)
            .collect();
        if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(",")
        }
    }
}

/// One GPU as `agsInitialize` listed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgsAdapter {
    pub vendor_id: u32,
    pub device_id: u32,
    /// `AGSAsicFamily` (header lines 267-282).
    pub asic_family: &'static str,
}

/// `AGSAsicFamily` (header lines 267-282) as text.
fn asic_family_name(family: i32) -> &'static str {
    match family {
        0 => "unknown",
        1 => "PreGCN",
        2 => "GCN1",
        3 => "GCN2",
        4 => "GCN3",
        5 => "GCN4",
        6 => "Vega",
        7 => "RDNA",
        8 => "RDNA2",
        9 => "RDNA3",
        10 => "RDNA4",
        _ => "unrecognised",
    }
}

/// What `agsInitialize` reported about the system, copied out of AGS-owned memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgsInfo {
    pub adapters: Vec<AgsAdapter>,
    /// `AGSGPUInfo::driverVersion`.
    pub driver_version: String,
    /// `AGSGPUInfo::radeonSoftwareVersion`.
    pub radeon_software_version: String,
    pub device_count: i32,
}

/// Why an AGS step did not produce a usable result.
#[derive(Debug, Clone)]
pub(crate) enum AgsError {
    /// The DLL or one of its exports could not be loaded.
    Unavailable(GpuError),
    /// An AGS call returned something other than `AGS_SUCCESS`.
    Call { call: &'static str, code: i32 },
}

impl AgsError {
    /// Text for an `Unsupported` reason: no paths, only the DLL name or the AGS return code.
    pub(crate) fn reason(&self) -> String {
        match self {
            AgsError::Unavailable(error) => format!(
                "{AGS_DLL} could not be loaded (hresult {})",
                super::hresult_hex(error.hresult())
            ),
            AgsError::Call { call, code } => {
                format!("{call} returned {code} ({})", return_code_name(*code))
            }
        }
    }

    pub(crate) fn code(&self) -> Option<i32> {
        match self {
            AgsError::Unavailable(_) => None,
            AgsError::Call { code, .. } => Some(*code),
        }
    }
}

/// An initialised AGS context. Dropping it calls `agsDeInitialize`; every [`AgsDevice`]
/// borrows it, so devices are destroyed first. A device that must outlive its leaked D3D12
/// children is leaked together with the context: `agsDeInitialize` must not run while a device
/// created from it is alive, and the device keeps the context pointer.
pub(crate) struct Ags {
    _library: Library,
    context: *mut AgsContext,
    deinitialize: DeInitializeFn,
    create_device: CreateDeviceFn,
    destroy_device: DestroyDeviceFn,
    info: AgsInfo,
}

fn text(pointer: *const c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    // SAFETY: AGS fills `GpuInfo` string fields with NUL-terminated strings it owns until
    // `agsDeInitialize`; callers copy them out before that, and null was handled above.
    unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned()
}

impl Ags {
    /// Loads `amd_ags_x64.dll` from `dll_dir` (absolute; `None` is the exe directory) and calls
    /// `agsInitialize`.
    pub(crate) fn init(dll_dir: Option<&Path>) -> Result<Self, AgsError> {
        let library = Library::load(dll_dir, AGS_DLL).map_err(AgsError::Unavailable)?;
        let symbol = |name: &'static [u8]| library.symbol(name).map_err(AgsError::Unavailable);
        // SAFETY: the address is the `agsInitialize` export (header line 429) and `InitializeFn`
        // spells out its prototype; on x64 `extern "C"` is the only calling convention.
        let initialize =
            unsafe { std::mem::transmute::<*const (), InitializeFn>(symbol(b"agsInitialize\0")?) };
        // SAFETY: the address is the `agsDeInitialize` export (header line 436) and
        // `DeInitializeFn` spells out its prototype.
        let deinitialize = unsafe {
            std::mem::transmute::<*const (), DeInitializeFn>(symbol(b"agsDeInitialize\0")?)
        };
        // SAFETY: the address is the `agsDriverExtensionsDX12_CreateDevice` export (header line
        // 585) and `CreateDeviceFn` spells out its prototype.
        let create_device = unsafe {
            std::mem::transmute::<*const (), CreateDeviceFn>(symbol(
                b"agsDriverExtensionsDX12_CreateDevice\0",
            )?)
        };
        // SAFETY: the address is the `agsDriverExtensionsDX12_DestroyDevice` export (header line
        // 595) and `DestroyDeviceFn` spells out its prototype.
        let destroy_device = unsafe {
            std::mem::transmute::<*const (), DestroyDeviceFn>(symbol(
                b"agsDriverExtensionsDX12_DestroyDevice\0",
            )?)
        };

        let mut context: *mut AgsContext = std::ptr::null_mut();
        let mut gpu_info = GpuInfo {
            driver_version: std::ptr::null(),
            radeon_software_version: std::ptr::null(),
            num_devices: 0,
            devices: std::ptr::null_mut(),
        };
        // SAFETY: `context` and `gpu_info` are valid out slots for the whole call; a null
        // configuration selects the default allocator (header line 429).
        let code = unsafe {
            initialize(
                CURRENT_VERSION as c_int,
                std::ptr::null(),
                &mut context,
                &mut gpu_info,
            )
        };
        if code != AGS_SUCCESS {
            return Err(AgsError::Call {
                call: "agsInitialize",
                code,
            });
        }
        let adapters = if gpu_info.devices.is_null() || gpu_info.num_devices <= 0 {
            Vec::new()
        } else {
            // SAFETY: on success AGS points `devices` at `numDevices` initialised entries it
            // owns until agsDeInitialize (header lines 341-348); they are read here, before
            // that, and the pointer was checked for null.
            unsafe { std::slice::from_raw_parts(gpu_info.devices, gpu_info.num_devices as usize) }
                .iter()
                .map(|device| AgsAdapter {
                    vendor_id: device.vendor_id as u32,
                    device_id: device.device_id as u32,
                    asic_family: asic_family_name(device.asic_family),
                })
                .collect()
        };
        let info = AgsInfo {
            adapters,
            driver_version: text(gpu_info.driver_version),
            radeon_software_version: text(gpu_info.radeon_software_version),
            device_count: gpu_info.num_devices,
        };
        Ok(Self {
            _library: library,
            context,
            deinitialize,
            create_device,
            destroy_device,
            info,
        })
    }

    pub(crate) fn info(&self) -> &AgsInfo {
        &self.info
    }

    /// Creates a D3D12 device on `adapter` through AGS, which enables the shader intrinsics
    /// the driver reports.
    pub(crate) fn create_device(&self, adapter: &IDXGIAdapter1) -> Result<AgsDevice<'_>, AgsError> {
        let creation = Dx12DeviceCreationParams {
            adapter: adapter.as_raw(),
            iid: ID3D12Device::IID,
            feature_level: D3D_FEATURE_LEVEL_12_0.0,
        };
        let extension = Dx12ExtensionParams {
            app_name: w!("emax hardware probe"),
            engine_name: w!("emax"),
            app_version: UNSPECIFIED_VERSION,
            engine_version: UNSPECIFIED_VERSION,
            uav_slot: 0,
        };
        let mut returned = Dx12ReturnedParams {
            device: std::ptr::null_mut(),
            extensions_supported: 0,
        };
        // SAFETY: `self.context` came from a successful agsInitialize and is live; the three
        // structs are valid for the whole call, `adapter` is a live IDXGIAdapter1 (an
        // IDXGIAdapter by inheritance) and `iid` names ID3D12Device, the type `device`
        // receives.
        let code =
            unsafe { (self.create_device)(self.context, &creation, &extension, &mut returned) };
        if code != AGS_SUCCESS {
            // Deliberately not released even if `returned.device` is non-null: the header only
            // promises a device on success, so on failure it is unknown whether AGS handed over
            // a reference or still owns it, and a leak in a one-shot probe process is safer
            // than a double release.
            return Err(AgsError::Call {
                call: "agsDriverExtensionsDX12_CreateDevice",
                code,
            });
        }
        if returned.device.is_null() {
            return Err(AgsError::Call {
                call: "agsDriverExtensionsDX12_CreateDevice (null device)",
                code: 1,
            });
        }
        // SAFETY: AGS returned success and a non-null ID3D12Device pointer holding the one
        // reference this call owns. `ManuallyDrop` keeps Rust from releasing it: releasing
        // it is `agsDriverExtensionsDX12_DestroyDevice`'s job (header line 589), done in
        // `AgsDevice::drop`.
        let device = ManuallyDrop::new(unsafe { ID3D12Device::from_raw(returned.device) });
        Ok(AgsDevice {
            ags: self,
            device,
            destroyed: false,
            extensions: AgsExtensions(returned.extensions_supported),
        })
    }
}

impl Drop for Ags {
    fn drop(&mut self) {
        // SAFETY: `context` is the live context from agsInitialize, deinitialised exactly
        // once here, after every `AgsDevice` (which borrows `self`) is gone. The result has
        // no recovery path.
        let _ = unsafe { (self.deinitialize)(self.context) };
    }
}

/// A device created by AGS. [`AgsDevice::destroy`] (or the drop) hands it back through
/// `agsDriverExtensionsDX12_DestroyDevice`, which releases AGS's own reference.
pub(crate) struct AgsDevice<'a> {
    ags: &'a Ags,
    device: ManuallyDrop<ID3D12Device>,
    destroyed: bool,
    pub(crate) extensions: AgsExtensions,
}

impl AgsDevice<'_> {
    /// A new reference to the device (an `AddRef`'d clone).
    ///
    /// Every clone, and every object created from the device that holds it, must be dropped
    /// before this `AgsDevice` is destroyed: AGS releases its reference and frees its per-device
    /// state in `DestroyDevice`, and a clone that outlives that is a device whose extension
    /// state is gone.
    ///
    /// # Safety
    /// Every clone returned here, and every object created from it that holds a reference, is
    /// dropped before this `AgsDevice` is destroyed. The borrow checker does not enforce this.
    pub(crate) unsafe fn device(&self) -> ID3D12Device {
        (*self.device).clone()
    }

    /// Destroys the device now and returns the count AGS reports from `device->Release()`
    /// (header line 589): the references still alive after AGS's own was released. It is not
    /// necessarily zero: the probe's separate plain device on the same adapter may be the same
    /// underlying object (measured: 2 on an RX 6650 XT, with every clone of this device gone).
    pub(crate) fn destroy(mut self) -> u32 {
        self.release()
    }

    fn release(&mut self) -> u32 {
        if self.destroyed {
            return 0;
        }
        self.destroyed = true;
        let mut references: c_uint = 0;
        // SAFETY: `ags.context` is live (this borrows `ags`); `device` is the pointer AGS
        // created and still owns one reference to, which this call releases (header line 589),
        // at most once because of `destroyed`; `references` is a valid out slot.
        let _ = unsafe {
            (self.ags.destroy_device)(self.ags.context, self.device.as_raw(), &mut references)
        };
        references
    }
}

impl Drop for AgsDevice<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ags_struct_sizes_match_header() {
        // The const block above fails the build on a mismatch; this restates the headline
        // sizes so a reader sees them in the test list.
        assert_eq!(size_of::<DeviceInfo>(), 120);
        assert_eq!(size_of::<GpuInfo>(), 32);
        assert_eq!(size_of::<Dx12DeviceCreationParams>(), 32);
        assert_eq!(size_of::<Dx12ExtensionParams>(), 32);
        assert_eq!(size_of::<Dx12ReturnedParams>(), 16);
    }

    #[test]
    fn version_macro_matches_the_header_formula() {
        assert_eq!(make_version(6, 3, 1), (6 << 22) | (3 << 12) | 1);
        assert_eq!(CURRENT_VERSION, 25_178_113);
    }

    #[test]
    fn extension_bits_decode_in_header_order() {
        assert_eq!(AgsExtensions(0).names(), "none");
        assert_eq!(AgsExtensions(0b1).names(), "intrinsics16");
        assert_eq!(
            AgsExtensions((1 << 4) | (1 << 12)).names(),
            "UAVBindSlot,shaderClock"
        );
        assert!(AgsExtensions(1).intrinsics16());
    }

    #[test]
    fn return_codes_have_names() {
        assert_eq!(return_code_name(0), "AGS_SUCCESS");
        assert_eq!(return_code_name(6), "AGS_NO_AMD_DRIVER_INSTALLED");
        assert_eq!(return_code_name(99), "unknown AGSReturnCode");
    }

    #[test]
    fn reasons_name_the_dll_or_the_return_code_and_no_path() {
        let missing = AgsError::Unavailable(GpuError::Library(
            AGS_DLL,
            windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL),
        ));
        assert!(
            missing
                .reason()
                .starts_with("amd_ags_x64.dll could not be loaded")
        );
        assert!(!missing.reason().contains('\\'));
        let call = AgsError::Call {
            call: "agsInitialize",
            code: 6,
        };
        assert_eq!(
            call.reason(),
            "agsInitialize returned 6 (AGS_NO_AMD_DRIVER_INSTALLED)"
        );
    }
}
