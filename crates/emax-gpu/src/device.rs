use emax_core::switches::TestAdapter;
use windows::Win32::Foundation::{
    CloseHandle, E_POINTER, HANDLE, LUID, S_OK, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_FENCE_FLAG_NONE,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_MESSAGE,
    D3D12_MESSAGE_SEVERITY_CORRUPTION, D3D12_MESSAGE_SEVERITY_ERROR, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    D3D12CreateDevice, D3D12GetDebugInterface, ID3D12CommandQueue, ID3D12Debug1, ID3D12Device,
    ID3D12Fence, ID3D12InfoQueue, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_REMOTE, DXGI_ADAPTER_FLAG_SOFTWARE,
    DXGI_CREATE_FACTORY_DEBUG, DXGI_CREATE_FACTORY_FLAGS, DXGI_ERROR_NOT_FOUND,
    DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, IDXGIAdapter1, IDXGIFactory6,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HRESULT, Interface, PCWSTR};

use crate::error::GpuError;

const FENCE_WAIT_MS: u32 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterInfo {
    pub name: String,
    pub is_software: bool,
    pub vendor_id: u32,
    /// The adapter LUID as `(HighPart << 32) | LowPart`.
    pub luid: u64,
}

pub struct GpuDevice {
    pub device: ID3D12Device,
    pub adapter_desc: AdapterInfo,
}

pub(crate) struct OwnedEvent(pub(crate) HANDLE);

// SAFETY: a Win32 event handle is process-wide and may be waited on, set and closed from any
// thread. This guard owns its handle exclusively, so moving it to another thread transfers the
// only owner and cannot race a close.
unsafe impl Send for OwnedEvent {}

impl OwnedEvent {
    pub(crate) fn new() -> windows::core::Result<Self> {
        // SAFETY: no security attributes and no name are passed; the returned handle is
        // owned exclusively by the new `OwnedEvent`, which closes it exactly once in `Drop`.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }?;
        Ok(Self(handle))
    }
}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid event handle owned by this guard and never closed elsewhere.
        // A failure to close leaves nothing actionable, so the result is ignored.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn luid_to_u64(luid: LUID) -> u64 {
    (u64::from(luid.HighPart as u32) << 32) | u64::from(luid.LowPart)
}

fn enable_debug_layer() -> Result<(), GpuError> {
    let mut debug: Option<ID3D12Debug1> = None;
    // SAFETY: `debug` is a valid out slot for the requested interface for the whole call.
    unsafe { D3D12GetDebugInterface(&mut debug) }.map_err(GpuError::DebugLayerUnavailable)?;
    let debug = debug.ok_or_else(|| {
        GpuError::DebugLayerUnavailable(windows::core::Error::from_hresult(E_POINTER))
    })?;
    // SAFETY: `debug` is a live COM interface returned by D3D12GetDebugInterface.
    unsafe {
        debug.EnableDebugLayer();
        debug.SetEnableGPUBasedValidation(true);
    }
    Ok(())
}

fn adapter_desc(adapter: &IDXGIAdapter1) -> Result<DXGI_ADAPTER_DESC1, GpuError> {
    // SAFETY: `adapter` is a live IDXGIAdapter1; GetDesc1 only writes the returned struct.
    unsafe { adapter.GetDesc1() }.map_err(GpuError::Dxgi)
}

fn adapter_info(desc: &DXGI_ADAPTER_DESC1) -> AdapterInfo {
    let len = desc
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.Description.len());
    AdapterInfo {
        name: String::from_utf16_lossy(&desc.Description[..len]),
        is_software: desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
        vendor_id: desc.VendorId,
        luid: luid_to_u64(desc.AdapterLuid),
    }
}

fn is_real_hardware(desc: &DXGI_ADAPTER_DESC1) -> bool {
    let excluded = (DXGI_ADAPTER_FLAG_SOFTWARE.0 | DXGI_ADAPTER_FLAG_REMOTE.0) as u32;
    desc.Flags & excluded == 0
}

fn device_on(adapter: &IDXGIAdapter1) -> Result<ID3D12Device, GpuError> {
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: `adapter` is a live adapter and `device` is a valid out slot for the whole call.
    unsafe { D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }
        .map_err(GpuError::CreateDevice)?;
    device.ok_or_else(|| GpuError::CreateDevice(windows::core::Error::from_hresult(E_POINTER)))
}

/// Walks hardware adapters in high-performance order, skipping software and remote ones, and
/// returns the first that can create a device. If every eligible adapter fails, the last
/// `CreateDevice` error is returned; if none was eligible, `NoHardwareAdapter`.
fn first_hardware_device(factory: &IDXGIFactory6) -> Result<(ID3D12Device, AdapterInfo), GpuError> {
    let mut last_error = None;
    for index in 0.. {
        // SAFETY: `factory` is a live IDXGIFactory6 and `index` is a plain value.
        let adapter = match unsafe {
            factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(
                index,
                DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
            )
        } {
            Ok(adapter) => adapter,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(GpuError::Dxgi(e)),
        };
        let desc = adapter_desc(&adapter)?;
        if !is_real_hardware(&desc) {
            continue;
        }
        match device_on(&adapter) {
            Ok(device) => return Ok((device, adapter_info(&desc))),
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.unwrap_or(GpuError::NoHardwareAdapter))
}

/// Creates a D3D12 device on the requested adapter with the debug layer and
/// GPU-based validation enabled. A missing debug layer is an error, never a fallback.
///
/// The debug layer is enabled before the DXGI factory or the device exist, because it only
/// covers objects created afterwards. It is process-wide.
pub fn create_device(kind: TestAdapter) -> Result<GpuDevice, GpuError> {
    create_device_with_debug(kind, true)
}

/// [`create_device`] with the debug layer optional. Only probes that must test whether the
/// debug layer itself changes a result pass `false`; everything else keeps it on.
pub fn create_device_with_debug(
    kind: TestAdapter,
    debug_layer: bool,
) -> Result<GpuDevice, GpuError> {
    let factory_flags = if debug_layer {
        enable_debug_layer()?;
        DXGI_CREATE_FACTORY_DEBUG
    } else {
        DXGI_CREATE_FACTORY_FLAGS(0)
    };

    // SAFETY: plain factory creation with a flags value; no pointers are passed.
    let factory: IDXGIFactory6 =
        unsafe { CreateDXGIFactory2(factory_flags) }.map_err(GpuError::Dxgi)?;

    let (device, adapter_desc) = match kind {
        TestAdapter::Warp => {
            // SAFETY: `factory` is a live IDXGIFactory6 (an IDXGIFactory4 by inheritance).
            let adapter =
                unsafe { factory.EnumWarpAdapter::<IDXGIAdapter1>() }.map_err(GpuError::Dxgi)?;
            let info = adapter_info(&adapter_desc(&adapter)?);
            (device_on(&adapter)?, info)
        }
        TestAdapter::Hardware => first_hardware_device(&factory)?,
    };

    Ok(GpuDevice {
        device,
        adapter_desc,
    })
}

impl GpuDevice {
    pub fn adapter(&self) -> &AdapterInfo {
        &self.adapter_desc
    }

    /// The LUID of the adapter the device actually runs on, in the same encoding as
    /// [`AdapterInfo::luid`].
    pub fn device_luid(&self) -> u64 {
        // SAFETY: the device is live; GetAdapterLuid only returns a value.
        luid_to_u64(unsafe { self.device.GetAdapterLuid() })
    }

    /// Signals a fence from a direct queue and waits for the GPU to reach it.
    pub fn fence_round_trip(&self) -> Result<(), GpuError> {
        let desc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        };
        // SAFETY: `desc` outlives the call and the device is live.
        let queue: ID3D12CommandQueue =
            unsafe { self.device.CreateCommandQueue(&desc) }.map_err(GpuError::Fence)?;
        // SAFETY: the device is live; the arguments are plain values.
        let fence: ID3D12Fence = unsafe { self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .map_err(GpuError::Fence)?;
        let event = OwnedEvent::new().map_err(GpuError::Fence)?;

        // SAFETY: `queue` and `fence` are live. The signal is submitted first, so a failure here
        // has registered nothing and the event guard may close the handle.
        unsafe { queue.Signal(&fence, 1) }.map_err(GpuError::Fence)?;
        // SAFETY: `fence` and `event.0` are live. Registration is the last fallible step before
        // the wait, so a failure here has registered nothing either. No fault seam makes
        // `Signal`, `SetEventOnCompletion` or `WaitForSingleObject` fail, so this ordering is
        // the only testable guarantee.
        unsafe { fence.SetEventOnCompletion(1, event.0) }.map_err(GpuError::Fence)?;

        // SAFETY: `event.0` is a valid event handle owned by the guard, and a registration for
        // it is outstanding. `WAIT_OBJECT_0` means the registration fired, so the guard may
        // close the handle.
        let wait = unsafe { WaitForSingleObject(event.0, FENCE_WAIT_MS) };
        if wait == WAIT_OBJECT_0 {
            return Ok(());
        }
        let error = if wait == WAIT_FAILED {
            windows::core::Error::from_thread()
        } else {
            debug_assert_eq!(wait, WAIT_TIMEOUT);
            windows::core::Error::new(
                HRESULT::from_win32(WAIT_TIMEOUT.0),
                "timed out waiting for the fence",
            )
        };
        // Deliberate leak: a successful registration is still outstanding when the wait fails,
        // so the runtime may signal this handle later; closing it could signal a reused handle.
        std::mem::forget(event);
        Err(GpuError::Fence(error))
    }

    pub fn removed_reason(&self) -> HRESULT {
        // SAFETY: the device is live; the call only reads device state.
        match unsafe { self.device.GetDeviceRemovedReason() } {
            Ok(()) => S_OK,
            Err(e) => e.code(),
        }
    }

    /// Test hook: makes one call the debug layer reports as an ERROR (a zero-width buffer)
    /// without removing the device. The call's own failure is ignored on purpose.
    #[doc(hidden)]
    pub fn provoke_validation_error(&self) {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 0,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: `heap`, `desc` and `resource` outlive the call; the device is live. The call is
        // expected to fail with E_INVALIDARG, which is the point.
        let _ = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut resource,
            )
        };
    }

    /// Drops every stored debug-layer message, so a later [`GpuDevice::validation_errors`]
    /// counts only what happened since.
    pub fn clear_validation_messages(&self) -> Result<(), GpuError> {
        let queue: ID3D12InfoQueue = self
            .device
            .cast()
            .map_err(GpuError::DebugLayerUnavailable)?;
        // SAFETY: `queue` is a live ID3D12InfoQueue; the call only clears queue state.
        unsafe { queue.ClearStoredMessages() };
        Ok(())
    }

    /// Text of every stored debug-layer message with severity ERROR or CORRUPTION.
    /// Any info-queue failure is reported as `DebugLayerUnavailable`.
    pub fn validation_errors(&self) -> Result<Vec<String>, GpuError> {
        let queue: ID3D12InfoQueue = self
            .device
            .cast()
            .map_err(GpuError::DebugLayerUnavailable)?;
        // SAFETY: `queue` is a live ID3D12InfoQueue; the call only reads queue state.
        let count = unsafe { queue.GetNumStoredMessages() };

        let mut errors = Vec::new();
        for index in 0..count {
            let mut byte_len = 0usize;
            // SAFETY: a null message pointer asks only for the required size, written to `byte_len`.
            unsafe { queue.GetMessage(index, None, &mut byte_len) }
                .map_err(GpuError::DebugLayerUnavailable)?;

            // u64 backing storage keeps the buffer 8-byte aligned, as D3D12_MESSAGE requires.
            let mut storage = vec![0u64; byte_len.div_ceil(size_of::<u64>())];
            let message = storage.as_mut_ptr().cast::<D3D12_MESSAGE>();
            // SAFETY: `storage` is at least `byte_len` bytes and 8-byte aligned, which is the
            // size and alignment GetMessage asked for; it outlives the call and the read below.
            unsafe { queue.GetMessage(index, Some(message), &mut byte_len) }
                .map_err(GpuError::DebugLayerUnavailable)?;

            // SAFETY: GetMessage succeeded, so `message` points at an initialised D3D12_MESSAGE
            // whose `pDescription` points at `DescriptionByteLength` bytes inside `storage`.
            let (severity, text) = unsafe {
                let message = &*message;
                let bytes =
                    std::slice::from_raw_parts(message.pDescription, message.DescriptionByteLength);
                (
                    message.Severity,
                    String::from_utf8_lossy(bytes).into_owned(),
                )
            };
            if severity == D3D12_MESSAGE_SEVERITY_ERROR
                || severity == D3D12_MESSAGE_SEVERITY_CORRUPTION
            {
                errors.push(text.trim_end_matches('\0').to_owned());
            }
        }
        Ok(errors)
    }
}
