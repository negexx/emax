//! `emax-host`: runs one title image in this process.
//!
//! The launcher normally starts it with `EMAX_BOOT` naming a private `emax-boot.json`; the host reads that descriptor,
//! removes the variable from its environment, maps the inherited telemetry section, takes the inherited manifest pipe,
//! and only then prepares the title. It writes the v2 startup manifest on the dedicated pipe, counts stub calls and
//! claims the terminal word in the fixed mapping, and passes a discarding event sink so no stub or trap does pipe I/O.
//!
//! `emax-host --image <abs path> --scratch <abs dir> [--relocate]` remains for a direct diagnostic launch: no
//! descriptor, no mapping, and the legacy stdout event stream.
//!
//! On success the process's own exit code is the title's (or the winning terminal status); a loader failure is one of
//! the reserved [`emax_loader::ExitCode`] values with a one-line message on stderr.
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(debug_assertions)]
#[path = "emax-host/fixture.rs"]
mod fixture;

#[cfg(debug_assertions)]
use std::ffi::OsStr;
use std::ffi::c_void;
use std::io::Write;
use std::path::PathBuf;

use emax_launcher::boot::BootDescriptor;
use emax_launcher::spawn::{
    BOOTSTRAP_VARIABLE, PipeManifest, clear_inherited, map_snapshot, scrub_bootstrap,
};
use emax_loader::events::{Event, Telemetry};
use emax_loader::exit::RuntimeCounters;
use emax_loader::run::{BootChannels, ManifestSink, boot_with_channels};
use emax_loader::tls::{TlsCallback, forward_tls_callback};
use emax_loader::{BasePolicy, BootOptions, EventSink, ExitCode, StdoutSink, boot};

const USAGE: &str = "usage: emax-host --image <abs path> --scratch <abs dir> [--relocate]\n       \
       emax-host (with EMAX_BOOT naming the launcher's emax-boot.json) [-- <title args...>]";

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
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    #[cfg(debug_assertions)]
    if args
        .first()
        .is_some_and(|arg| arg == OsStr::new("--emax-hold"))
    {
        fixture::hold(&args[1..]);
    }
    #[cfg(debug_assertions)]
    if args
        .first()
        .is_some_and(|arg| arg == OsStr::new("--emax-hold-flood"))
    {
        fixture::hold_flood(&args[1..]);
    }
    let configuration = match Configuration::parse(args.into_iter()) {
        Ok(configuration) => configuration,
        Err(message) => fail(&message),
    };
    match configuration {
        Configuration::Direct(args) => run_direct(args),
        Configuration::Bootstrap(descriptor, title_args) => run_bootstrap(descriptor, &title_args),
    }
}

fn fail(message: &str) -> ! {
    let _ = writeln!(std::io::stderr(), "emax-host: {message}\n{USAGE}");
    // `ExitCode::from` takes a `u8` and would truncate a reserved code; the OS reads the DWORD.
    std::process::exit(ExitCode::BadArguments as u32 as i32);
}

fn boot_failed(error: emax_loader::LoaderError) -> ! {
    let _ = writeln!(std::io::stderr(), "emax-host: {error}");
    std::process::exit(ExitCode::LoaderFailed as u32 as i32);
}

/// The legacy direct launch: no descriptor, no mapping, the stdout event stream.
fn run_direct(args: DirectArgs) -> ! {
    let options = BootOptions {
        image: &args.image,
        scratch: &args.scratch,
        base_policy: if args.relocate {
            BasePolicy::ForceRelocate
        } else {
            BasePolicy::AllowRelocate
        },
    };
    // SAFETY: this is the production call site for exactly the case `boot` documents. This process is the dedicated,
    // disposable host the launcher started for one supplied title; its command line names the image and scratch
    // directory, and it does nothing else with native code. `boot` only returns on failure: on success it calls the
    // title's entry and ends the process with the title's code.
    match unsafe { boot(options, &StdoutSink) } {
        Ok(never) => match never {},
        Err(error) => boot_failed(error),
    }
}

/// The launcher's launch: the fixed mapping, the dedicated manifest pipe, and no event I/O from a stub or a trap.
fn run_bootstrap(descriptor: BootDescriptor, title_args: &[std::ffi::OsString]) -> ! {
    // An opted-in overlay is not mounted yet in this build. Refusing here keeps title code from running against the
    // read-only install; Task 3 replaces this with the mount and the structured `overlay_unavailable` refusal.
    if descriptor.overlay_root.is_some() {
        let _ = writeln!(std::io::stderr(), "emax-host: overlay unavailable");
        std::process::exit(ExitCode::LoaderFailed as u32 as i32);
    }
    #[cfg(debug_assertions)]
    if title_args
        .first()
        .is_some_and(|arg| arg == OsStr::new("--emax-fixture"))
    {
        fixture::run(descriptor, &title_args[1..]);
    }
    #[cfg(not(debug_assertions))]
    let _ = title_args;
    // The descriptor is in hand; the variable and the path it names are not title data and must not survive into
    // native code. This runs before any thread exists in this process.
    //
    // SAFETY: the host is still its startup thread here: it has created no thread and no title code exists yet.
    unsafe { scrub_bootstrap() };
    // The counter bank is this host's alone from here on: a descendant the title starts must not inherit the writable
    // section.
    if let Err(error) = clear_inherited(descriptor.snapshot_handle) {
        fail(&format!("cannot take over the runtime snapshot: {error}"));
    }
    let words = match map_snapshot(descriptor.snapshot_handle, descriptor.snapshot_bytes) {
        Ok(words) => words,
        Err(error) => fail(&format!("cannot map the runtime snapshot: {error}")),
    };
    let Some(counters) = RuntimeCounters::new(words) else {
        fail("the runtime snapshot is not the fixed layout");
    };
    // SAFETY: the descriptor's handle is this process's inherited manifest write end, and the leaked sink is its only
    // owner for the rest of the process.
    let manifest = match unsafe { PipeManifest::new(descriptor.manifest_handle) } {
        Ok(manifest) => manifest,
        Err(error) => fail(&format!("cannot open the startup manifest: {error}")),
    };
    let manifest: &'static dyn ManifestSink = Box::leak(Box::new(manifest));
    let options = BootOptions {
        image: &descriptor.image,
        scratch: &descriptor.scratch,
        base_policy: descriptor.base_policy,
    };
    // SAFETY: as `run_direct`; the descriptor names the one supplied title this disposable host was started for, and
    // the channels are the launcher's process-lifetime objects inherited through the handle list.
    match unsafe {
        boot_with_channels(
            options,
            &DISCARDING,
            BootChannels::attach(Telemetry::attach(counters), manifest),
        )
    } {
        Ok(never) => match never {},
        Err(error) => boot_failed(error),
    }
}

/// The sink used when the fixed mapping carries the telemetry: a stub call is one atomic update and a trap claims the
/// terminal word, so no diagnostic path may touch a pipe.
struct DiscardingSink;

impl EventSink for DiscardingSink {
    fn emit(&self, _event: &Event) {}
}

static DISCARDING: DiscardingSink = DiscardingSink;

/// The host's own command line. `EMAX_BOOT` and direct arguments are alternative configurations and are never
/// combined: one names the launcher's descriptor, the other is a person starting the host for diagnostics.
enum Configuration {
    Direct(DirectArgs),
    Bootstrap(BootDescriptor, Vec<std::ffi::OsString>),
}

impl Configuration {
    fn parse(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<Self, String> {
        let mut image = None;
        let mut scratch = None;
        let mut relocate = false;
        let mut direct = false;
        let mut title_args = Vec::new();
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--") => {
                    // The title's own arguments. They are part of the host's command line because the title shares
                    // this process, and they are not launcher configuration.
                    title_args.extend(args.by_ref());
                    break;
                }
                Some("--image") => {
                    direct = true;
                    let path = args.next().ok_or("--image needs a path")?;
                    if image.replace(PathBuf::from(path)).is_some() {
                        return Err("--image is given twice".to_owned());
                    }
                }
                Some("--scratch") => {
                    direct = true;
                    let path = args.next().ok_or("--scratch needs a path")?;
                    if scratch.replace(PathBuf::from(path)).is_some() {
                        return Err("--scratch is given twice".to_owned());
                    }
                }
                Some("--relocate") => {
                    direct = true;
                    relocate = true;
                }
                _ => return Err(format!("unknown argument {:?}", arg.to_string_lossy())),
            }
        }

        if std::env::var_os(BOOTSTRAP_VARIABLE).is_some() {
            if direct {
                return Err(
                    "the bootstrap descriptor and direct arguments cannot be combined".to_owned(),
                );
            }
            let Some(descriptor) =
                BootDescriptor::read_from_environment().map_err(|error| error.to_string())?
            else {
                return Err(format!("{BOOTSTRAP_VARIABLE} names no descriptor"));
            };
            return Ok(Self::Bootstrap(descriptor, title_args));
        }

        let image = image.ok_or("--image is missing")?;
        let scratch = scratch.ok_or("--scratch is missing")?;
        if !image.is_absolute() {
            return Err(format!("--image must be absolute: {}", image.display()));
        }
        if !scratch.is_absolute() {
            return Err(format!("--scratch must be absolute: {}", scratch.display()));
        }
        Ok(Self::Direct(DirectArgs {
            image,
            scratch,
            relocate,
        }))
    }
}

/// A direct diagnostic launch.
struct DirectArgs {
    image: PathBuf,
    scratch: PathBuf,
    relocate: bool,
}
