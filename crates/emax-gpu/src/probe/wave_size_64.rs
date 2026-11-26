//! Probe 5: whether `[WaveSize(64)]` really runs a compute group in wave64.
//!
//! Records the adapter's `WaveLaneCountMin/Max`, then compiles a `cs_6_6` kernel that writes
//! `WaveGetLaneCount()` to a UAV, once with the attribute and once without, and dispatches each
//! as one small group. `Supported` means the attribute run reported 64 lanes; anything else
//! (no shader model 6.6, a rejected pipeline, a different lane count) is `Unsupported` with the
//! reason, because it says what the adapter cannot do, not that the probe broke.

use windows::Win32::Graphics::Direct3D12::{
    D3D_SHADER_MODEL_6_6, D3D12_FEATURE_DATA_D3D12_OPTIONS1, D3D12_FEATURE_DATA_SHADER_MODEL,
};

use super::compute::{Job, RunError, SlotKind, UavSlot, run_once};
use super::context::{Halt, ProbeContext, halt_from_gpu_error, machine_info_for};
use super::dxc;
use super::feature_matrix::query;
use super::heap_common::{
    clear_validation_messages, record_debug_layer_errors, validation_error_count,
};
use super::outcome::{
    MeasuredValue, Measurements, ProbeName, ProbeOutcome, Record, Verdict, conclude, hresult_hex,
};
use crate::device::GpuDevice;
use crate::error::GpuError;

/// The attribute under test, on its own line so the entry point text is the same in both runs.
const WAVE_SIZE_ATTRIBUTE: &str = "[WaveSize(64)]\n";

const DECLARATIONS: &str = "RWByteAddressBuffer report : register(u0);\n";

/// What the kernel writes (little-endian dwords): `[0]` the wave lane count seen by thread 0,
/// `[1]` how many threads are the first lane of their wave, `[2]` `WaveActiveCountBits(true)`
/// seen by thread 0, and from byte 16 each thread's own `WaveGetLaneIndex()`. The output
/// buffer starts zeroed, which the first-lane counter relies on.
const REPORT_BYTES: u64 = 16 + 64 * 4;

/// An attribute goes in front of `[numthreads]`, on the entry point. The wave ops run in uniform
/// control flow, as they must.
const ENTRY: &str = "[numthreads(64, 1, 1)]\n\
    void main(uint index : SV_GroupIndex)\n\
    {\n\
        report.Store(16 + index * 4, WaveGetLaneIndex());\n\
        if (WaveIsFirstLane())\n\
        {\n\
            uint before;\n\
            report.InterlockedAdd(4, 1, before);\n\
        }\n\
        uint active = WaveActiveCountBits(true);\n\
        if (index == 0)\n\
        {\n\
            report.Store(0, WaveGetLaneCount());\n\
            report.Store(8, active);\n\
        }\n\
    }\n";

const OUTPUT: [UavSlot; 1] = [UavSlot {
    register: 0,
    space: 0,
    kind: SlotKind::Output,
}];

/// What one run of the kernel reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WaveReport {
    lane_count: u32,
    first_lanes: u32,
    active_bits: u32,
    lane_index_max: u32,
}

fn parse_report(bytes: &[u8]) -> Option<WaveReport> {
    if (bytes.len() as u64) < REPORT_BYTES {
        return None;
    }
    let mut words = bytes
        .chunks_exact(4)
        .map(|chunk| u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    let lane_count = words.next()?;
    let first_lanes = words.next()?;
    let active_bits = words.next()?;
    let lane_index_max = words.skip(1).take(64).max()?;
    Some(WaveReport {
        lane_count,
        first_lanes,
        active_bits,
        lane_index_max,
    })
}

fn natural_kernel() -> String {
    format!("{DECLARATIONS}{ENTRY}")
}

fn kernel_with_attribute() -> String {
    format!("{DECLARATIONS}{WAVE_SIZE_ATTRIBUTE}{ENTRY}")
}

/// What one lane-count run came to.
enum Lanes {
    Report(WaveReport),
    /// The pipeline was rejected with this HRESULT while the device stayed alive.
    Rejected(i32),
}

/// Failure that ends the probe with an outcome other than `Supported`.
enum Stop {
    Halt(Halt),
    Unsupported(String),
}

impl From<Halt> for Stop {
    fn from(halt: Halt) -> Self {
        Stop::Halt(halt)
    }
}

fn compile(
    ctx: &ProbeContext,
    source: &str,
    profile: &str,
    stage: &'static str,
    m: &mut Measurements,
) -> Result<Vec<u8>, Stop> {
    let dll_dir = ctx.tool_dirs.dlls.as_deref();
    dxc::compile(source, "main", profile, &[], &[], dll_dir).map_err(|error| match error {
        GpuError::Library(..) => Stop::Unsupported(dxc::library_reason(&error)),
        GpuError::ShaderCompile(log) => {
            m.record("compile_log", MeasuredValue::Text(log));
            Stop::Halt(Halt::Failed {
                stage,
                hresult: windows::Win32::Foundation::E_FAIL.0,
            })
        }
        other => Stop::Halt(halt_from_gpu_error(stage, &other)),
    })
}

fn lane_count_run(
    dev: &GpuDevice,
    ctx: &ProbeContext,
    dxil: &[u8],
    m: &mut Measurements,
    label: &str,
) -> Result<Lanes, Halt> {
    if ctx.debug_layer {
        clear_validation_messages(dev)?;
    }
    let job = Job {
        dxil,
        slots: &OUTPUT,
        output_bytes: REPORT_BYTES,
        root_constants: &[],
    };
    let run = run_once(dev, &job);
    if ctx.debug_layer {
        m.record(
            &format!("{label}_validation_errors"),
            MeasuredValue::U64(validation_error_count(dev)?),
        );
    }
    match run {
        Ok(bytes) => {
            let report = parse_report(&bytes).ok_or(Halt::Failed {
                stage: "short_readback",
                hresult: windows::Win32::Foundation::E_UNEXPECTED.0,
            })?;
            m.record(
                &format!("{label}_lane_index_max"),
                MeasuredValue::U64(u64::from(report.lane_index_max)),
            );
            m.record(
                &format!("{label}_first_lanes"),
                MeasuredValue::U64(u64::from(report.first_lanes)),
            );
            m.record(
                &format!("{label}_active_bits"),
                MeasuredValue::U64(u64::from(report.active_bits)),
            );
            Ok(Lanes::Report(report))
        }
        Err(RunError::Pipeline(hresult)) => {
            m.record(
                &format!("{label}_pso_hresult"),
                MeasuredValue::Hresult(hresult),
            );
            if ctx.debug_layer {
                record_debug_layer_errors(dev, m);
            }
            Ok(Lanes::Rejected(hresult))
        }
        Err(RunError::Halt(halt) | RunError::Busy(halt)) => Err(halt),
    }
}

fn probe(ctx: &ProbeContext, dev: &GpuDevice, m: &mut Measurements) -> Result<Verdict, Stop> {
    let info = machine_info_for(dev).map_err(|e| halt_from_gpu_error("machine_info", &e))?;
    m.record("adapter_name", MeasuredValue::Text(info.adapter_name));
    m.record("runtime", MeasuredValue::Text(info.runtime));

    match query(&dev.device, D3D12_FEATURE_DATA_D3D12_OPTIONS1::default()) {
        Ok(options) => {
            m.record(
                "wave_lane_count_min",
                MeasuredValue::U64(u64::from(options.WaveLaneCountMin)),
            );
            m.record(
                "wave_lane_count_max",
                MeasuredValue::U64(u64::from(options.WaveLaneCountMax)),
            );
        }
        Err(e) => m.record(
            "wave_lane_count_min",
            MeasuredValue::Text(format!(
                "Unsupported: OPTIONS1 query failed with {}",
                hresult_hex(e.code().0)
            )),
        ),
    }

    let model = query(
        &dev.device,
        D3D12_FEATURE_DATA_SHADER_MODEL {
            HighestShaderModel: D3D_SHADER_MODEL_6_6,
        },
    );
    let has_sm_6_6 = model
        .as_ref()
        .is_ok_and(|d| d.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0);
    m.record("shader_model_6_6", MeasuredValue::Bool(has_sm_6_6));

    // The natural run only needs wave ops, so it also works where 6.6 is missing.
    let natural_profile = if has_sm_6_6 { "cs_6_6" } else { "cs_6_0" };

    let attribute_dxil = if has_sm_6_6 {
        Some(compile(
            ctx,
            &kernel_with_attribute(),
            "cs_6_6",
            "compile_wave_size_attr",
            m,
        )?)
    } else {
        None
    };
    let natural_dxil = compile(
        ctx,
        &natural_kernel(),
        natural_profile,
        "compile_natural",
        m,
    )?;

    let attribute_run = match &attribute_dxil {
        Some(dxil) => Some(lane_count_run(dev, ctx, dxil, m, "wave_size_attr")?),
        None => None,
    };
    let natural_run = lane_count_run(dev, ctx, &natural_dxil, m, "natural")?;
    let natural = match natural_run {
        Lanes::Report(report) => {
            m.record(
                "natural_lanes",
                MeasuredValue::U64(u64::from(report.lane_count)),
            );
            Some(report.lane_count)
        }
        Lanes::Rejected(hresult) => {
            return Err(Stop::Halt(Halt::Failed {
                stage: "natural_pipeline",
                hresult,
            }));
        }
    };

    let natural_text = natural.map_or_else(String::new, |n| format!(" (natural lanes {n})"));
    match attribute_run {
        None => Ok(Verdict::Unsupported(format!(
            "shader model 6.6 is not supported, so [WaveSize] cannot be used{natural_text}"
        ))),
        Some(Lanes::Rejected(hresult)) => Ok(Verdict::Unsupported(format!(
            "[WaveSize(64)] was rejected: pipeline creation failed with {}{natural_text}",
            hresult_hex(hresult)
        ))),
        Some(Lanes::Report(WaveReport {
            lane_count: lanes, ..
        })) => {
            m.record("wave_size_attr_lanes", MeasuredValue::U64(u64::from(lanes)));
            if lanes == 64 {
                Ok(Verdict::Supported)
            } else {
                Ok(Verdict::Unsupported(format!(
                    "[WaveSize(64)] was accepted but the wave had {lanes} lanes{natural_text}"
                )))
            }
        }
    }
}

pub(super) fn run(ctx: &ProbeContext) -> Result<ProbeOutcome, GpuError> {
    let dev = ctx.device()?;
    let mut m = Vec::new();
    let result = match probe(ctx, &dev, &mut m) {
        Ok(verdict) => Ok(verdict),
        Err(Stop::Unsupported(reason)) => Ok(Verdict::Unsupported(reason)),
        Err(Stop::Halt(halt)) => Err(halt),
    };
    Ok(conclude(ProbeName::WaveSize64, ctx.debug_layer, m, result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_attribute_sits_directly_in_front_of_the_entry_point() {
        assert!(
            kernel_with_attribute().contains("[WaveSize(64)]\n[numthreads(64, 1, 1)]\nvoid main")
        );
    }

    fn report_bytes(
        lane_count: u32,
        first_lanes: u32,
        active_bits: u32,
        indexes: &[u32],
    ) -> Vec<u8> {
        let mut words = vec![lane_count, first_lanes, active_bits, 0];
        words.extend_from_slice(indexes);
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn a_wave64_report_has_lane_index_63_one_first_lane_and_64_active_bits() {
        let indexes: Vec<u32> = (0..64).collect();
        let report = parse_report(&report_bytes(64, 1, 64, &indexes));
        assert_eq!(
            report,
            Some(WaveReport {
                lane_count: 64,
                first_lanes: 1,
                active_bits: 64,
                lane_index_max: 63
            })
        );
    }

    #[test]
    fn a_wave32_report_has_lane_index_31_two_first_lanes_and_32_active_bits() {
        let indexes: Vec<u32> = (0..64).map(|i| i % 32).collect();
        let report = parse_report(&report_bytes(32, 2, 32, &indexes));
        assert_eq!(
            report,
            Some(WaveReport {
                lane_count: 32,
                first_lanes: 2,
                active_bits: 32,
                lane_index_max: 31
            })
        );
    }

    #[test]
    fn a_short_readback_is_not_a_report() {
        assert_eq!(parse_report(&[0; 16]), None);
    }

    #[test]
    fn the_kernel_writes_every_threads_lane_index_and_the_wave_counts() {
        let kernel = natural_kernel();
        for needle in [
            "WaveGetLaneIndex()",
            "WaveIsFirstLane()",
            "WaveActiveCountBits(true)",
            "WaveGetLaneCount()",
        ] {
            assert!(kernel.contains(needle), "missing {needle}");
        }
        assert_eq!(REPORT_BYTES, 16 + 64 * 4);
    }

    #[test]
    fn the_two_kernels_differ_only_by_the_attribute() {
        assert_eq!(
            kernel_with_attribute().replace(WAVE_SIZE_ATTRIBUTE, ""),
            natural_kernel()
        );
    }
}
