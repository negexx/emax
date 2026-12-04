//! Probe 2: the same search over pagefile-backed sections and
//! `OpenExistingHeapFromFileMapping`, plus whether a `SEC_RESERVE` section is accepted.
//!
//! Opened file-mapping heaps leak about their size in commit charge until reboot, so this
//! probe never searches above 256 MiB, and `--stress` adds nothing to it.

use windows::Win32::Graphics::Direct3D12::{ID3D12Device3, ID3D12Heap};
use windows::core::Interface;

use super::context::{Halt, ProbeContext, alive};
use super::heap_common::{HeapSource, MIB, run_heap_probe, try_open_once};
use super::memory::{MappedView, PagefileMapping};
use super::outcome::{MeasuredValue, Measurements, ProbeName, ProbeOutcome, Record, conclude};
use crate::device::GpuDevice;
use crate::error::GpuError;

/// Largest heap the file-mapping search ever tries, with or without stress. Opened
/// file-mapping heaps were measured to leave roughly their size in commit charge behind after
/// the process exits, until reboot, so no mode searches larger.
const SEARCH_CEILING: u64 = 256 * MIB;
const STRESS_SKIPPED_REASON: &str = "file-mapping heaps leak commit until reboot";
const SEC_RESERVE_TRIAL_BYTES: u64 = 64 * MIB;

fn search_ceiling(ctx: &ProbeContext) -> u64 {
    ctx.max_search_bytes
        .map_or(SEARCH_CEILING, |ceiling| ceiling.min(SEARCH_CEILING))
}

/// Stress would add a full-size search and copy; file-mapping heaps don't get one.
fn stress_skipped_reason(ctx: &ProbeContext) -> Option<&'static str> {
    ctx.stress.then_some(STRESS_SKIPPED_REASON)
}

fn open_mapping(
    device: &ID3D12Device3,
    backing: &PagefileMapping,
) -> windows::core::Result<ID3D12Heap> {
    // SAFETY: `backing.handle()` is a live section handle that the caller keeps open until
    // the returned heap is released.
    unsafe { device.OpenExistingHeapFromFileMapping::<ID3D12Heap>(backing.handle()) }
}

/// `SEC_COMMIT` section with its CPU view mapped: the copy can be verified.
pub(super) struct CommittedMappingSource;

impl HeapSource for CommittedMappingSource {
    type Backing = PagefileMapping;
    const FINAL_HEAP_AT_MAX: bool = false;

    fn create(bytes: usize) -> Result<PagefileMapping, GpuError> {
        PagefileMapping::create(bytes, true)
    }

    fn open_raw(
        device: &ID3D12Device3,
        backing: &PagefileMapping,
    ) -> windows::core::Result<ID3D12Heap> {
        open_mapping(device, backing)
    }

    fn view(backing: &PagefileMapping) -> MappedView<'_> {
        backing.mapped_view()
    }
}

/// `SEC_COMMIT` section opened from its handle alone, with no CPU view mapped (a leak-control
/// run): there is nothing to verify a copy through.
pub(super) struct UnmappedMappingSource;

impl HeapSource for UnmappedMappingSource {
    type Backing = PagefileMapping;
    const FINAL_HEAP_AT_MAX: bool = false;

    fn create(bytes: usize) -> Result<PagefileMapping, GpuError> {
        PagefileMapping::create_with_view(bytes, true, false)
    }

    fn open_raw(
        device: &ID3D12Device3,
        backing: &PagefileMapping,
    ) -> windows::core::Result<ID3D12Heap> {
        open_mapping(device, backing)
    }

    fn view(_backing: &PagefileMapping) -> MappedView<'_> {
        MappedView::empty()
    }
}

struct ReservedMappingSource;

impl HeapSource for ReservedMappingSource {
    type Backing = PagefileMapping;
    const FINAL_HEAP_AT_MAX: bool = false;

    fn create(bytes: usize) -> Result<PagefileMapping, GpuError> {
        PagefileMapping::create(bytes, false)
    }

    fn open_raw(
        device: &ID3D12Device3,
        backing: &PagefileMapping,
    ) -> windows::core::Result<ID3D12Heap> {
        open_mapping(device, backing)
    }

    fn view(backing: &PagefileMapping) -> MappedView<'_> {
        backing.mapped_view()
    }
}

fn record_sec_reserve(dev: &GpuDevice, m: &mut Measurements) -> Result<(), Halt> {
    let Ok(device3) = dev.device.cast::<ID3D12Device3>() else {
        return Ok(());
    };
    match try_open_once::<ReservedMappingSource>(dev, &device3, SEC_RESERVE_TRIAL_BYTES)? {
        Ok(()) => m.record("sec_reserve_works", MeasuredValue::Bool(true)),
        Err(hresult) => {
            m.record("sec_reserve_works", MeasuredValue::Bool(false));
            m.record("sec_reserve_hresult", MeasuredValue::Hresult(hresult));
        }
    }
    alive(dev)
}

pub(super) fn run(ctx: &ProbeContext) -> Result<ProbeOutcome, GpuError> {
    let dev = ctx.device()?;
    let mut measurements = Vec::new();
    if let Some(reason) = stress_skipped_reason(ctx) {
        measurements.record(
            "stress_skipped_reason",
            MeasuredValue::Text(reason.to_owned()),
        );
    }
    let default_mode = ProbeContext {
        stress: false,
        ..ctx.clone()
    };
    let result = run_heap_probe::<CommittedMappingSource>(
        &default_mode,
        &dev,
        search_ceiling(ctx),
        &mut measurements,
    )
    .and_then(|verdict| record_sec_reserve(&dev, &mut measurements).map(|()| verdict));
    Ok(conclude(
        ProbeName::HeapFromFileMapping,
        ctx.debug_layer,
        measurements,
        result,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use emax_core::switches::TestAdapter;

    fn context(stress: bool, max_search_bytes: Option<u64>) -> ProbeContext {
        ProbeContext {
            stress,
            max_search_bytes,
            ..ProbeContext::new(TestAdapter::Warp)
        }
    }

    #[test]
    fn file_mapping_search_is_capped_at_256_mib_by_default() {
        assert_eq!(search_ceiling(&context(false, None)), 256 * MIB);
    }

    #[test]
    fn file_mapping_search_stays_at_256_mib_even_under_stress() {
        assert_eq!(search_ceiling(&context(true, None)), 256 * MIB);
        assert_eq!(search_ceiling(&context(true, Some(4096 * MIB))), 256 * MIB);
    }

    #[test]
    fn a_test_ceiling_lowers_the_file_mapping_search_but_never_raises_it() {
        assert_eq!(search_ceiling(&context(false, Some(128 * MIB))), 128 * MIB);
        assert_eq!(search_ceiling(&context(false, Some(8192 * MIB))), 256 * MIB);
    }

    #[test]
    fn stress_is_skipped_for_file_mapping_with_a_reason() {
        assert_eq!(
            stress_skipped_reason(&context(true, None)),
            Some("file-mapping heaps leak commit until reboot")
        );
        assert_eq!(stress_skipped_reason(&context(false, None)), None);
    }
}
