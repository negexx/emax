#![allow(clippy::expect_used)]

use emax_core::switches::TestAdapter;
use emax_gpu::create_device;
use emax_gpu::probe::memory_budget::{MemoryBudgetSampler, Reading, run_memory_budget};
use serde_json::Value;

fn adapter() -> TestAdapter {
    TestAdapter::from_env().expect("an adapter selection")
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
