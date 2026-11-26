//! Probe 6: what the adapter and runtime report, for the ADR tables and WARP-vs-hardware tests.

use windows::Win32::Graphics::Direct3D12::{
    D3D_ROOT_SIGNATURE_VERSION, D3D_ROOT_SIGNATURE_VERSION_1_0, D3D_ROOT_SIGNATURE_VERSION_1_1,
    D3D_ROOT_SIGNATURE_VERSION_1_2, D3D_SHADER_MODEL, D3D_SHADER_MODEL_5_1, D3D_SHADER_MODEL_6_0,
    D3D_SHADER_MODEL_6_1, D3D_SHADER_MODEL_6_2, D3D_SHADER_MODEL_6_3, D3D_SHADER_MODEL_6_4,
    D3D_SHADER_MODEL_6_5, D3D_SHADER_MODEL_6_6, D3D_SHADER_MODEL_6_7, D3D_SHADER_MODEL_6_8,
    D3D_SHADER_MODEL_6_9, D3D12_FEATURE, D3D12_FEATURE_D3D12_OPTIONS, D3D12_FEATURE_D3D12_OPTIONS1,
    D3D12_FEATURE_D3D12_OPTIONS5, D3D12_FEATURE_D3D12_OPTIONS7, D3D12_FEATURE_D3D12_OPTIONS9,
    D3D12_FEATURE_D3D12_OPTIONS11, D3D12_FEATURE_D3D12_OPTIONS16, D3D12_FEATURE_DATA_D3D12_OPTIONS,
    D3D12_FEATURE_DATA_D3D12_OPTIONS1, D3D12_FEATURE_DATA_D3D12_OPTIONS5,
    D3D12_FEATURE_DATA_D3D12_OPTIONS7, D3D12_FEATURE_DATA_D3D12_OPTIONS9,
    D3D12_FEATURE_DATA_D3D12_OPTIONS11, D3D12_FEATURE_DATA_D3D12_OPTIONS16,
    D3D12_FEATURE_DATA_ROOT_SIGNATURE, D3D12_FEATURE_DATA_SHADER_MODEL,
    D3D12_FEATURE_ROOT_SIGNATURE, D3D12_FEATURE_SHADER_MODEL, ID3D12Device,
};

use super::context::{ProbeContext, alive, halt_from_gpu_error, machine_info_for};
use super::outcome::{
    MeasuredValue, Measurements, ProbeName, ProbeOutcome, Record, Verdict, conclude, hresult_hex,
};
use crate::error::GpuError;

/// A `D3D12_FEATURE_DATA_*` struct paired with the `D3D12_FEATURE` value that selects it.
/// Implemented only for structs whose layout matches `FEATURE`, which is what makes
/// [`query`] sound.
pub(super) trait FeatureData: Copy {
    const FEATURE: D3D12_FEATURE;
}

macro_rules! feature_data {
    ($($data:ty => $feature:expr),+ $(,)?) => {
        $(impl FeatureData for $data {
            const FEATURE: D3D12_FEATURE = $feature;
        })+
    };
}

feature_data! {
    D3D12_FEATURE_DATA_D3D12_OPTIONS => D3D12_FEATURE_D3D12_OPTIONS,
    D3D12_FEATURE_DATA_D3D12_OPTIONS1 => D3D12_FEATURE_D3D12_OPTIONS1,
    D3D12_FEATURE_DATA_D3D12_OPTIONS5 => D3D12_FEATURE_D3D12_OPTIONS5,
    D3D12_FEATURE_DATA_D3D12_OPTIONS7 => D3D12_FEATURE_D3D12_OPTIONS7,
    D3D12_FEATURE_DATA_D3D12_OPTIONS9 => D3D12_FEATURE_D3D12_OPTIONS9,
    D3D12_FEATURE_DATA_D3D12_OPTIONS11 => D3D12_FEATURE_D3D12_OPTIONS11,
    D3D12_FEATURE_DATA_D3D12_OPTIONS16 => D3D12_FEATURE_D3D12_OPTIONS16,
    D3D12_FEATURE_DATA_SHADER_MODEL => D3D12_FEATURE_SHADER_MODEL,
    D3D12_FEATURE_DATA_ROOT_SIGNATURE => D3D12_FEATURE_ROOT_SIGNATURE,
}

/// Asks the runtime to fill `data`. For the two "highest supported" queries, `data` carries
/// the version being asked about on input.
pub(super) fn query<T: FeatureData>(
    device: &ID3D12Device,
    mut data: T,
) -> windows::core::Result<T> {
    // SAFETY: `FeatureData` is implemented only for the struct that `T::FEATURE` selects, so
    // `size_of::<T>()` is the exact byte size the runtime reads and writes; `data` outlives
    // the call.
    unsafe {
        device.CheckFeatureSupport(T::FEATURE, (&raw mut data).cast(), size_of::<T>() as u32)
    }?;
    Ok(data)
}

fn record_query<T: FeatureData>(
    device: &ID3D12Device,
    m: &mut Measurements,
    key: &str,
    initial: T,
    record: impl FnOnce(&mut Measurements, T),
) {
    match query(device, initial) {
        Ok(data) => record(m, data),
        Err(e) => m.record(
            key,
            MeasuredValue::Text(format!(
                "Unsupported: query failed with {}",
                hresult_hex(e.code().0)
            )),
        ),
    }
}

const SHADER_MODELS: [D3D_SHADER_MODEL; 11] = [
    D3D_SHADER_MODEL_6_9,
    D3D_SHADER_MODEL_6_8,
    D3D_SHADER_MODEL_6_7,
    D3D_SHADER_MODEL_6_6,
    D3D_SHADER_MODEL_6_5,
    D3D_SHADER_MODEL_6_4,
    D3D_SHADER_MODEL_6_3,
    D3D_SHADER_MODEL_6_2,
    D3D_SHADER_MODEL_6_1,
    D3D_SHADER_MODEL_6_0,
    D3D_SHADER_MODEL_5_1,
];

const ROOT_SIGNATURE_VERSIONS: [D3D_ROOT_SIGNATURE_VERSION; 3] = [
    D3D_ROOT_SIGNATURE_VERSION_1_2,
    D3D_ROOT_SIGNATURE_VERSION_1_1,
    D3D_ROOT_SIGNATURE_VERSION_1_0,
];

/// `0x66` is shader model 6.6.
fn shader_model_text(raw: u32) -> String {
    format!("{}.{}", raw >> 4, raw & 0xF)
}

fn root_signature_text(version: D3D_ROOT_SIGNATURE_VERSION) -> String {
    match version {
        D3D_ROOT_SIGNATURE_VERSION_1_0 => "1.0".to_owned(),
        D3D_ROOT_SIGNATURE_VERSION_1_1 => "1.1".to_owned(),
        D3D_ROOT_SIGNATURE_VERSION_1_2 => "1.2".to_owned(),
        other => format!("unknown({})", other.0),
    }
}

fn tier_text(raw: i32, none_value: i32) -> String {
    if raw == none_value {
        "not_supported".to_owned()
    } else {
        format!("{}.{}", raw / 10, raw % 10)
    }
}

fn record_shader_model(device: &ID3D12Device, m: &mut Measurements) {
    // The runtime rejects a model it does not know with E_INVALIDARG, so ask from the top.
    for candidate in SHADER_MODELS {
        let asked = D3D12_FEATURE_DATA_SHADER_MODEL {
            HighestShaderModel: candidate,
        };
        if let Ok(answer) = query(device, asked) {
            let raw = answer.HighestShaderModel.0 as u32;
            m.record("shader_model", MeasuredValue::Text(shader_model_text(raw)));
            m.record("shader_model_raw", MeasuredValue::U64(u64::from(raw)));
            return;
        }
    }
    m.record(
        "shader_model",
        MeasuredValue::Text("Unsupported: no shader model query succeeded".to_owned()),
    );
}

fn record_root_signature(device: &ID3D12Device, m: &mut Measurements) {
    for candidate in ROOT_SIGNATURE_VERSIONS {
        let asked = D3D12_FEATURE_DATA_ROOT_SIGNATURE {
            HighestVersion: candidate,
        };
        if let Ok(answer) = query(device, asked) {
            m.record(
                "root_signature_highest",
                MeasuredValue::Text(root_signature_text(answer.HighestVersion)),
            );
            m.record(
                "root_signature_1_1_or_higher",
                MeasuredValue::Bool(answer.HighestVersion.0 >= D3D_ROOT_SIGNATURE_VERSION_1_1.0),
            );
            return;
        }
    }
    m.record(
        "root_signature_highest",
        MeasuredValue::Text("Unsupported: no root signature query succeeded".to_owned()),
    );
}

fn record_features(device: &ID3D12Device, m: &mut Measurements) {
    record_shader_model(device, m);
    record_root_signature(device, m);
    record_query(
        device,
        m,
        "options",
        D3D12_FEATURE_DATA_D3D12_OPTIONS::default(),
        |m, d| {
            m.record(
                "resource_binding_tier",
                MeasuredValue::Text(d.ResourceBindingTier.0.to_string()),
            );
            m.record(
                "max_gpu_va_bits_per_resource",
                MeasuredValue::U64(u64::from(d.MaxGPUVirtualAddressBitsPerResource)),
            );
        },
    );
    record_query(
        device,
        m,
        "options1",
        D3D12_FEATURE_DATA_D3D12_OPTIONS1::default(),
        |m, d| {
            m.record("wave_ops", MeasuredValue::Bool(d.WaveOps.as_bool()));
            m.record(
                "wave_lane_count_min",
                MeasuredValue::U64(u64::from(d.WaveLaneCountMin)),
            );
            m.record(
                "wave_lane_count_max",
                MeasuredValue::U64(u64::from(d.WaveLaneCountMax)),
            );
            m.record(
                "int64_shader_ops",
                MeasuredValue::Bool(d.Int64ShaderOps.as_bool()),
            );
        },
    );
    record_query(
        device,
        m,
        "options5",
        D3D12_FEATURE_DATA_D3D12_OPTIONS5::default(),
        |m, d| {
            m.record(
                "raytracing_tier",
                MeasuredValue::Text(tier_text(d.RaytracingTier.0, 0)),
            );
        },
    );
    record_query(
        device,
        m,
        "options7",
        D3D12_FEATURE_DATA_D3D12_OPTIONS7::default(),
        |m, d| {
            m.record(
                "mesh_shader_tier",
                MeasuredValue::Text(tier_text(d.MeshShaderTier.0, 0)),
            );
        },
    );
    record_query(
        device,
        m,
        "options9",
        D3D12_FEATURE_DATA_D3D12_OPTIONS9::default(),
        |m, d| {
            m.record(
                "atomic_int64_typed_resource",
                MeasuredValue::Bool(d.AtomicInt64OnTypedResourceSupported.as_bool()),
            );
            m.record(
                "atomic_int64_group_shared",
                MeasuredValue::Bool(d.AtomicInt64OnGroupSharedSupported.as_bool()),
            );
        },
    );
    record_query(
        device,
        m,
        "options11",
        D3D12_FEATURE_DATA_D3D12_OPTIONS11::default(),
        |m, d| {
            m.record(
                "atomic_int64_descriptor_heap",
                MeasuredValue::Bool(d.AtomicInt64OnDescriptorHeapResourceSupported.as_bool()),
            );
        },
    );
    record_query(
        device,
        m,
        "options16",
        D3D12_FEATURE_DATA_D3D12_OPTIONS16::default(),
        |m, d| {
            m.record(
                "options16_dynamic_depth_bias",
                MeasuredValue::Bool(d.DynamicDepthBiasSupported.as_bool()),
            );
            m.record(
                "options16_gpu_upload_heap",
                MeasuredValue::Bool(d.GPUUploadHeapSupported.as_bool()),
            );
        },
    );
}

pub(super) fn run(ctx: &ProbeContext) -> Result<ProbeOutcome, GpuError> {
    let dev = ctx.device()?;
    let mut m = Vec::new();
    let result = match machine_info_for(&dev) {
        Ok(info) => {
            m.record("adapter_name", MeasuredValue::Text(info.adapter_name));
            m.record("vendor_id", MeasuredValue::U64(u64::from(info.vendor_id)));
            m.record("device_id", MeasuredValue::U64(u64::from(info.device_id)));
            m.record("driver_version", MeasuredValue::Text(info.driver_version));
            m.record("dedicated_vram", MeasuredValue::Bytes(info.dedicated_vram));
            m.record("os_build", MeasuredValue::Text(info.os_build));
            m.record("runtime", MeasuredValue::Text(info.runtime));
            record_features(&dev.device, &mut m);
            alive(&dev).map(|()| Verdict::Supported)
        }
        Err(e) => Err(halt_from_gpu_error("machine_info", &e)),
    };
    Ok(conclude(
        ProbeName::FeatureMatrix,
        ctx.debug_layer,
        m,
        result,
    ))
}
