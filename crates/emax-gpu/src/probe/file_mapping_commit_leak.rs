//! Probe 7: one controlled `SEC_COMMIT` file-mapping heap open and close, so a caller outside
//! this process can measure the commit charge it leaves behind. Destructive: see
//! [`ProbeName::is_destructive`].
//!
//! Control variants, chosen through the context: debug layer off, and no CPU view (the heap is
//! opened from the section handle alone and the copy is skipped). The outcome records which
//! variant ran.

use super::context::ProbeContext;
use super::heap_common::{MIB, open_once_and_copy};
use super::heap_from_file_mapping::{CommittedMappingSource, UnmappedMappingSource};
use super::outcome::{MeasuredValue, ProbeName, ProbeOutcome, Record, conclude};
use crate::error::GpuError;

const HEAP_BYTES: u64 = 256 * MIB;
const COPY_BYTES: u64 = MIB;

pub(super) fn run(ctx: &ProbeContext) -> Result<ProbeOutcome, GpuError> {
    let dev = ctx.device()?;
    let mut measurements = Vec::new();
    measurements.record("variant_debug_layer", MeasuredValue::Bool(ctx.debug_layer));
    measurements.record("variant_cpu_view", MeasuredValue::Bool(ctx.map_view));
    let result = if ctx.map_view {
        open_once_and_copy::<CommittedMappingSource>(
            &dev,
            HEAP_BYTES,
            COPY_BYTES,
            &mut measurements,
        )
    } else {
        open_once_and_copy::<UnmappedMappingSource>(&dev, HEAP_BYTES, 0, &mut measurements)
    };
    Ok(conclude(
        ProbeName::FileMappingCommitLeak,
        ctx.debug_layer,
        measurements,
        result,
    ))
}
