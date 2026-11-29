//! Use EMAX_TEST_ADAPTER=warp or hw to select the measurement adapter.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

use emax_core::switches::TestAdapter;
use emax_gpu::probe::memory_budget::run_memory_budget;

fn main() -> ExitCode {
    let adapter = match TestAdapter::from_env() {
        Ok(adapter) => adapter,
        Err(error) => {
            eprintln!("Invalid adapter selection: {error}");
            return ExitCode::FAILURE;
        }
    };
    let report = run_memory_budget(adapter);
    println!("{report:#}");
    if report["status"] == "complete" {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
