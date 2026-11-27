//! Launcher binary: run a title, inspect it and write report.json.
#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let code = match emax_launcher::cli::run(&args, &mut io::stdout().lock()) {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(io::stderr(), "emax-launcher: {err}");
            err.exit_code()
        }
    };
    match code {
        0 => ExitCode::SUCCESS,
        // `ExitCode` carries only a `u8`; a run's code is a 32-bit DWORD (the title's `0x45`, a trap's
        // `0xE0A0_0002`), so end the process with the full value (Windows reads the DWORD; the `i32` is only the same
        // bits).
        code => std::process::exit(code as i32),
    }
}
