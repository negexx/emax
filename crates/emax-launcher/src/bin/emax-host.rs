//! `emax-host`: runs one title image in this process.
//!
//! `emax-host --image <abs path> --scratch <abs dir> [--relocate]`
//!
//! The launcher starts this binary with a minimal environment and a stdout pipe, and reads the JSON event stream from
//! it. On success the process's own exit code is the title's; a loader failure is one of the reserved
//! [`emax_loader::ExitCode`] values with a one-line message on stderr.
#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::{OsString, c_void};
use std::io::Write;
use std::path::PathBuf;

use emax_loader::tls::{TlsCallback, forward_tls_callback};
use emax_loader::{BasePolicy, BootOptions, ExitCode, StdoutSink, boot};

const USAGE: &str = "usage: emax-host --image <abs path> --scratch <abs dir> [--relocate]";

/// The callback registered with Windows. Exported (through `build.rs`) so `tests/host_tls_registration.rs` can match
/// the TLS directory's entries against this exact address: Rust std registers a callback of its own, so "the host has
/// a TLS callback" stays true even with this registration deleted.
#[unsafe(no_mangle)]
unsafe extern "system" fn emax_host_tls_callback(
    module: *mut c_void,
    reason: u32,
    reserved: *mut c_void,
) {
    // SAFETY: Windows calls a TLS callback with exactly this module handle, reason and reserved value, which is the
    // contract `forward_tls_callback` documents.
    unsafe { forward_tls_callback(module, reason, reserved) }
}

/// Registers the loader's TLS callback with the same `.CRT$XLB` array the test title uses. Windows calls the whole
/// array for this process's attach and for every thread attach and detach in it, which is how a thread the host never
/// created still reaches `forward_tls_callback` — and, through it, the title's own callbacks.
///
/// A single pointer, not a null-terminated array: `.CRT$XLB` contributions merge in link order, and a `None` here
/// would end the list before std's own TLS callback, silently disabling std's thread-local destructor guard. The CRT's
/// `__xl_z` marker terminates the merged array.
#[unsafe(link_section = ".CRT$XLB")]
#[used]
static LOADER_TLS_CALLBACK: TlsCallback = emax_host_tls_callback;

fn main() {
    let args = match Args::parse(std::env::args_os().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "emax-host: {message}\n{USAGE}");
            // `ExitCode::from` takes a `u8` and would truncate a reserved code; the OS reads the DWORD.
            std::process::exit(ExitCode::BadArguments as u32 as i32);
        }
    };
    let base_policy = if args.relocate {
        BasePolicy::ForceRelocate
    } else {
        BasePolicy::AllowRelocate
    };
    let options = BootOptions {
        image: &args.image,
        scratch: &args.scratch,
        base_policy,
    };
    // SAFETY: this is the production call site for exactly the case `boot` documents. This process is the dedicated,
    // disposable host the launcher started for one supplied title; its command line names the image and scratch
    // directory, and it does nothing else with native code. `boot` only returns on failure: on success it calls the
    // title's entry and ends the process with the title's code.
    match unsafe { boot(options, &StdoutSink) } {
        Ok(never) => match never {},
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "emax-host: {error}");
            std::process::exit(ExitCode::LoaderFailed as u32 as i32);
        }
    }
}

/// The host's own command line.
struct Args {
    image: PathBuf,
    scratch: PathBuf,
    relocate: bool,
}

impl Args {
    /// Reads `--image`, `--scratch` and `--relocate`, rejecting everything else. Both paths must be absolute: the host
    /// runs with its own working directory, so a path relative to the launcher's would name a different file here.
    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let mut image = None;
        let mut scratch = None;
        let mut relocate = false;
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--image") => {
                    let path = args.next().ok_or("--image needs a path")?;
                    if image.replace(PathBuf::from(path)).is_some() {
                        return Err("--image is given twice".to_owned());
                    }
                }
                Some("--scratch") => {
                    let path = args.next().ok_or("--scratch needs a path")?;
                    if scratch.replace(PathBuf::from(path)).is_some() {
                        return Err("--scratch is given twice".to_owned());
                    }
                }
                Some("--relocate") => relocate = true,
                _ => return Err(format!("unknown argument {:?}", arg.to_string_lossy())),
            }
        }
        let image = image.ok_or("--image is missing")?;
        let scratch = scratch.ok_or("--scratch is missing")?;
        if !image.is_absolute() {
            return Err(format!("--image must be absolute: {}", image.display()));
        }
        if !scratch.is_absolute() {
            return Err(format!("--scratch must be absolute: {}", scratch.display()));
        }
        Ok(Self {
            image,
            scratch,
            relocate,
        })
    }
}
