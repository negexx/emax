//! Runs the generated test title through `emax-host` and checks what the title did.
//!
//! Every test here needs `cargo xtask gen-test-title` first, so each is `#[ignore]`d and its name carries
//! `run_test_title` for the hosted CI selection `--run-ignored only -E 'test(/run_test_title/)'`.
#![allow(clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use emax_launcher::run::{RunOptions, run_title};

/// The host binary this package builds for the tests.
const HOST: &str = env!("CARGO_BIN_EXE_emax-host");

/// The generated test title's folder.
fn title_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles/basic")
}

/// A scratch directory under `target/`, removed when dropped. Never shared: a run writes a fixed carrier file name
/// into the scratch directory, so two runs must not use one.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/emax-run/tests")
            .join(format!("{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create the scratch directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The rule the report recorded for one import.
fn rule_of<'a>(report: &'a emax_launcher::run::RunReport, dll: &str, import: &str) -> &'a str {
    report
        .imports
        .iter()
        .find(|row| row.dll.eq_ignore_ascii_case(dll) && row.import == import)
        .unwrap_or_else(|| panic!("{dll}!{import} is not in the report: {:#?}", report.imports))
        .rule
        .as_str()
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_exits_0x45() {
    let scratch = Scratch::new("preferred");

    let report = run_title(
        &title_dir(),
        None,
        Path::new(HOST),
        scratch.path(),
        RunOptions::default(),
    )
    .expect("the test title runs at its preferred base");

    assert_eq!(report.exit_code, 0x45, "{report:#?}");
    assert_eq!(report.title_exe, "basic.exe");
    assert_eq!(report.preferred_base, 0x1_4000_0000);
    assert!(!report.relocated, "the preferred base was free");
    assert_eq!(report.actual_base, report.preferred_base);
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_title_bindings(&report);
}

/// The title's eight imports and their binding rules, and the stub calls they produced.
///
/// Both run tests use this: a relocated run that still exits `0x45` but dropped its bindings must not pass.
fn assert_title_bindings(report: &emax_launcher::run::RunReport) {
    assert_eq!(report.imports.len(), 8, "{:#?}", report.imports);
    for import in ["VirtualAlloc", "CreateThread", "WaitForSingleObject"] {
        assert_eq!(rule_of(report, "kernelx.dll", import), "hle", "{import}");
    }
    for import in ["XGameRuntimeInitialize", "XTaskQueueCreate"] {
        assert_eq!(
            rule_of(report, "xgameruntime.dll", import),
            "stub",
            "{import}"
        );
    }
    for ordinal in ["#1", "#7"] {
        assert_eq!(
            rule_of(report, "emax_synthetic_ordinals.dll", ordinal),
            "stub",
            "{ordinal}"
        );
    }
    let xaudio = rule_of(report, "xaudio2_9.dll", "XAudio2Create");
    assert!(
        matches!(xaudio, "system_dll" | "passthrough_unavailable"),
        "{xaudio}"
    );

    let mut expected: BTreeMap<String, u32> = BTreeMap::from([
        ("xgameruntime.dll!XGameRuntimeInitialize".to_owned(), 1u32),
        ("xgameruntime.dll!XTaskQueueCreate".to_owned(), 1),
        ("emax_synthetic_ordinals.dll!#1".to_owned(), 1),
        ("emax_synthetic_ordinals.dll!#7".to_owned(), 1),
    ]);
    if xaudio == "passthrough_unavailable" {
        // The missing DLL's stub is called exactly as often as the title calls the import.
        expected.insert("xaudio2_9.dll!XAudio2Create".to_owned(), 1);
    }
    assert_eq!(report.stub_calls, expected);
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_relocated_exits_0x45() {
    let scratch = Scratch::new("relocated");

    let report = run_title(
        &title_dir(),
        None,
        Path::new(HOST),
        scratch.path(),
        RunOptions {
            base_policy: emax_loader::BasePolicy::ForceRelocate,
            ..RunOptions::default()
        },
    )
    .expect("the test title runs relocated");

    assert_eq!(report.exit_code, 0x45, "{report:#?}");
    assert!(report.relocated, "the image was forced elsewhere");
    assert_ne!(report.actual_base, report.preferred_base);
    assert_eq!(
        report.actual_base % 0x1_0000,
        0,
        "an allocation granularity"
    );
    assert!(report.traps.is_empty(), "{:?}", report.traps);
    assert_title_bindings(&report);
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_leaves_the_title_folder_unchanged() {
    let scratch = Scratch::new("unchanged");
    let before = tree_digest(&title_dir());
    assert!(
        before.contains_key("basic.exe"),
        "the generated title is there: {before:?}"
    );

    let report = run_title(
        &title_dir(),
        None,
        Path::new(HOST),
        scratch.path(),
        RunOptions::default(),
    )
    .expect("the test title runs");

    assert_eq!(report.exit_code, 0x45, "{report:#?}");
    assert_eq!(
        before,
        tree_digest(&title_dir()),
        "the title folder is byte-identical after a run"
    );
}

#[test]
fn run_refuses_an_image_the_host_cannot_parse() {
    // A title image that is not a PE: the host reads it, fails to parse it, and exits with the reserved loader code
    // before mapping or running anything. The fold persists an unconfirmed report (the manifest holds only its session
    // frame) instead of failing the launcher outright, and keeps the raw reserved code.
    let scratch = Scratch::new("not-a-pe");
    let title = scratch.path().join("title");
    std::fs::create_dir_all(&title).expect("create the title folder");
    std::fs::write(title.join("basic.exe"), b"not a PE image").expect("write a bad image");

    let report = run_title(
        &title,
        None,
        Path::new(HOST),
        &scratch.path().join("run"),
        RunOptions::default(),
    )
    .expect("an unparseable image is an unconfirmed run, not a launcher failure");

    assert_eq!(report.outcome, "protocol_damage", "{report:#?}");
    assert_eq!(report.damage.as_deref(), Some("manifest_fault"));
    assert_eq!(report.exit_code, 1);
    assert_eq!(
        report.child_exit_code,
        Some(emax_loader::ExitCode::LoaderFailed as u32)
    );
    assert!(!report.protocol_complete);
    assert!(
        report.incomplete.is_some(),
        "missing confirmation is explicit"
    );
    assert_eq!(
        report
            .incomplete
            .as_ref()
            .map(|incomplete| incomplete.reason.as_str()),
        Some("missing_confirmation")
    );
    assert!(
        report
            .host_diagnostic
            .as_deref()
            .is_some_and(|message| message.contains("cannot parse the image")),
        "{:?}",
        report.host_diagnostic
    );
}

#[test]
fn cli_run_persists_the_unconfirmed_report_and_repeats_the_hosts_message() {
    // The host's one-line `emax-host: {error}` goes to stderr; the launcher repeats it and persists the partial
    // report, returning 1 because nothing about the run was confirmed.
    let scratch = Scratch::new("cli-unconfirmed");
    let title = scratch.path().join("title");
    std::fs::create_dir_all(&title).expect("create the title folder");
    std::fs::write(title.join("basic.exe"), b"not a PE image").expect("write a bad image");
    let out = scratch.path().join("run-report.json");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_emax-launcher"))
        .arg("run")
        .arg(&title)
        .arg("--out")
        .arg(&out)
        .output()
        .expect("the launcher starts");

    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(1),
        "an unconfirmed run is a launcher-side failure; stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("emax-host: cannot parse the image"),
        "the host's own line is repeated: {stderr}"
    );
    let raw = std::fs::read_to_string(&out).expect("the partial report is persisted");
    let report: serde_json::Value = serde_json::from_str(&raw).expect("the report is JSON");
    assert_eq!(report["outcome"], "protocol_damage");
    assert_eq!(report["exit_code"], 1);
    assert_eq!(
        report["child_exit_code"],
        emax_loader::ExitCode::LoaderFailed as u32
    );
    assert_eq!(report["damage"], "manifest_fault");
    assert_eq!(report["incomplete"]["reason"], "missing_confirmation");
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn run_test_title_from_inside_its_folder_writes_nothing_into_it() {
    // The reported reproduction: start the launcher with its working directory inside the title folder. Its scratch
    // directory (where the host writes the TLS carrier) must still be outside, and the run must still succeed.
    let scratch = Scratch::new("cli-inside");
    let title = title_dir();
    let before = tree_digest(&title);
    assert!(
        before.contains_key("basic.exe"),
        "the generated title is there: {before:?}"
    );
    let out = scratch.path().join("run-report.json");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_emax-launcher"))
        .current_dir(&title)
        .arg("run")
        .arg(".")
        .arg("--out")
        .arg(&out)
        .output()
        .expect("the launcher starts");

    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(0x45),
        "the launcher's own exit code is the run's; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        before,
        tree_digest(&title),
        "the title folder is byte-identical after a run started inside it"
    );
    assert!(out.exists(), "the report still goes where --out says");
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn cli_run_test_title_exits_with_the_titles_own_code() {
    // The launcher's process exit code is the run's: the title's own 0x45, not 0, once the report is written.
    let scratch = Scratch::new("cli-exit-code");
    let out = scratch.path().join("run-report.json");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_emax-launcher"))
        .arg("run")
        .arg(title_dir())
        .arg("--out")
        .arg(&out)
        .output()
        .expect("the launcher starts");

    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(0x45),
        "the launcher's own exit code is the run's; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        out.exists(),
        "the report is written before the launcher exits"
    );
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn cli_run_relocated_test_title_exits_with_the_titles_own_code() {
    // The same contract when the image is forced to relocate: still the title's 0x45.
    let scratch = Scratch::new("cli-exit-code-relocated");
    let out = scratch.path().join("run-report.json");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_emax-launcher"))
        .arg("run")
        .arg(title_dir())
        .arg("--out")
        .arg(&out)
        .arg("--relocate")
        .output()
        .expect("the launcher starts");

    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(0x45),
        "the launcher's own exit code is the run's; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        out.exists(),
        "the report is written before the launcher exits"
    );
}

#[test]
fn the_host_refuses_a_missing_argument_with_its_reserved_code() {
    // No `--image`: the host's own command line is wrong, which is a code of its own, not a loader failure.
    let output = std::process::Command::new(HOST)
        .arg("--scratch")
        .arg("somewhere")
        .output()
        .expect("the host starts");

    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(emax_loader::ExitCode::BadArguments as u32)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--image is missing"), "{stderr}");
    assert!(stderr.contains("usage: emax-host"), "{stderr}");
}

/// Every file under `root`, by forward-slash relative path, with its SHA-256 in hex.
fn tree_digest(root: &Path) -> BTreeMap<String, String> {
    let mut files = Vec::new();
    collect_files(root, "", &mut files);
    files
        .into_iter()
        .map(|(relative, path)| {
            let bytes = std::fs::read(&path).expect("read a title file");
            (relative, sha256::hex(&sha256::digest(&bytes)))
        })
        .collect()
}

fn collect_files(dir: &Path, prefix: &str, files: &mut Vec<(String, PathBuf)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read the title folder")
        .collect::<Result<_, _>>()
        .expect("read a title entry");
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        if entry
            .file_type()
            .expect("a title entry has a type")
            .is_dir()
        {
            collect_files(&path, &relative, files);
        } else {
            files.push((relative, path));
        }
    }
}

/// SHA-256 (FIPS 180-4), std only: a reviewed copy of `xtask/src/sha256.rs` for this test's own use (no new dependency,
/// no public API). Constants are derived from the first primes rather than typed in, exactly as there.
mod sha256 {
    use std::sync::OnceLock;

    const BLOCK: usize = 64;
    const FIRST_PRIMES: [u64; 64] = first_primes();

    const fn first_primes() -> [u64; 64] {
        let mut primes = [0u64; 64];
        let mut found = 0;
        let mut candidate = 2;
        while found < 64 {
            let mut divisor = 2;
            let mut prime = true;
            while divisor * divisor <= candidate {
                if candidate % divisor == 0 {
                    prime = false;
                    break;
                }
                divisor += 1;
            }
            if prime {
                primes[found] = candidate;
                found += 1;
            }
            candidate += 1;
        }
        primes
    }

    fn integer_root(value: u128, power: u32) -> u128 {
        let (mut low, mut high) = (0u128, 1u128 << 40);
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            if mid.checked_pow(power).is_some_and(|raised| raised <= value) {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        low
    }

    fn constants() -> &'static ([u32; 8], [u32; 64]) {
        static TABLES: OnceLock<([u32; 8], [u32; 64])> = OnceLock::new();
        TABLES.get_or_init(|| {
            let mut state = [0u32; 8];
            for (slot, prime) in state.iter_mut().zip(FIRST_PRIMES) {
                *slot = integer_root(u128::from(prime) << 64, 2) as u32;
            }
            let mut rounds = [0u32; 64];
            for (slot, prime) in rounds.iter_mut().zip(FIRST_PRIMES) {
                *slot = integer_root(u128::from(prime) << 96, 3) as u32;
            }
            (state, rounds)
        })
    }

    pub fn digest(bytes: &[u8]) -> [u8; 32] {
        let (mut state, rounds) = *constants();
        let bit_length = (bytes.len() as u64).wrapping_mul(8);
        let mut message = bytes.to_vec();
        message.push(0x80);
        while message.len() % BLOCK != BLOCK - 8 {
            message.push(0);
        }
        message.extend_from_slice(&bit_length.to_be_bytes());
        for block in message.chunks_exact(BLOCK) {
            compress(&mut state, &rounds, block);
        }
        let mut out = [0u8; 32];
        for (chunk, word) in out.chunks_exact_mut(4).zip(state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(state: &mut [u32; 8], rounds: &[u32; 64], block: &[u8]) {
        let mut schedule = [0u32; 64];
        for (word, chunk) in schedule.iter_mut().zip(block.chunks_exact(4)) {
            *word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for index in 16..64 {
            let w15 = schedule[index - 15];
            let w2 = schedule[index - 2];
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for index in 0..64 {
            let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(sum1)
                .wrapping_add(choose)
                .wrapping_add(rounds[index])
                .wrapping_add(schedule[index]);
            let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = sum0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    pub fn hex(digest: &[u8; 32]) -> String {
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// FIPS 180-4's `abc` example, as decimal bytes so the file carries no long hex run.
    const ABC_DIGEST: [u8; 32] = [
        186, 120, 22, 191, 143, 1, 207, 234, 65, 65, 64, 222, 93, 174, 34, 35, 176, 3, 97, 163,
        150, 23, 122, 156, 180, 16, 255, 97, 242, 0, 21, 173,
    ];

    #[test]
    fn the_copy_matches_a_published_vector_and_changes_with_its_input() {
        assert_eq!(digest(b"abc"), ABC_DIGEST);
        assert_ne!(digest(b""), digest(b"a"));
        assert_ne!(digest(b"a"), digest(b"b"));
    }
}
