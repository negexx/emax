//! Repository automation: policy check, codegen and replay tooling.
#![deny(unsafe_op_in_unsafe_fn)]

mod allow;
mod files;
mod gen_isa;
mod gen_test_title;
mod json;
mod policy;
mod probe;
mod sdks;
mod sha256;
#[cfg(test)]
mod testdir;
mod xml;

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    ExitCode::from(run(&args, &root))
}

fn run(args: &[String], root: &Path) -> u8 {
    match args.first().map(String::as_str) {
        Some("policy") => match &args[1..] {
            [] => run_policy(root),
            // Scan another tree, e.g. the merge-base side of a diff about to leave the machine.
            [flag, dir] if flag == "--root" => run_policy(Path::new(dir)),
            _ => {
                eprintln!("usage: cargo xtask policy [--root <dir>]");
                2
            }
        },
        Some("gen-isa") => run_gen_isa(root, &args[1..]),
        Some("gen-test-title") => run_gen_test_title(root),
        Some("fetch-sdks") => run_fetch_sdks(root),
        Some("probe") => probe::run(root, &args[1..]),
        _ => {
            eprintln!("usage: cargo xtask <policy|gen-isa|gen-test-title|fetch-sdks|probe>");
            2
        }
    }
}

fn run_policy(root: &Path) -> u8 {
    match policy::scan(root) {
        Ok(findings) => {
            for finding in &findings {
                println!("{finding}");
            }
            println!("policy: {} finding(s)", findings.len());
            u8::from(!findings.is_empty())
        }
        Err(error) => {
            eprintln!("policy: {error}");
            2
        }
    }
}

/// Runs `gen-isa` and returns the exit code: 0 when the file was written or already matches,
/// 1 when `--check` found it stale or the XML could not be read, 2 for a bad `--check` flag.
fn run_gen_isa(root: &Path, args: &[String]) -> u8 {
    let check = match args {
        [] => false,
        [flag] if flag == "--check" => true,
        _ => {
            eprintln!("usage: cargo xtask gen-isa [--check]");
            return 2;
        }
    };
    match gen_isa::run(root, check) {
        Ok(gen_isa::Outcome::Written(path)) => {
            println!("{}", path.display());
            0
        }
        Ok(gen_isa::Outcome::Unchanged(path)) => {
            println!("{}", path.display());
            0
        }
        Ok(gen_isa::Outcome::Stale(path)) => {
            eprintln!(
                "gen-isa: {} is stale; run `cargo xtask gen-isa` and commit the result",
                path.display()
            );
            1
        }
        Err(error) => {
            eprintln!("gen-isa: {error}");
            1
        }
    }
}

fn run_gen_test_title(root: &Path) -> u8 {
    match gen_test_title::run(root) {
        Ok(artifacts) => {
            println!("{}", artifacts.baseline.display());
            println!("{}", artifacts.overlay.display());
            println!("{}", artifacts.graphics.display());
            println!("{}", artifacts.guarded.display());
            println!("{}", artifacts.guarded_active.display());
            println!("{}", artifacts.guarded_zero_table.display());
            0
        }
        Err(error) => {
            eprintln!("gen-test-title: {error}");
            1
        }
    }
}

fn run_fetch_sdks(root: &Path) -> u8 {
    match sdks::fetch_all(root) {
        Ok(dirs) => {
            for dir in dirs {
                println!("{}", dir.display());
            }
            0
        }
        Err(error) => {
            eprintln!("fetch-sdks: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::fs;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn unknown_subcommand_exits_2() {
        let dir = TempDir::new("main-unknown");
        assert_eq!(run(&args(&["bogus"]), &dir), 2);
    }

    #[test]
    fn policy_exits_1_when_there_are_findings() {
        let dir = TempDir::new("main-finding");
        fs::create_dir_all(dir.join("src")).expect("create src");
        let key = "deadbeef".repeat(4);
        fs::write(
            dir.join("src").join("keys.rs"),
            format!("const K: &str = \"{key}\";\n"),
        )
        .expect("write keys.rs");
        assert_eq!(run(&args(&["policy"]), &dir), 1);
    }

    #[test]
    fn policy_exits_0_when_clean() {
        let dir = TempDir::new("main-clean");
        fs::create_dir_all(dir.join("src")).expect("create src");
        fs::write(dir.join("src").join("lib.rs"), "fn main() {}\n").expect("write lib.rs");
        assert_eq!(run(&args(&["policy"]), &dir), 0);
    }

    #[test]
    fn policy_root_scans_the_given_tree_not_the_repo() {
        let repo = TempDir::new("main-root-repo");
        let other = TempDir::new("main-root-other");
        fs::create_dir_all(other.join("src")).expect("create src");
        let key = "deadbeef".repeat(4);
        fs::write(
            other.join("src").join("keys.rs"),
            format!("const K: &str = \"{key}\";\n"),
        )
        .expect("write keys.rs");
        let other_path = other.to_str().expect("utf-8 temp path");
        assert_eq!(run(&args(&["policy", "--root", other_path]), &repo), 1);
        assert_eq!(run(&args(&["policy"]), &repo), 0);
    }

    #[test]
    fn policy_rejects_unknown_arguments_with_exit_2() {
        let dir = TempDir::new("main-policy-args");
        assert_eq!(run(&args(&["policy", "--bogus"]), &dir), 2);
        assert_eq!(run(&args(&["policy", "--root"]), &dir), 2);
    }

    #[test]
    fn fetch_sdks_exits_1_when_pins_file_is_missing() {
        let dir = TempDir::new("main-no-pins");
        assert_eq!(run(&args(&["fetch-sdks"]), &dir), 1);
    }

    #[test]
    fn fetch_sdks_exits_0_when_there_are_no_pins() {
        let dir = TempDir::new("main-empty-pins");
        fs::create_dir_all(dir.join("xtask")).expect("create xtask");
        fs::write(dir.join("xtask").join("sdk-pins.txt"), "# nothing pinned\n")
            .expect("write pins");
        assert_eq!(run(&args(&["fetch-sdks"]), &dir), 0);
    }

    #[test]
    fn policy_exits_2_when_allowlist_is_malformed() {
        let dir = TempDir::new("main-bad-allow");
        fs::create_dir_all(dir.join("xtask")).expect("create xtask");
        fs::write(
            dir.join("xtask").join("policy-allow.txt"),
            "src/keys.rs\tnope\treason\n",
        )
        .expect("write allowlist");
        assert_eq!(run(&args(&["policy"]), &dir), 2);
    }

    #[test]
    fn gen_isa_rejects_an_unknown_flag_with_exit_2() {
        let dir = TempDir::new("main-gen-isa-flag");
        assert_eq!(run(&args(&["gen-isa", "--write"]), &dir), 2);
        assert_eq!(run(&args(&["gen-isa", "--check", "extra"]), &dir), 2);
    }

    #[test]
    fn gen_isa_check_exits_1_for_a_stale_file_and_0_once_current() {
        let dir = TempDir::new("main-gen-isa-stale");
        crate::gen_isa::fixture_root(&dir);
        assert_eq!(run(&args(&["gen-isa", "--check"]), &dir), 1);
        assert_eq!(run(&args(&["gen-isa"]), &dir), 0);
        assert_eq!(run(&args(&["gen-isa", "--check"]), &dir), 0);
    }
}
