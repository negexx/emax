//! The G1 measurements the user runs on the card.
//!
//! `g1_measure --adapter hw|warp <subcommand> [--accept-commit-loss]`, where the subcommand is
//! one of `from_address_rules`, `section_view`, `aligned_window`, `home_bandwidth` or
//! `submit_latency`. Each run writes `target/probes/<date>-<adapter>-g1-<subcommand>.json` with
//! `machine`, `pins`, `debug_layer` and the routine's `measurements`, and prints its path.
//!
//! `section_view` is destructive: it can lose up to 512 MiB of commit until reboot (ADR 0003) and
//! only runs with `--accept-commit-loss`. `--commit` is a mode of its own that prints the system
//! commit figures, so `section_view` can meter itself from a second process as the probes do.
//!
//! The exports below make `d3d12.dll` load `D3D12Core.dll` from `<exe dir>\D3D12\`, exactly as
//! `examples/probe_agility.rs` does. `cargo xtask probe` stages that directory; the example
//! refuses to run without it rather than silently measuring the OS runtime.
#![allow(non_upper_case_globals)]
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use emax_core::switches::TestAdapter;
use emax_gpu::memory::MAX_WINDOW_BYTES;
use emax_gpu::memory::measure::{self, Measurements};
use emax_gpu::probe::{
    AGILITY_PACKAGE_VERSION, AGILITY_SDK_VERSION, AGILITY_SUBDIR, MachineInfo, commit_status,
    loaded_runtime, machine_info_for, suppress_error_dialogs,
};
use emax_gpu::{GpuDevice, create_device_with_debug};
use serde_json::{Map, Value, json};
use windows::Win32::System::SystemInformation::GetSystemTime;

/// The Agility SDK version the exe asks for; the pinned package is `1.620.x`.
#[unsafe(no_mangle)]
pub static D3D12SDKVersion: u32 = AGILITY_SDK_VERSION;

/// Where to look for `D3D12Core.dll`, relative to the exe: `.\D3D12\`, NUL-terminated. The
/// loader reads a `const char*` from this symbol, so the static must itself be a pointer.
#[unsafe(no_mangle)]
pub static D3D12SDKPath: &[u8; 9] = b".\\D3D12\\\0";

const DIRECTIVES: &[u8] = b" /EXPORT:D3D12SDKVersion,DATA /EXPORT:D3D12SDKPath,DATA ";

#[unsafe(link_section = ".drectve")]
#[used]
static EXPORT_DIRECTIVES: [u8; DIRECTIVES.len()] = {
    let mut bytes = [0u8; DIRECTIVES.len()];
    let mut i = 0;
    while i < bytes.len() {
        bytes[i] = DIRECTIVES[i];
        i += 1;
    }
    bytes
};

const USAGE: &str = "usage: g1_measure --adapter hw|warp <subcommand> [--accept-commit-loss]\n\
                     subcommands: from_address_rules | section_view | aligned_window | home_bandwidth | submit_latency";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Subcommand {
    FromAddressRules,
    SectionView,
    AlignedWindow,
    HomeBandwidth,
    SubmitLatency,
}

impl Subcommand {
    const ALL: [Subcommand; 5] = [
        Subcommand::FromAddressRules,
        Subcommand::SectionView,
        Subcommand::AlignedWindow,
        Subcommand::HomeBandwidth,
        Subcommand::SubmitLatency,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Subcommand::FromAddressRules => "from_address_rules",
            Subcommand::SectionView => "section_view",
            Subcommand::AlignedWindow => "aligned_window",
            Subcommand::HomeBandwidth => "home_bandwidth",
            Subcommand::SubmitLatency => "submit_latency",
        }
    }

    /// The debug layer stays on where an HRESULT is the result, and is left off where validation
    /// work would distort a measured time or bandwidth.
    fn debug_layer(self) -> bool {
        !matches!(self, Subcommand::AlignedWindow | Subcommand::HomeBandwidth)
    }
}

struct Args {
    adapter: TestAdapter,
    subcommand: Subcommand,
    accept_commit_loss: bool,
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut adapter = None;
    let mut subcommand = None;
    let mut accept_commit_loss = false;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--adapter" => {
                let value = args.next().ok_or("--adapter needs a value")?;
                adapter = Some(TestAdapter::parse(Some(&value)).map_err(|e| e.to_string())?);
            }
            "--accept-commit-loss" => accept_commit_loss = true,
            other => {
                let parsed = Subcommand::ALL
                    .into_iter()
                    .find(|subcommand| subcommand.as_str() == other)
                    .ok_or_else(|| format!("unknown argument {other:?}"))?;
                if subcommand.replace(parsed).is_some() {
                    return Err("only one subcommand may be given".to_owned());
                }
            }
        }
    }
    Ok(Args {
        adapter: adapter.ok_or("--adapter is required")?,
        subcommand: subcommand.ok_or("a subcommand is required")?,
        accept_commit_loss,
    })
}

fn adapter_slug(adapter: TestAdapter) -> &'static str {
    match adapter {
        TestAdapter::Warp => "warp",
        TestAdapter::Hardware => "hw",
    }
}

/// The UTC date and `YYYY-MM-DDTHH:MM:SSZ` stamp, so the file names line up with the probes'
/// committed copies.
fn utc_now() -> (String, String) {
    // SAFETY: GetSystemTime takes no arguments and writes only its return value.
    let time = unsafe { GetSystemTime() };
    let date = format!("{:04}-{:02}-{:02}", time.wYear, time.wMonth, time.wDay);
    let stamp = format!(
        "{date}T{:02}:{:02}:{:02}Z",
        time.wHour, time.wMinute, time.wSecond
    );
    (date, stamp)
}

/// The workspace root, from this crate's manifest, so the output does not depend on the cwd.
fn workspace_root() -> Result<PathBuf, String> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| "the workspace root is not two levels above the manifest".to_owned())
}

fn machine_json(machine: &MachineInfo) -> Value {
    json!({
        "adapter_name": machine.adapter_name,
        "vendor_id": machine.vendor_id,
        "device_id": machine.device_id,
        "driver_version": machine.driver_version,
        "dedicated_vram": machine.dedicated_vram,
        "os_build": machine.os_build,
        "runtime": machine.runtime,
    })
}

fn measurements_json(measurements: Measurements) -> Value {
    let mut map = Map::new();
    for (key, value) in measurements {
        map.insert(key, value);
    }
    Value::Object(map)
}

fn print_commit() -> ExitCode {
    match commit_status() {
        Some(status) => {
            println!(
                "{}",
                json!({
                    "free_bytes": status.free_bytes,
                    "total_bytes": status.total_bytes,
                    "limit_bytes": status.limit_bytes,
                })
            );
            ExitCode::SUCCESS
        }
        None => {
            eprintln!("commit status unavailable: GetPerformanceInfo failed");
            ExitCode::from(1)
        }
    }
}

/// Whether `cargo xtask probe` has staged the Agility runtime next to this exe.
fn staged_runtime() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .is_some_and(|dir| dir.join(AGILITY_SUBDIR).is_dir())
}

fn run(args: &Args) -> Result<PathBuf, String> {
    let debug_layer = args.subcommand.debug_layer();
    let dev: GpuDevice =
        create_device_with_debug(args.adapter, debug_layer).map_err(|error| error.to_string())?;
    let machine = match machine_info_for(&dev) {
        Ok(machine) => machine_json(&machine),
        Err(error) => {
            eprintln!("machine info unavailable: {error}");
            Value::Null
        }
    };
    let measurements = match args.subcommand {
        Subcommand::FromAddressRules => measure::from_address_rules(&dev),
        Subcommand::SectionView => measure::section_view(&dev, args.accept_commit_loss),
        Subcommand::AlignedWindow => measure::aligned_window(&dev, MAX_WINDOW_BYTES),
        Subcommand::HomeBandwidth => measure::home_bandwidth(&dev),
        Subcommand::SubmitLatency => measure::submit_latency(&dev),
    }
    .map_err(|error| error.to_string())?;

    let (date, run_at) = utc_now();
    let doc = json!({
        "schema_version": 1,
        "run_at": run_at,
        "adapter": adapter_slug(args.adapter),
        "subcommand": args.subcommand.as_str(),
        "debug_layer": debug_layer,
        "pins": {
            "agility_sdk_version": AGILITY_SDK_VERSION,
            "agility_package": AGILITY_PACKAGE_VERSION,
            "runtime": loaded_runtime(),
        },
        "machine": machine,
        "measurements": measurements_json(measurements),
    });

    let dir = workspace_root()?.join("target").join("probes");
    std::fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let path = dir.join(format!(
        "{date}-{}-g1-{}.json",
        adapter_slug(args.adapter),
        args.subcommand.as_str()
    ));
    let text = serde_json::to_string_pretty(&doc)
        .map_err(|error| format!("the document could not be written: {error}"))?;
    std::fs::write(&path, format!("{text}\n"))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(path)
}

fn main() -> ExitCode {
    suppress_error_dialogs();
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.iter().any(|arg| arg == "--commit") {
        return if raw.len() == 1 {
            print_commit()
        } else {
            eprintln!("--commit takes no other arguments");
            ExitCode::from(2)
        };
    }
    let args = match parse_args(raw.into_iter()) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if !staged_runtime() {
        eprintln!("run `cargo xtask probe --adapter warp` once to stage the Agility runtime");
        return ExitCode::from(2);
    }
    if args.subcommand == Subcommand::SectionView {
        if !args.accept_commit_loss {
            eprintln!("--accept-commit-loss required");
            return ExitCode::from(2);
        }
        eprintln!("WARNING: section_view can lose up to 512 MiB of commit until reboot");
    }
    match run(&args) {
        Ok(path) => {
            println!("{}", path.display());
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("g1_measure: {message}");
            ExitCode::from(1)
        }
    }
}
