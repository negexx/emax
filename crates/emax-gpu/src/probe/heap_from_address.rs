//! Probe 1: how large an `OpenExistingHeapFromAddress` heap over `VirtualAlloc` memory can be.

use windows::Win32::Graphics::Direct3D12::{ID3D12Device3, ID3D12Heap};

use super::context::ProbeContext;
use super::heap_common::{HeapSource, MIB, run_heap_probe};
use super::memory::{MappedView, VirtualRegion};
use super::outcome::{ProbeName, ProbeOutcome, conclude};
use crate::error::GpuError;

pub(super) struct AddressSource;

impl HeapSource for AddressSource {
    type Backing = VirtualRegion;

    fn create(bytes: usize) -> Result<VirtualRegion, GpuError> {
        VirtualRegion::commit(bytes)
    }

    const FINAL_HEAP_AT_MAX: bool = true;

    fn open_raw(
        device: &ID3D12Device3,
        backing: &VirtualRegion,
    ) -> windows::core::Result<ID3D12Heap> {
        // SAFETY: `backing.address()` is the base of a committed read-write `VirtualAlloc`
        // region. `OpenHeap` owns `backing`, and `release_in_order` drops `heap` before
        // `backing` (field order, then `Drop::drop`), so the region stays committed for the
        // heap's whole life. The call takes no size: the heap covers the whole region.
        unsafe { device.OpenExistingHeapFromAddress::<ID3D12Heap>(backing.address()) }
    }

    fn view(backing: &VirtualRegion) -> MappedView<'_> {
        backing.mapped_view()
    }
}

pub(super) fn run(ctx: &ProbeContext) -> Result<ProbeOutcome, GpuError> {
    let dev = ctx.device()?;
    let ceiling = ctx.max_search_bytes.unwrap_or(u64::MAX).min(4096 * MIB);
    let mut measurements = Vec::new();
    let result = run_heap_probe::<AddressSource>(ctx, &dev, ceiling, &mut measurements);
    Ok(conclude(
        ProbeName::HeapFromAddress,
        ctx.debug_layer,
        measurements,
        result,
    ))
}
