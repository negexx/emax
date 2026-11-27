//! Launcher binary: run a title, inspect it and write report.json.
#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match emax_launcher::cli::run(&args, &mut io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(io::stderr(), "emax-launcher: {err}");
            // `ExitCode` carries only a `u8`; a loader failure carries the host's reserved 32-bit code, so end the
            // process with the full value (Windows reads the DWORD; the `i32` is only the same bits).
            std::process::exit(err.exit_code() as i32)
        }
    }
}
