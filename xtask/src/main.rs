//! Repository automation: policy check, codegen and replay tooling.
#![deny(unsafe_op_in_unsafe_fn)]

mod allow;
mod files;
mod gen_test_title;
mod json;
mod policy;
mod probe;
mod sdks;
mod sha256;
#[cfg(test)]
mod testdir;

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    ExitCode::from(run(&args, &root))
}

fn run(args: &[String], root: &Path) -> u8 {
    match args.first().map(String::as_str) {
        Some("policy") => run_policy(root),
        Some("gen-test-title") => run_gen_test_title(root),
        Some("fetch-sdks") => run_fetch_sdks(root),
        Some("probe") => probe::run(root, &args[1..]),
        _ => {
            eprintln!("usage: cargo xtask <policy|gen-test-title|fetch-sdks|probe>");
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

fn run_gen_test_title(root: &Path) -> u8 {
    match gen_test_title::run(root) {
        Ok(path) => {
            println!("{}", path.display());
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
}
