//! Use EMAX_TEST_ADAPTER=warp or hw to select the measurement adapter.
#![allow(clippy::print_stdout)]

use std::process::ExitCode;

use emax_core::switches::TestAdapter;
use emax_gpu::probe::memory_budget::{adapter_selection_failure_report, run_memory_budget};

fn main() -> ExitCode {
    let report = match TestAdapter::from_env() {
        Ok(adapter) => run_memory_budget(adapter),
        Err(_) => adapter_selection_failure_report(),
    };
    println!("{report:#}");
    if report["status"] == "complete" {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
