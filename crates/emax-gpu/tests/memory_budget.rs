#![allow(clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use emax_core::switches::TestAdapter;
use emax_gpu::create_device;
use emax_gpu::probe::memory_budget::{MemoryBudgetSampler, Reading, run_memory_budget};
use serde_json::Value;

fn adapter() -> TestAdapter {
    TestAdapter::from_env().expect("an adapter selection")
}

/// Builds the example on demand because examples have no `CARGO_BIN_EXE_<name>` variable, and
/// returns the exe path. The build is limited to the example, so it never recurses into tests.
fn built_example() -> PathBuf {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build = Command::new(cargo);
    build.args([
        "build",
        "-q",
        "-p",
        "emax-gpu",
        "--example",
        "memory_budget",
        "--features",
        "test-memory",
    ]);
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    let build = build
        .output()
        .expect("cargo must start to build the memory_budget example");
    assert!(
        build.status.success(),
        "building the memory_budget example failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let current_exe = std::env::current_exe().expect("the test executable path");
    let mut candidates = Vec::new();
    if let Some(target) = std::env::var_os("CARGO_TARGET_DIR") {
        candidates.push(
            PathBuf::from(target)
                .join(profile)
                .join("examples")
                .join("memory_budget.exe"),
        );
    }
    candidates.push(
        manifest
            .join("../../target")
            .join(profile)
            .join("examples")
            .join("memory_budget.exe"),
    );
    if let Some(profile_dir) = current_exe.parent().and_then(Path::parent) {
        candidates.push(profile_dir.join("examples").join("memory_budget.exe"));
    }
    match candidates.iter().find(|path| path.is_file()) {
        Some(path) => path.clone(),
        None => {
            panic!("cargo built the memory_budget example but no candidate exists: {candidates:?}")
        }
    }
}

/// Spawns the real example with `selection` set on the child only, leaving this process'
/// environment untouched.
fn run_example(selection: &str) -> Output {
    Command::new(built_example())
        .env("EMAX_TEST_ADAPTER", selection)
        .output()
        .expect("the memory_budget example must start")
}

#[test]
fn example_reports_a_complete_warp_run_for_the_device_adapter() {
    let (name, luid) = {
        let device = create_device(TestAdapter::Warp).expect("a debug-enabled WARP device");
        (device.adapter().name.clone(), device.device_luid())
    };
    let output = run_example("warp");
    assert!(
        output.status.success(),
        "the WARP example run must exit 0:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value =
        serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("stdout is JSON");
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["status"], "complete", "{report}");
    assert_eq!(report["adapter"]["requested"], "warp");
    assert_eq!(report["adapter"]["name"], name);
    assert_eq!(report["adapter"]["luid"], luid);
}

#[test]
fn example_reports_an_invalid_adapter_selection_as_one_partial_report() {
    const INVALID: &str = "definitely-not-an-adapter";
    let output = run_example(INVALID);
    assert!(
        !output.status.success(),
        "the invalid-selection example run must exit nonzero"
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    let report: Value = serde_json::from_str(&stdout).expect("stdout is exactly one JSON value");
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["status"], "partial");
    assert_eq!(report["failure"]["stage"], "adapter_selection");
    assert_eq!(report["retirement"], "no_submission");
    assert_eq!(report["samples"].as_array().map(Vec::len), Some(0));
    assert!(
        report.get("observed_max").is_none(),
        "an unmeasured run must not invent an observed maximum"
    );
    for field in ["requested", "name", "luid"] {
        assert!(
            report["adapter"][field].is_null(),
            "adapter {field} must be null in the adapter-selection report"
        );
    }
    assert!(
        !stdout.contains(INVALID),
        "the raw invalid adapter value must not appear in the report"
    );
}

#[test]
fn sampler_reads_process_and_system_commit_separately() {
    let device = create_device(adapter()).expect("a debug-enabled device");
    let sampled = MemoryBudgetSampler::new(&device).sample();
    let Reading::Available(process) = sampled.process else {
        panic!("process memory was unavailable");
    };
    let Reading::Available(system) = sampled.system_commit else {
        panic!("system commit was unavailable");
    };
    assert!(process.private_commit_bytes > 0);
    assert!(process.working_set_bytes > 0);
    assert!(system.limit_bytes > 0);
    assert_eq!(
        system.headroom_bytes(),
        system.limit_bytes.saturating_sub(system.used_bytes)
    );
    assert!(matches!(
        sampled.physical_available_bytes,
        Reading::Available(_)
    ));
    for reading in [sampled.local, sampled.non_local] {
        if let Reading::Unavailable(reason) = reading {
            assert!(!reason.operation.is_empty());
        }
    }
}

#[test]
fn copy_burst_reports_held_bytes_and_idle_allocator_pairs() {
    let report = run_memory_budget(adapter());
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["status"], "complete", "{report}");
    let samples = report["samples"].as_array().expect("ordered samples");
    assert_eq!(samples.len(), 3);
    for ((sample, phase), bytes) in
        samples
            .iter()
            .zip(["baseline", "held", "retired"])
            .zip([0, 8 * 1024 * 1024, 0])
    {
        assert_eq!(sample["stage"], phase);
        assert_eq!(sample["copy_payload_held_bytes"], bytes);
        for segment in ["local", "non_local"] {
            let counter = &sample["memory"][segment];
            match counter["status"].as_str() {
                Some("available") => {
                    assert!(counter["usage_bytes"].is_u64());
                    assert!(counter["budget_bytes"].is_u64());
                }
                Some("unavailable") => {
                    assert!(counter["operation"].is_string());
                    assert_eq!(counter["usage_bytes"], Value::Null);
                }
                other => panic!("unexpected availability {other:?}"),
            }
        }
    }
    assert_eq!(samples[0]["idle_direct_pairs"], 0);
    assert_eq!(samples[1]["idle_direct_pairs"], 0);
    assert_eq!(samples[2]["idle_direct_pairs"], 8);
    assert_eq!(report["retirement"], "confirmed");
    assert_eq!(
        report["observed_max"]["copy_payload_held_bytes"],
        8 * 1024 * 1024
    );
    assert_eq!(report["observed_max"]["idle_direct_pairs"], 8);
}
