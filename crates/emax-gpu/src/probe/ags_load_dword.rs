//! Probe 4: whether AMD's raw-address dword load (`LoadDwordAtAddr`, through AGS) works.
//!
//! On an AMD adapter the probe asks AGS to create the device (which enables the driver's shader
//! intrinsics), puts a known pattern in a buffer, passes the buffer's GPU virtual address to a
//! compute shader as two 32-bit halves, and checks the dwords the shader loads from that address.
//! Anything that stops the probe from getting that far (a non-AMD adapter, AGS or its DLL
//! missing, the driver reporting no intrinsics) is `Unsupported`, with the reason.
//!
//! The shader includes AMD's own `ags_shader_intrinsics_dx12.hlsl` from the fetched SDK
//! (`ags-<pinned version>/hlsl` under the SDKs root); it is never copied. The root is
//! `ToolDirs::sdks` when the caller passes one, and exactly that pinned directory is used.
//! Without one, the root is found by walking up from the exe to the `target` directory.

use std::path::{Path, PathBuf};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ,
};

use super::ags::{AGS_VERSION, Ags, AgsError, INTRINSICS_SPACE_ID};
use super::compute::{Job, RunError, SlotKind, UavSlot, create_buffer, run_once};
use super::context::{
    Halt, ProbeContext, ToolDirs, adapter_for, alive, halt_from_gpu_error, machine_info_for, step,
};
use super::dxc;
use super::heap_common::{
    clear_validation_messages, expected_word, record_debug_layer_errors, validation_error_count,
};
use super::outcome::{
    MeasuredValue, Measurements, ProbeName, ProbeOutcome, Record, Verdict, conclude,
};
use crate::device::GpuDevice;
use crate::error::GpuError;

const AMD_VENDOR_ID: u32 = 0x1002;
const INCLUDE_FILE: &str = "ags_shader_intrinsics_dx12.hlsl";
/// The pattern buffer: one page, filled with `expected_word(index)`.
const SOURCE_BYTES: u64 = 4096;
/// Byte offsets the shader loads from, and the dword indexes they correspond to. The third one
/// is the value recorded as `load_value`.
const OFFSETS: [u32; 4] = [0, 4, 68, 4092];
const RECORDED: usize = 2;

const SHADER: &str = "#include \"ags_shader_intrinsics_dx12.hlsl\"\n\
    cbuffer Args : register(b0) { uint gpuVaLo; uint gpuVaHi; };\n\
    RWByteAddressBuffer loaded : register(u1);\n\
    [numthreads(1, 1, 1)]\n\
    void main()\n\
    {\n\
        loaded.Store(0, AmdExtD3DShaderIntrinsics_LoadDwordAtAddr(gpuVaLo, gpuVaHi, 0));\n\
        loaded.Store(4, AmdExtD3DShaderIntrinsics_LoadDwordAtAddr(gpuVaLo, gpuVaHi, 4));\n\
        loaded.Store(8, AmdExtD3DShaderIntrinsics_LoadDwordAtAddr(gpuVaLo, gpuVaHi, 68));\n\
        loaded.Store(12, AmdExtD3DShaderIntrinsics_LoadDwordAtAddr(gpuVaLo, gpuVaHi, 4092));\n\
    }\n";

/// Name of the pinned AGS SDK directory, `ags-<major>.<minor>.<patch>`.
fn pinned_sdk_dir() -> String {
    let (major, minor, patch) = AGS_VERSION;
    format!("ags-{major}.{minor}.{patch}")
}

/// `sdks/ags-<pinned version>/hlsl` under the nearest ancestor of `exe` that has it, looking at
/// each ancestor up to and including the first one named `target` and no further (at most six
/// levels if there is none). Only the pinned version is accepted.
pub(crate) fn find_hlsl_dir(exe: &Path) -> Option<PathBuf> {
    let relative = Path::new("sdks").join(pinned_sdk_dir()).join("hlsl");
    for ancestor in exe.ancestors().skip(1).take(6) {
        let candidate = ancestor.join(&relative);
        if candidate.join(INCLUDE_FILE).is_file() {
            return Some(candidate);
        }
        let is_target = ancestor
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("target"));
        if is_target {
            return None;
        }
    }
    None
}

/// The include directory for the probe: with an explicit SDKs root, exactly
/// `sdks/ags-<pinned version>/hlsl` if it holds the include file (no other version, no walking
/// up); without one, [`find_hlsl_dir`] from `exe`.
fn include_dir(tool_dirs: &ToolDirs, exe: &Path) -> Option<PathBuf> {
    match &tool_dirs.sdks {
        // A relative root would resolve against the current directory: refuse it, as `in_dir`
        // does for the DLL directory.
        Some(sdks) if !sdks.is_absolute() => None,
        Some(sdks) => {
            let dir = sdks.join(pinned_sdk_dir()).join("hlsl");
            dir.join(INCLUDE_FILE).is_file().then_some(dir)
        }
        None => find_hlsl_dir(exe),
    }
}

/// `Unsupported` reason for a missing include file. Names the directory by its shape under the
/// SDKs root only, so no outcome carries an absolute path.
fn missing_include_reason() -> String {
    format!(
        "{INCLUDE_FILE} not found under sdks/{}/hlsl: run cargo xtask fetch-sdks",
        pinned_sdk_dir()
    )
}

fn pattern(
    device: &GpuDevice,
) -> Result<windows::Win32::Graphics::Direct3D12::ID3D12Resource, Halt> {
    let buffer = create_buffer(
        device,
        "create_source_buffer",
        D3D12_HEAP_TYPE_UPLOAD,
        SOURCE_BYTES,
        false,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    )?;
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
    step(device, "map_source_buffer", unsafe {
        buffer.Map(0, None, Some(&mut mapped))
    })?;
    // SAFETY: Map succeeded, so `mapped` points at `SOURCE_BYTES` writable bytes that stay
    // mapped until the Unmap below; nothing else references them. The memory is only written.
    let words =
        unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), SOURCE_BYTES as usize) };
    for (index, chunk) in words.chunks_exact_mut(4).enumerate() {
        chunk.copy_from_slice(&expected_word(index).to_le_bytes());
    }
    // SAFETY: the resource is mapped (above) and `words` is not used past this point.
    unsafe { buffer.Unmap(0, None) };
    Ok(buffer)
}

fn record_ags_failure(m: &mut Measurements, error: &AgsError) -> Verdict {
    if let Some(code) = error.code() {
        m.record("ags_return_code", MeasuredValue::U64(code as u64));
    }
    Verdict::Unsupported(error.reason())
}

fn probe(ctx: &ProbeContext, dev: &GpuDevice, m: &mut Measurements) -> Result<Verdict, Halt> {
    let info = machine_info_for(dev).map_err(|e| halt_from_gpu_error("machine_info", &e))?;
    m.record(
        "adapter_name",
        MeasuredValue::Text(info.adapter_name.clone()),
    );
    m.record("vendor_id", MeasuredValue::U64(u64::from(info.vendor_id)));
    m.record("device_id", MeasuredValue::U64(u64::from(info.device_id)));
    m.record("driver_version", MeasuredValue::Text(info.driver_version));
    m.record("runtime", MeasuredValue::Text(info.runtime));
    if info.vendor_id != AMD_VENDOR_ID {
        return Ok(Verdict::Unsupported(format!(
            "adapter is not AMD (vendor id {:#06X})",
            info.vendor_id
        )));
    }

    // `run` creates `dev` (and the example's machine-info query one more) before AGS is
    // initialised: only the adapter is needed to create the AGS device, but this crate builds
    // adapters and devices together. Recorded so the JSON states the order that was measured.
    m.record("ags_init_after_device_creation", MeasuredValue::Bool(true));
    let ags = match Ags::init(ctx.tool_dirs.dlls.as_deref()) {
        Ok(ags) => ags,
        Err(error) => return Ok(record_ags_failure(m, &error)),
    };
    let (major, minor, patch) = AGS_VERSION;
    m.record(
        "ags_version",
        MeasuredValue::Text(format!("{major}.{minor}.{patch}")),
    );
    let ags_info = ags.info();
    m.record(
        "ags_driver_version",
        MeasuredValue::Text(ags_info.driver_version.clone()),
    );
    m.record(
        "ags_radeon_software_version",
        MeasuredValue::Text(ags_info.radeon_software_version.clone()),
    );
    m.record(
        "ags_device_count",
        MeasuredValue::U64(ags_info.device_count.max(0) as u64),
    );
    if let Some(adapter) = ags_info
        .adapters
        .iter()
        .find(|a| a.vendor_id == info.vendor_id && a.device_id == info.device_id)
    {
        m.record(
            "ags_asic_family",
            MeasuredValue::Text(adapter.asic_family.to_owned()),
        );
    }

    let adapter = adapter_for(dev).map_err(|e| halt_from_gpu_error("adapter", &e))?;
    let ags_device = match ags.create_device(&adapter) {
        Ok(device) => device,
        Err(error) => return Ok(record_ags_failure(m, &error)),
    };
    let extensions = ags_device.extensions;
    m.record(
        "extensions_supported_bits",
        MeasuredValue::U64(u64::from(extensions.bits())),
    );
    m.record(
        "extensions_supported",
        MeasuredValue::Text(extensions.names()),
    );
    if !extensions.intrinsics16() {
        return Ok(Verdict::Unsupported(
            "the driver reports no shader intrinsics (intrinsics16 is not set)".to_owned(),
        ));
    }

    // From here on every D3D12 object belongs to the AGS-created device. On the normal path
    // `gpu` and everything made from it are dropped before the device is destroyed. If
    // `check_load` leaks objects after submission, the device is leaked instead: the forgotten
    // objects still hold references to it (see `AgsDevice::device`).
    // SAFETY: on the normal path `gpu` is dropped below, before `ags_device.destroy()`, and
    // every object `check_load` made from it is dropped. On the busy path `check_load` leaks
    // those objects, so `ags_device` and the AGS context are forgotten and never destroyed. No
    // clone outlives a destroyed device, and `agsDeInitialize` never runs under a live device.
    let ags_device_ref = unsafe { ags_device.device() };
    let gpu = GpuDevice {
        device: ags_device_ref,
        adapter_desc: dev.adapter().clone(),
    };
    let mut gpu_busy = false;
    let verdict = check_load(ctx, &gpu, m, &mut gpu_busy);
    drop(gpu);
    if gpu_busy {
        // Deliberate one-shot leak: the forgotten objects still hold references to this device,
        // so destroying it would free state they still depend on. The context is leaked with it:
        // AGS asks for `agsDeInitialize` after the device is destroyed, and the device keeps the
        // context pointer.
        std::mem::forget(ags_device);
        std::mem::forget(ags);
        return verdict;
    }
    m.record(
        "ags_device_refs_after_destroy",
        MeasuredValue::U64(u64::from(ags_device.destroy())),
    );
    verdict
}

/// Compiles the load shader, runs it once on the AGS device `gpu` and compares what it loaded.
/// Sets `gpu_busy` when a post-submission failure left D3D12 objects alive; the caller must then
/// leak the device those objects were created from instead of destroying it.
fn check_load(
    ctx: &ProbeContext,
    gpu: &GpuDevice,
    m: &mut Measurements,
    gpu_busy: &mut bool,
) -> Result<Verdict, Halt> {
    alive(gpu)?;
    let exe = std::env::current_exe().unwrap_or_default();
    let Some(include_dir) = include_dir(&ctx.tool_dirs, &exe) else {
        return Ok(Verdict::Unsupported(missing_include_reason()));
    };
    let dll_dir = ctx.tool_dirs.dlls.as_deref();
    let dxil = match dxc::compile(SHADER, "main", "cs_6_0", &[], &[include_dir], dll_dir) {
        Ok(dxil) => dxil,
        Err(error @ GpuError::Library(..)) => {
            return Ok(Verdict::Unsupported(dxc::library_reason(&error)));
        }
        Err(GpuError::ShaderCompile(log)) => {
            m.record("compile_log", MeasuredValue::Text(log));
            return Err(Halt::Failed {
                stage: "compile_load_dword",
                hresult: windows::Win32::Foundation::E_FAIL.0,
            });
        }
        Err(other) => return Err(halt_from_gpu_error("compile_load_dword", &other)),
    };

    let source = pattern(gpu)?;
    // SAFETY: `source` is a live committed buffer; the call only returns its address.
    let va = unsafe { source.GetGPUVirtualAddress() };
    m.record("source_gpu_va_high", MeasuredValue::U64(va >> 32));
    let constants = [va as u32, (va >> 32) as u32];
    let slots = [
        UavSlot {
            register: 0,
            space: INTRINSICS_SPACE_ID,
            kind: SlotKind::Placeholder,
        },
        UavSlot {
            register: 1,
            space: 0,
            kind: SlotKind::Output,
        },
    ];
    let job = Job {
        dxil: &dxil,
        slots: &slots,
        output_bytes: 16,
        root_constants: &constants,
    };
    if ctx.debug_layer {
        clear_validation_messages(gpu)?;
    }
    let run = run_once(gpu, &job);
    if run.as_ref().is_err_and(RunError::gpu_may_be_busy) {
        // The shader reads `source` through its GPU address, which D3D12 does not track as a
        // reference, so freeing it while the GPU may still run would be a use after free.
        std::mem::forget(source);
        // `run_once` has already leaked the rest of the dispatch; the caller must leak the
        // device these objects reference rather than destroy it.
        *gpu_busy = true;
    }
    if ctx.debug_layer {
        m.record(
            "dispatch_validation_errors",
            MeasuredValue::U64(validation_error_count(gpu)?),
        );
        if matches!(run, Err(RunError::Pipeline(_))) {
            record_debug_layer_errors(gpu, m);
        }
    }
    let bytes = match run {
        Ok(bytes) => bytes,
        Err(RunError::Pipeline(hresult)) => {
            return Err(Halt::Failed {
                stage: "create_pipeline",
                hresult,
            });
        }
        Err(RunError::Halt(halt) | RunError::Busy(halt)) => return Err(halt),
    };
    alive(gpu)?;

    let loaded: Vec<u32> = bytes
        .chunks_exact(4)
        .map(|chunk| u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect();
    let expected: Vec<u32> = OFFSETS
        .iter()
        .map(|offset| expected_word((offset / 4) as usize))
        .collect();
    let verified = loaded == expected;
    m.record("load_verified", MeasuredValue::Bool(verified));
    m.record(
        "load_value",
        MeasuredValue::U64(u64::from(loaded.get(RECORDED).copied().unwrap_or(0))),
    );
    m.record(
        "load_expected",
        MeasuredValue::U64(u64::from(expected[RECORDED])),
    );
    Ok(if verified {
        Verdict::Supported
    } else {
        Verdict::Unsupported(
            "the shader loaded values that differ from what the CPU wrote".to_owned(),
        )
    })
}

pub(super) fn run(ctx: &ProbeContext) -> Result<ProbeOutcome, GpuError> {
    let dev = ctx.device()?;
    let mut m = Vec::new();
    let result = probe(ctx, &dev, &mut m);
    Ok(conclude(
        ProbeName::AgsLoadDwordAtAddr,
        ctx.debug_layer,
        m,
        result,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shader_loads_exactly_the_offsets_the_probe_checks() {
        for offset in OFFSETS {
            assert!(
                SHADER.contains(&format!("gpuVaHi, {offset})")),
                "no load at offset {offset}"
            );
        }
        assert_eq!(SHADER.matches("LoadDwordAtAddr(").count(), OFFSETS.len());
        assert!(OFFSETS.iter().all(|&o| u64::from(o) + 4 <= SOURCE_BYTES));
    }

    /// A scratch directory tree that is removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("emax-hlsl-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            Self(root)
        }

        fn stub(&self, relative: &str) {
            let dir = self.0.join(relative);
            std::fs::create_dir_all(&dir).expect("create sdk dir");
            std::fs::write(dir.join(INCLUDE_FILE), "// test stub").expect("write stub");
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_include_dir_is_the_pinned_version_under_the_targets_sdks() {
        let scratch = Scratch::new("pinned");
        scratch.stub("target/sdks/ags-6.3.1/hlsl");
        scratch.stub("target/sdks/ags-6.9.9/hlsl");
        let exe = scratch.0.join("target/release/examples/probe.exe");
        assert_eq!(
            find_hlsl_dir(&exe),
            Some(scratch.0.join("target/sdks/ags-6.3.1/hlsl"))
        );
    }

    #[test]
    fn another_ags_version_is_not_picked_even_if_it_is_the_only_one() {
        let scratch = Scratch::new("other-version");
        scratch.stub("target/sdks/ags-6.2.0/hlsl");
        let exe = scratch.0.join("target/release/examples/probe.exe");
        assert_eq!(find_hlsl_dir(&exe), None);
    }

    #[test]
    fn the_search_stops_at_the_target_directory() {
        let scratch = Scratch::new("above-target");
        // Above `target`: must never be looked at.
        scratch.stub("sdks/ags-6.3.1/hlsl");
        let exe = scratch.0.join("target/release/examples/probe.exe");
        assert_eq!(find_hlsl_dir(&exe), None);
    }

    #[test]
    fn a_nearer_target_wins_over_one_further_up() {
        let scratch = Scratch::new("nested-target");
        scratch.stub("target/sdks/ags-6.3.1/hlsl");
        scratch.stub("target/work/target/sdks/ags-6.3.1/hlsl");
        let exe = scratch.0.join("target/work/target/debug/deps/probe.exe");
        assert_eq!(
            find_hlsl_dir(&exe),
            Some(scratch.0.join("target/work/target/sdks/ags-6.3.1/hlsl"))
        );
    }

    #[test]
    fn no_sdk_directory_means_no_include_dir() {
        let scratch = Scratch::new("none");
        assert_eq!(
            find_hlsl_dir(&scratch.0.join("target/release/probe.exe")),
            None
        );
    }

    #[test]
    fn an_explicit_sdks_root_gives_exactly_the_pinned_include_dir() {
        let scratch = Scratch::new("explicit");
        scratch.stub("sdks/ags-6.3.1/hlsl");
        scratch.stub("sdks/ags-6.9.9/hlsl");
        let dirs = ToolDirs::under_sdks(scratch.0.join("sdks"));
        let exe = scratch.0.join("elsewhere/probe.exe");
        assert_eq!(
            include_dir(&dirs, &exe),
            Some(scratch.0.join("sdks/ags-6.3.1/hlsl"))
        );
    }

    #[test]
    fn an_explicit_sdks_root_never_falls_back_to_another_ags_version() {
        let scratch = Scratch::new("explicit-other-version");
        scratch.stub("sdks/ags-6.2.0/hlsl");
        let dirs = ToolDirs::under_sdks(scratch.0.join("sdks"));
        assert_eq!(include_dir(&dirs, &scratch.0.join("probe.exe")), None);
    }

    #[test]
    fn a_relative_sdks_root_is_never_resolved_against_the_current_directory() {
        let dirs = ToolDirs::under_sdks(PathBuf::from("target/sdks"));
        assert_eq!(include_dir(&dirs, Path::new(r"C:\x\probe.exe")), None);
    }

    #[test]
    fn an_explicit_sdks_root_without_the_include_file_is_not_an_include_dir() {
        let scratch = Scratch::new("explicit-empty");
        std::fs::create_dir_all(scratch.0.join("sdks/ags-6.3.1/hlsl")).expect("create sdk dir");
        let dirs = ToolDirs::under_sdks(scratch.0.join("sdks"));
        assert_eq!(include_dir(&dirs, &scratch.0.join("probe.exe")), None);
    }

    #[test]
    fn an_explicit_sdks_root_ignores_a_walk_up_hit() {
        let scratch = Scratch::new("explicit-no-walk");
        scratch.stub("target/sdks/ags-6.3.1/hlsl");
        let exe = scratch.0.join("target/release/examples/probe.exe");
        let dirs = ToolDirs::under_sdks(scratch.0.join("unrelated/sdks"));
        assert_eq!(include_dir(&dirs, &exe), None);
    }

    #[test]
    fn without_an_sdks_root_the_include_dir_is_found_by_walking_up() {
        let scratch = Scratch::new("walk-up");
        scratch.stub("target/sdks/ags-6.3.1/hlsl");
        let exe = scratch.0.join("target/release/examples/probe.exe");
        assert_eq!(
            include_dir(&ToolDirs::default(), &exe),
            Some(scratch.0.join("target/sdks/ags-6.3.1/hlsl"))
        );
    }

    #[test]
    fn the_missing_include_reason_names_the_fix_and_no_absolute_path() {
        let reason = missing_include_reason();
        assert!(reason.contains("cargo xtask fetch-sdks"), "{reason}");
        assert!(reason.contains("ags-6.3.1"), "{reason}");
        assert!(reason.contains(INCLUDE_FILE), "{reason}");
        assert!(
            !reason.contains(":\\") && !reason.contains(":/"),
            "{reason}"
        );
    }
}
