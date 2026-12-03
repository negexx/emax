//! Replays a synthetic fixture through the G1 clear path and prints its read-back pixels.
//!
//! Run with `cargo run -p emax-gpu --features synthetic-replay --example synthetic_replay --
//! <fixture> [--frames N] [--frame-log <path>]`; the adapter follows `EMAX_TEST_ADAPTER` (warp
//! by default). The exit code is zero only for an exact-pixel replay, one for a replay failure
//! and two for a usage, adapter or frame-log error.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use emax_core::switches::TestAdapter;
use emax_diag::frame_log::{DEFAULT_CAPACITY, FrameLog};
use emax_gpu::{ReplayOptions, run_synthetic_replay_with};
use tracing_subscriber::EnvFilter;

fn usage() -> ExitCode {
    tracing::error!("usage: synthetic_replay <fixture> [--frames N] [--frame-log <path>]");
    ExitCode::from(2)
}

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
    let mut fixture: Option<OsString> = None;
    let mut frames = 1u32;
    let mut frame_log_path: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--frames") => {
                let parsed = args
                    .next()
                    .and_then(|value| value.to_str().and_then(|text| text.parse::<u32>().ok()));
                let Some(count) = parsed else {
                    return usage();
                };
                frames = count;
            }
            Some("--frame-log") => {
                let Some(value) = args.next() else {
                    return usage();
                };
                frame_log_path = Some(PathBuf::from(value));
            }
            Some(flag) if flag.starts_with("--") => return usage(),
            _ => {
                if fixture.replace(arg).is_some() {
                    return usage();
                }
            }
        }
    }
    let Some(fixture) = fixture else {
        return usage();
    };
    let adapter = match TestAdapter::from_env() {
        Ok(adapter) => adapter,
        Err(error) => {
            tracing::error!(%error, "invalid adapter selection");
            return ExitCode::from(2);
        }
    };
    let frame_log = match frame_log_path {
        None => None,
        Some(path) => match FrameLog::create(&path, DEFAULT_CAPACITY) {
            Ok(sink) => Some(sink),
            Err(error) => {
                tracing::error!(%error, "cannot open the frame log");
                return ExitCode::from(2);
            }
        },
    };

    let options = ReplayOptions { frames, frame_log };
    match run_synthetic_replay_with(Path::new(&fixture), adapter, options) {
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
