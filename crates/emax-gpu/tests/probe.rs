//! Probe tests. Helpers here are not `#[test]` fns, so `expect` is allowed file-wide.
#![allow(clippy::expect_used)]

use emax_core::switches::TestAdapter;
use emax_gpu::probe::{
    InjectedOom, MAX_SAFE_COPY_BYTES, MeasuredValue, ProbeContext, ProbeName, ProbeOutcome,
    ProbeStatus, ToolDirs, machine_info, run,
};

const MIB: u64 = 1 << 20;
const ADDRESS_TEST_CEILING: u64 = 256 * MIB;
const FILE_MAPPING_TEST_CEILING: u64 = 128 * MIB;

/// The suite never does a full-size heap search: opened heaps are the suspected source of
/// commit charge left behind after a process exits.
fn context_for(name: ProbeName) -> ProbeContext {
    ProbeContext {
        max_search_bytes: match name {
            ProbeName::HeapFromAddress => Some(ADDRESS_TEST_CEILING),
            ProbeName::HeapFromFileMapping => Some(FILE_MAPPING_TEST_CEILING),
            _ => None,
        },
        ..ProbeContext::new(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
    }
}

/// Where the shader tests find the tools: the workspace's `target/sdks` and its `probe-dlls`
/// staging directory (filled by `cargo xtask probe --stage-tests`). A compile-time path, so it
/// does not depend on where cargo puts the test exe or on `CARGO_TARGET_DIR`.
fn workspace_tool_dirs() -> ToolDirs {
    ToolDirs::under_sdks(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/sdks"))
}

#[test]
fn the_workspace_tool_dirs_are_absolute_and_name_the_staging_directory() {
    let dirs = workspace_tool_dirs();
    let dlls = dirs.dlls.expect("a staging directory");
    assert!(dlls.is_absolute(), "{dlls:?}");
    assert!(
        dlls.ends_with(std::path::Path::new("sdks").join(emax_gpu::probe::STAGED_DLLS_DIR)),
        "{dlls:?}"
    );
    assert!(dirs.sdks.expect("an sdks root").is_absolute());
}

fn run_probe(name: ProbeName) -> ProbeOutcome {
    run(name, &context_for(name)).expect("probe must reach a recorded outcome")
}

fn assert_heap_outcome_is_sound(outcome: &ProbeOutcome) {
    assert!(
        outcome.debug_layer,
        "debug layer must be on for heap probes"
    );
    assert!(
        !matches!(outcome.status, ProbeStatus::DeviceRemoved { .. }),
        "default mode must not lose the device: {outcome:#?}"
    );
    if outcome.status == ProbeStatus::Supported {
        assert_eq!(
            outcome.measurement("copy_verified"),
            Some(&MeasuredValue::Bool(true)),
            "{outcome:#?}"
        );
        assert_eq!(
            outcome.measurement("copy_validation_errors"),
            Some(&MeasuredValue::U64(0)),
            "{outcome:#?}"
        );
    }
}

#[test]
fn feature_matrix_on_warp_reports_shader_model_and_machine_info() {
    let outcome = run_probe(ProbeName::FeatureMatrix);
    assert_eq!(outcome.status, ProbeStatus::Supported, "{outcome:#?}");
    let Some(MeasuredValue::U64(raw)) = outcome.measurement("shader_model_raw") else {
        panic!("shader_model_raw missing: {outcome:#?}");
    };
    assert!(*raw >= 0x60, "shader model {raw:#x} is below 6.0");

    let info = machine_info(&context_for(ProbeName::FeatureMatrix)).expect("machine info");
    assert!(!info.driver_version.is_empty());
    assert!(
        !info.driver_version.starts_with("unavailable"),
        "driver version query failed: {}",
        info.driver_version
    );
    assert!(!info.adapter_name.is_empty());
    assert_eq!(info.runtime, "os");
    assert_ne!(info.os_build, "unknown");
}

/// The limits every default-mode heap run must respect.
fn assert_default_mode_limits(outcome: &ProbeOutcome, ceiling: u64) {
    assert_eq!(
        outcome.measurement("search_ceiling"),
        Some(&MeasuredValue::Bytes(ceiling)),
        "{outcome:#?}"
    );
    let Some(MeasuredValue::Bytes(max)) = outcome.measurement("max_bytes") else {
        panic!("no max_bytes recorded: {outcome:#?}");
    };
    assert!(*max <= ceiling, "searched up to {max} bytes: {outcome:#?}");
    if let Some(MeasuredValue::Bytes(copied)) = outcome.measurement("copy_bytes") {
        assert!(
            *copied <= MAX_SAFE_COPY_BYTES,
            "copied {copied} bytes in default mode: {outcome:#?}"
        );
    }
    for key in ["stress_copy_ms", "stress_planned_bytes", "stress_device_ok"] {
        assert!(
            outcome.measurement(key).is_none(),
            "recorded {key} without --stress: {outcome:#?}"
        );
    }
}

#[test]
fn heap_from_address_on_warp_returns_a_status() {
    let outcome = run_probe(ProbeName::HeapFromAddress);
    assert_eq!(outcome.name, ProbeName::HeapFromAddress);
    assert_heap_outcome_is_sound(&outcome);
    assert_default_mode_limits(&outcome, ADDRESS_TEST_CEILING);
}

// Opt-in: opened file-mapping heaps leak about their size in commit until reboot, so no test in
// the normal run may open one. The search-ceiling logic is covered by unit tests that don't.
#[test]
#[ignore = "opens a file-mapping heap, which leaks ~ its size in commit until reboot (see ADR 0003)"]
fn heap_from_file_mapping_on_warp_returns_a_status() {
    let outcome = run_probe(ProbeName::HeapFromFileMapping);
    assert_eq!(outcome.name, ProbeName::HeapFromFileMapping);
    assert_heap_outcome_is_sound(&outcome);
    assert_default_mode_limits(&outcome, FILE_MAPPING_TEST_CEILING);
}

#[test]
fn default_mode_never_copies_more_than_64_mib() {
    assert_eq!(MAX_SAFE_COPY_BYTES, 64 << 20);
    let outcome = run_probe(ProbeName::HeapFromAddress);
    let Some(MeasuredValue::Bytes(copied)) = outcome.measurement("copy_bytes") else {
        panic!("the address probe made no copy: {outcome:#?}");
    };
    assert!(*copied <= MAX_SAFE_COPY_BYTES, "copied {copied} bytes");
}

#[cfg(not(feature = "probe-shaders"))]
#[test]
fn shader_probes_report_unsupported_when_built_without_probe_shaders() {
    for name in [ProbeName::AgsLoadDwordAtAddr, ProbeName::WaveSize64] {
        let outcome = run_probe(name);
        assert_eq!(
            outcome.status,
            ProbeStatus::Unsupported {
                reason: "built without probe-shaders".to_owned()
            },
            "{outcome:#?}"
        );
    }
}

/// Always WARP, whatever `EMAX_TEST_ADAPTER` says: the point is the non-AMD path. With the
/// feature off the probe is not built, which is also `Unsupported`.
#[test]
fn ags_probe_is_unsupported_on_warp() {
    let ctx = ProbeContext {
        tool_dirs: workspace_tool_dirs(),
        ..ProbeContext::new(TestAdapter::Warp)
    };
    let outcome = run(ProbeName::AgsLoadDwordAtAddr, &ctx).expect("probe must reach an outcome");
    let ProbeStatus::Unsupported { reason } = &outcome.status else {
        panic!("expected Unsupported: {outcome:#?}");
    };
    #[cfg(feature = "probe-shaders")]
    assert!(reason.contains("not AMD"), "{reason}");
    #[cfg(not(feature = "probe-shaders"))]
    assert_eq!(reason, "built without probe-shaders");
}

/// True if the shader tool DLLs sit in the workspace staging directory, where the shader tests
/// point the probes.
#[cfg(feature = "probe-shaders")]
fn tool_dlls_are_staged() -> bool {
    let dir = workspace_tool_dirs().dlls.expect("a staging directory");
    ["dxil.dll", "dxcompiler.dll"]
        .iter()
        .all(|name| dir.join(name).is_file())
}

#[cfg(feature = "probe-shaders")]
#[test]
fn wave_size_64_is_unsupported_on_warp() {
    let ctx = ProbeContext {
        tool_dirs: workspace_tool_dirs(),
        ..ProbeContext::new(TestAdapter::Warp)
    };
    let outcome = run(ProbeName::WaveSize64, &ctx).expect("probe must reach an outcome");
    let ProbeStatus::Unsupported { reason } = &outcome.status else {
        panic!("expected Unsupported: {outcome:#?}");
    };
    // Without staged DLLs the shader tools cannot load; with them, WARP rejects the attribute.
    let expected = if tool_dlls_are_staged() {
        "was rejected"
    } else {
        "could not be used"
    };
    assert!(reason.contains(expected), "{reason}");
}

#[cfg(feature = "probe-shaders")]
#[test]
#[ignore = "needs fetch-sdks, cargo xtask probe --stage-tests and an AMD RDNA GPU (wave64)"]
fn wave_size_64_on_hw_reports_64() {
    let ctx = ProbeContext {
        tool_dirs: workspace_tool_dirs(),
        ..ProbeContext::new(TestAdapter::Hardware)
    };
    let outcome = run(ProbeName::WaveSize64, &ctx).expect("probe must reach an outcome");
    assert_eq!(outcome.status, ProbeStatus::Supported, "{outcome:#?}");
    assert_eq!(
        outcome.measurement("wave_size_attr_lanes"),
        Some(&MeasuredValue::U64(64)),
        "{outcome:#?}"
    );
    for (key, expected) in [
        ("wave_size_attr_lane_index_max", 63),
        ("wave_size_attr_first_lanes", 1),
        ("wave_size_attr_active_bits", 64),
    ] {
        assert_eq!(
            outcome.measurement(key),
            Some(&MeasuredValue::U64(expected)),
            "{key}: {outcome:#?}"
        );
    }
}

#[cfg(feature = "probe-shaders")]
#[test]
#[ignore = "needs fetch-sdks and cargo xtask probe --stage-tests"]
fn wave_size_64_on_warp_records_lane_counts_when_dlls_are_staged() {
    let ctx = ProbeContext {
        tool_dirs: workspace_tool_dirs(),
        ..ProbeContext::new(TestAdapter::Warp)
    };
    let outcome = run(ProbeName::WaveSize64, &ctx).expect("probe must reach an outcome");
    let ProbeStatus::Unsupported { reason } = &outcome.status else {
        panic!("expected Unsupported: {outcome:#?}");
    };
    assert!(reason.contains("was rejected"), "{reason}");
    assert!(
        outcome.measurement("wave_lane_count_max").is_some(),
        "{outcome:#?}"
    );
}

#[cfg(feature = "probe-shaders")]
#[test]
#[ignore = "needs fetch-sdks, cargo xtask probe --stage-tests and an AMD RDNA GPU"]
#[allow(clippy::print_stderr, reason = "the skip line is the point")]
fn ags_load_dword_on_amd_hw_verifies_the_loaded_value() {
    let ctx = ProbeContext {
        tool_dirs: workspace_tool_dirs(),
        ..ProbeContext::new(TestAdapter::Hardware)
    };
    let outcome = run(ProbeName::AgsLoadDwordAtAddr, &ctx).expect("probe must reach an outcome");
    if outcome.measurement("vendor_id") != Some(&MeasuredValue::U64(0x1002)) {
        eprintln!(
            "SKIPPED ags_load_dword_on_amd_hw_verifies_the_loaded_value: the hardware adapter is not AMD"
        );
        return;
    }
    assert_eq!(outcome.status, ProbeStatus::Supported, "{outcome:#?}");
    assert!(
        outcome
            .measurement("ags_device_refs_after_destroy")
            .is_some(),
        "{outcome:#?}"
    );
    assert_eq!(
        outcome.measurement("ags_init_after_device_creation"),
        Some(&MeasuredValue::Bool(true)),
        "{outcome:#?}"
    );
    assert_eq!(
        outcome.measurement("load_verified"),
        Some(&MeasuredValue::Bool(true)),
        "{outcome:#?}"
    );
}

#[test]
#[ignore = "opens a 256 MiB file-mapping heap, which may leave commit charge behind; run on purpose"]
fn file_mapping_commit_leak_probe_returns_a_status() {
    let outcome = run_probe(ProbeName::FileMappingCommitLeak);
    assert_eq!(outcome.name, ProbeName::FileMappingCommitLeak);
    assert!(
        !matches!(outcome.status, ProbeStatus::DeviceRemoved { .. }),
        "{outcome:#?}"
    );
}

#[test]
fn a_context_without_the_debug_layer_creates_a_device_with_no_info_queue() {
    let ctx = ProbeContext {
        debug_layer: false,
        ..context_for(ProbeName::FeatureMatrix)
    };
    let dev = ctx.device().expect("device without the debug layer");
    assert!(
        dev.validation_errors().is_err(),
        "no debug layer means no info queue"
    );
    let outcome = run(ProbeName::FeatureMatrix, &ctx).expect("feature matrix");
    assert!(!outcome.debug_layer, "{outcome:#?}");
    assert_eq!(outcome.status, ProbeStatus::Supported, "{outcome:#?}");
}

#[test]
#[ignore = "opens a 256 MiB file-mapping heap without a CPU view, which leaks commit until reboot (see ADR 0003)"]
fn file_mapping_commit_leak_without_a_view_skips_the_copy() {
    let ctx = ProbeContext {
        map_view: false,
        ..context_for(ProbeName::FileMappingCommitLeak)
    };
    let outcome = run(ProbeName::FileMappingCommitLeak, &ctx).expect("probe outcome");
    assert_eq!(
        outcome.measurement("variant_cpu_view"),
        Some(&MeasuredValue::Bool(false)),
        "{outcome:#?}"
    );
    assert!(outcome.measurement("copy_bytes").is_none(), "{outcome:#?}");
}

#[test]
fn gpu_upload_heap_on_warp_returns_a_status() {
    let outcome = run_probe(ProbeName::GpuUploadHeap);
    assert_eq!(outcome.name, ProbeName::GpuUploadHeap);
    assert!(outcome.debug_layer, "{outcome:#?}");
    assert!(
        !matches!(
            outcome.status,
            ProbeStatus::DeviceRemoved { .. } | ProbeStatus::Failed { .. }
        ),
        "{outcome:#?}"
    );
    let Some(MeasuredValue::Bool(supported)) = outcome.measurement("gpu_upload_heap_supported")
    else {
        panic!("gpu_upload_heap_supported missing: {outcome:#?}");
    };
    match &outcome.status {
        ProbeStatus::Supported => {
            assert!(*supported, "{outcome:#?}");
            assert_eq!(
                outcome.measurement("copy_verified"),
                Some(&MeasuredValue::Bool(true)),
                "{outcome:#?}"
            );
            assert!(outcome.measurement("large_buffer_ok").is_some());
            assert!(outcome.measurement("dedicated_vram").is_some());
            assert!(outcome.measurement("runtime").is_some());
        }
        ProbeStatus::Unsupported { reason } => {
            assert!(!*supported, "{outcome:#?}");
            assert!(!reason.is_empty());
        }
        other => panic!("unexpected status {other:?}: {outcome:#?}"),
    }
}

#[test]
fn example_candidates_try_the_env_target_dir_then_the_workspace_then_the_exe() {
    let candidates = example_candidates(
        Some(std::path::PathBuf::from("/scratch/target")),
        std::path::Path::new("/repo/crates/emax-gpu"),
        std::path::Path::new("/repo/target/debug/deps/probe-1234.exe"),
        "debug",
        "probe",
    );
    assert_eq!(
        candidates,
        [
            std::path::PathBuf::from("/scratch/target/debug/examples/probe.exe"),
            std::path::PathBuf::from("/repo/crates/emax-gpu/../../target/debug/examples/probe.exe"),
            std::path::PathBuf::from("/repo/target/debug/examples/probe.exe"),
        ]
    );
}

#[test]
fn example_candidates_skip_the_env_target_dir_when_it_is_unset() {
    let candidates = example_candidates(
        None,
        std::path::Path::new("/repo/crates/emax-gpu"),
        std::path::Path::new("/repo/target/release/deps/probe_agility-1234.exe"),
        "release",
        "probe_agility",
    );
    assert_eq!(
        candidates,
        [
            std::path::PathBuf::from(
                "/repo/crates/emax-gpu/../../target/release/examples/probe_agility.exe"
            ),
            std::path::PathBuf::from("/repo/target/release/examples/probe_agility.exe"),
        ]
    );
}

#[test]
fn the_build_hint_names_the_profile_of_this_test_build() {
    assert_eq!(
        build_examples_command("debug"),
        "cargo build -p emax-gpu --examples"
    );
    assert_eq!(
        build_examples_command("release"),
        "cargo build -p emax-gpu --examples --release"
    );
}

/// The command that builds the examples a test of the given profile reads.
fn build_examples_command(profile: &str) -> String {
    let release = if profile == "release" {
        " --release"
    } else {
        ""
    };
    format!("cargo build -p emax-gpu --examples{release}")
}

/// Where `built_example` looks for `<name>.exe`, in the order it tries them. The exe-relative path
/// comes last because test binaries have moved between cargo versions.
fn example_candidates(
    env_target_dir: Option<std::path::PathBuf>,
    manifest_dir: &std::path::Path,
    current_exe: &std::path::Path,
    profile: &str,
    name: &str,
) -> Vec<std::path::PathBuf> {
    let file = format!("{name}.exe");
    let mut candidates = Vec::with_capacity(3);
    candidates.extend(env_target_dir.map(|dir| dir.join(profile).join("examples").join(&file)));
    candidates.push(
        manifest_dir
            .join("../../target")
            .join(profile)
            .join("examples")
            .join(&file),
    );
    candidates.extend(
        current_exe
            .parent()
            .and_then(std::path::Path::parent)
            .map(|profile_dir| profile_dir.join("examples").join(&file)),
    );
    candidates
}

/// The example binary `target/<profile>/examples/<name>.exe`, from the first candidate that exists.
///
/// The tests read these exes, so they must exist before the test run: CI builds them in a separate
/// step. Locally, build them first with the same profile ([`build_examples_command`]). Only this
/// test build's own profile is looked at, on purpose: the tests inspect what that build produced.
fn built_example(name: &str) -> std::path::PathBuf {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let current_exe = std::env::current_exe().expect("test exe path");
    let candidates = example_candidates(
        std::env::var_os("CARGO_TARGET_DIR").map(std::path::PathBuf::from),
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
        &current_exe,
        profile,
        name,
    );
    if let Some(found) = candidates.iter().find(|path| path.is_file()) {
        return found.clone();
    }
    let tried = candidates
        .iter()
        .map(|path| format!("  {}", path.display()))
        .collect::<Vec<_>>()
        .join("\n");
    panic!(
        "example {name} is not built; tried:\n{tried}\ncurrent_exe: {}\nrun `{}`",
        current_exe.display(),
        build_examples_command(profile)
    );
}

fn example_bytes(example: &str) -> Vec<u8> {
    let path = built_example(example);
    std::fs::read(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

fn exported_names(example: &str) -> Vec<String> {
    let bytes = example_bytes(example);
    let image = emax_pe::PeImage::parse(&bytes).expect("example is a PE image");
    image
        .exports()
        .expect("export directory parses")
        .map(|exports| exports.names)
        .unwrap_or_default()
}

fn le_u16(bytes: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}

fn le_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// The RVA the export table gives for `symbol`: name table index, then ordinal, then function
/// table, read straight from the export directory.
fn export_rva(image: &emax_pe::PeImage<'_>, symbol: &str) -> u32 {
    use emax_pe::{DirectoryIndex, Rva};
    let bytes = image.bytes();
    let directory = image
        .data_directory(DirectoryIndex::Export)
        .expect("export directory");
    let header = image
        .rva_to_offset(directory.rva, 40)
        .expect("export directory header is mapped");
    let functions = le_u32(bytes, header + 28);
    let ordinals = le_u32(bytes, header + 36);
    let index = image
        .exports()
        .expect("export directory parses")
        .expect("exports present")
        .names
        .iter()
        .position(|name| name == symbol)
        .unwrap_or_else(|| panic!("{symbol} is not exported"));
    let ordinal_at = image
        .rva_to_offset(Rva(ordinals + 2 * index as u32), 2)
        .expect("ordinal table is mapped");
    let function_at = image
        .rva_to_offset(Rva(functions + 4 * le_u16(bytes, ordinal_at) as u32), 4)
        .expect("function table is mapped");
    le_u32(bytes, function_at)
}

#[test]
fn agility_example_exports_sdk_version() {
    let names = exported_names("probe_agility");
    for required in ["D3D12SDKVersion", "D3D12SDKPath"] {
        assert!(
            names.iter().any(|n| n == required),
            "probe_agility must export {required}; exports: {names:?}"
        );
    }
}

/// The loader reads a `const char*` from the `D3D12SDKPath` export, so the exported data must be
/// a pointer to `.\D3D12\`, not the text itself.
#[test]
fn agility_example_sdk_path_points_at_the_d3d12_subdirectory() {
    use emax_pe::Rva;
    let bytes = example_bytes("probe_agility");
    let image = emax_pe::PeImage::parse(&bytes).expect("example is a PE image");

    let pointer_at = image
        .rva_to_offset(Rva(export_rva(&image, "D3D12SDKPath")), 8)
        .expect("the pointer is in file-backed data");
    let pointer = u64::from_le_bytes(
        bytes[pointer_at..pointer_at + 8]
            .try_into()
            .expect("eight bytes"),
    );
    let text_rva = pointer
        .checked_sub(image.headers().preferred_base.get())
        .and_then(|rva| u32::try_from(rva).ok())
        .unwrap_or_else(|| panic!("pointer {pointer:#x} is not inside the image"));
    let text_at = image
        .rva_to_offset(Rva(text_rva), 9)
        .expect("the string is in file-backed data");
    assert_eq!(&bytes[text_at..text_at + 9], b".\\D3D12\\\0");
}

/// The version constants in the library must follow the pinned Agility package.
#[test]
fn agility_constants_match_the_pinned_package() {
    let pins_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../xtask/sdk-pins.txt");
    let pins = std::fs::read_to_string(&pins_path).expect("xtask/sdk-pins.txt is readable");
    let version = pins
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .map(|line| line.split('\t').collect::<Vec<_>>())
        .find(|fields| fields.first() == Some(&"agility"))
        .and_then(|fields| fields.get(1).map(|v| (*v).to_owned()))
        .expect("an agility record with a version field");
    assert_eq!(version, emax_gpu::probe::AGILITY_PACKAGE_VERSION);
    let minor = version.split('.').nth(1).expect("a minor version field");
    assert_eq!(
        minor.parse::<u32>().expect("numeric minor version"),
        emax_gpu::probe::AGILITY_SDK_VERSION
    );
}

#[test]
fn os_example_exports_no_agility_symbols() {
    let names = exported_names("probe");
    assert!(
        !names.iter().any(|n| n.starts_with("D3D12SDK")),
        "probe must use the OS runtime; exports: {names:?}"
    );
}

/// The stress path with the heap capped at the 64 MiB default copy size: one chunk, so the GPU
/// work stays within the default-mode limit while the chunking, readback and measurement code
/// all run.
#[test]
fn stress_copy_on_a_capped_heap_streams_one_chunk_and_records_the_measurements() {
    let ctx = ProbeContext {
        stress: true,
        max_search_bytes: Some(64 * MIB),
        ..context_for(ProbeName::HeapFromAddress)
    };
    let outcome = run(ProbeName::HeapFromAddress, &ctx).expect("probe outcome");
    assert_eq!(outcome.status, ProbeStatus::Supported, "{outcome:#?}");
    let get = |key: &str| outcome.measurement(key);
    assert_eq!(
        get("stress_chunks"),
        Some(&MeasuredValue::U64(1)),
        "{outcome:#?}"
    );
    assert_eq!(
        get("stress_chunk_bytes"),
        Some(&MeasuredValue::Bytes(256 * MIB))
    );
    assert_eq!(
        get("stress_planned_bytes"),
        Some(&MeasuredValue::Bytes(64 * MIB))
    );
    assert_eq!(get("stress_verified_chunks"), Some(&MeasuredValue::U64(1)));
    assert_eq!(get("stress_device_ok"), Some(&MeasuredValue::Bool(true)));
    assert!(get("stress_copy_ms").is_some() && get("stress_max_chunk_ms").is_some());
    assert_eq!(
        get("stress_copied_bytes"),
        Some(&MeasuredValue::Bytes(64 * MIB))
    );
    assert_eq!(
        get("stress_final_view_verified_chunks"),
        Some(&MeasuredValue::U64(1))
    );
    assert_eq!(
        get("stress_source"),
        Some(&MeasuredValue::Text(
            "256 MiB upload buffer, re-filled per chunk".to_owned()
        ))
    );
    assert!(
        get("stress_single_upload_buffer_ok").is_none(),
        "the transient single-buffer attempt is gone: {outcome:#?}"
    );
}

fn oom_context(injected_oom: InjectedOom, stress: bool) -> ProbeContext {
    ProbeContext {
        injected_oom,
        stress,
        max_search_bytes: Some(128 * MIB),
        ..context_for(ProbeName::HeapFromAddress)
    }
}

#[test]
fn an_oom_while_copying_against_the_max_heap_falls_back_to_a_copy_sized_heap() {
    let outcome = run(
        ProbeName::HeapFromAddress,
        &oom_context(InjectedOom::WhenLargerThanCopy, false),
    )
    .expect("probe outcome");
    assert_eq!(outcome.status, ProbeStatus::Supported, "{outcome:#?}");
    assert_eq!(
        outcome.measurement("max_bytes"),
        Some(&MeasuredValue::Bytes(128 * MIB)),
        "the search still measures the size limit"
    );
    assert_eq!(
        outcome.measurement("copy_heap_bytes"),
        Some(&MeasuredValue::Bytes(64 * MIB)),
        "{outcome:#?}"
    );
    assert_eq!(
        outcome.measurement("copy_heap_fallback_reason"),
        Some(&MeasuredValue::Text(
            "out of memory at create_upload_buffer with a max_bytes heap; copied into a copy_bytes heap"
                .to_owned()
        )),
        "{outcome:#?}"
    );
    assert_eq!(
        outcome.measurement("copy_verified"),
        Some(&MeasuredValue::Bool(true))
    );
    assert_eq!(
        outcome.measurement("copy_validation_errors"),
        Some(&MeasuredValue::U64(0))
    );
}

#[test]
fn when_the_fallback_copy_also_runs_out_of_memory_the_probe_is_skipped() {
    let outcome = run(
        ProbeName::HeapFromAddress,
        &oom_context(InjectedOom::Always, false),
    )
    .expect("probe outcome");
    assert_eq!(
        outcome.status,
        ProbeStatus::Skipped {
            reason: "insufficient memory for the safe copy".to_owned()
        },
        "{outcome:#?}"
    );
    assert_eq!(
        outcome.measurement("max_bytes"),
        Some(&MeasuredValue::Bytes(128 * MIB))
    );
}

/// Heap capped at 128 MiB, so the stress copy is two 64 MiB-or-smaller chunks of GPU work at
/// most; nothing is copied because the injected OOM fails first.
#[test]
fn an_oom_in_stress_mode_stays_a_failure_with_its_measurements() {
    let outcome = run(
        ProbeName::HeapFromAddress,
        &oom_context(InjectedOom::WhenLargerThanCopy, true),
    )
    .expect("probe outcome");
    assert_eq!(
        outcome.status,
        ProbeStatus::Failed {
            stage: "create_upload_buffer".to_owned(),
            hresult: 0x8007_000E_u32 as i32
        },
        "{outcome:#?}"
    );
    assert!(outcome.measurement("copy_heap_fallback_reason").is_none());
    assert_eq!(
        outcome.measurement("max_bytes"),
        Some(&MeasuredValue::Bytes(128 * MIB))
    );
}
