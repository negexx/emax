//! `cargo xtask probe`: builds the probe examples, stages the SDK DLLs next to them, runs one
//! child process per probe, and merges the outcomes into `target/probes/`.
//!
//! The probes live in `emax-gpu`. xtask stays std-only, so it mirrors their names here, and a
//! test reads the runner's source to keep the two in step. The commit meter is the OS example's
//! `--commit` mode, read from a separate process before and after each probe.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::json::{self, Json, object};
use crate::policy;
use crate::sdks::{self, Pin};

const PINS_FILE: &str = "xtask/sdk-pins.txt";
const PROBES_DIR: &str = "target/probes";
/// Under `target/sdks`: where `--stage-tests` copies the shader DLLs for the `emax-gpu` tests.
/// Mirrors `emax_gpu::probe::STAGED_DLLS_DIR`; a test reads that source to keep the two in step.
const STAGED_DLLS_DIR: &str = "probe-dlls";
const COMMITTED_DIR: &str = ".claude/docs/decisions/probes";
const AGILITY_STAGE_DIR: &str = "D3D12";
const CHILD_TIMEOUT: Duration = Duration::from_secs(120);
const STRESS_CHILD_TIMEOUT: Duration = Duration::from_secs(600);
const CHILD_POLL: Duration = Duration::from_millis(50);
const OUTPUT_GRACE: Duration = Duration::from_secs(5);
const UNKILLABLE_WAIT: Duration = Duration::from_secs(10);
const METER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_STDOUT_BYTES: usize = 16 * 1024 * 1024;
/// xtask has no `emax-core` dependency, so this must match `emax_core::switches::PROBE_ORCHESTRATED`.
const ORCHESTRATED_ENV: &str = "EMAX_PROBE_ORCHESTRATED";
const SCHEMA_VERSION: u64 = 1;
const COMMIT_NOISE_NOTE: &str = "cross-process commit deltas are noisy: \u{2212}194 MB to +53 MB observed with no heap work (ADR 0003); only losses far above that, or an in-process bracket that stays charged, indicate a leak";
const ADAPTERS: [&str; 2] = ["hw", "warp"];
const RUNTIME_CHOICES: [&str; 3] = ["os", "agility", "both"];
const FEATURE_MATRIX: &str = "feature_matrix";
const COMPILE_LOG: &str = "compile_log";
const COMPILE_LOG_REMOVED: &str = "<removed: DXC compile log>";
const PATH_MARK: &str = "<path>";
const REDACTED: &str = "<redacted: matches the policy's hex or base64 rule>";
/// Not reachable from `execute`: `stage` copies the Agility DLL before any probe runs. It stays so
/// a DLL removed mid-run is recorded as `Unsupported`, not as a harness failure.
const NOT_STAGED: &str = "Agility runtime not staged: run cargo xtask fetch-sdks";
const AGILITY_FILES: [&str; 2] = ["bin/x64/D3D12Core.dll", "bin/x64/d3d12SDKLayers.dll"];
const SHADER_FILES: [(&str, &str); 3] = [
    ("dxc", "bin/x64/dxcompiler.dll"),
    ("dxc", "bin/x64/dxil.dll"),
    ("ags", "amd_ags_x64.dll"),
];
/// Mirrors `emax_gpu::probe::ProbeName::ALL`.
const ALL_PROBES: [&str; 7] = [
    "heap_from_address",
    "heap_from_file_mapping",
    "gpu_upload_heap",
    "ags_load_dword_at_addr",
    "wave_size_64",
    "feature_matrix",
    "file_mapping_commit_leak",
];
/// Mirrors `ProbeName::DEFAULT`.
const DEFAULT_PROBES: [&str; 5] = [
    "heap_from_address",
    "gpu_upload_heap",
    "ags_load_dword_at_addr",
    "wave_size_64",
    "feature_matrix",
];
/// Mirrors `ProbeName::OPT_IN`: the destructive probes.
const OPT_IN_PROBES: [&str; 2] = ["heap_from_file_mapping", "file_mapping_commit_leak"];
const USAGE: &str = "usage: cargo xtask probe [--adapter hw|warp] [--runtime os|agility|both] [--only <probe>] [--accept-commit-loss] [--stress --yes-i-closed-gpu-apps] [--commit-copy] [--ci] [--stage-tests] [--no-fetch]";
const STRESS_WARNING: &str = "--stress makes full-size GPU copies. A GPU job that runs past the driver's watchdog (Timeout Detection and Recovery, TDR) makes Windows reset the GPU driver: the screen goes black, every GPU application loses its device, and the reset can take the desktop session down. Close all GPU applications (browsers, games, GPU-accelerated editors), then re-run with --yes-i-closed-gpu-apps. Stress runs never run in CI.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Runtime {
    Os,
    Agility,
}

impl Runtime {
    fn slug(self) -> &'static str {
        match self {
            Self::Os => "os",
            Self::Agility => "agility",
        }
    }

    fn exe_stem(self) -> &'static str {
        match self {
            Self::Os => "probe",
            Self::Agility => "probe_agility",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Options {
    adapter: &'static str,
    runtimes: Vec<Runtime>,
    only: Option<&'static str>,
    stress: bool,
    commit_copy: bool,
    ci: bool,
    stage_tests: bool,
    no_fetch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildEnd {
    Exited,
    TimedOut,
    /// Still running after the kill and a grace period; the child is abandoned.
    Unkillable,
}

struct ChildRun {
    code: Option<i32>,
    stdout: String,
    end: ChildEnd,
    truncated: bool,
}

struct Settings<'a> {
    /// Where cargo built the probe examples; also where their DLLs are staged.
    examples: &'a Path,
    /// The absolute fetched-SDKs root (`target/sdks`).
    sdks: &'a Path,
    adapter: &'static str,
    stress: bool,
}

struct RuntimeRun {
    machine: Option<Json>,
    outcomes: Vec<Json>,
    error: Option<String>,
}

/// Machine values that must never reach a committed copy. Read from the environment by the
/// caller, so tests pass fake values.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Identity {
    user: Option<String>,
    computer: Option<String>,
    profile_leaf: Option<String>,
    repo_root: Option<String>,
}

impl Identity {
    fn from_env(root: &Path) -> Self {
        Self::from_lookup(|name| std::env::var(name).ok(), absolute_root(root))
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>, repo_root: Option<String>) -> Self {
        let profile_leaf = lookup("USERPROFILE").and_then(|profile| {
            profile
                .rsplit(['\\', '/'])
                .next()
                .filter(|leaf| !leaf.is_empty())
                .map(str::to_owned)
        });
        Self {
            user: lookup("USERNAME"),
            computer: lookup("COMPUTERNAME"),
            profile_leaf,
            repo_root,
        }
    }

    /// True when `text` contains one of the values, ignoring case. Values under three characters
    /// are not checked: they match too much to mean anything.
    fn appears_in(&self, text: &str) -> bool {
        let haystack = text.to_ascii_lowercase();
        [
            &self.user,
            &self.computer,
            &self.profile_leaf,
            &self.repo_root,
        ]
        .into_iter()
        .flatten()
        .map(|value| value.to_ascii_lowercase())
        .filter(|needle| needle.len() >= 3)
        .any(|needle| haystack.contains(&needle))
    }
}

fn absolute_root(root: &Path) -> Option<String> {
    let canonical = fs::canonicalize(root).ok()?.to_string_lossy().into_owned();
    Some(
        canonical
            .strip_prefix(r"\\?\")
            .unwrap_or(&canonical)
            .to_owned(),
    )
}

/// One system commit reading, from the OS example's `--commit` mode or the OS fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommitReading {
    free: u64,
    total: u64,
    limit: u64,
    meter: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
enum Meter {
    ProbeExe,
    OsFallback,
}

pub fn run(root: &Path, args: &[String]) -> u8 {
    let in_ci = ci_environment(|name| std::env::var(name).ok());
    let options = match parse_args(args, in_ci) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("probe: {message}");
            return 2;
        }
    };
    match execute(root, &options) {
        Ok(failures) if failures.is_empty() => 0,
        Ok(failures) => {
            eprintln!("probe --ci: {} probe(s) failed the gate", failures.len());
            for failure in failures {
                eprintln!("probe --ci:   {failure}");
            }
            1
        }
        Err(message) => {
            eprintln!("probe: {message}");
            1
        }
    }
}

/// True when the environment marks a CI run. The caller reads the environment and passes a lookup,
/// so tests never mutate the process environment.
fn ci_environment(lookup: impl Fn(&str) -> Option<String>) -> bool {
    ["CI", "GITHUB_ACTIONS"]
        .into_iter()
        .any(|name| lookup(name).is_some())
}

fn parse_args(args: &[String], in_ci: bool) -> Result<Options, String> {
    let mut adapter = None;
    let mut runtime = None;
    let mut only: Option<&'static str> = None;
    let mut stress = false;
    let mut yes_closed_gpu_apps = false;
    let mut accept_commit_loss = false;
    let mut commit_copy = false;
    let mut ci = false;
    let mut stage_tests = false;
    let mut no_fetch = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--adapter" => set_once(
                &mut adapter,
                "--adapter",
                choose(iter.next(), "--adapter", &ADAPTERS)?,
            )?,
            "--runtime" => set_once(
                &mut runtime,
                "--runtime",
                choose(iter.next(), "--runtime", &RUNTIME_CHOICES)?,
            )?,
            "--only" => set_once(
                &mut only,
                "--only",
                choose(iter.next(), "--only", &ALL_PROBES)?,
            )?,
            "--stress" => stress = true,
            "--yes-i-closed-gpu-apps" => yes_closed_gpu_apps = true,
            "--accept-commit-loss" => accept_commit_loss = true,
            "--commit-copy" => commit_copy = true,
            "--ci" => ci = true,
            "--stage-tests" => stage_tests = true,
            "--no-fetch" => no_fetch = true,
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }
    if stress && !yes_closed_gpu_apps {
        return Err(STRESS_WARNING.to_owned());
    }
    if yes_closed_gpu_apps && !stress {
        return Err("--yes-i-closed-gpu-apps only applies with --stress".to_owned());
    }
    if stress && ci {
        return Err("--stress is never allowed with --ci".to_owned());
    }
    if in_ci && stress {
        return Err("--stress is refused when CI or GITHUB_ACTIONS is set".to_owned());
    }
    if in_ci && accept_commit_loss {
        return Err("--accept-commit-loss is refused when CI or GITHUB_ACTIONS is set".to_owned());
    }
    match only {
        Some(probe) if is_opt_in(probe) => {
            if stress {
                return Err(format!(
                    "{probe} is destructive: it cannot be combined with --stress"
                ));
            }
            if ci {
                return Err(format!("{probe} is destructive and never runs with --ci"));
            }
            if !accept_commit_loss {
                return Err(format!(
                    "{} Pass --accept-commit-loss to run it.",
                    destructive_warning(probe)
                ));
            }
        }
        _ if accept_commit_loss => {
            return Err(
                "--accept-commit-loss only applies with --only <destructive probe>".to_owned(),
            );
        }
        _ => {}
    }
    let options = Options {
        adapter: adapter.unwrap_or("hw"),
        runtimes: runtimes_for(runtime.unwrap_or("both")),
        only,
        stress,
        commit_copy,
        ci,
        stage_tests,
        no_fetch,
    };
    if plan(&options).is_empty() {
        return Err(match options.only {
            Some(probe) => {
                format!("{probe} runs only on the agility runtime: use --runtime agility or both")
            }
            None => "nothing to run for the selected runtime".to_owned(),
        });
    }
    Ok(options)
}

fn set_once<T>(slot: &mut Option<T>, flag: &str, value: T) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("{flag} given more than once"));
    }
    *slot = Some(value);
    Ok(())
}

fn choose(
    value: Option<&String>,
    flag: &str,
    choices: &[&'static str],
) -> Result<&'static str, String> {
    let value = value.ok_or_else(|| format!("{flag} needs a value"))?;
    choices
        .iter()
        .copied()
        .find(|choice| *choice == value.as_str())
        .ok_or_else(|| format!("{flag} {value}: expected one of {}", choices.join(", ")))
}

fn runtimes_for(choice: &str) -> Vec<Runtime> {
    match choice {
        "os" => vec![Runtime::Os],
        "agility" => vec![Runtime::Agility],
        _ => vec![Runtime::Os, Runtime::Agility],
    }
}

/// `feature_matrix` runs on both runtimes; every other probe runs on Agility only. Under `--ci`
/// a single `--only` probe is paired with `feature_matrix`, which the gate needs.
fn plan(options: &Options) -> Vec<(Runtime, &'static str)> {
    let probes: Vec<&'static str> = match options.only {
        Some(probe) if options.ci && probe != FEATURE_MATRIX => vec![probe, FEATURE_MATRIX],
        Some(probe) => vec![probe],
        None => DEFAULT_PROBES.to_vec(),
    };
    let mut pairs = Vec::new();
    for &runtime in &options.runtimes {
        for &probe in &probes {
            if runtime == Runtime::Os && probe != FEATURE_MATRIX {
                continue;
            }
            pairs.push((runtime, probe));
        }
    }
    pairs
}

/// Says what the OS runtime will not run when `--only` names a probe it lacks.
fn os_coverage_warning(options: &Options) -> Option<String> {
    let only = options.only?;
    if only == FEATURE_MATRIX || !options.runtimes.contains(&Runtime::Os) {
        return None;
    }
    let os_probes: Vec<&str> = plan(options)
        .into_iter()
        .filter(|(runtime, _)| *runtime == Runtime::Os)
        .map(|(_, probe)| probe)
        .collect();
    let ran = if os_probes.is_empty() {
        "nothing".to_owned()
    } else {
        os_probes.join(", ")
    };
    Some(format!(
        "{only} is not defined for the os runtime; the os runtime runs {ran}"
    ))
}

/// The MiB of commit a destructive probe leaves charged, from `ProbeName::estimated_commit_loss_mib`.
fn estimated_commit_loss_mib(probe: &str) -> Option<u64> {
    match probe {
        "heap_from_file_mapping" => Some(448),
        "file_mapping_commit_leak" => Some(256),
        _ => None,
    }
}

fn is_opt_in(probe: &str) -> bool {
    OPT_IN_PROBES.contains(&probe)
}

fn destructive_warning(probe: &str) -> String {
    let loss = estimated_commit_loss_mib(probe).map_or_else(
        || "an unknown amount of commit".to_owned(),
        |mib| format!("about {mib} MiB of commit"),
    );
    format!("WARNING: {probe} loses {loss}; that commit stays lost until reboot.")
}

/// The evidence file name. A `--stress` or `--only` run never takes the default name.
fn evidence_stem(adapter: &str, runtime: Runtime, stress: bool, only: Option<&str>) -> String {
    let mut stem = format!("{adapter}-{}", runtime.slug());
    if stress {
        stem.push_str("-stress");
    }
    if let Some(probe) = only {
        stem.push_str("-only-");
        stem.push_str(probe);
    }
    stem
}

fn execute(root: &Path, options: &Options) -> Result<Vec<String>, String> {
    let run_at = iso_utc(unix_now());
    let date = run_at[..10].to_owned();
    if options.no_fetch {
        eprintln!("probe: --no-fetch: using target/sdks as it is");
    } else {
        sdks::fetch_all(root).map_err(|error| error.to_string())?;
    }
    let pins = sdks::load_pins(&root.join(PINS_FILE)).map_err(|error| error.to_string())?;
    if let Some(warning) = os_coverage_warning(options) {
        eprintln!("probe: warning: {warning}");
    }
    if options.stress {
        eprintln!("probe: stress run: full-size GPU copies, GPU applications should be closed");
    }
    let examples = build_examples(root)?;
    let sdks_dir = absolute_sdks_dir(root)?;
    stage(root, &examples, &pins, options.stage_tests)?;
    let identity = Identity::from_env(root);
    let settings = Settings {
        examples: &examples,
        sdks: &sdks_dir,
        adapter: options.adapter,
        stress: options.stress,
    };
    let pairs = plan(options);
    let mut records: Vec<(Runtime, Json)> = Vec::new();
    let mut failure = None;
    for &runtime in &options.runtimes {
        let probes: Vec<&str> = pairs
            .iter()
            .filter(|(planned, _)| *planned == runtime)
            .map(|(_, probe)| *probe)
            .collect();
        if probes.is_empty() {
            continue;
        }
        let RuntimeRun {
            machine,
            outcomes,
            error,
        } = run_runtime(&settings, runtime, &probes, &|| read_commit(&examples));
        let doc = document(&run_at, &pins, machine, outcomes.clone());
        let stem = evidence_stem(options.adapter, runtime, options.stress, options.only);
        let file = root.join(PROBES_DIR).join(format!("{stem}.json"));
        write_text(&file, &format!("{}\n", json::to_pretty(&doc)))?;
        println!("probe: wrote {}", file.display());
        if error.is_none() && options.commit_copy {
            let relative = Path::new(COMMITTED_DIR).join(format!("{date}-{stem}.json"));
            let text = sanitised_text(&doc, &relative, &identity)?;
            write_text(&root.join(&relative), &text)?;
            println!("probe: wrote sanitised copy {}", relative.display());
        }
        records.extend(outcomes.into_iter().map(|outcome| (runtime, outcome)));
        if let Some(error) = error {
            failure = Some(error);
            break;
        }
    }
    let lines: Vec<String> = records
        .iter()
        .map(|(runtime, outcome)| status_line(options.adapter, *runtime, outcome))
        .collect();
    append_step_summary(&lines);
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(if options.ci {
        ci_failures(&records)
    } else {
        Vec::new()
    })
}

/// Builds the release probe examples and returns the directory cargo put them in, taken from
/// cargo's own report of the executables, so `CARGO_TARGET_DIR` and the target layout don't matter.
fn build_examples(root: &Path) -> Result<PathBuf, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .current_dir(root)
        .args([
            "build",
            "-p",
            "emax-gpu",
            "--examples",
            "--release",
            "--features",
            "probe-shaders",
            "--message-format=json-render-diagnostics",
        ])
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("could not run cargo: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "building the probe examples failed ({})",
            output.status
        ));
    }
    examples_dir_from_messages(&String::from_utf8_lossy(&output.stdout))
}

/// The directory holding the probe examples, from the `compiler-artifact` lines of a
/// `cargo build --message-format=json*` run: every runtime's example must have a reported
/// `executable`, and they must all sit in one directory. Lines that are not JSON, other messages
/// and other artifacts are ignored.
fn examples_dir_from_messages(output: &str) -> Result<PathBuf, String> {
    let messages: Vec<Json> = output
        .lines()
        .filter_map(|line| json::parse(line).ok())
        .collect();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for runtime in [Runtime::Os, Runtime::Agility] {
        let name = runtime.exe_stem();
        let before = dirs.len();
        dirs.extend(
            messages
                .iter()
                .filter_map(|message| example_executable(message, name))
                .filter_map(|executable| executable.parent().map(Path::to_path_buf)),
        );
        if dirs.len() == before {
            return Err(format!(
                "cargo did not report an executable for the `{name}` example"
            ));
        }
    }
    let mut dirs = dirs.into_iter();
    let first = dirs
        .next()
        .ok_or_else(|| "cargo reported no probe examples".to_owned())?;
    match dirs.find(|dir| *dir != first) {
        Some(other) => Err(format!(
            "the probe examples were built into different directories: {} and {}",
            first.display(),
            other.display()
        )),
        None => Ok(first),
    }
}

/// The `executable` of a `compiler-artifact` message for the example `name`.
fn example_executable(message: &Json, name: &str) -> Option<PathBuf> {
    if message.get("reason")?.as_str()? != "compiler-artifact" {
        return None;
    }
    let target = message.get("target")?;
    let Json::Array(kinds) = target.get("kind")? else {
        return None;
    };
    let is_example = kinds.iter().any(|kind| kind.as_str() == Some("example"));
    (is_example && target.get("name")?.as_str()? == name)
        .then(|| message.get("executable")?.as_str().map(PathBuf::from))
        .flatten()
}

/// `<root>/target/sdks` as an absolute path with no `..` and no `\\?\` prefix: the root xtask is
/// built with contains `..`, and the probes get this directory on their command line.
fn absolute_sdks_dir(root: &Path) -> Result<PathBuf, String> {
    let canonical = fs::canonicalize(root)
        .map_err(|error| format!("repository root {}: {error}", root.display()))?;
    Ok(without_verbatim_prefix(&canonical.to_string_lossy()).join(sdks::SDKS_DIR))
}

/// `\\?\C:\x` → `C:\x` and `\\?\UNC\server\share` → `\\server\share`; anything else unchanged.
fn without_verbatim_prefix(text: &str) -> PathBuf {
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{share}"))
    } else {
        PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text))
    }
}

/// Copies the pinned DLLs next to the examples; with `stage_tests`, the shader DLLs also go to
/// `target/sdks/probe-dlls`, where the `emax-gpu` tests look for them. Versions come from
/// `sdk-pins.txt`, never a glob.
fn stage(root: &Path, examples: &Path, pins: &[Pin], stage_tests: bool) -> Result<(), String> {
    let agility = pin_dir(root, pins, "agility")?;
    for file in AGILITY_FILES {
        copy_into(&agility.join(file), &examples.join(AGILITY_STAGE_DIR))?;
    }
    let test_dlls = root.join(sdks::SDKS_DIR).join(STAGED_DLLS_DIR);
    for (name, file) in SHADER_FILES {
        let source = pin_dir(root, pins, name)?.join(file);
        copy_into(&source, examples)?;
        if stage_tests {
            copy_into(&source, &test_dlls)?;
        }
    }
    Ok(())
}

fn pin_dir(root: &Path, pins: &[Pin], name: &str) -> Result<PathBuf, String> {
    let pin = pins
        .iter()
        .find(|pin| pin.name == name)
        .ok_or_else(|| format!("no `{name}` pin in {PINS_FILE}"))?;
    Ok(root
        .join(sdks::SDKS_DIR)
        .join(format!("{}-{}", pin.name, pin.version)))
}

fn copy_into(from: &Path, to_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(to_dir).map_err(|error| format!("{}: {error}", to_dir.display()))?;
    let Some(name) = from.file_name() else {
        return Err(format!("{}: no file name", from.display()));
    };
    let to = to_dir.join(name);
    fs::copy(from, &to).map(|_| ()).map_err(|error| {
        format!(
            "copying {} to {}: {error} (run cargo xtask fetch-sdks)",
            from.display(),
            to.display()
        )
    })
}

fn agility_staged(examples: &Path) -> bool {
    examples
        .join(AGILITY_STAGE_DIR)
        .join("D3D12Core.dll")
        .is_file()
}

fn child_timeout(stress: bool) -> Duration {
    if stress {
        STRESS_CHILD_TIMEOUT
    } else {
        CHILD_TIMEOUT
    }
}

fn run_runtime(
    settings: &Settings<'_>,
    runtime: Runtime,
    probes: &[&str],
    meter: &dyn Fn() -> Option<CommitReading>,
) -> RuntimeRun {
    let staged = agility_staged(settings.examples);
    let exe = settings.examples.join(format!(
        "{}{}",
        runtime.exe_stem(),
        std::env::consts::EXE_SUFFIX
    ));
    let timeout = child_timeout(settings.stress);
    let (machine, outcomes, error) = run_probes(probes, |probe| {
        if is_opt_in(probe) {
            eprintln!("{}", destructive_warning(probe));
        }
        let before = meter();
        let args = child_args(settings, probe);
        let (child_machine, mut outcome) = run_one(&exe, runtime, probe, &args, staged, timeout)?;
        let after = meter();
        attach_commit(&mut outcome, before.as_ref(), after.as_ref());
        println!("{}", status_line(settings.adapter, runtime, &outcome));
        Ok((child_machine, outcome))
    });
    RuntimeRun {
        machine,
        outcomes,
        error,
    }
}

/// Runs the probes in order. An error stops the run, but the outcomes completed so far are kept
/// so they can still be written.
fn run_probes(
    probes: &[&str],
    mut probe_once: impl FnMut(&str) -> Result<(Option<Json>, Json), String>,
) -> (Option<Json>, Vec<Json>, Option<String>) {
    let mut machine = None;
    let mut outcomes = Vec::new();
    for &probe in probes {
        match probe_once(probe) {
            Ok((found, outcome)) => {
                if machine.is_none() {
                    machine = found;
                }
                outcomes.push(outcome);
            }
            Err(error) => return (machine, outcomes, Some(error)),
        }
    }
    (machine, outcomes, None)
}

fn child_args(settings: &Settings<'_>, probe: &str) -> Vec<String> {
    let mut args = strings(&["--adapter", settings.adapter, "--probe", probe]);
    args.push("--dll-dir".to_owned());
    args.push(settings.examples.to_string_lossy().into_owned());
    args.push("--sdk-dir".to_owned());
    args.push(settings.sdks.to_string_lossy().into_owned());
    if settings.stress {
        args.push("--stress".to_owned());
    }
    args
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|item| (*item).to_owned()).collect()
}

/// Runs one probe in its own process. A spawn failure is a harness error and aborts the run.
fn run_one(
    exe: &Path,
    runtime: Runtime,
    probe: &str,
    args: &[String],
    staged: bool,
    timeout: Duration,
) -> Result<(Option<Json>, Json), String> {
    if runtime == Runtime::Agility && !staged {
        let outcome = synthetic_outcome(
            probe,
            vec![
                ("kind", Json::text("unsupported")),
                ("reason", Json::text(NOT_STAGED)),
            ],
        );
        return Ok((None, outcome));
    }
    let child = run_child(exe, args, timeout)
        .map_err(|error| format!("could not run {}: {error}", exe.display()))?;
    Ok(child_outcome(probe, child))
}

/// The command for a probe child. The marker tells the example that xtask already printed the
/// destructive warning.
fn child_command(exe: &Path, args: &[String]) -> Command {
    let mut command = Command::new(exe);
    command
        .args(args)
        .env(ORCHESTRATED_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    command
}

/// Runs a child with a deadline. Stdout is read on a thread and capped; stderr is inherited.
fn run_child(exe: &Path, args: &[String], timeout: Duration) -> io::Result<ChildRun> {
    let mut child = child_command(exe, args).spawn()?;
    let Some(pipe) = child.stdout.take() else {
        let _ = child.kill();
        return Err(io::Error::other("child stdout is not piped"));
    };
    // On timeout the reader is left behind: a grandchild may still hold the pipe open.
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let (bytes, truncated) = read_capped(pipe, MAX_STDOUT_BYTES);
        let _ = sender.send((String::from_utf8_lossy(&bytes).into_owned(), truncated));
    });
    let deadline = Instant::now() + timeout;
    loop {
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => {
                let _ = child.kill();
                let _ = wait_for_exit(&mut child, UNKILLABLE_WAIT);
                return Err(error);
            }
        };
        if let Some(status) = status {
            let (stdout, truncated) = receiver.recv_timeout(OUTPUT_GRACE).unwrap_or_default();
            return Ok(ChildRun {
                code: status.code(),
                stdout,
                end: ChildEnd::Exited,
                truncated,
            });
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let end = if wait_for_exit(&mut child, UNKILLABLE_WAIT) {
                ChildEnd::TimedOut
            } else {
                ChildEnd::Unkillable
            };
            return Ok(ChildRun {
                code: None,
                stdout: String::new(),
                end,
                truncated: false,
            });
        }
        thread::sleep(CHILD_POLL);
    }
}

/// True once the child has exited, or false when `limit` passes first.
fn wait_for_exit(child: &mut Child, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < deadline => thread::sleep(CHILD_POLL),
            _ => return false,
        }
    }
}

/// Reads to the end of `reader`, keeping at most `limit` bytes. The rest is drained and dropped so
/// the child never blocks on a full pipe. Returns the kept bytes and whether any were dropped.
fn read_capped(mut reader: impl Read, limit: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        let read = match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        let take = read.min(limit.saturating_sub(kept.len()));
        kept.extend_from_slice(&chunk[..take]);
        if take < read {
            truncated = true;
        }
    }
    (kept, truncated)
}

/// Turns a child's result into `(machine, outcome)`. A timeout, a non-zero exit, oversized output
/// or output without an outcome is recorded as a failed probe.
fn child_outcome(probe: &str, child: ChildRun) -> (Option<Json>, Json) {
    match child.end {
        ChildEnd::TimedOut => return (None, failed_stage(probe, "timeout")),
        ChildEnd::Unkillable => return (None, failed_stage(probe, "timeout_unkillable")),
        ChildEnd::Exited => {}
    }
    if child.truncated || child.code != Some(0) {
        return (None, crashed(probe, child.code));
    }
    let Ok(doc) = json::parse(&child.stdout) else {
        return (None, crashed(probe, child.code));
    };
    let Some(outcome) = doc
        .get("outcome")
        .filter(|outcome| !status_kind(outcome).is_empty())
    else {
        return (None, crashed(probe, child.code));
    };
    let machine = doc
        .get("machine")
        .filter(|machine| matches!(machine, Json::Object(_)))
        .cloned();
    (machine, outcome.clone())
}

fn failed_stage(probe: &str, stage: &str) -> Json {
    synthetic_outcome(
        probe,
        vec![("kind", Json::text("failed")), ("stage", Json::text(stage))],
    )
}

fn crashed(probe: &str, code: Option<i32>) -> Json {
    synthetic_outcome(
        probe,
        vec![
            ("kind", Json::text("failed")),
            ("stage", Json::text("crashed")),
            (
                "exit_code",
                code.map_or(Json::Null, |code| Json::int(i64::from(code))),
            ),
        ],
    )
}

fn synthetic_outcome(probe: &str, status: Vec<(&str, Json)>) -> Json {
    object(vec![
        ("name", Json::text(probe)),
        ("status", object(status)),
        ("debug_layer", Json::Null),
        ("measurements", Json::Array(Vec::new())),
    ])
}

fn status_kind(outcome: &Json) -> &str {
    outcome
        .get("status")
        .and_then(|status| status.get("kind"))
        .and_then(Json::as_str)
        .unwrap_or("")
}

fn outcome_name(outcome: &Json) -> &str {
    outcome.get("name").and_then(Json::as_str).unwrap_or("")
}

fn reading_json(reading: Option<&CommitReading>) -> Json {
    reading.map_or(Json::Null, |reading| {
        object(vec![
            ("free", Json::uint(reading.free)),
            ("total", Json::uint(reading.total)),
            ("limit", Json::uint(reading.limit)),
            ("meter", Json::text(reading.meter)),
        ])
    })
}

/// Records the commit reading before and after a child. `commit_lost_bytes` is the free commit
/// before minus after, so a positive value means the probe left commit consumed.
fn attach_commit(
    outcome: &mut Json,
    before: Option<&CommitReading>,
    after: Option<&CommitReading>,
) {
    let lost = match (before, after) {
        (Some(before), Some(after)) => i64::try_from(before.free)
            .ok()
            .zip(i64::try_from(after.free).ok())
            .and_then(|(before, after)| before.checked_sub(after))
            .map_or(Json::Null, Json::int),
        _ => Json::Null,
    };
    outcome.set("xtask_commit_before", reading_json(before));
    outcome.set("xtask_commit_after", reading_json(after));
    outcome.set("commit_lost_bytes", lost);
}

fn read_commit(examples: &Path) -> Option<CommitReading> {
    match meter_source(examples) {
        Meter::ProbeExe => {
            probe_commit(&examples.join(format!("probe{}", std::env::consts::EXE_SUFFIX)))
        }
        Meter::OsFallback => os_commit(),
    }
}

/// The built OS example is the meter; the PowerShell fallback is used only before it is built.
fn meter_source(examples: &Path) -> Meter {
    if examples
        .join(format!("probe{}", std::env::consts::EXE_SUFFIX))
        .is_file()
    {
        Meter::ProbeExe
    } else {
        Meter::OsFallback
    }
}

fn probe_commit(exe: &Path) -> Option<CommitReading> {
    let child = run_child(exe, &strings(&["--commit"]), METER_TIMEOUT).ok()?;
    if child.end != ChildEnd::Exited || child.code != Some(0) || child.truncated {
        return None;
    }
    let (free, total, limit) = parse_probe_commit(&child.stdout)?;
    Some(CommitReading {
        free,
        total,
        limit,
        meter: "probe --commit",
    })
}

/// `{free_bytes, total_bytes, limit_bytes}` as `(free, total, limit)`.
fn parse_probe_commit(text: &str) -> Option<(u64, u64, u64)> {
    let doc = json::parse(text).ok()?;
    let figure = |key: &str| {
        doc.get(key)
            .and_then(Json::as_number)
            .and_then(|number| number.parse::<u64>().ok())
    };
    Some((
        figure("free_bytes")?,
        figure("total_bytes")?,
        figure("limit_bytes")?,
    ))
}

/// Fallback reading: `TotalVirtualMemorySize` then `FreeVirtualMemory`, both in KB, from
/// `Win32_OperatingSystem`. Returns `(free, total, limit)` in bytes.
fn os_commit() -> Option<CommitReading> {
    let script = "$o = Get-CimInstance -ClassName Win32_OperatingSystem; \
                  Write-Output $o.TotalVirtualMemorySize; Write-Output $o.FreeVirtualMemory";
    let args = strings(&["-NoProfile", "-NonInteractive", "-Command", script]);
    let child = run_child(&powershell(), &args, METER_TIMEOUT).ok()?;
    if child.end != ChildEnd::Exited || child.code != Some(0) || child.truncated {
        return None;
    }
    let (free, total, limit) = parse_os_commit(&child.stdout)?;
    Some(CommitReading {
        free,
        total,
        limit,
        meter: "os fallback",
    })
}

fn parse_os_commit(text: &str) -> Option<(u64, u64, u64)> {
    let mut numbers = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::parse::<u64>);
    let total_kb = numbers.next()?.ok()?;
    let free_kb = numbers.next()?.ok()?;
    let limit = total_kb.checked_mul(1024)?;
    let free = free_kb.checked_mul(1024)?;
    Some((free, limit.checked_sub(free)?, limit))
}

fn powershell() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(|root| {
            Path::new(&root)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        })
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

fn status_summary(outcome: &Json) -> String {
    let status = outcome.get("status");
    let field = |key: &str| {
        status
            .and_then(|status| status.get(key))
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned()
    };
    match status_kind(outcome) {
        "supported" => "supported".to_owned(),
        "unsupported" => format!("unsupported: {}", field("reason")),
        "skipped" => format!("skipped: {}", field("reason")),
        "failed" => {
            let mut text = format!("failed at {}", field("stage"));
            let hresult = field("hresult");
            if !hresult.is_empty() {
                text += &format!(" ({hresult})");
            }
            if let Some(code) = status
                .and_then(|status| status.get("exit_code"))
                .and_then(Json::as_number)
            {
                text += &format!(" (exit code {code})");
            }
            text
        }
        "device_removed" => format!("device removed ({})", field("reason_hresult")),
        _ => "unknown status".to_owned(),
    }
}

fn status_line(adapter: &str, runtime: Runtime, outcome: &Json) -> String {
    let lost = outcome
        .get("commit_lost_bytes")
        .and_then(Json::as_number)
        .map_or_else(
            || "commit lost n/a".to_owned(),
            |bytes| format!("commit lost {bytes} bytes"),
        );
    format!(
        "{adapter} {:<7} {:<26} {}; {lost}",
        runtime.slug(),
        outcome_name(outcome),
        status_summary(outcome)
    )
}

/// Fails the gate when a probe is `Failed` or `DeviceRemoved` and either it is `feature_matrix`
/// or the same runtime's `feature_matrix` reports it supported.
fn ci_failures(records: &[(Runtime, Json)]) -> Vec<String> {
    records
        .iter()
        .filter(|(_, outcome)| matches!(status_kind(outcome), "failed" | "device_removed"))
        .filter(|(runtime, outcome)| {
            outcome_name(outcome) == FEATURE_MATRIX
                || records.iter().any(|(other_runtime, other)| {
                    other_runtime == runtime
                        && outcome_name(other) == FEATURE_MATRIX
                        && status_kind(other) == "supported"
                })
        })
        .map(|(runtime, outcome)| {
            format!(
                "{} on {}: {}",
                outcome_name(outcome),
                runtime.slug(),
                status_summary(outcome)
            )
        })
        .collect()
}

fn document(run_at: &str, pins: &[Pin], machine: Option<Json>, outcomes: Vec<Json>) -> Json {
    let pins: Vec<Json> = pins
        .iter()
        .map(|pin| {
            object(vec![
                ("name", Json::text(&pin.name)),
                ("version", Json::text(&pin.version)),
            ])
        })
        .collect();
    object(vec![
        ("schema_version", Json::uint(SCHEMA_VERSION)),
        ("run_at", Json::text(run_at)),
        ("commit_noise_note", Json::text(COMMIT_NOISE_NOTE)),
        ("pins", Json::Array(pins)),
        ("machine", machine.unwrap_or(Json::Null)),
        ("outcomes", Json::Array(outcomes)),
    ])
}

/// Returns the sanitised copy of `doc`, or an error that names no value. The checks run after
/// sanitising: the policy's hex and base64 rules, then the machine identity values.
fn sanitised_text(doc: &Json, dest: &Path, identity: &Identity) -> Result<String, String> {
    let text = format!("{}\n", json::to_pretty(&sanitise_tree(doc)));
    if let Some(finding) = policy::check_content(dest, text.as_bytes()).first() {
        return Err(format!(
            "the sanitised copy for {} still matches the policy ({finding}); nothing was written",
            dest.display()
        ));
    }
    if identity.appears_in(&text) {
        return Err(format!(
            "the sanitised copy for {} still contains a machine identity value; nothing was written",
            dest.display()
        ));
    }
    Ok(text)
}

fn sanitise_tree(value: &Json) -> Json {
    match value {
        Json::String(text) => Json::String(sanitise_text(text)),
        Json::Array(items) => Json::Array(items.iter().map(sanitise_tree).collect()),
        Json::Object(pairs) => {
            let is_log_measurement = pairs
                .iter()
                .any(|(key, item)| key == "name" && item.as_str().is_some_and(is_compile_log));
            Json::Object(
                pairs
                    .iter()
                    .map(|(key, item)| {
                        let redact = is_compile_log(key) || (is_log_measurement && key == "value");
                        let clean = if redact {
                            Json::text(COMPILE_LOG_REMOVED)
                        } else {
                            sanitise_tree(item)
                        };
                        (key.clone(), clean)
                    })
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

fn is_compile_log(name: &str) -> bool {
    name == COMPILE_LOG || name.ends_with("_log")
}

/// Strips paths first, then withholds any string the policy's hex or base64 rules would flag.
fn sanitise_text(text: &str) -> String {
    let stripped = strip_paths(text);
    if policy::check_content(Path::new("json-string"), stripped.as_bytes()).is_empty() {
        stripped
    } else {
        REDACTED.to_owned()
    }
}

/// Replaces absolute paths (`X:\`, `\\?\`, UNC, `/c/`) and `Users\<name>` segments. A path can
/// contain spaces, so everything after it on the same line is dropped too.
fn strip_paths(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        if is_path_start(bytes, at) {
            out.push_str(&text[copied..at]);
            out.push_str(PATH_MARK);
            at = path_end(bytes, at);
            copied = at;
        } else {
            at += 1;
        }
    }
    out.push_str(&text[copied..]);
    replace_user_segments(&out)
}

fn is_path_start(bytes: &[u8], at: usize) -> bool {
    let boundary = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
    if !boundary {
        return false;
    }
    let byte = |offset: usize| bytes.get(at + offset).copied();
    match byte(0) {
        Some(drive) if drive.is_ascii_alphabetic() => {
            byte(1) == Some(b':') && matches!(byte(2), Some(b'\\' | b'/'))
        }
        Some(b'\\') => byte(1) == Some(b'\\'),
        Some(b'/') => byte(1).is_some_and(|c| c.is_ascii_alphabetic()) && byte(2) == Some(b'/'),
        _ => false,
    }
}

fn path_end(bytes: &[u8], from: usize) -> usize {
    bytes[from..]
        .iter()
        .position(|byte| matches!(byte, b'"' | b'\n' | b'\r'))
        .map_or(bytes.len(), |offset| from + offset)
}

/// `Users\<name>` or `Users/<name>` starts a path: the segment and the rest of its line go.
fn replace_user_segments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while at + 6 <= bytes.len() {
        let boundary = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let names_user = boundary
            && bytes[at..at + 5].eq_ignore_ascii_case(b"users")
            && matches!(bytes[at + 5], b'\\' | b'/')
            && bytes.get(at + 6).is_some_and(|byte| {
                !matches!(byte, b'\\' | b'/' | b'"' | b' ' | b'\t' | b'\r' | b'\n')
            });
        if names_user {
            let end = path_end(bytes, at);
            out.push_str(&text[copied..at]);
            out.push_str(PATH_MARK);
            copied = end;
            at = end;
            continue;
        }
        at += 1;
    }
    out.push_str(&text[copied..]);
    out
}

fn write_text(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    fs::write(path, text).map_err(|error| format!("{}: {error}", path.display()))
}

/// Job-summary lines are markdown inside a fence: backticks and line breaks would break it.
fn summary_safe(line: &str) -> String {
    line.chars()
        .map(|ch| match ch {
            '`' => '\'',
            '\r' | '\n' => ' ',
            other => other,
        })
        .collect()
}

fn append_step_summary(lines: &[String]) {
    let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") else {
        return;
    };
    if lines.is_empty() {
        return;
    }
    let mut text = String::from("```text\n");
    for line in lines {
        text.push_str(&summary_safe(line));
        text.push('\n');
    }
    text.push_str("```\n");
    let written = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(text.as_bytes()));
    if let Err(error) = written {
        eprintln!("probe: could not write the job summary: {error}");
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// ISO 8601 UTC, `YYYY-MM-DDTHH:MM:SSZ`, computed without a date crate.
fn iso_utc(unix_secs: u64) -> String {
    let days = i64::try_from(unix_secs / 86_400).unwrap_or(i64::MAX);
    let secs_of_day = unix_secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs_of_day / 3_600,
        secs_of_day % 3_600 / 60,
        secs_of_day % 60
    )
}

/// Days since 1970-01-01 to (year, month, day), after Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{object, to_pretty};
    use crate::policy;
    use crate::testdir::TempDir;
    use std::fs;
    use std::time::Instant;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    fn parse(list: &[&str]) -> Result<Options, String> {
        parse_args(&args(list), false)
    }

    fn status(kind: &str) -> Json {
        object(vec![("kind", Json::text(kind))])
    }

    fn outcome_with(name: &str, status: Json) -> Json {
        object(vec![
            ("name", Json::text(name)),
            ("status", status),
            ("debug_layer", Json::Null),
            ("measurements", Json::Array(Vec::new())),
        ])
    }

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
    }

    fn dest() -> PathBuf {
        Path::new(COMMITTED_DIR).join("2026-11-26-hw-agility.json")
    }

    #[cfg(windows)]
    fn write_cmd(dir: &Path, name: &str, script: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, script).expect("write fake child");
        path
    }

    #[test]
    fn stress_requires_confirmation_flag() {
        let refused = parse(&["--stress"]).expect_err("stress needs confirmation");
        assert!(refused.contains("--yes-i-closed-gpu-apps"), "{refused}");
        assert!(
            refused.contains("TDR"),
            "the warning explains a TDR: {refused}"
        );
        assert!(parse(&["--stress", "--yes-i-closed-gpu-apps"]).is_ok());
        assert!(parse(&["--yes-i-closed-gpu-apps"]).is_err());
    }

    #[test]
    fn sanitiser_strips_paths_and_usernames() {
        let machine = object(vec![
            (
                "adapter_name",
                Json::text(r"C:\Users\someone\AppData\Local\probe.exe"),
            ),
            (
                "runtime",
                Json::text(r"\\?\C:\Users\someone\Downloads\emax\probe.exe"),
            ),
            ("driver_version", Json::text("/c/Users/someone/bin/probe")),
            ("os_build", Json::text(r"10.0.26300 (Users\someone)")),
        ]);
        let doc = object(vec![("machine", machine)]);
        let text = sanitised_text(&doc, &dest(), &Identity::default()).expect("sanitised");
        assert!(!text.contains("someone"), "{text}");
        assert!(!text.contains("Users"), "{text}");
        assert!(text.contains(PATH_MARK), "{text}");
    }

    #[test]
    fn sanitised_copy_passes_policy() {
        let key = "deadbeef".repeat(4);
        let blob = "Kq7x".repeat(16);
        let doc = object(vec![
            ("schema_version", Json::uint(1)),
            ("note", Json::text(&key)),
            ("blob", Json::text(&blob)),
            ("hexes", Json::Array(vec![Json::text(&format!("0x{key}"))])),
        ]);
        let text = sanitised_text(&doc, &dest(), &Identity::default()).expect("sanitised copy");
        assert!(
            policy::check_content(&dest(), text.as_bytes()).is_empty(),
            "{text}"
        );
        assert!(!text.contains(&key) && !text.contains(&blob), "{text}");
    }

    #[test]
    fn sanitiser_strips_compile_log_paths() {
        let log =
            r"C:\Users\someone\AppData\Local\Temp\probe.hlsl(3,5): error X3000: unexpected token";
        let measurement = object(vec![
            ("name", Json::text(COMPILE_LOG)),
            ("type", Json::text("text")),
            ("value", Json::text(log)),
        ]);
        let outcome = object(vec![
            ("name", Json::text("ags_load_dword_at_addr")),
            ("measurements", Json::Array(vec![measurement])),
        ]);
        let doc = object(vec![("outcome", outcome)]);
        let text = sanitised_text(&doc, &dest(), &Identity::default()).expect("sanitised");
        assert!(
            !text.contains("someone") && !text.contains("X3000"),
            "{text}"
        );
        assert!(text.contains(COMPILE_LOG_REMOVED), "{text}");
    }

    #[cfg(windows)]
    #[test]
    fn merge_records_crashed_probe_as_failed() {
        let dir = TempDir::new("probe-crash");
        let crash = write_cmd(&dir, "crash.cmd", "@echo off\r\nexit /b 3\r\n");
        let child = run_child(&crash, &[], Duration::from_secs(60)).expect("fake child runs");
        let (machine, outcome) = child_outcome("feature_matrix", child);
        assert_eq!(machine, None);
        assert_eq!(status_kind(&outcome), "failed");
        let status = outcome.get("status").expect("status object");
        assert_eq!(status.get("stage").and_then(Json::as_str), Some("crashed"));
        assert_eq!(status.get("exit_code").and_then(Json::as_number), Some("3"));

        let quiet = write_cmd(&dir, "quiet.cmd", "@echo off\r\n");
        let child = run_child(&quiet, &[], Duration::from_secs(60)).expect("fake child runs");
        let (_, outcome) = child_outcome("feature_matrix", child);
        assert_eq!(
            status_kind(&outcome),
            "failed",
            "exit 0 without JSON is a crash"
        );
    }

    #[cfg(windows)]
    #[test]
    fn merge_records_timeout() {
        let dir = TempDir::new("probe-timeout");
        let hang = write_cmd(&dir, "hang.cmd", "@echo off\r\n:loop\r\ngoto loop\r\n");
        let started = Instant::now();
        let child = run_child(&hang, &[], Duration::from_secs(1)).expect("fake child starts");
        assert_eq!(child.end, ChildEnd::TimedOut, "the 1 s limit must expire");
        let (_, outcome) = child_outcome("heap_from_address", child);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the child is killed, not waited for: {:?}",
            started.elapsed()
        );
        assert_eq!(status_kind(&outcome), "failed");
        let stage = outcome
            .get("status")
            .and_then(|status| status.get("stage"))
            .and_then(Json::as_str);
        assert_eq!(stage, Some("timeout"));
    }

    #[test]
    fn child_json_becomes_the_outcome() {
        let stdout = r#"{"machine": {"adapter_name": "Test"}, "outcome": {"name": "feature_matrix", "status": {"kind": "supported"}, "debug_layer": true, "measurements": []}}"#;
        let child = ChildRun {
            code: Some(0),
            stdout: stdout.to_owned(),
            end: ChildEnd::Exited,
            truncated: false,
        };
        let (machine, outcome) = child_outcome("feature_matrix", child);
        let adapter = machine
            .as_ref()
            .and_then(|machine| machine.get("adapter_name"))
            .and_then(Json::as_str);
        assert_eq!(adapter, Some("Test"));
        assert_eq!(status_kind(&outcome), "supported");
    }

    #[test]
    fn destructive_probe_requires_only_and_accept_flag() {
        assert!(
            DEFAULT_PROBES
                .iter()
                .all(|probe| estimated_commit_loss_mib(probe).is_none()),
            "no destructive probe is in the default set"
        );
        let refused = parse(&["--only", "heap_from_file_mapping"])
            .expect_err("a destructive probe needs --accept-commit-loss");
        assert!(refused.contains("448"), "{refused}");
        assert!(refused.contains("until reboot"), "{refused}");
        assert!(refused.contains("--accept-commit-loss"), "{refused}");
        let accepted =
            parse(&["--only", "heap_from_file_mapping", "--accept-commit-loss"]).expect("accepted");
        assert_eq!(accepted.only, Some("heap_from_file_mapping"));
        assert!(parse(&["--accept-commit-loss"]).is_err());
    }

    #[test]
    fn ci_never_runs_destructive_or_stress() {
        for probe in ["heap_from_file_mapping", "file_mapping_commit_leak"] {
            assert!(
                parse(&["--ci", "--only", probe, "--accept-commit-loss"]).is_err(),
                "{probe} must not run in --ci"
            );
        }
        assert!(parse(&["--ci", "--stress", "--yes-i-closed-gpu-apps"]).is_err());
    }

    #[test]
    fn unstaged_agility_is_unsupported_not_failed() {
        let dir = TempDir::new("probe-unstaged");
        let missing_exe = dir.join("probe_agility.exe");
        let (machine, outcome) = run_one(
            &missing_exe,
            Runtime::Agility,
            "heap_from_address",
            &args(&["--adapter", "hw"]),
            false,
            Duration::from_secs(1),
        )
        .expect("no child is launched when the runtime is not staged");
        assert_eq!(machine, None);
        assert_eq!(status_kind(&outcome), "unsupported");
        let reason = outcome
            .get("status")
            .and_then(|status| status.get("reason"))
            .and_then(Json::as_str);
        assert_eq!(reason, Some(NOT_STAGED));

        assert!(!agility_staged(&dir));
        fs::create_dir_all(dir.join(AGILITY_STAGE_DIR)).expect("create the staging directory");
        fs::write(dir.join(AGILITY_STAGE_DIR).join("D3D12Core.dll"), b"").expect("stage");
        assert!(agility_staged(&dir));
    }

    #[test]
    fn probe_names_match_the_runner() {
        let source = fs::read_to_string(repo_root().join("crates/emax-gpu/src/probe/outcome.rs"))
            .expect("read the probe names");
        let mut snake_of: Vec<(String, String)> = Vec::new();
        let mut loss_of: Vec<(String, u64)> = Vec::new();
        for line in source.lines().map(str::trim) {
            let Some(rest) = line.strip_prefix("ProbeName::") else {
                continue;
            };
            if let Some((variant, value)) = rest.split_once(" => \"") {
                if let Some(value) = value.strip_suffix("\",") {
                    snake_of.push((variant.to_owned(), value.to_owned()));
                }
            } else if let Some((variant, tail)) = rest.split_once(" => Some(") {
                let number = tail.strip_suffix("),").expect("commit loss arm");
                loss_of.push((variant.to_owned(), number.parse().expect("MiB")));
            }
        }
        let snake = |variant: &str| -> String {
            snake_of
                .iter()
                .find(|(name, _)| name == variant)
                .map(|(_, value)| value.clone())
                .expect("every variant has an as_str arm")
        };
        let block = |marker: &str| -> Vec<String> {
            let mut names = Vec::new();
            let mut inside = false;
            for line in source.lines() {
                if line.contains(marker) {
                    inside = true;
                }
                if inside {
                    for token in line.split("ProbeName::").skip(1) {
                        let variant: String =
                            token.chars().take_while(|c| c.is_alphanumeric()).collect();
                        names.push(snake(&variant));
                    }
                    if line.contains("];") {
                        break;
                    }
                }
            }
            names
        };

        let mut emitted: Vec<&str> = snake_of.iter().map(|(_, value)| value.as_str()).collect();
        emitted.sort_unstable();
        let mut mirrored = ALL_PROBES.to_vec();
        mirrored.sort_unstable();
        assert_eq!(
            mirrored, emitted,
            "ALL_PROBES drifted from ProbeName::as_str"
        );
        assert_eq!(DEFAULT_PROBES.to_vec(), block("pub const DEFAULT"));
        assert_eq!(OPT_IN_PROBES.to_vec(), block("pub const OPT_IN"));
        for probe in ALL_PROBES {
            let parsed = loss_of
                .iter()
                .find(|(variant, _)| snake(variant) == probe)
                .map(|(_, mib)| *mib);
            assert_eq!(estimated_commit_loss_mib(probe), parsed, "{probe}");
            assert_eq!(is_opt_in(probe), parsed.is_some(), "{probe}");
        }
    }

    #[test]
    fn iso_utc_matches_known_instants() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(iso_utc(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn ci_fails_only_on_failures_the_feature_matrix_supports() {
        let agility = Runtime::Agility;
        let failed = status("failed");
        let supported = vec![
            (agility, outcome_with(FEATURE_MATRIX, status("supported"))),
            (agility, outcome_with("heap_from_address", failed.clone())),
            (agility, outcome_with("wave_size_64", status("unsupported"))),
        ];
        assert_eq!(ci_failures(&supported).len(), 1);

        let unsupported = vec![
            (agility, outcome_with(FEATURE_MATRIX, status("unsupported"))),
            (agility, outcome_with("heap_from_address", failed.clone())),
        ];
        assert!(ci_failures(&unsupported).is_empty());

        let broken_matrix = vec![(Runtime::Os, outcome_with(FEATURE_MATRIX, failed))];
        assert_eq!(ci_failures(&broken_matrix).len(), 1);
    }

    #[test]
    fn default_plan_runs_feature_matrix_on_both_runtimes_and_the_rest_on_agility() {
        let options = parse(&[]).expect("defaults parse");
        assert_eq!(options.runtimes, vec![Runtime::Os, Runtime::Agility]);
        let plan = plan(&options);
        assert!(plan.contains(&(Runtime::Os, FEATURE_MATRIX)));
        assert_eq!(
            plan.iter()
                .filter(|(runtime, _)| *runtime == Runtime::Os)
                .count(),
            1
        );
        assert!(plan.contains(&(Runtime::Agility, "heap_from_address")));
        assert!(plan.iter().all(|(_, probe)| !is_opt_in(probe)));
    }

    #[test]
    fn document_carries_pin_names_and_versions_only() {
        let pin = Pin {
            name: "agility".to_owned(),
            version: "1.620.2".to_owned(),
            url: "https://example.com/agility.nupkg".to_owned(),
            sha256: "ab".repeat(32),
            extract: Vec::new(),
        };
        let doc = document("2026-11-26T08:00:00Z", &[pin], None, Vec::new());
        let text = to_pretty(&doc);
        assert!(text.contains("\"version\": \"1.620.2\""), "{text}");
        assert!(!text.contains(&"ab".repeat(32)), "no pin hash: {text}");
        assert!(!text.contains("example.com"), "no pin URL: {text}");
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use crate::json::{object, to_pretty};
    use crate::testdir::TempDir;
    use std::ffi::OsStr;
    use std::io::Cursor;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|word| (*word).to_owned()).collect()
    }

    fn parse(list: &[&str]) -> Result<Options, String> {
        parse_args(&words(list), false)
    }

    fn parse_in_ci(list: &[&str]) -> Result<Options, String> {
        parse_args(&words(list), true)
    }

    fn status(kind: &str) -> Json {
        object(vec![("kind", Json::text(kind))])
    }

    fn outcome_with(name: &str, status: Json) -> Json {
        object(vec![
            ("name", Json::text(name)),
            ("status", status),
            ("debug_layer", Json::Null),
            ("measurements", Json::Array(Vec::new())),
        ])
    }

    fn dest() -> PathBuf {
        Path::new(COMMITTED_DIR).join("2026-11-26-hw-agility.json")
    }

    #[test]
    fn evidence_stem_marks_stress_and_only_runs() {
        assert_eq!(
            evidence_stem("hw", Runtime::Agility, false, None),
            "hw-agility"
        );
        assert_eq!(
            evidence_stem("warp", Runtime::Os, true, None),
            "warp-os-stress"
        );
        assert_eq!(
            evidence_stem("hw", Runtime::Agility, false, Some("heap_from_address")),
            "hw-agility-only-heap_from_address"
        );
        assert_eq!(
            evidence_stem("hw", Runtime::Agility, true, Some("heap_from_address")),
            "hw-agility-stress-only-heap_from_address"
        );
        let default = evidence_stem("hw", Runtime::Agility, false, None);
        assert_ne!(
            evidence_stem("hw", Runtime::Agility, false, Some("feature_matrix")),
            default,
            "an --only run never takes the default name"
        );
    }

    #[test]
    fn sanitiser_drops_the_rest_of_a_line_after_a_users_segment() {
        assert_eq!(
            strip_paths("owner Users\\example-user\\Docs secret note\nnext line"),
            "owner <path>\nnext line"
        );
        assert_eq!(
            strip_paths("owner Users/example-user/Docs secret"),
            "owner <path>"
        );
    }

    #[test]
    fn sanitised_text_fails_closed_on_identity_values() {
        let identity = Identity {
            user: Some("Example-User".to_owned()),
            computer: Some("DESKTOP-EXAMPLE".to_owned()),
            profile_leaf: Some("example-user".to_owned()),
            repo_root: Some("/repo/emax".to_owned()),
        };
        let computer = object(vec![("note", Json::text("built on desktop-example"))]);
        let err = sanitised_text(&computer, &dest(), &identity)
            .expect_err("a computer name must fail closed");
        assert!(!err.to_lowercase().contains("desktop-example"), "{err}");

        let root = object(vec![("note", Json::text("log at /repo/emax/out"))]);
        assert!(
            sanitised_text(&root, &dest(), &identity).is_err(),
            "the repo root must fail closed"
        );

        let clean = object(vec![("note", Json::text("nothing sensitive here"))]);
        assert!(sanitised_text(&clean, &dest(), &identity).is_ok());
    }

    #[test]
    fn identity_needles_are_case_insensitive_and_skip_short_values() {
        let identity = Identity {
            user: Some("EXAMPLE-USER".to_owned()),
            computer: Some("ab".to_owned()),
            profile_leaf: None,
            repo_root: None,
        };
        let upper = object(vec![("note", Json::text("ran as example-user"))]);
        assert!(sanitised_text(&upper, &dest(), &identity).is_err());
        let short = object(vec![("note", Json::text("ab cd"))]);
        assert!(
            sanitised_text(&short, &dest(), &identity).is_ok(),
            "two-character values are not checked"
        );
    }

    #[test]
    fn identity_reads_env_through_a_lookup() {
        let identity = Identity::from_lookup(
            |name| match name {
                "USERNAME" => Some("example-user".to_owned()),
                "COMPUTERNAME" => Some("PC-EXAMPLE".to_owned()),
                "USERPROFILE" => Some("C:\\Users\\example-user".to_owned()),
                _ => None,
            },
            Some("/repo/emax".to_owned()),
        );
        assert_eq!(identity.user.as_deref(), Some("example-user"));
        assert_eq!(identity.computer.as_deref(), Some("PC-EXAMPLE"));
        assert_eq!(identity.profile_leaf.as_deref(), Some("example-user"));
        assert_eq!(identity.repo_root.as_deref(), Some("/repo/emax"));
    }

    #[test]
    fn ci_environment_is_read_through_the_lookup() {
        assert!(ci_environment(
            |name| (name == "CI").then(|| "true".to_owned())
        ));
        assert!(ci_environment(|name| {
            (name == "GITHUB_ACTIONS").then(|| "true".to_owned())
        }));
        assert!(!ci_environment(|_| None));
    }

    #[test]
    fn ci_environment_refuses_stress_and_accept_commit_loss() {
        assert!(parse_in_ci(&["--stress", "--yes-i-closed-gpu-apps"]).is_err());
        assert!(parse_in_ci(&["--ci", "--stress", "--yes-i-closed-gpu-apps"]).is_err());
        assert!(
            parse_in_ci(&["--only", "heap_from_file_mapping", "--accept-commit-loss"]).is_err()
        );
        assert!(parse_in_ci(&["--ci"]).is_ok(), "a plain CI run is allowed");
        assert!(
            parse(&["--stress", "--yes-i-closed-gpu-apps"]).is_ok(),
            "outside CI, stress is allowed with the confirmation flag"
        );
    }

    #[test]
    fn stress_with_a_destructive_probe_is_refused() {
        let err = parse(&[
            "--stress",
            "--yes-i-closed-gpu-apps",
            "--only",
            "heap_from_file_mapping",
            "--accept-commit-loss",
        ])
        .expect_err("stress and a destructive probe never combine");
        assert!(err.contains("stress"), "{err}");
    }

    #[test]
    fn repeated_flags_are_refused() {
        assert!(parse(&["--only", "heap_from_address", "--only", "feature_matrix"]).is_err());
        assert!(parse(&["--adapter", "hw", "--adapter", "warp"]).is_err());
        assert!(parse(&["--runtime", "os", "--runtime", "both"]).is_err());
    }

    #[test]
    fn no_fetch_flag_parses() {
        assert!(parse(&["--no-fetch"]).expect("parses").no_fetch);
        assert!(!parse(&[]).expect("parses").no_fetch);
    }

    #[test]
    fn stage_names_the_missing_file_and_the_fix() {
        let dir = TempDir::new("probe-stage-missing");
        let examples = dir.join("examples");
        fs::create_dir_all(&examples).expect("create examples");
        let pins = vec![Pin {
            name: "agility".to_owned(),
            version: "1.620.2".to_owned(),
            url: String::new(),
            sha256: String::new(),
            extract: Vec::new(),
        }];
        let err = stage(&dir, &examples, &pins, false).expect_err("the SDK files are missing");
        assert!(err.contains("D3D12Core.dll"), "{err}");
        assert!(err.contains("fetch-sdks"), "{err}");
    }

    #[test]
    fn os_runtime_cannot_run_only_warns() {
        let warned = parse(&["--only", "heap_from_address"]).expect("parses");
        let warning = os_coverage_warning(&warned).expect("the os runtime skips heap_from_address");
        assert!(warning.contains("heap_from_address"), "{warning}");
        assert!(warning.contains("os runtime"), "{warning}");
        let agility_only =
            parse(&["--runtime", "agility", "--only", "heap_from_address"]).expect("parses");
        assert_eq!(os_coverage_warning(&agility_only), None);
        let matrix = parse(&["--only", "feature_matrix"]).expect("parses");
        assert_eq!(os_coverage_warning(&matrix), None);
    }

    #[test]
    fn summary_line_has_no_backticks_or_newlines() {
        assert_eq!(
            summary_safe("unknown argument `x`\nnext\rline"),
            "unknown argument 'x' next line"
        );
    }

    #[test]
    fn document_header_carries_the_noise_note() {
        let text = to_pretty(&document("2026-11-26T08:00:00Z", &[], None, Vec::new()));
        assert!(
            text.contains("\"commit_noise_note\": \"cross-process commit deltas are noisy: "),
            "{text}"
        );
        assert!(
            text.contains("observed with no heap work (ADR 0003); only losses far above that, or an in-process bracket that stays charged, indicate a leak\""),
            "{text}"
        );
        assert!(!text.contains("~20 MB"), "{text}");
    }

    #[test]
    fn commit_figures_come_from_the_probe_or_the_os_fallback() {
        assert_eq!(
            parse_probe_commit(r#"{"free_bytes":3,"total_bytes":4,"limit_bytes":7}"#),
            Some((3, 4, 7))
        );
        assert_eq!(parse_probe_commit("not json"), None);
        assert_eq!(parse_probe_commit(r#"{"free_bytes":3}"#), None);
        assert_eq!(
            parse_os_commit("1000\n400\n"),
            Some((409_600, 614_400, 1_024_000)),
            "the OS fallback reads KB: total virtual, then free"
        );
    }

    #[test]
    fn meter_prefers_the_built_probe_exe() {
        let dir = TempDir::new("probe-meter");
        assert_eq!(meter_source(&dir), Meter::OsFallback);
        fs::write(
            dir.join(format!("probe{}", std::env::consts::EXE_SUFFIX)),
            b"",
        )
        .expect("stand-in exe");
        assert_eq!(meter_source(&dir), Meter::ProbeExe);
        assert_eq!(METER_TIMEOUT, Duration::from_secs(10));
    }

    #[test]
    fn commit_lost_is_free_before_minus_free_after() {
        let before = CommitReading {
            free: 1000,
            total: 1,
            limit: 1001,
            meter: "probe --commit",
        };
        let after = CommitReading {
            free: 400,
            total: 601,
            limit: 1001,
            meter: "probe --commit",
        };
        let mut outcome = object(vec![("name", Json::text("heap_from_address"))]);
        attach_commit(&mut outcome, Some(&before), Some(&after));
        assert_eq!(
            outcome.get("commit_lost_bytes").and_then(Json::as_number),
            Some("600")
        );
        let kept = outcome
            .get("xtask_commit_before")
            .and_then(|reading| reading.get("free"))
            .and_then(Json::as_number);
        assert_eq!(kept, Some("1000"));
        let mut unmeasured = object(vec![("name", Json::text("x"))]);
        attach_commit(&mut unmeasured, None, Some(&after));
        assert_eq!(unmeasured.get("commit_lost_bytes"), Some(&Json::Null));
    }

    #[test]
    fn capped_read_keeps_the_limit_and_flags_truncation() {
        let (kept, truncated) = read_capped(Cursor::new(vec![7u8; 20]), 10);
        assert_eq!((kept.len(), truncated), (10, true));
        let (kept, truncated) = read_capped(Cursor::new(vec![7u8; 5]), 10);
        assert_eq!((kept.len(), truncated), (5, false));
        let (kept, truncated) = read_capped(Cursor::new(vec![7u8; 10]), 10);
        assert_eq!((kept.len(), truncated), (10, false));
    }

    #[test]
    fn oversized_output_is_a_crash() {
        let child = ChildRun {
            code: Some(0),
            stdout: r#"{"outcome":{"name":"x","status":{"kind":"supported"}}}"#.to_owned(),
            end: ChildEnd::Exited,
            truncated: true,
        };
        let (machine, outcome) = child_outcome("x", child);
        assert_eq!(machine, None);
        assert_eq!(status_kind(&outcome), "failed");
        let stage = outcome
            .get("status")
            .and_then(|status| status.get("stage"))
            .and_then(Json::as_str);
        assert_eq!(stage, Some("crashed"));
    }

    #[test]
    fn unkillable_child_is_a_timeout_that_names_itself() {
        let child = ChildRun {
            code: None,
            stdout: String::new(),
            end: ChildEnd::Unkillable,
            truncated: false,
        };
        let (_, outcome) = child_outcome("heap_from_address", child);
        assert_eq!(status_kind(&outcome), "failed");
        let stage = outcome
            .get("status")
            .and_then(|status| status.get("stage"))
            .and_then(Json::as_str);
        assert_eq!(stage, Some("timeout_unkillable"));
    }

    #[cfg(windows)]
    #[test]
    fn wait_gives_up_on_a_running_child_and_returns_for_an_exited_one() {
        let dir = TempDir::new("probe-wait");
        let hang = dir.join("hang.cmd");
        fs::write(&hang, "@echo off\r\n:loop\r\ngoto loop\r\n").expect("write hang.cmd");
        let mut running = Command::new(&hang)
            .stdout(Stdio::null())
            .spawn()
            .expect("start the hanging child");
        assert!(
            !wait_for_exit(&mut running, Duration::from_millis(300)),
            "a running child is not reported as exited"
        );
        running.kill().expect("kill the hanging child");
        running.wait().expect("reap the hanging child");

        let quit = dir.join("quit.cmd");
        fs::write(&quit, "@echo off\r\nexit /b 0\r\n").expect("write quit.cmd");
        let mut quick = Command::new(&quit)
            .stdout(Stdio::null())
            .spawn()
            .expect("start the quick child");
        assert!(wait_for_exit(&mut quick, Duration::from_secs(60)));
    }

    #[test]
    fn run_probes_keeps_completed_outcomes_when_a_later_probe_errors() {
        let (machine, outcomes, error) = run_probes(&["a", "b", "c"], |probe| {
            if probe == "b" {
                Err("spawn failed".to_owned())
            } else {
                Ok((None, outcome_with(probe, status("supported"))))
            }
        });
        assert!(machine.is_none());
        assert_eq!(outcomes.len(), 1);
        assert_eq!(error.as_deref(), Some("spawn failed"));
    }

    #[test]
    fn stress_raises_the_child_timeout_to_600_seconds() {
        assert_eq!(child_timeout(false), Duration::from_secs(120));
        assert_eq!(child_timeout(true), Duration::from_secs(600));
    }

    #[test]
    fn probe_child_is_marked_as_orchestrated() {
        let command = child_command(
            Path::new("probe.exe"),
            &words(&["--probe", "file_mapping_commit_leak"]),
        );
        let marked = command
            .get_envs()
            .any(|(key, value)| key == ORCHESTRATED_ENV && value == Some(OsStr::new("1")));
        assert!(
            marked,
            "{ORCHESTRATED_ENV}=1 missing from the child environment"
        );
    }
}

#[cfg(test)]
mod tool_dir_tests {
    use super::*;
    use crate::testdir::TempDir;

    const EXAMPLES: &str = r"C:\cargo-out\release\examples";

    fn artifact(kind: &str, name: &str, executable: &str) -> String {
        let executable = if executable.is_empty() {
            "null".to_owned()
        } else {
            format!("\"{}\"", executable.replace('\\', "\\\\"))
        };
        format!(
            r#"{{"reason":"compiler-artifact","package_id":"emax-gpu 0.0.0","target":{{"kind":["{kind}"],"crate_types":["bin"],"name":"{name}"}},"fresh":true,"executable":{executable}}}"#
        )
    }

    fn example_exe(name: &str) -> String {
        format!(r"{EXAMPLES}\{name}.exe")
    }

    fn cargo_output(lines: &[String]) -> String {
        lines.join("\n") + "\n"
    }

    #[test]
    fn the_examples_dir_is_the_common_parent_of_the_example_executables() {
        let output = cargo_output(&[
            r#"{"reason":"compiler-message","message":{"rendered":"warning"}}"#.to_owned(),
            artifact("lib", "emax_gpu", ""),
            artifact("example", "probe", &example_exe("probe")),
            artifact("example", "probe_agility", &example_exe("probe_agility")),
            r#"{"reason":"build-finished","success":true}"#.to_owned(),
        ]);
        assert_eq!(
            examples_dir_from_messages(&output),
            Ok(PathBuf::from(EXAMPLES))
        );
    }

    #[test]
    fn other_artifacts_and_unparsable_lines_are_ignored() {
        let output = cargo_output(&[
            "not json at all".to_owned(),
            String::new(),
            artifact("bin", "probe", r"C:\elsewhere\probe.exe"),
            artifact("example", "some_other_example", r"C:\elsewhere\other.exe"),
            artifact("example", "probe", &example_exe("probe")),
            artifact("example", "probe_agility", &example_exe("probe_agility")),
        ]);
        assert_eq!(
            examples_dir_from_messages(&output),
            Ok(PathBuf::from(EXAMPLES))
        );
    }

    #[test]
    fn a_missing_example_is_an_error_that_names_it() {
        let output = cargo_output(&[artifact("example", "probe", &example_exe("probe"))]);
        let error = examples_dir_from_messages(&output).expect_err("probe_agility is missing");
        assert!(error.contains("probe_agility"), "{error}");
        let error = examples_dir_from_messages("").expect_err("no messages at all");
        assert!(error.contains("probe"), "{error}");
    }

    #[test]
    fn an_example_without_an_executable_counts_as_missing() {
        let output = cargo_output(&[
            artifact("example", "probe", &example_exe("probe")),
            artifact("example", "probe_agility", ""),
        ]);
        let error = examples_dir_from_messages(&output).expect_err("no executable reported");
        assert!(error.contains("probe_agility"), "{error}");
    }

    #[test]
    fn examples_built_into_different_directories_are_an_error() {
        let output = cargo_output(&[
            artifact("example", "probe", &example_exe("probe")),
            artifact(
                "example",
                "probe_agility",
                r"C:\cargo-out\debug\examples\probe_agility.exe",
            ),
        ]);
        let error = examples_dir_from_messages(&output).expect_err("two directories");
        assert!(error.contains("different directories"), "{error}");
    }

    fn settings<'a>(examples: &'a Path, sdks: &'a Path, stress: bool) -> Settings<'a> {
        Settings {
            examples,
            sdks,
            adapter: "warp",
            stress,
        }
    }

    #[test]
    fn child_args_carry_the_dll_and_sdk_directories() {
        let examples = Path::new(EXAMPLES);
        let sdks = Path::new(r"C:\repo\target\sdks");
        assert_eq!(
            child_args(&settings(examples, sdks, false), "wave_size_64"),
            [
                "--adapter",
                "warp",
                "--probe",
                "wave_size_64",
                "--dll-dir",
                EXAMPLES,
                "--sdk-dir",
                r"C:\repo\target\sdks",
            ]
        );
        let stressed = child_args(&settings(examples, sdks, true), "heap_from_address");
        assert!(stressed.contains(&"--stress".to_owned()), "{stressed:?}");
        assert!(stressed.contains(&"--dll-dir".to_owned()), "{stressed:?}");
        assert!(stressed.contains(&"--sdk-dir".to_owned()), "{stressed:?}");
    }

    #[test]
    fn the_sdks_dir_is_absolute_and_has_no_dot_dot_or_verbatim_prefix() {
        let dir = TempDir::new("probe-sdks-dir");
        fs::create_dir_all(dir.join("sub")).expect("create sub");
        let sdks = absolute_sdks_dir(&dir.join("sub").join("..")).expect("the root exists");
        let text = sdks.to_string_lossy().into_owned();
        assert!(sdks.is_absolute(), "{text}");
        assert!(sdks.ends_with(Path::new("target").join("sdks")), "{text}");
        assert!(!text.contains(".."), "{text}");
        assert!(!text.starts_with(r"\\?\"), "{text}");
    }

    #[test]
    fn verbatim_prefixes_are_dropped_without_making_the_path_relative() {
        assert_eq!(
            without_verbatim_prefix(r"\\?\C:\repo"),
            PathBuf::from(r"C:\repo")
        );
        assert_eq!(
            without_verbatim_prefix(r"\\?\UNC\server\share\repo"),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            without_verbatim_prefix(r"\\server\share\repo"),
            PathBuf::from(r"\\server\share\repo")
        );
    }

    #[test]
    fn a_missing_root_is_an_error_not_a_relative_sdks_dir() {
        let dir = TempDir::new("probe-sdks-dir-missing");
        assert!(absolute_sdks_dir(&dir.join("no-such-root")).is_err());
    }

    fn pins() -> Vec<Pin> {
        ["agility", "dxc", "ags"]
            .iter()
            .map(|name| Pin {
                name: (*name).to_owned(),
                version: "1.0.0".to_owned(),
                url: String::new(),
                sha256: String::new(),
                extract: Vec::new(),
            })
            .collect()
    }

    /// A repository root whose `target/sdks` holds a stand-in for every file `stage` copies.
    fn fetched_root(tag: &str) -> TempDir {
        let root = TempDir::new(tag);
        let sdks = root.join(sdks::SDKS_DIR);
        let files = [
            "agility-1.0.0/bin/x64/D3D12Core.dll",
            "agility-1.0.0/bin/x64/d3d12SDKLayers.dll",
            "dxc-1.0.0/bin/x64/dxcompiler.dll",
            "dxc-1.0.0/bin/x64/dxil.dll",
            "ags-1.0.0/amd_ags_x64.dll",
        ];
        for file in files {
            let path = sdks.join(file);
            fs::create_dir_all(path.parent().expect("a parent")).expect("create sdk dir");
            fs::write(&path, file.as_bytes()).expect("write stand-in");
        }
        root
    }

    #[test]
    fn stage_tests_copies_the_shader_dlls_into_the_probe_dlls_directory() {
        let root = fetched_root("probe-stage-tests");
        let examples = root.join("out").join("examples");
        stage(&root, &examples, &pins(), true).expect("stage");
        let staged = root.join(sdks::SDKS_DIR).join(STAGED_DLLS_DIR);
        for name in ["dxcompiler.dll", "dxil.dll", "amd_ags_x64.dll"] {
            assert!(staged.join(name).is_file(), "{name} not staged for tests");
            assert!(
                examples.join(name).is_file(),
                "{name} not next to the examples"
            );
        }
        assert!(
            !root.join("target").join("debug").exists()
                && !root.join("target").join("release").exists(),
            "nothing is copied under target/<profile> any more"
        );
    }

    #[test]
    fn stage_without_stage_tests_leaves_the_probe_dlls_directory_alone() {
        let root = fetched_root("probe-stage-plain");
        let examples = root.join("out").join("examples");
        stage(&root, &examples, &pins(), false).expect("stage");
        assert!(!root.join(sdks::SDKS_DIR).join(STAGED_DLLS_DIR).exists());
        assert!(examples.join("dxil.dll").is_file());
    }

    #[test]
    fn the_staging_directory_name_matches_emax_gpus() {
        let source = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("crates/emax-gpu/src/probe/context.rs"),
        )
        .expect("read the probe context");
        let declared = source
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix("pub const STAGED_DLLS_DIR: &str = \"")
                    .and_then(|rest| rest.strip_suffix("\";"))
            })
            .expect("emax-gpu declares STAGED_DLLS_DIR");
        assert_eq!(declared, STAGED_DLLS_DIR);
    }
}
