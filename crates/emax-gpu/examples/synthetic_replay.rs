//! Replays one synthetic fixture through the G1 clear path and prints its read-back pixels.
//!
//! Run with `cargo run -p emax-gpu --features synthetic-replay --example synthetic_replay --
//! <fixture>`; the adapter follows `EMAX_TEST_ADAPTER` (warp by default). The exit code is zero
//! only for an exact-pixel replay, one for a replay failure and two for a usage or adapter error.

use std::path::Path;
use std::process::ExitCode;

use emax_core::switches::TestAdapter;
use emax_gpu::run_synthetic_replay;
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

    let mut args = std::env::args_os().skip(1);
    let Some(path) = args.next() else {
        tracing::error!("usage: synthetic_replay <fixture>");
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        tracing::error!("usage: synthetic_replay <fixture>");
        return ExitCode::from(2);
    }
    let adapter = match TestAdapter::from_env() {
        Ok(adapter) => adapter,
        Err(error) => {
            tracing::error!(%error, "invalid adapter selection");
            return ExitCode::from(2);
        }
    };

    match run_synthetic_replay(Path::new(&path), adapter) {
        Ok(output) => {
            let first = output.pixels.first().copied().unwrap_or_default();
            tracing::info!(
                width = output.width,
                height = output.height,
                pixels = output.pixels.len(),
                first = %format!(
                    "{:02x}{:02x}{:02x}{:02x}",
                    first[0], first[1], first[2], first[3]
                ),
                "synthetic replay complete"
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!(%error, "synthetic replay failed");
            ExitCode::from(1)
        }
    }
}
