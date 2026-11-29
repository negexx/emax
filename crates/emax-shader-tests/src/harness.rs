//! The WARP differential harness (ADR 0005): one program, two shaders, two readbacks.
//!
//! Both paths receive the same heap layout: window 0 holds the input words, window 1 is the
//! result. Each window is a 1 KiB raw UAV bound at descriptor-heap slot 0 or 1. The translated
//! container is validated with the pinned `dxil.dll` before any device work, so a bad container
//! is a clear error rather than a device removal. The oracle's HLSL is compiled with the pinned
//! DXC (see [`crate::oracle::hlsl`]).
//!
//! The root signature is version 1.1 with `D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED`
//! (the descriptor heap is indexed by `window`), plus one 32-bit-constants parameter at `b0`
//! space 0 when the interface delivers user SGPRs. Its count is the same rounded count the
//! lowering's CBV declares (`round4(user_sgprs)`), because `cbufferLoadLegacy` reads a whole
//! 16-byte row. [`Harness::run`] binds [`default_roots`]; [`Harness::run_with_roots`] binds a
//! program's own dwords so a test can choose the user SGPR values; [`Harness::run_with_hlsl`]
//! compiles a caller-supplied oracle source instead of the generated C3 dispatcher, for shapes
//! the generated oracle does not cover.
//!
//! The dispatch runs one thread group of `iface.threads`; C3 programs are lane-independent, so
//! every lane computes the same values and the stores are identical.

use std::cell::Cell;
use std::fmt;
use std::mem::ManuallyDrop;

use emax_core::switches::{SwitchError, TestAdapter};
use emax_gpu::{GpuDevice, GpuError, create_device};
use emax_shader::error::ShaderError;
use emax_shader::lower::{ComputeInterface, translate_compute};
use windows::Win32::Foundation::{CloseHandle, E_POINTER, HANDLE, S_OK, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::{
    D3D_ROOT_SIGNATURE_VERSION_1_1, D3D12_BUFFER_UAV, D3D12_BUFFER_UAV_FLAG_RAW,
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMPUTE_PIPELINE_STATE_DESC,
    D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_READBACK,
    D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
    D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    D3D12_RESOURCE_STATES, D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_ROOT_CONSTANTS,
    D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, D3D12_ROOT_PARAMETER1, D3D12_ROOT_PARAMETER1_0,
    D3D12_ROOT_SIGNATURE_DESC1, D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
    D3D12_SHADER_BYTECODE, D3D12_SHADER_VISIBILITY_ALL, D3D12_UAV_DIMENSION_BUFFER,
    D3D12_UNORDERED_ACCESS_VIEW_DESC, D3D12_UNORDERED_ACCESS_VIEW_DESC_0,
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC, D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0,
    D3D12SerializeVersionedRootSignature, ID3D12CommandAllocator, ID3D12CommandList,
    ID3D12CommandQueue, ID3D12DescriptorHeap, ID3D12Fence, ID3D12GraphicsCommandList,
    ID3D12PipelineState, ID3D12Resource, ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_TYPELESS, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, PCWSTR, Result as WinResult};

use crate::oracle::OracleError;
use crate::oracle::hlsl;

/// Size of each heap window the harness binds, in bytes and in dwords.
pub const WINDOW_BYTES: u64 = 1024;
pub const WINDOW_WORDS: usize = 256;

/// Heap window 0 holds the input; window 1 is read back as the result.
pub const INPUT_WINDOW: u32 = 0;
pub const OUTPUT_WINDOW: u32 = 1;

const WAIT_MS: u32 = 10_000;

/// The root-constant dword at `index` that both dispatches receive.
pub fn root_constant(index: usize) -> u32 {
    0xA5A5_0000u32.wrapping_add(index as u32)
}

/// The root-constant dwords `run` binds by default: `root_constant(i)` for every user SGPR
/// dword, rounded up to the CBV row's 16-byte stride.
pub fn default_roots(user_sgprs: u8) -> Vec<u32> {
    let dwords = usize::from(user_sgprs).next_multiple_of(4);
    (0..dwords).map(root_constant).collect()
}

/// Why the harness could not produce both results.
#[derive(Debug, Clone)]
pub enum HarnessError {
    /// `EMAX_TEST_ADAPTER` was invalid.
    Switch(SwitchError),
    /// The device or a D3D12 call failed.
    Gpu(GpuError),
    /// The lowering refused the program.
    Translate(ShaderError),
    /// The pinned `dxil.dll` rejected the translated container.
    Validate(String),
    /// The oracle could not generate or compile its HLSL.
    Oracle(OracleError),
    /// The caller's input does not fit the harness's window layout.
    Input(String),
    /// A D3D12 call failed at `stage`.
    Device { stage: &'static str, hresult: i32 },
    /// The device was removed at `stage`.
    DeviceRemoved { stage: &'static str, hresult: i32 },
    /// The GPU did not finish within the timeout.
    TimedOut,
    /// The debug layer stored error or corruption messages for a dispatch.
    DebugLayer(Vec<String>),
}

impl fmt::Display for HarnessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Switch(error) => error.fmt(f),
            Self::Gpu(error) => error.fmt(f),
            Self::Translate(error) => write!(f, "the program did not translate: {error}"),
            Self::Validate(error) => {
                write!(f, "the pinned dxil.dll rejected the container: {error}")
            }
            Self::Oracle(error) => error.fmt(f),
            Self::Input(message) => write!(f, "the harness input is invalid: {message}"),
            Self::Device { stage, hresult } => {
                write!(f, "{stage} failed (hresult {hresult:#010x})")
            }
            Self::DeviceRemoved { stage, hresult } => {
                write!(
                    f,
                    "the device was removed at {stage} (hresult {hresult:#010x})"
                )
            }
            Self::TimedOut => write!(f, "the GPU did not finish within {WAIT_MS} ms"),
            Self::DebugLayer(messages) => write!(
                f,
                "the debug layer reported {} error(s): {}",
                messages.len(),
                messages.join("; ")
            ),
        }
    }
}

impl std::error::Error for HarnessError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Switch(error) => Some(error),
            Self::Gpu(error) => Some(error),
            Self::Translate(error) => Some(error),
            Self::Oracle(error) => Some(error),
            _ => None,
        }
    }
}

fn call<T>(stage: &'static str, result: WinResult<T>) -> Result<T, HarnessError> {
    result.map_err(|error| HarnessError::Device {
        stage,
        hresult: error.code().0,
    })
}

/// A device the differential tests reuse across programs.
///
/// `!Sync`: the test-only debug-layer injection flag is a `Cell<bool>`. Keep one harness on one
/// thread; the crate's `gpu` nextest group already serialises its tests.
pub struct Harness {
    device: GpuDevice,
    injected_error_pending: Cell<bool>,
}

impl Harness {
    /// Creates the device `EMAX_TEST_ADAPTER` selects (WARP by default), debug layer and
    /// GPU-based validation on.
    pub fn new() -> Result<Self, HarnessError> {
        let adapter = TestAdapter::from_env().map_err(HarnessError::Switch)?;
        let device = create_device(adapter).map_err(HarnessError::Gpu)?;
        Ok(Self {
            device,
            injected_error_pending: Cell::new(false),
        })
    }

    /// Test hook: makes the next run provoke one debug-layer error before it creates the root
    /// signature, so a test can prove the drain covers pipeline creation.
    #[doc(hidden)]
    pub fn inject_debug_layer_error_on_next_run(&self) {
        self.injected_error_pending.set(true);
    }

    /// Text of the debug layer's stored error and corruption messages.
    #[doc(hidden)]
    pub fn debug_layer_errors(&self) -> Result<Vec<String>, HarnessError> {
        self.device.validation_errors().map_err(HarnessError::Gpu)
    }

    /// Translates `code`, validates it, compiles the oracle, and runs both once.
    ///
    /// The debug layer is cleared once here, before the root signature and either pipeline
    /// exists, and checked after each dispatch and once more after both. An error or corruption
    /// message from pipeline creation, either dispatch or a readback therefore fails the run
    /// even when the D3D12 call that caused it returned success.
    ///
    /// The returned pair is `(translated, oracle)`, each the whole output window.
    pub fn run(
        &self,
        code: &[u32],
        iface: &ComputeInterface,
        input: &[u32],
    ) -> Result<(Vec<u32>, Vec<u32>), HarnessError> {
        self.run_with_roots(code, iface, input, &default_roots(iface.user_sgprs))
    }

    /// [`Harness::run`], binding `roots` as the root constants (user SGPRs `s0..`) instead of
    /// the default [`default_roots`]. Both programs receive the same values.
    ///
    /// The oracle source is the generated C3 dispatcher; [`Harness::run_with_hlsl`] takes a
    /// caller's own source instead.
    pub fn run_with_roots(
        &self,
        code: &[u32],
        iface: &ComputeInterface,
        input: &[u32],
        roots: &[u32],
    ) -> Result<(Vec<u32>, Vec<u32>), HarnessError> {
        // The input checks stay ahead of source generation, as they were before the two paths
        // shared `run_with_hlsl`.
        Self::validate_input(iface, input, roots)?;
        let source = hlsl::program(
            code,
            &hlsl::ProgramInterface {
                user_sgprs: iface.user_sgprs,
                threads: iface.threads,
            },
        )
        .map_err(HarnessError::Oracle)?;
        self.run_with_hlsl(code, iface, input, roots, &source)
    }

    /// Translates and validates `code`, compiles the caller-supplied `source` as the oracle,
    /// and runs both once with `roots` bound as the root constants.
    ///
    /// The C3 dispatcher is generated by [`hlsl::program`]; a shape it does not model (the C4
    /// control-flow fixtures) supplies hand-written HLSL instead. Input validation, translation,
    /// DXIL validation, resource setup, both dispatches and the debug-layer drain are shared
    /// with [`Harness::run_with_roots`], so the oracle source is the only difference.
    pub fn run_with_hlsl(
        &self,
        code: &[u32],
        iface: &ComputeInterface,
        input: &[u32],
        roots: &[u32],
        source: &str,
    ) -> Result<(Vec<u32>, Vec<u32>), HarnessError> {
        Self::validate_input(iface, input, roots)?;
        let translated = translate_compute(code, iface).map_err(HarnessError::Translate)?;
        crate::validate::validate(&translated.dxil)
            .map_err(|error| HarnessError::Validate(error.to_string()))?;
        let oracle_dxil = hlsl::compile(source).map_err(HarnessError::Oracle)?;

        self.run_pair(&translated.dxil, &oracle_dxil, roots, input)
    }

    /// The input window and the root dwords must fit the layout both programs share.
    fn validate_input(
        iface: &ComputeInterface,
        input: &[u32],
        roots: &[u32],
    ) -> Result<(), HarnessError> {
        if input.len() > WINDOW_WORDS {
            return Err(HarnessError::Input(format!(
                "the input is {} words; a window holds {WINDOW_WORDS}",
                input.len()
            )));
        }
        let expected_roots = usize::from(iface.user_sgprs).next_multiple_of(4);
        if roots.len() != expected_roots {
            return Err(HarnessError::Input(format!(
                "{} root dwords given, but s0..s{} needs {expected_roots}",
                roots.len(),
                iface.user_sgprs
            )));
        }
        Ok(())
    }

    /// Creates the root signature and both pipelines, dispatches each program, and checks the
    /// debug layer after each dispatch and once more after both.
    fn run_pair(
        &self,
        lowered_dxil: &[u8],
        oracle_dxil: &[u8],
        roots: &[u32],
        input: &[u32],
    ) -> Result<(Vec<u32>, Vec<u32>), HarnessError> {
        self.device
            .clear_validation_messages()
            .map_err(HarnessError::Gpu)?;
        if self.injected_error_pending.take() {
            self.device.provoke_validation_error();
        }
        let root = root_signature(&self.device, roots.len() as u32)?;
        let lowered_pso = pipeline(&self.device, &root, lowered_dxil)?;
        let oracle_pso = pipeline(&self.device, &root, oracle_dxil)?;

        let lowered = self.dispatch(&root, &lowered_pso, roots, input)?;
        let oracle = self.dispatch(&root, &oracle_pso, roots, input)?;
        // Covers the last dispatch's readback; earlier readbacks were caught by the next check.
        self.check_debug_layer()?;
        Ok((lowered, oracle))
    }

    fn dispatch(
        &self,
        root: &ID3D12RootSignature,
        pso: &ID3D12PipelineState,
        roots: &[u32],
        input: &[u32],
    ) -> Result<Vec<u32>, HarnessError> {
        let work = build(&self.device, root, pso, roots, input)?;
        if let Err(error) = execute(&self.device, &work) {
            if let HarnessError::TimedOut
            | HarnessError::DeviceRemoved { .. }
            | HarnessError::Device {
                stage: "signal", ..
            } = error
            {
                // The GPU may still be using the command list and the buffers it names.
                std::mem::forget(work);
            }
            return Err(error);
        }
        self.check_debug_layer()?;
        read_back(&self.device, &work)
    }

    /// Fails with the debug layer's own text if it stored any error or corruption message since
    /// the run cleared the queue. Each dispatch has waited on its fence, so recording and
    /// execution messages are complete; the call after both dispatches also covers the last
    /// readback.
    fn check_debug_layer(&self) -> Result<(), HarnessError> {
        let errors = self.debug_layer_errors()?;
        if errors.is_empty() {
            Ok(())
        } else {
            Err(HarnessError::DebugLayer(errors))
        }
    }
}

/// Dispatches the translated program and the oracle and returns both output windows.
///
/// This is the task's fixed signature; `Harness` is what tests use so one device serves many
/// programs. The signature has no error channel, so a harness failure panics with the typed
/// cause: a test-harness failure is a test failure, never a silently empty comparison.
#[allow(clippy::expect_used)]
pub fn run_both(code: &[u32], iface: &ComputeInterface, input: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let harness = Harness::new().expect("the differential harness creates its device");
    harness
        .run(code, iface, input)
        .expect("the differential harness runs both programs")
}

fn heap_properties(heap_type: D3D12_HEAP_TYPE) -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    }
}

fn buffer_desc(bytes: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: windows::Win32::Graphics::Direct3D12::D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    }
}

fn create_buffer(
    device: &GpuDevice,
    stage: &'static str,
    heap_type: D3D12_HEAP_TYPE,
    bytes: u64,
    allow_uav: bool,
    state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource, HarnessError> {
    let props = heap_properties(heap_type);
    let mut desc = buffer_desc(bytes);
    if allow_uav {
        desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    }
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: the properties, description and out slot outlive the call; the device is live.
    call(stage, unsafe {
        device.device.CreateCommittedResource(
            &props,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            state,
            None,
            &mut resource,
        )
    })?;
    resource.ok_or(HarnessError::Device {
        stage,
        hresult: E_POINTER.0,
    })
}

fn root_signature(
    device: &GpuDevice,
    root_dwords: u32,
) -> Result<ID3D12RootSignature, HarnessError> {
    let mut parameters: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
    if root_dwords > 0 {
        parameters.push(D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: root_dwords,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        });
    }
    let desc = D3D12_ROOT_SIGNATURE_DESC1 {
        NumParameters: parameters.len() as u32,
        pParameters: if parameters.is_empty() {
            std::ptr::null()
        } else {
            parameters.as_ptr()
        },
        NumStaticSamplers: 0,
        pStaticSamplers: std::ptr::null(),
        Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
    };
    let versioned = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 { Desc_1_1: desc },
    };
    let mut blob: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: `versioned` and the arrays it points at (`parameters`) outlive the call; both
    // blob slots are valid out slots.
    call("serialize_root_signature", unsafe {
        D3D12SerializeVersionedRootSignature(&versioned, &mut blob, Some(&mut errors))
    })?;
    let blob = blob.ok_or(HarnessError::Device {
        stage: "serialize_root_signature",
        hresult: E_POINTER.0,
    })?;
    // SAFETY: the blob is live and its pointer is valid for `GetBufferSize` bytes while it is.
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    // SAFETY: `bytes` is a serialized root signature produced above; the device is live.
    call("create_root_signature", unsafe {
        device.device.CreateRootSignature(0, bytes)
    })
}

fn pipeline(
    device: &GpuDevice,
    root: &ID3D12RootSignature,
    dxil: &[u8],
) -> Result<ID3D12PipelineState, HarnessError> {
    let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        // SAFETY: a bitwise copy of the interface pointer into a `ManuallyDrop` field that is
        // never dropped, so no reference is released; `root` outlives the call.
        pRootSignature: unsafe { std::mem::transmute_copy(root) },
        CS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: dxil.as_ptr().cast(),
            BytecodeLength: dxil.len(),
        },
        ..Default::default()
    };
    // SAFETY: `desc` and the DXIL bytes it points at outlive the call; the device is live.
    let state: ID3D12PipelineState = call("create_compute_pipeline_state", unsafe {
        device
            .device
            .CreateComputePipelineState::<ID3D12PipelineState>(&desc)
    })?;
    Ok(state)
}

fn raw_uav() -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    D3D12_UNORDERED_ACCESS_VIEW_DESC {
        // A raw UAV view requires R32_TYPELESS (D3D12_BUFFER_UAV_FLAG_RAW documentation); the
        // shader reads and writes dwords through rawBufferLoad/rawBufferStore.
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV {
                FirstElement: 0,
                NumElements: (WINDOW_BYTES / 4) as u32,
                StructureByteStride: 0,
                CounterOffsetInBytes: 0,
                Flags: D3D12_BUFFER_UAV_FLAG_RAW,
            },
        },
    }
}

/// An event owned by the harness, closed exactly once on the normal path.
struct Event(HANDLE);

impl Event {
    fn new() -> Result<Self, HarnessError> {
        // SAFETY: no security attributes and no name are passed; the returned handle is owned
        // exclusively by the new guard.
        let handle = call("create_event", unsafe {
            CreateEventW(None, false, false, PCWSTR::null())
        })?;
        Ok(Self(handle))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid event handle owned by this guard and never closed
        // elsewhere. On a wait timeout the caller forgets the whole `Work`, so this does not run
        // while the GPU may still signal the event.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Everything one dispatch uses. Forgotten whole if the GPU may still be running it.
struct Work {
    root: ID3D12RootSignature,
    pipeline_state: ID3D12PipelineState,
    heap: ID3D12DescriptorHeap,
    input: ID3D12Resource,
    output: ID3D12Resource,
    upload_input: ID3D12Resource,
    upload_zero: ID3D12Resource,
    readback: ID3D12Resource,
    _allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    event: Event,
}

fn build(
    device: &GpuDevice,
    root: &ID3D12RootSignature,
    pso: &ID3D12PipelineState,
    roots: &[u32],
    input: &[u32],
) -> Result<Work, HarnessError> {
    let input_buffer = create_buffer(
        device,
        "create_input_buffer",
        D3D12_HEAP_TYPE_DEFAULT,
        WINDOW_BYTES,
        true,
        D3D12_RESOURCE_STATE_COMMON,
    )?;
    let output_buffer = create_buffer(
        device,
        "create_output_buffer",
        D3D12_HEAP_TYPE_DEFAULT,
        WINDOW_BYTES,
        true,
        D3D12_RESOURCE_STATE_COMMON,
    )?;
    let upload_input = create_buffer(
        device,
        "create_upload_input",
        D3D12_HEAP_TYPE_UPLOAD,
        WINDOW_BYTES,
        false,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    )?;
    let upload_zero = create_buffer(
        device,
        "create_upload_zero",
        D3D12_HEAP_TYPE_UPLOAD,
        WINDOW_BYTES,
        false,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    )?;
    let readback = create_buffer(
        device,
        "create_readback",
        D3D12_HEAP_TYPE_READBACK,
        WINDOW_BYTES,
        false,
        D3D12_RESOURCE_STATE_COPY_DEST,
    )?;

    let mut input_bytes = vec![0u8; WINDOW_BYTES as usize];
    for (index, word) in input.iter().enumerate() {
        input_bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    write_upload(&upload_input, &input_bytes)?;
    write_upload(&upload_zero, &vec![0u8; WINDOW_BYTES as usize])?;

    let heap_desc = D3D12_DESCRIPTOR_HEAP_DESC {
        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        NumDescriptors: 2,
        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
        NodeMask: 0,
    };
    // SAFETY: `heap_desc` outlives the call and the device is live.
    let heap: ID3D12DescriptorHeap = call("create_descriptor_heap", unsafe {
        device.device.CreateDescriptorHeap(&heap_desc)
    })?;
    // SAFETY: the device is live; the type is a plain value.
    let increment = unsafe {
        device
            .device
            .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
    } as usize;
    // SAFETY: the heap is live; the call only returns a handle value.
    let mut cpu = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
    let view = raw_uav();
    // SAFETY: `input_buffer` is a live buffer with ALLOW_UNORDERED_ACCESS for `WINDOW_BYTES`;
    // `view` outlives the call; `cpu` is slot 0 of a two-slot heap.
    unsafe {
        device.device.CreateUnorderedAccessView(
            &input_buffer,
            None::<&ID3D12Resource>,
            Some(&view),
            cpu,
        );
    }
    cpu.ptr += increment;
    // SAFETY: as above, with `output_buffer` and slot 1 of the same heap.
    unsafe {
        device.device.CreateUnorderedAccessView(
            &output_buffer,
            None::<&ID3D12Resource>,
            Some(&view),
            cpu,
        );
    }

    let queue_desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: `queue_desc` outlives the call and the device is live.
    let queue: ID3D12CommandQueue = call("create_queue", unsafe {
        device.device.CreateCommandQueue(&queue_desc)
    })?;
    // SAFETY: the device is live and the list type is a plain value.
    let allocator: ID3D12CommandAllocator = call("create_allocator", unsafe {
        device
            .device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
    })?;
    // SAFETY: the allocator is live and matches the list type; the pipeline state is live. The
    // list starts in the recording state.
    let list: ID3D12GraphicsCommandList = call("create_list", unsafe {
        device
            .device
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, pso)
    })?;
    // SAFETY: the device is live; the arguments are plain values.
    let fence: ID3D12Fence = call("create_fence", unsafe {
        device.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)
    })?;
    let event = Event::new()?;

    let work = Work {
        root: root.clone(),
        pipeline_state: pso.clone(),
        heap,
        input: input_buffer,
        output: output_buffer,
        upload_input,
        upload_zero,
        readback,
        _allocator: allocator,
        list,
        queue,
        fence,
        event,
    };
    record(device, &work, roots)?;
    Ok(work)
}

fn write_upload(buffer: &ID3D12Resource, bytes: &[u8]) -> Result<(), HarnessError> {
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; the read range defaults to the whole buffer.
    call("map_upload", unsafe {
        buffer.Map(0, None, Some(&mut mapped))
    })?;
    // SAFETY: Map succeeded, so `mapped` is writable for `WINDOW_BYTES`; `bytes` is a local
    // slice of exactly that length.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.cast::<u8>(), bytes.len());
        buffer.Unmap(0, None);
    }
    Ok(())
}

fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a bitwise copy of the interface pointer into a `ManuallyDrop` field
                // that is never dropped; the caller keeps `resource` alive while the barrier
                // is recorded and executed.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

fn record(device: &GpuDevice, work: &Work, roots: &[u32]) -> Result<(), HarnessError> {
    // `CopyBufferRegion` promotes a destination out of COMMON to COPY_DEST on first use, so the
    // following transition must declare COPY_DEST as its before state.
    let input_upload = transition(
        &work.input,
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    );
    let output_upload = transition(
        &work.output,
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    );
    let output_copy = transition(
        &work.output,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
    );
    // SAFETY: the list is recording; the root signature, pipeline and heap it names are live
    // fields of `work`. The descriptor heap is set before the root signature, as the directly
    // indexed flag requires. The buffers are at least `WINDOW_BYTES` long, and the readback
    // buffer was created in COPY_DEST.
    unsafe {
        work.list.SetDescriptorHeaps(&[Some(work.heap.clone())]);
        work.list.SetComputeRootSignature(&work.root);
        work.list.SetPipelineState(&work.pipeline_state);
        if !roots.is_empty() {
            work.list
                .SetComputeRoot32BitConstants(0, roots.len() as u32, roots.as_ptr().cast(), 0);
        }
        work.list
            .CopyBufferRegion(&work.input, 0, &work.upload_input, 0, WINDOW_BYTES);
        work.list
            .CopyBufferRegion(&work.output, 0, &work.upload_zero, 0, WINDOW_BYTES);
        work.list.ResourceBarrier(&[input_upload, output_upload]);
        work.list.Dispatch(1, 1, 1);
        work.list.ResourceBarrier(&[output_copy]);
        work.list
            .CopyBufferRegion(&work.readback, 0, &work.output, 0, WINDOW_BYTES);
    }
    // SAFETY: the list is in the recording state.
    call("close_list", unsafe { work.list.Close() })?;
    // SAFETY: `fence` and `event.0` are live fields of `work`.
    call("set_event", unsafe {
        work.fence.SetEventOnCompletion(1, work.event.0)
    })?;
    device_ok(device, "record")?;
    Ok(())
}

fn execute(device: &GpuDevice, work: &Work) -> Result<(), HarnessError> {
    // SAFETY: the list is closed and everything it references is live. After the submit a
    // failure reports `TimedOut`/`DeviceRemoved`, and the caller forgets the whole `Work`.
    let list = call("cast_list", work.list.cast::<ID3D12CommandList>())?;
    // SAFETY: the list is closed and everything it references is live.
    unsafe { work.queue.ExecuteCommandLists(&[Some(list)]) };
    // SAFETY: `queue` and `fence` are live.
    if let Err(error) = unsafe { work.queue.Signal(&work.fence, 1) } {
        return Err(HarnessError::Device {
            stage: "signal",
            hresult: error.code().0,
        });
    }
    // SAFETY: `event.0` is a valid event handle owned by `work`.
    let wait = unsafe { WaitForSingleObject(work.event.0, WAIT_MS) };
    if wait != WAIT_OBJECT_0 {
        return Err(HarnessError::TimedOut);
    }
    device_ok(device, "dispatch")
}

fn device_ok(device: &GpuDevice, stage: &'static str) -> Result<(), HarnessError> {
    let reason = device.removed_reason();
    if reason == S_OK {
        Ok(())
    } else {
        Err(HarnessError::DeviceRemoved {
            stage,
            hresult: reason.0,
        })
    }
}

fn read_back(device: &GpuDevice, work: &Work) -> Result<Vec<u32>, HarnessError> {
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; the read range defaults to the whole buffer.
    call("map_readback", unsafe {
        work.readback.Map(0, None, Some(&mut mapped))
    })?;
    // SAFETY: Map succeeded, so `mapped` points at `WINDOW_BYTES` readable bytes until the
    // Unmap below; the fence was waited on, so the GPU copy has completed.
    let bytes =
        unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), WINDOW_BYTES as usize).to_vec() };
    // SAFETY: the resource is mapped (above) and the slice is not used past this point.
    unsafe { work.readback.Unmap(0, None) };
    device_ok(device, "readback")?;
    Ok(bytes
        .chunks_exact(4)
        .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
        .collect())
}
