//! Runs one hardware probe in this process and prints one JSON object on stdout:
//! `{ "machine": {...} | null, "outcome": {...} }`.
//!
//! Usage: `probe --adapter hw|warp --probe <name> [--stress] [--yes-i-closed-gpu-apps]
//! [--accept-commit-loss] [--no-debug-layer] [--no-view] [--dll-dir <dir>] [--sdk-dir <dir>]`
//!
//! `probe --commit` prints `{free_bytes, total_bytes, limit_bytes}` for the system commit
//! (`GetPerformanceInfo`) and exits; `cargo xtask probe` uses it as its commit meter.
//!
//! `--stress` enables the full-size GPU copies, which can reset the driver. The example refuses it
//! (exit 2, no JSON) unless `--yes-i-closed-gpu-apps` is passed or `cargo xtask probe` set
//! `EMAX_PROBE_ORCHESTRATED`, in which case xtask's own gates stand in for the flag.
//!
//! `--no-debug-layer` and `--no-view` are control variants for `file_mapping_commit_leak`: the
//! first creates the device without the debug layer, the second opens the heap from the
//! section handle without mapping a CPU view (and skips the copy).
//!
//! Destructive probes (`ProbeName::is_destructive`) leave commit charge behind until reboot;
//! the example refuses to run one (exit 2, no JSON) unless `--accept-commit-loss` is passed or
//! `EMAX_PROBE_ORCHESTRATED` is set, and warns on stderr before running one unless xtask already
//! did.
//!
//! `--dll-dir` and `--sdk-dir` (absolute directories) tell the shader probes where `dxil.dll`,
//! `dxcompiler.dll` and `amd_ags_x64.dll` are and where the fetched SDKs root (`target/sdks`) is;
//! `cargo xtask probe` passes both. Without them the DLLs are expected next to this exe and the
//! HLSL include directory is found by walking up from it. Nothing else is searched.
//!
//! This is the OS-runtime build. `probe_agility` includes this file and adds the exports that make
//! `d3d12.dll` load the staged Agility runtime; the machine info's `runtime` field says which
//! one actually loaded.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::path::PathBuf;
use std::process::ExitCode;

use emax_core::switches::{PROBE_ORCHESTRATED, TestAdapter};
use emax_gpu::probe::{
    CommitStatus, MachineInfo, MeasuredValue, ProbeContext, ProbeName, ProbeOutcome, ProbeStatus,
    RuntimeKind, ToolDirs, commit_status, failed_outcome, hresult_hex, machine_info, run,
    suppress_error_dialogs,
};
use serde_json::{Value, json};

const USAGE: &str = "usage: probe --adapter hw|warp --probe <name> [--stress] [--yes-i-closed-gpu-apps] [--accept-commit-loss] [--no-debug-layer] [--no-view] [--dll-dir <dir>] [--sdk-dir <dir>]";

struct Args {
    adapter: TestAdapter,
    probe: ProbeName,
    stress: bool,
    yes_closed_gpu_apps: bool,
    accept_commit_loss: bool,
    debug_layer: bool,
    map_view: bool,
    tool_dirs: ToolDirs,
}

/// What the caller asked for and which confirmations it supplied.
#[derive(Clone, Copy)]
struct Gates {
    destructive: bool,
    stress: bool,
    orchestrated: bool,
    accept_commit_loss: bool,
    yes_closed_gpu_apps: bool,
}

/// The reason to refuse the run, if any. Destructive probes and stress runs need either the
/// orchestrator marker or their own confirmation flag.
fn gate_refusal(gates: Gates) -> Option<&'static str> {
    if gates.orchestrated {
        return None;
    }
    if gates.destructive && !gates.accept_commit_loss {
        return Some(
            "this probe is destructive: it loses commit until reboot; pass --accept-commit-loss to run it",
        );
    }
    if gates.stress && !gates.yes_closed_gpu_apps {
        return Some(
            "--stress can reset the GPU driver and take the desktop down; close all GPU applications and pass --yes-i-closed-gpu-apps",
        );
    }
    None
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut adapter = None;
    let mut probe = None;
    let mut stress = false;
    let mut yes_closed_gpu_apps = false;
    let mut accept_commit_loss = false;
    let mut debug_layer = true;
    let mut map_view = true;
    let mut tool_dirs = ToolDirs::default();
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--adapter" => {
                let value = args.next().ok_or("--adapter needs a value")?;
                adapter = Some(TestAdapter::parse(Some(&value)).map_err(|e| e.to_string())?);
            }
            "--probe" => {
                let value = args.next().ok_or("--probe needs a value")?;
                probe = Some(value.parse::<ProbeName>().map_err(|e| e.to_string())?);
            }
            "--stress" => stress = true,
            "--yes-i-closed-gpu-apps" => yes_closed_gpu_apps = true,
            "--accept-commit-loss" => accept_commit_loss = true,
            "--no-debug-layer" => debug_layer = false,
            "--no-view" => map_view = false,
            "--dll-dir" => {
                let value = args.next().ok_or("--dll-dir needs a value")?;
                tool_dirs.dlls = Some(PathBuf::from(value));
            }
            "--sdk-dir" => {
                let value = args.next().ok_or("--sdk-dir needs a value")?;
                tool_dirs.sdks = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(Args {
        adapter: adapter.ok_or("--adapter is required")?,
        probe: probe.ok_or("--probe is required")?,
        stress,
        yes_closed_gpu_apps,
        accept_commit_loss,
        debug_layer,
        map_view,
        tool_dirs,
    })
}

/// `--commit` is a mode of its own: it prints the system commit figures and exits, so the xtask
/// meter can read them from a separate process.
enum Invocation {
    Commit,
    Probe(Args),
}

fn parse_invocation(args: impl Iterator<Item = String>) -> Result<Invocation, String> {
    let args: Vec<String> = args.collect();
    if args.iter().any(|arg| arg == "--commit") {
        return if args.len() == 1 {
            Ok(Invocation::Commit)
        } else {
            Err("--commit takes no other arguments".to_owned())
        };
    }
    parse_args(args.into_iter()).map(Invocation::Probe)
}

fn commit_json(status: CommitStatus) -> Value {
    json!({
        "free_bytes": status.free_bytes,
        "total_bytes": status.total_bytes,
        "limit_bytes": status.limit_bytes,
    })
}

fn print_commit() -> ExitCode {
    match commit_status() {
        Some(status) => {
            println!("{}", commit_json(status));
            ExitCode::SUCCESS
        }
        None => {
            eprintln!("commit status unavailable: GetPerformanceInfo failed");
            ExitCode::from(1)
        }
    }
}

fn status_json(status: &ProbeStatus) -> Value {
    match status {
        ProbeStatus::Supported => json!({ "kind": "supported" }),
        ProbeStatus::Unsupported { reason } => json!({ "kind": "unsupported", "reason": reason }),
        ProbeStatus::Failed { stage, hresult } => {
            json!({ "kind": "failed", "stage": stage, "hresult": hresult_hex(*hresult) })
        }
        ProbeStatus::Skipped { reason } => json!({ "kind": "skipped", "reason": reason }),
        ProbeStatus::DeviceRemoved { reason_hresult } => {
            json!({ "kind": "device_removed", "reason_hresult": hresult_hex(*reason_hresult) })
        }
    }
}

fn measurement_json(key: &str, value: &MeasuredValue) -> Value {
    let (kind, value) = match value {
        MeasuredValue::Bool(v) => ("bool", json!(v)),
        MeasuredValue::U64(v) => ("u64", json!(v)),
        MeasuredValue::Bytes(v) => ("bytes", json!(v)),
        MeasuredValue::Millis(v) => ("millis", json!(v)),
        MeasuredValue::Text(v) => ("text", json!(v)),
        MeasuredValue::Hresult(v) => ("hresult", json!(hresult_hex(*v))),
    };
    json!({ "name": key, "type": kind, "value": value })
}

fn outcome_json(outcome: &ProbeOutcome) -> Value {
    json!({
        "name": outcome.name.as_str(),
        "status": status_json(&outcome.status),
        "debug_layer": outcome.debug_layer,
        "measurements": outcome
            .measurements
            .iter()
            .map(|(key, value)| measurement_json(key, value))
            .collect::<Vec<_>>(),
    })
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

/// Shared entry point; `runtime` is the D3D12 runtime this binary asks for, which decides how a
/// device-creation failure is reported.
pub fn run_main(runtime: RuntimeKind) -> ExitCode {
    suppress_error_dialogs();
    let args = match parse_invocation(std::env::args().skip(1)) {
        Ok(Invocation::Commit) => return print_commit(),
        Ok(Invocation::Probe(args)) => args,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    let orchestrated = std::env::var_os(PROBE_ORCHESTRATED).is_some();
    let gates = Gates {
        destructive: args.probe.is_destructive(),
        stress: args.stress,
        orchestrated,
        accept_commit_loss: args.accept_commit_loss,
        yes_closed_gpu_apps: args.yes_closed_gpu_apps,
    };
    if let Some(reason) = gate_refusal(gates) {
        eprintln!("refusing to run {}: {reason}", args.probe.as_str());
        return ExitCode::from(2);
    }
    if let Some(loss) = args.probe.estimated_commit_loss_mib() {
        if !orchestrated {
            eprintln!(
                "WARNING: {} is destructive: it loses ~{loss} MiB of commit until reboot",
                args.probe.as_str()
            );
        }
    }
    let ctx = ProbeContext {
        stress: args.stress,
        debug_layer: args.debug_layer,
        map_view: args.map_view,
        tool_dirs: args.tool_dirs,
        ..ProbeContext::new(args.adapter)
    };
    let commit_before = commit_status();
    let machine = match machine_info(&ctx) {
        Ok(info) => machine_json(&info),
        Err(error) => {
            eprintln!("machine info unavailable: {error}");
            Value::Null
        }
    };
    let outcome = run(args.probe, &ctx).unwrap_or_else(|error| {
        eprintln!("probe {} could not start: {error}", args.probe.as_str());
        failed_outcome(args.probe, runtime, &error)
    });

    let free = |status: Option<CommitStatus>| status.map(|s| s.free_bytes);
    eprintln!(
        "system commit free (bytes): before {:?}, after {:?}",
        free(commit_before),
        free(commit_status())
    );
    println!(
        "{}",
        json!({ "machine": machine, "outcome": outcome_json(&outcome) })
    );
    ExitCode::SUCCESS
}

// `probe_agility` includes this file as a module and has its own `main`, so this one is unused
// there.
#[allow(dead_code)]
fn main() -> ExitCode {
    run_main(RuntimeKind::Os)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> std::vec::IntoIter<String> {
        list.iter()
            .map(|word| (*word).to_owned())
            .collect::<Vec<_>>()
            .into_iter()
    }

    const QUIET: Gates = Gates {
        destructive: false,
        stress: false,
        orchestrated: false,
        accept_commit_loss: false,
        yes_closed_gpu_apps: false,
    };

    #[test]
    fn plain_probe_needs_no_confirmation() {
        assert_eq!(gate_refusal(QUIET), None);
    }

    #[test]
    fn destructive_probe_is_refused_without_a_flag_or_orchestrator() {
        let gates = Gates {
            destructive: true,
            ..QUIET
        };
        assert!(gate_refusal(gates).is_some_and(|reason| reason.contains("--accept-commit-loss")));
        assert_eq!(
            gate_refusal(Gates {
                accept_commit_loss: true,
                ..gates
            }),
            None
        );
        assert_eq!(
            gate_refusal(Gates {
                orchestrated: true,
                ..gates
            }),
            None
        );
    }

    #[test]
    fn stress_is_refused_without_a_flag_or_orchestrator() {
        let gates = Gates {
            stress: true,
            ..QUIET
        };
        assert!(
            gate_refusal(gates).is_some_and(|reason| reason.contains("--yes-i-closed-gpu-apps"))
        );
        assert_eq!(
            gate_refusal(Gates {
                yes_closed_gpu_apps: true,
                ..gates
            }),
            None
        );
        assert_eq!(
            gate_refusal(Gates {
                orchestrated: true,
                ..gates
            }),
            None
        );
    }

    #[test]
    fn the_other_probes_flag_does_not_unlock_a_gate() {
        assert!(
            gate_refusal(Gates {
                stress: true,
                accept_commit_loss: true,
                ..QUIET
            })
            .is_some()
        );
        assert!(
            gate_refusal(Gates {
                destructive: true,
                yes_closed_gpu_apps: true,
                ..QUIET
            })
            .is_some()
        );
    }

    #[test]
    fn confirmation_flags_parse() {
        let parsed = parse_invocation(words(&[
            "--adapter",
            "warp",
            "--probe",
            "feature_matrix",
            "--stress",
            "--yes-i-closed-gpu-apps",
            "--accept-commit-loss",
        ]));
        match parsed {
            Ok(Invocation::Probe(args)) => {
                assert!(args.stress && args.yes_closed_gpu_apps && args.accept_commit_loss);
            }
            _ => panic!("expected a probe invocation"),
        }
    }

    #[test]
    fn commit_flag_is_a_mode_of_its_own() {
        assert!(matches!(
            parse_invocation(words(&["--commit"])),
            Ok(Invocation::Commit)
        ));
        assert!(parse_invocation(words(&["--commit", "--adapter", "warp"])).is_err());
    }

    #[test]
    fn probe_arguments_still_parse_as_a_probe_run() {
        assert!(matches!(
            parse_invocation(words(&["--adapter", "warp", "--probe", "feature_matrix"])),
            Ok(Invocation::Probe(_))
        ));
    }

    fn parsed_args(list: &[&str]) -> Result<Args, String> {
        match parse_invocation(words(list)) {
            Ok(Invocation::Probe(args)) => Ok(args),
            Ok(Invocation::Commit) => Err("parsed as --commit".to_owned()),
            Err(message) => Err(message),
        }
    }

    #[test]
    fn tool_dirs_default_to_none() {
        let args =
            parsed_args(&["--adapter", "warp", "--probe", "feature_matrix"]).expect("parses");
        assert_eq!(args.tool_dirs, ToolDirs::default());
    }

    #[test]
    fn dll_dir_and_sdk_dir_fill_the_tool_dirs() {
        let args = parsed_args(&[
            "--adapter",
            "warp",
            "--probe",
            "wave_size_64",
            "--dll-dir",
            r"C:\work\target\release\examples",
            "--sdk-dir",
            r"C:\work\target\sdks",
        ])
        .expect("parses");
        assert_eq!(
            args.tool_dirs,
            ToolDirs {
                dlls: Some(PathBuf::from(r"C:\work\target\release\examples")),
                sdks: Some(PathBuf::from(r"C:\work\target\sdks")),
            }
        );
    }

    #[test]
    fn the_two_tool_dir_flags_are_independent() {
        let args = parsed_args(&[
            "--adapter",
            "warp",
            "--probe",
            "feature_matrix",
            "--sdk-dir",
            r"C:\s",
        ])
        .expect("parses");
        assert_eq!(args.tool_dirs.dlls, None);
        assert_eq!(args.tool_dirs.sdks, Some(PathBuf::from(r"C:\s")));
    }

    #[test]
    fn a_tool_dir_flag_without_a_value_is_an_error() {
        for flag in ["--dll-dir", "--sdk-dir"] {
            let error = parsed_args(&["--adapter", "warp", "--probe", "feature_matrix", flag])
                .err()
                .unwrap_or_default();
            assert!(error.contains(flag), "{flag}: {error:?}");
        }
    }

    #[test]
    fn commit_json_names_the_three_figures() {
        let value = commit_json(CommitStatus {
            free_bytes: 1,
            total_bytes: 2,
            limit_bytes: 3,
        });
        assert_eq!(
            value,
            json!({ "free_bytes": 1, "total_bytes": 2, "limit_bytes": 3 })
        );
    }
}
