//! One compute dispatch of a single small group, with a readback, for the shader probes.
//!
//! The root signature has one descriptor table of single-descriptor UAV ranges (one per
//! [`UavSlot`], in order) and, if the job has root constants, a 32-bit constants parameter at
//! `b0`. One slot may be the readback [`SlotKind::Output`]; any [`SlotKind::Placeholder`] slot is
//! bound to a small dummy buffer the shader never touches (the AMD intrinsics UAV is one).
//!
//! If the GPU may still be using the work when something goes wrong after submission, the whole
//! [`Work`] is leaked rather than released, as the other probes do.

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::{E_POINTER, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::{
    D3D_ROOT_SIGNATURE_VERSION_1_0, D3D12_BUFFER_UAV, D3D12_BUFFER_UAV_FLAG_RAW,
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMPUTE_PIPELINE_STATE_DESC,
    D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, D3D12_DESCRIPTOR_RANGE,
    D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND, D3D12_DESCRIPTOR_RANGE_TYPE_UAV, D3D12_FENCE_FLAG_NONE,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_READBACK,
    D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
    D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATES,
    D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_ROOT_CONSTANTS, D3D12_ROOT_DESCRIPTOR_TABLE,
    D3D12_ROOT_PARAMETER, D3D12_ROOT_PARAMETER_0, D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
    D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE, D3D12_ROOT_SIGNATURE_DESC,
    D3D12_ROOT_SIGNATURE_FLAG_NONE, D3D12_SHADER_BYTECODE, D3D12_SHADER_VISIBILITY_ALL,
    D3D12_UAV_DIMENSION_BUFFER, D3D12_UNORDERED_ACCESS_VIEW_DESC,
    D3D12_UNORDERED_ACCESS_VIEW_DESC_0, D3D12SerializeRootSignature, ID3D12CommandAllocator,
    ID3D12CommandList, ID3D12CommandQueue, ID3D12DescriptorHeap, ID3D12Fence,
    ID3D12GraphicsCommandList, ID3D12PipelineState, ID3D12Resource, ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::Interface;

use super::context::{Halt, alive, step};
use super::dxc;
use super::heap_common::buffer_desc;
use crate::device::{GpuDevice, OwnedEvent};

const WAIT_MS: u32 = 10_000;
/// Size of the buffer behind a placeholder slot. The shader never reads or writes it.
const PLACEHOLDER_BYTES: u64 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotKind {
    /// Bound to a dummy buffer the shader does not access.
    Placeholder,
    /// The buffer read back after the dispatch.
    Output,
}

/// One UAV in the descriptor table, as the shader declares it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UavSlot {
    pub register: u32,
    pub space: u32,
    pub kind: SlotKind,
}

pub(crate) struct Job<'a> {
    pub dxil: &'a [u8],
    pub slots: &'a [UavSlot],
    /// Bytes of the output buffer (a multiple of 4). Exactly one slot must be `Output`.
    pub output_bytes: u64,
    /// 32-bit values bound at `b0`, space 0; empty for none.
    pub root_constants: &'a [u32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunError {
    /// `CreateComputePipelineState` failed while the device was still alive.
    Pipeline(i32),
    /// The run stopped before anything was submitted, or after the GPU had finished.
    Halt(Halt),
    /// The run stopped after submission with the GPU possibly still executing the dispatch.
    /// `run_once` has leaked its own resources; a caller must leak whatever the shader reads
    /// or writes (buffers it created and addressed by GPU virtual address, for instance) and
    /// the device those leaked objects reference (the AGS probe's device, for instance).
    Busy(Halt),
}

impl RunError {
    pub(crate) fn gpu_may_be_busy(&self) -> bool {
        matches!(self, RunError::Busy(_))
    }
}

impl From<Halt> for RunError {
    fn from(halt: Halt) -> Self {
        RunError::Halt(halt)
    }
}

fn heap_props(
    heap_type: windows::Win32::Graphics::Direct3D12::D3D12_HEAP_TYPE,
) -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    }
}

pub(super) fn create_buffer(
    dev: &GpuDevice,
    stage: &'static str,
    heap_type: windows::Win32::Graphics::Direct3D12::D3D12_HEAP_TYPE,
    bytes: u64,
    allow_uav: bool,
    state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource, Halt> {
    let props = heap_props(heap_type);
    let mut desc = buffer_desc(bytes);
    if allow_uav {
        desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    }
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: the properties, description and out slot outlive the call; the device is live.
    step(dev, stage, unsafe {
        dev.device.CreateCommittedResource(
            &props,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            state,
            None,
            &mut resource,
        )
    })?;
    resource.ok_or(Halt::Failed {
        stage,
        hresult: E_POINTER.0,
    })
}

fn root_signature(dev: &GpuDevice, job: &Job<'_>) -> Result<ID3D12RootSignature, Halt> {
    let ranges: Vec<D3D12_DESCRIPTOR_RANGE> = job
        .slots
        .iter()
        .map(|slot| D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
            NumDescriptors: 1,
            BaseShaderRegister: slot.register,
            RegisterSpace: slot.space,
            OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
        })
        .collect();
    let mut parameters = vec![D3D12_ROOT_PARAMETER {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                NumDescriptorRanges: ranges.len() as u32,
                pDescriptorRanges: ranges.as_ptr(),
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }];
    if !job.root_constants.is_empty() {
        parameters.push(D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: job.root_constants.len() as u32,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        });
    }
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: parameters.len() as u32,
        pParameters: parameters.as_ptr(),
        NumStaticSamplers: 0,
        pStaticSamplers: std::ptr::null(),
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };
    let mut blob = None;
    let mut errors = None;
    // SAFETY: `desc` and the arrays it points at (`parameters`, `ranges`) outlive the call;
    // both blob slots are valid out slots.
    let serialized = unsafe {
        D3D12SerializeRootSignature(
            &desc,
            D3D_ROOT_SIGNATURE_VERSION_1_0,
            &mut blob,
            Some(&mut errors),
        )
    };
    step(dev, "serialize_root_signature", serialized)?;
    let blob = blob.ok_or(Halt::Failed {
        stage: "serialize_root_signature",
        hresult: E_POINTER.0,
    })?;
    let bytes = serialized_bytes(&blob);
    // SAFETY: `bytes` is a serialized root signature produced above; the device is live.
    step(dev, "create_root_signature", unsafe {
        dev.device.CreateRootSignature(0, bytes)
    })
}

/// The serialized root signature; empty when the runtime returned no buffer.
/// `D3D12SerializeRootSignature` hands back an `ID3DBlob`, a different interface from DXC's
/// `IDxcBlob`.
fn serialized_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: `blob` is live for the borrow, and its pointer is valid for `GetBufferSize` bytes
    // for at least that long, which bounds the returned slice.
    unsafe { dxc::blob_slice(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) }
}

fn pipeline(
    dev: &GpuDevice,
    root: &ID3D12RootSignature,
    dxil: &[u8],
) -> Result<ID3D12PipelineState, RunError> {
    alive(dev)?;
    let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        pRootSignature: ManuallyDrop::new(Some(root.clone())),
        CS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: dxil.as_ptr().cast(),
            BytecodeLength: dxil.len(),
        },
        ..Default::default()
    };
    // SAFETY: `desc` and the DXIL bytes it points at outlive the call; the device is live.
    let result = unsafe {
        dev.device
            .CreateComputePipelineState::<ID3D12PipelineState>(&desc)
    };
    // SAFETY: the call has returned, so nothing reads the descriptor; its nested `ManuallyDrop`
    // root signature is the descriptor's only owner, and dropping it here keeps the cloned COM
    // reference balanced.
    unsafe { ManuallyDrop::drop(&mut desc.pRootSignature) };
    match result {
        Ok(state) => Ok(state),
        Err(e) => {
            alive(dev)?;
            Err(RunError::Pipeline(e.code().0))
        }
    }
}

fn raw_uav(buffer_bytes: u64) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV {
                FirstElement: 0,
                NumElements: (buffer_bytes / 4) as u32,
                StructureByteStride: 0,
                CounterOffsetInBytes: 0,
                Flags: D3D12_BUFFER_UAV_FLAG_RAW,
            },
        },
    }
}

/// Everything one dispatch uses. Leaked whole if the GPU may still be running it.
struct Work {
    root_signature: ID3D12RootSignature,
    pipeline_state: ID3D12PipelineState,
    heap: ID3D12DescriptorHeap,
    _placeholder: Option<ID3D12Resource>,
    output: ID3D12Resource,
    readback: ID3D12Resource,
    _allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    event: OwnedEvent,
}

fn build(dev: &GpuDevice, job: &Job<'_>) -> Result<Work, RunError> {
    let root = root_signature(dev, job)?;
    let pso = pipeline(dev, &root, job.dxil)?;

    let heap_desc = D3D12_DESCRIPTOR_HEAP_DESC {
        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        NumDescriptors: job.slots.len() as u32,
        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
        NodeMask: 0,
    };
    // SAFETY: `heap_desc` outlives the call and the device is live.
    let heap: ID3D12DescriptorHeap = step(dev, "create_descriptor_heap", unsafe {
        dev.device.CreateDescriptorHeap(&heap_desc)
    })?;

    let uses_placeholder = job.slots.iter().any(|s| s.kind == SlotKind::Placeholder);
    let placeholder = if uses_placeholder {
        Some(create_buffer(
            dev,
            "create_placeholder_buffer",
            D3D12_HEAP_TYPE_DEFAULT,
            PLACEHOLDER_BYTES,
            true,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )?)
    } else {
        None
    };
    let output = create_buffer(
        dev,
        "create_output_buffer",
        D3D12_HEAP_TYPE_DEFAULT,
        job.output_bytes,
        true,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    )?;
    let readback = create_buffer(
        dev,
        "create_readback_buffer",
        D3D12_HEAP_TYPE_READBACK,
        job.output_bytes,
        false,
        D3D12_RESOURCE_STATE_COPY_DEST,
    )?;

    // SAFETY: the device is live; the type is a plain value.
    let increment = unsafe {
        dev.device
            .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
    } as usize;
    // SAFETY: the heap is live; the call only returns a handle value.
    let mut cpu = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
    for slot in job.slots {
        let (resource, bytes) = match (slot.kind, &placeholder) {
            (SlotKind::Output, _) => (&output, job.output_bytes),
            (SlotKind::Placeholder, Some(buffer)) => (buffer, PLACEHOLDER_BYTES),
            (SlotKind::Placeholder, None) => {
                return Err(RunError::Halt(Halt::Failed {
                    stage: "placeholder_missing",
                    hresult: E_POINTER.0,
                }));
            }
        };
        let view = raw_uav(bytes);
        // SAFETY: `resource` is a live buffer with ALLOW_UNORDERED_ACCESS of at least `bytes`
        // bytes; `view` outlives the call; `cpu` is a slot inside the heap's descriptor range,
        // since there is one descriptor per slot.
        unsafe {
            dev.device.CreateUnorderedAccessView(
                resource,
                None::<&ID3D12Resource>,
                Some(&view),
                cpu,
            );
        }
        cpu.ptr += increment;
    }
    alive(dev)?;

    let queue_desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: `queue_desc` outlives the call and the device is live.
    let queue: ID3D12CommandQueue = step(dev, "create_queue", unsafe {
        dev.device.CreateCommandQueue(&queue_desc)
    })?;
    // SAFETY: the device is live and the list type is a plain value.
    let allocator: ID3D12CommandAllocator = step(dev, "create_allocator", unsafe {
        dev.device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
    })?;
    // SAFETY: the allocator is live and matches the list type; the initial pipeline state is
    // live. The list starts in the recording state.
    let list: ID3D12GraphicsCommandList = step(dev, "create_list", unsafe {
        dev.device
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, &pso)
    })?;
    // SAFETY: the device is live; the arguments are plain values.
    let fence: ID3D12Fence = step(dev, "create_fence", unsafe {
        dev.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)
    })?;
    let event = step(dev, "create_event", OwnedEvent::new())?;

    Ok(Work {
        root_signature: root,
        pipeline_state: pso,
        heap,
        _placeholder: placeholder,
        output,
        readback,
        _allocator: allocator,
        list,
        queue,
        fence,
        event,
    })
}

fn resource_barrier(
    list: &ID3D12GraphicsCommandList,
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) {
    let mut barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(resource.clone())),
                Subresource:
                    windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    };
    // SAFETY: the list is recording and the barrier names a live resource moving from `before`
    // to the state the recorded work next needs.
    unsafe { list.ResourceBarrier(std::slice::from_ref(&barrier)) };
    // SAFETY: the call has returned, so nothing reads the barrier; its nested `ManuallyDrop`
    // resource field is the barrier's only owner, and releasing it here keeps the cloned COM
    // reference balanced.
    unsafe {
        let transition = &mut *barrier.Anonymous.Transition;
        ManuallyDrop::drop(&mut transition.pResource);
    }
}

/// Records, submits and waits. `Err((error, true))` means the GPU may still be running the work.
fn execute(dev: &GpuDevice, work: &Work, job: &Job<'_>) -> Result<(), (RunError, bool)> {
    let idle = |halt: Halt| (RunError::Halt(halt), false);
    // SAFETY: the list is recording; the root signature, pipeline and heap it names are live
    // fields of `work`; the descriptor table starts at the heap's GPU start.
    unsafe {
        work.list.SetComputeRootSignature(&work.root_signature);
        work.list.SetPipelineState(&work.pipeline_state);
        work.list.SetDescriptorHeaps(&[Some(work.heap.clone())]);
        work.list
            .SetComputeRootDescriptorTable(0, work.heap.GetGPUDescriptorHandleForHeapStart());
        if !job.root_constants.is_empty() {
            work.list.SetComputeRoot32BitConstants(
                1,
                job.root_constants.len() as u32,
                job.root_constants.as_ptr().cast(),
                0,
            );
        }
        work.list.Dispatch(1, 1, 1);
    }
    resource_barrier(
        &work.list,
        &work.output,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
    );
    // SAFETY: the list is recording; `work.output` is live and was transitioned to COPY_SOURCE
    // above; `readback` was created in COPY_DEST. Both are buffers of at least `output_bytes`
    // bytes.
    unsafe {
        work.list
            .CopyBufferRegion(&work.readback, 0, &work.output, 0, job.output_bytes);
    }
    // SAFETY: the list is in the recording state.
    step(dev, "close_list", unsafe { work.list.Close() }).map_err(idle)?;
    let list = step(dev, "cast_list", work.list.cast::<ID3D12CommandList>()).map_err(idle)?;
    // SAFETY: `fence` and `event.0` are live. This is the last fallible step before submission,
    // so if it fails nothing was submitted and the whole `Work` (including the event guard) may
    // be dropped; every failure after submission reports `gpu_busy` and leaks it instead. No
    // fault seam makes `Signal`, `SetEventOnCompletion` or `WaitForSingleObject` fail, so this
    // ordering is the only testable guarantee.
    step(dev, "set_event", unsafe {
        work.fence.SetEventOnCompletion(1, work.event.0)
    })
    .map_err(idle)?;

    // SAFETY: the list is closed and everything it references is live. After this point a
    // failure reports `gpu_busy`, and the caller leaks the whole `Work`.
    unsafe { work.queue.ExecuteCommandLists(&[Some(list)]) };
    // SAFETY: `queue` and `fence` are live.
    if let Err(e) = unsafe { work.queue.Signal(&work.fence, 1) } {
        let halt = alive(dev).err().unwrap_or(Halt::Failed {
            stage: "signal",
            hresult: e.code().0,
        });
        return Err((RunError::Halt(halt), true));
    }
    // SAFETY: `event.0` is a valid event handle owned by `work`.
    let wait = unsafe { WaitForSingleObject(work.event.0, WAIT_MS) };
    if wait != WAIT_OBJECT_0 {
        let halt = alive(dev).err().unwrap_or(Halt::Failed {
            stage: "dispatch_wait",
            hresult: windows::core::HRESULT::from_win32(wait.0).0,
        });
        return Err((RunError::Halt(halt), true));
    }
    alive(dev).map_err(|halt| (RunError::Halt(halt), false))
}

fn read_back(dev: &GpuDevice, work: &Work, bytes: u64) -> Result<Vec<u8>, Halt> {
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; the read range defaults to the whole buffer.
    step(dev, "map_readback", unsafe {
        work.readback.Map(0, None, Some(&mut mapped))
    })?;
    // SAFETY: Map succeeded, so `mapped` points at `bytes` readable bytes until the Unmap
    // below; the fence was waited on, so the GPU copy has completed.
    let data = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), bytes as usize) }.to_vec();
    // SAFETY: the resource is mapped (above) and the slice is not used past this point.
    unsafe { work.readback.Unmap(0, None) };
    Ok(data)
}

/// Runs the job once (one group) and returns the output buffer's bytes.
pub(crate) fn run_once(dev: &GpuDevice, job: &Job<'_>) -> Result<Vec<u8>, RunError> {
    let work = build(dev, job)?;
    if let Err((error, gpu_busy)) = execute(dev, &work, job) {
        if gpu_busy {
            std::mem::forget(work);
            if let RunError::Halt(halt) = error {
                return Err(RunError::Busy(halt));
            }
        }
        return Err(error);
    }
    Ok(read_back(dev, &work, job.output_bytes)?)
}

#[cfg(test)]
mod tests {
    use emax_core::switches::TestAdapter;

    use super::*;
    use crate::device::create_device;
    use crate::probe::context::test_tool_dirs;
    use crate::probe::dxc;

    /// Compiles `source` with the DLLs staged by `cargo xtask probe --stage-tests`.
    fn compile_staged(source: &str) -> Vec<u8> {
        let dirs = test_tool_dirs();
        dxc::compile(source, "main", "cs_6_0", &[], &[], dirs.dlls.as_deref()).expect("compile")
    }

    #[test]
    fn only_a_busy_error_says_the_gpu_may_still_be_running() {
        let halt = Halt::Failed {
            stage: "x",
            hresult: 1,
        };
        assert!(RunError::Busy(halt).gpu_may_be_busy());
        assert!(!RunError::Halt(halt).gpu_may_be_busy());
        assert!(!RunError::Pipeline(1).gpu_may_be_busy());
    }

    const STORE_42: &str = "RWByteAddressBuffer o : register(u0);\n\
        [numthreads(1,1,1)] void main() { o.Store(0, 42u); }\n";

    #[test]
    #[ignore = "needs fetch-sdks and cargo xtask probe --stage-tests"]
    fn a_trivial_shader_runs_once_and_reads_back_on_warp() {
        let dxil = compile_staged(STORE_42);
        let dev = create_device(TestAdapter::Warp).expect("warp device");
        let slots = [UavSlot {
            register: 0,
            space: 0,
            kind: SlotKind::Output,
        }];
        let job = Job {
            dxil: &dxil,
            slots: &slots,
            output_bytes: 16,
            root_constants: &[],
        };
        let bytes = run_once(&dev, &job).expect("dispatch");
        assert_eq!(
            u32::from_le_bytes(bytes[..4].try_into().expect("4 bytes")),
            42
        );
    }

    #[test]
    #[ignore = "needs fetch-sdks and cargo xtask probe --stage-tests"]
    fn root_constants_reach_the_shader_on_warp() {
        let source = "RWByteAddressBuffer o : register(u0);\n\
            cbuffer C : register(b0) { uint a; uint b; };\n\
            [numthreads(1,1,1)] void main() { o.Store(0, a + b); }\n";
        let dxil = compile_staged(source);
        let dev = create_device(TestAdapter::Warp).expect("warp device");
        let slots = [UavSlot {
            register: 0,
            space: 0,
            kind: SlotKind::Output,
        }];
        let job = Job {
            dxil: &dxil,
            slots: &slots,
            output_bytes: 16,
            root_constants: &[40, 2],
        };
        let bytes = run_once(&dev, &job).expect("dispatch");
        assert_eq!(
            u32::from_le_bytes(bytes[..4].try_into().expect("4 bytes")),
            42
        );
    }

    #[test]
    fn garbage_dxil_is_a_pipeline_error_not_a_halt() {
        let dev = create_device(TestAdapter::Warp).expect("warp device");
        let slots = [UavSlot {
            register: 0,
            space: 0,
            kind: SlotKind::Output,
        }];
        let job = Job {
            dxil: b"not a shader",
            slots: &slots,
            output_bytes: 16,
            root_constants: &[],
        };
        assert!(matches!(run_once(&dev, &job), Err(RunError::Pipeline(_))));
    }
}
