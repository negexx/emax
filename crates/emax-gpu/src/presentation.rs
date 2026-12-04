//! Recording generated clears through the submission spine and reading them back.
//!
//! [`ClearTarget`] owns a render target and its RTV heap; [`submit_clear`] records one clear
//! into it, optionally copies the result into a staging [`Readback`], and hands an owning bundle
//! to [`Spine::retire`] at the accepted submission's value on the direct queue. That hold is
//! independent of the caller: dropping the target, the readback or the returned ticket never
//! frees memory an accepted submission may still use.

#[cfg(test)]
mod tests;
#[cfg(feature = "presentation-smoke")]
pub(crate) mod windowed;

#[cfg(any(test, feature = "synthetic-replay"))]
use std::ffi::c_void;
use std::mem::ManuallyDrop;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(any(test, feature = "synthetic-replay"))]
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
    D3D12_DESCRIPTOR_HEAP_TYPE_RTV, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RESOURCE_BARRIER,
    D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
    D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATES,
    D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    ID3D12DescriptorHeap, ID3D12Resource,
};
#[cfg(any(test, feature = "synthetic-replay"))]
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_READBACK,
    D3D12_RANGE, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    D3D12_TEXTURE_LAYOUT_UNKNOWN,
};
#[cfg(any(test, feature = "synthetic-replay"))]
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
#[cfg(any(test, feature = "synthetic-replay"))]
use windows::core::Error;

use crate::device::GpuDevice;
use crate::error::GpuError;
use crate::ownership::{QUEUES, QueueKind};
use crate::submit::{CommandRecorder, Item, Spine, SubmissionTicket};

/// A render target and the RTV heap that describes it.
pub(crate) struct ClearTarget {
    resource: ID3D12Resource,
    rtv_heap: ID3D12DescriptorHeap,
    rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
    #[cfg(test)]
    witness: BundleWitness,
}

impl ClearTarget {
    pub(crate) fn new(device: &GpuDevice, resource: ID3D12Resource) -> Result<Self, GpuError> {
        let desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            NumDescriptors: 1,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        };
        // SAFETY: `desc` outlives the call and the device is live.
        let rtv_heap: ID3D12DescriptorHeap =
            unsafe { device.device.CreateDescriptorHeap(&desc) }.map_err(GpuError::CreateDevice)?;
        // SAFETY: the heap is live and holds one RTV descriptor.
        let rtv = unsafe { rtv_heap.GetCPUDescriptorHandleForHeapStart() };
        // SAFETY: `resource` is a live texture whose format the null view description inherits,
        // and `rtv` is a writable descriptor inside `rtv_heap`.
        unsafe { device.device.CreateRenderTargetView(&resource, None, rtv) };
        Ok(Self {
            resource,
            rtv_heap,
            rtv,
            #[cfg(test)]
            witness: BundleWitness::default(),
        })
    }

    #[cfg(any(test, feature = "synthetic-replay"))]
    pub(crate) fn desc(&self) -> D3D12_RESOURCE_DESC {
        // SAFETY: the resource is live; the call only writes its description.
        unsafe { self.resource.GetDesc() }
    }

    /// Creates a default-heap, single-mip, single-sample RGBA8 render target resting in
    /// `COMMON`, with no optimized clear value.
    #[cfg(any(test, feature = "synthetic-replay"))]
    pub(crate) fn offscreen_rgba8(
        device: &GpuDevice,
        width: u32,
        height: u32,
    ) -> Result<Self, GpuError> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: the heap properties, the description and the out slot outlive the call, the
        // device is live, and a render target passes no optimized clear value.
        unsafe {
            device.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut resource,
            )
        }
        .map_err(GpuError::CreateDevice)?;
        let resource =
            resource.ok_or_else(|| GpuError::CreateDevice(Error::from_hresult(E_POINTER)))?;
        Self::new(device, resource)
    }

    #[cfg(test)]
    pub(crate) fn drop_witness(&self) -> BundleWitness {
        self.witness.clone()
    }
}

/// A readback staging buffer and the device-provided copy layout of the texture it receives.
///
/// The type is nameable in every presentation build because `submit_clear` names it, but only
/// the test and synthetic-replay builds can allocate or map one.
pub(crate) struct Readback {
    #[cfg(any(test, feature = "synthetic-replay"))]
    staging: ID3D12Resource,
    #[cfg(any(test, feature = "synthetic-replay"))]
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    #[cfg(any(test, feature = "synthetic-replay"))]
    row_count: u32,
    #[cfg(any(test, feature = "synthetic-replay"))]
    row_size: u64,
    #[cfg(any(test, feature = "synthetic-replay"))]
    total_bytes: u64,
}

#[cfg(any(test, feature = "synthetic-replay"))]
impl Readback {
    /// Creates a staging buffer for subresource 0 of `desc`, with the footprint the device
    /// reports for it.
    pub(crate) fn new(device: &GpuDevice, desc: &D3D12_RESOURCE_DESC) -> Result<Self, GpuError> {
        let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut row_count = 0u32;
        let mut row_size = 0u64;
        let mut total_bytes = 0u64;
        // SAFETY: every out pointer refers to a live local for the whole call, `desc` is live,
        // and only subresource 0 is queried.
        unsafe {
            device.device.GetCopyableFootprints(
                desc,
                0,
                1,
                0,
                Some(&mut footprint),
                Some(&mut row_count),
                Some(&mut row_size),
                Some(&mut total_bytes),
            );
        }
        if total_bytes == 0 || row_count == 0 || row_size == 0 {
            return Err(GpuError::Unsupported("a readback of an empty texture"));
        }
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
            ..Default::default()
        };
        let buffer = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: total_bytes,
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
        let mut staging: Option<ID3D12Resource> = None;
        // SAFETY: the heap properties, the buffer description and the out slot outlive the call,
        // the device is live, and a buffer passes no optimized clear value.
        unsafe {
            device.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &buffer,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut staging,
            )
        }
        .map_err(GpuError::CreateDevice)?;
        let staging =
            staging.ok_or_else(|| GpuError::CreateDevice(Error::from_hresult(E_POINTER)))?;
        Ok(Self {
            staging,
            footprint,
            row_count,
            row_size,
            total_bytes,
        })
    }

    #[cfg(test)]
    pub(crate) fn footprint(&self) -> D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        self.footprint
    }

    #[cfg(test)]
    pub(crate) fn row_count(&self) -> u32 {
        self.row_count
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Every four-byte RGBA texel of subresource 0, row by row, read through the device-provided
    /// footprint: each row starts at the footprint's offset plus its pitch.
    ///
    /// The copy must have completed and the texture must use a four-byte RGBA format.
    pub(crate) fn pixels(&self) -> Result<Vec<[u8; 4]>, GpuError> {
        if !self.row_size.is_multiple_of(4)
            || self.row_size > u64::from(self.footprint.Footprint.RowPitch)
        {
            return Err(GpuError::Unsupported("a four-byte RGBA readback row"));
        }
        let row_bytes = usize::try_from(self.row_size)
            .map_err(|_| GpuError::Unsupported("a readback row that fits the CPU address space"))?;
        let row_pitch = self.footprint.Footprint.RowPitch as usize;
        let offset = usize::try_from(self.footprint.Offset).map_err(|_| {
            GpuError::Unsupported("a readback offset that fits the CPU address space")
        })?;
        let total_bytes = usize::try_from(self.total_bytes)
            .map_err(|_| GpuError::Unsupported("a readback that fits the CPU address space"))?;
        let range = D3D12_RANGE {
            Begin: 0,
            End: total_bytes,
        };
        let mut mapped: *mut c_void = std::ptr::null_mut();
        // SAFETY: subresource 0 is the only one, `range` covers the whole staging allocation and
        // `mapped` is a valid out slot.
        unsafe { self.staging.Map(0, Some(&range), Some(&mut mapped)) }
            .map_err(GpuError::Memory)?;
        let _unmap = UnmapOnDrop(&self.staging);
        if mapped.is_null() {
            return Err(GpuError::Memory(Error::from_hresult(E_POINTER)));
        }
        // SAFETY: Map succeeded with `range` covering `total_bytes`, so `mapped` points at that
        // many readable bytes for as long as the mapping lasts; `_unmap` releases it on return.
        let bytes = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), total_bytes) };
        let rows = self.row_count as usize;
        let mut pixels = Vec::with_capacity((row_bytes / 4) * rows);
        for row in 0..rows {
            let start = offset + row * row_pitch;
            let pixels_in_row = bytes
                .get(start..)
                .and_then(|row| row.get(..row_bytes))
                .ok_or(GpuError::Unsupported("a footprint that covers every row"))?;
            for texel in pixels_in_row.as_chunks::<4>().0 {
                pixels.push([texel[0], texel[1], texel[2], texel[3]]);
            }
        }
        Ok(pixels)
    }
}

/// Unmaps a staging resource when the read ends, including on an early return.
#[cfg(any(test, feature = "synthetic-replay"))]
struct UnmapOnDrop<'a>(&'a ID3D12Resource);

#[cfg(any(test, feature = "synthetic-replay"))]
impl Drop for UnmapOnDrop<'_> {
    fn drop(&mut self) {
        let no_writes = D3D12_RANGE { Begin: 0, End: 0 };
        // SAFETY: the staging resource is a readback buffer that is read-only for the CPU, so no
        // bytes were written through the mapping; the empty written range is exactly the D3D12
        // contract for "no bytes written", and the mapping is no longer read past this point.
        unsafe { self.0.Unmap(0, Some(&no_writes)) };
    }
}

/// The resource bundle one accepted clear keeps alive until its direct-fence value passes.
struct ClearResources {
    #[expect(
        dead_code,
        reason = "the field keeps the render target alive until the clear retires"
    )]
    target: ID3D12Resource,
    #[expect(
        dead_code,
        reason = "the field keeps the RTV heap alive until the clear retires"
    )]
    rtv_heap: ID3D12DescriptorHeap,
    #[expect(
        dead_code,
        reason = "the field keeps any readback staging alive until the clear retires"
    )]
    readback: Option<ReadbackHold>,
    #[cfg(test)]
    witness: BundleWitness,
}

#[cfg(test)]
impl Drop for ClearResources {
    fn drop(&mut self) {
        self.witness.record_drop();
    }
}

/// A readback staging buffer and its footprint, owned by the recording and by the bundle.
struct ReadbackHold {
    staging: ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
}

/// The target, its RTV and any readback copy the recording closure uses, plus the heap that
/// keeps the descriptor valid until the recording closes.
struct ClearRecording {
    target: ID3D12Resource,
    rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
    #[expect(
        dead_code,
        reason = "the field keeps the RTV descriptor heap alive while the clear records"
    )]
    rtv_heap: ID3D12DescriptorHeap,
    readback: Option<ReadbackHold>,
}

#[cfg(any(test, feature = "synthetic-replay"))]
fn readback_hold(readback: Option<&Readback>) -> Option<ReadbackHold> {
    readback.map(|readback| ReadbackHold {
        staging: readback.staging.clone(),
        footprint: readback.footprint,
    })
}

/// A build without readback mapping cannot construct a [`Readback`], so no accepted clear
/// carries a staging hold.
#[cfg(not(any(test, feature = "synthetic-replay")))]
fn readback_hold(_readback: Option<&Readback>) -> Option<ReadbackHold> {
    None
}

/// Records one clear into `target` on the direct queue and returns its submission ticket.
///
/// The clear transitions from `resting` to the render-target state, clears `color`, and returns
/// to `resting`; with a readback it visits the copy-source state and copies the cleared
/// subresource into the staging buffer first. The accepted submission retires its resources at
/// the ticket's own direct-fence value.
pub(crate) fn submit_clear(
    spine: &Spine,
    target: &ClearTarget,
    color: [f32; 4],
    resting: D3D12_RESOURCE_STATES,
    readback: Option<&Readback>,
) -> Result<SubmissionTicket, GpuError> {
    let resources = ClearResources {
        target: target.resource.clone(),
        rtv_heap: target.rtv_heap.clone(),
        readback: readback_hold(readback),
        #[cfg(test)]
        witness: target.witness.clone(),
    };
    let recording = ClearRecording {
        target: target.resource.clone(),
        rtv: target.rtv,
        rtv_heap: target.rtv_heap.clone(),
        readback: readback_hold(readback),
    };
    let recorded = spine.recorder().record(
        QueueKind::Direct,
        Box::new(move |list| record_clear(list, &recording, color, resting)),
    );
    // A build without readback mapping cannot construct a `Readback`, so no clear carries a
    // staging copy and nothing is declared.
    #[cfg(any(test, feature = "synthetic-replay"))]
    let readback_bytes = readback.map_or(0, |readback| readback.total_bytes);
    #[cfg(not(any(test, feature = "synthetic-replay")))]
    let readback_bytes = 0;
    let mut items = vec![Item::Lists(vec![recorded])];
    if readback.is_some() {
        items.push(Item::CopyBytes(readback_bytes));
    }
    let ticket = spine.submit(QueueKind::Direct, items)?;
    let id = ticket.id();
    let mut last_use = [0; QUEUES];
    last_use[id.queue as usize] = id.value;
    spine.retire(Box::new(resources), last_use);
    Ok(ticket)
}

fn record_clear(
    recorder: &CommandRecorder<'_>,
    resources: &ClearRecording,
    color: [f32; 4],
    resting: D3D12_RESOURCE_STATES,
) -> Result<(), GpuError> {
    transition(
        recorder,
        &resources.target,
        resting,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
    );
    // SAFETY: the list is recording, the target is in the render-target state, `rtv` names a
    // live descriptor in the retained heap, and a null rect list clears the whole view.
    unsafe { recorder.ClearRenderTargetView(resources.rtv, &color, None) };
    match &resources.readback {
        Some(readback) => {
            transition(
                recorder,
                &resources.target,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
            copy_to_readback(recorder, &resources.target, readback);
            transition(
                recorder,
                &resources.target,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                resting,
            );
        }
        None => transition(
            recorder,
            &resources.target,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            resting,
        ),
    }
    Ok(())
}

fn transition(
    recorder: &CommandRecorder<'_>,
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
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    };
    // SAFETY: the list is recording and the barrier names a live resource moving from `before`
    // to the state the recorded work next needs.
    unsafe { recorder.ResourceBarrier(std::slice::from_ref(&barrier)) };
    // SAFETY: the call has returned, so nothing reads the barrier; its nested `ManuallyDrop`
    // resource field is the barrier's only owner, and releasing it here keeps the cloned COM
    // reference balanced.
    unsafe {
        let transition = &mut *barrier.Anonymous.Transition;
        ManuallyDrop::drop(&mut transition.pResource);
    }
}

fn copy_to_readback(
    recorder: &CommandRecorder<'_>,
    source: &ID3D12Resource,
    readback: &ReadbackHold,
) {
    let mut dst = D3D12_TEXTURE_COPY_LOCATION {
        pResource: ManuallyDrop::new(Some(readback.staging.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: readback.footprint,
        },
    };
    let mut src = D3D12_TEXTURE_COPY_LOCATION {
        pResource: ManuallyDrop::new(Some(source.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    };
    // SAFETY: both resources are live, the source is in the copy-source state, the staging
    // buffer is in the copy-dest state, the footprint came from the device for this texture, and
    // a null box copies the whole subresource.
    unsafe { recorder.CopyTextureRegion(&dst, 0, 0, 0, &src, None) };
    // SAFETY: the call has returned, so nothing reads the locations; their nested `ManuallyDrop`
    // resource fields are the only owners of the clones, and releasing them here keeps the COM
    // references balanced.
    unsafe {
        ManuallyDrop::drop(&mut dst.pResource);
        ManuallyDrop::drop(&mut src.pResource);
    }
}

/// Test-only count of the resource bundles that reach their drop. A feature build carries no
/// witness at all.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct BundleWitness(Arc<AtomicUsize>);

#[cfg(test)]
impl BundleWitness {
    pub(crate) fn drops(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    fn record_drop(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
