//! Presents 120 generated clears through a real DXGI window.
//!
//! Run with `cargo run -p emax-gpu --features presentation-smoke --example first_frame`; the
//! adapter follows `EMAX_TEST_ADAPTER` (warp by default). The exit code is zero only for 120
//! successful presents, both back buffers, a confirmed final drain and a healthy device.

use std::process::ExitCode;

use emax_core::switches::TestAdapter;
use emax_gpu::run_first_frame;
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .finish();
    if tracing::subscriber::set_global_default(subscriber).is_err() {
        return ExitCode::from(2);
    }
    let adapter = match TestAdapter::from_env() {
        Ok(adapter) => adapter,
        Err(error) => {
            tracing::error!(%error, "invalid adapter selection");
            return ExitCode::from(2);
        }
    };
    match run_first_frame(adapter) {
        Ok(report) => {
            tracing::info!(
                adapter = report.adapter.as_str(),
                accepted = report.accepted,
                back_buffers = ?report.indices_seen,
                "first-frame smoke complete"
            );
            ExitCode::SUCCESS
        }
        Err(failure) => {
            tracing::error!(%failure, "first-frame smoke incomplete");
            ExitCode::from(1)
        }
    }
}
