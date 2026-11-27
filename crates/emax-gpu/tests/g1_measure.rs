//! The G1 measurement routines: the section-view refusal, the address-open rules and the
//! bandwidth of every home of title memory.

#![allow(clippy::expect_used, clippy::print_stdout)]

use emax_core::switches::TestAdapter;
use emax_gpu::memory::measure::{aligned_window, from_address_rules, home_bandwidth, section_view};
use emax_gpu::probe::commit_status;
use emax_gpu::{GpuDevice, GpuError, create_device};
use serde_json::Value;

const MIB: u64 = 1 << 20;
/// The most system commit a refusal may move: other processes share the figure.
const COMMIT_DRIFT_LIMIT: u64 = 16 * MIB;

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

fn value<'a>(measurements: &'a [(String, Value)], key: &str) -> &'a Value {
    measurements
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
        .unwrap_or_else(|| panic!("the measurements must carry {key}: {measurements:#?}"))
}

fn option<'a>(measurements: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
    measurements
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

fn print_measurements(routine: &str, measurements: &[(String, Value)]) {
    println!("{routine}:");
    for (key, value) in measurements {
        println!("  {key} = {value}");
    }
}

#[test]
fn section_view_refuses_without_consent() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let before = commit_status()
        .expect("the system commit figures must be readable")
        .total_bytes;

    let refused = section_view(&dev, false);

    let after = commit_status()
        .expect("the system commit figures must be readable")
        .total_bytes;
    assert!(
        matches!(refused, Err(GpuError::Unsupported(reason)) if reason.contains("--accept-commit-loss")),
        "a section view needs --accept-commit-loss, got {refused:?}"
    );
    let moved = before.abs_diff(after);
    assert!(
        moved < COMMIT_DRIFT_LIMIT,
        "a refused section_view must not touch memory; commit moved by {moved} bytes"
    );
    println!(
        "section_view refusal: {refused:?}; commit_total moved by {moved} bytes ({before} -> {after})"
    );

    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn aligned_window_refuses_a_window_smaller_than_its_copy() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");

    // 1 MiB is a valid stride window but shorter than the 64 MiB copy the routine verifies.
    let refused = aligned_window(&dev, MIB);

    assert!(
        matches!(refused, Err(GpuError::BadRange { len, .. }) if len == MIB),
        "a window shorter than the verified copy must be refused as a bad range, got {refused:?}"
    );
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn from_address_rules_reports_its_keys() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");

    let measurements = from_address_rules(&dev).expect("the rules must be measured");
    print_measurements("from_address_rules", &measurements);

    assert!(
        value(&measurements, "device13").is_boolean(),
        "device13 must be a bool: {measurements:#?}"
    );
    assert_eq!(
        value(&measurements, "whole_ok"),
        &Value::Bool(true),
        "a whole allocation must open from its base: {measurements:#?}"
    );
    let non_base = value(&measurements, "non_base_hresult")
        .as_str()
        .unwrap_or_else(|| panic!("non_base_hresult must be an HRESULT: {measurements:#?}"));
    assert!(
        non_base.starts_with("0x"),
        "non_base_hresult must be an HRESULT, was {non_base:?}"
    );
    assert_ne!(
        non_base, "0x00000000",
        "a non-base address must be refused with a failure code"
    );

    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn home_bandwidth_reports_every_home() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");

    let measurements = home_bandwidth(&dev).expect("the bandwidth must be measured");
    print_measurements("home_bandwidth", &measurements);

    let key = |home: &str, direction: &str| format!("{home}_{direction}_gbps_median");
    for direction in ["read", "write"] {
        for home in ["imported", "default"] {
            let name = key(home, direction);
            let gbps = value(&measurements, &name)
                .as_f64()
                .unwrap_or_else(|| panic!("{name} must be a number: {measurements:#?}"));
            assert!(gbps > 0.0, "{name} must be positive, was {gbps}");
        }
        // The custom L0 heap and GPU upload heaps are optional: a refusal leaves its keys out
        // and records a text reason instead. Whatever is reported must be a real number.
        for home in ["custom_l0", "gpu_upload"] {
            let name = key(home, direction);
            if let Some(value) = option(&measurements, &name) {
                let gbps = value
                    .as_f64()
                    .unwrap_or_else(|| panic!("{name} must be a number: {measurements:#?}"));
                assert!(gbps > 0.0, "{name} must be positive, was {gbps}");
            }
        }
    }

    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}
