//! Builds the synthetic test title under `test-titles/` and copies the executable
//! to `target/test-titles/basic/basic.exe`.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const MANIFEST: &str = "test-titles/basic/Cargo.toml";
const BUILD_DIR: &str = "target/test-titles-build";

pub fn run(root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let root = without_parent_components(root);
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .current_dir(&root)
        .args(["build", "--release", "--manifest-path", MANIFEST])
        .args(["--target-dir", BUILD_DIR])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "cargo build of the test title failed ({}):\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let built = root
        .join("target")
        .join("test-titles-build")
        .join("release")
        .join("basic.exe");
    let out_dir = root.join("target").join("test-titles").join("basic");
    install_exe(&built, &out_dir)
}

/// Copies `built` to a staging name and renames it over `basic.exe`, so a reader
/// never sees a partly written file. A stale staging file from an earlier run is
/// removed first.
fn install_exe(built: &Path, out_dir: &Path) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(out_dir)
        .map_err(|error| format!("cannot create {}: {error}", out_dir.display()))?;
    let staging = out_dir.join("basic.exe.tmp");
    let destination = out_dir.join("basic.exe");
    match fs::remove_file(&staging) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot remove stale {}: {error}", staging.display()).into());
        }
    }
    fs::copy(built, &staging).map_err(|error| {
        format!(
            "cannot copy {} to {}: {error}",
            built.display(),
            staging.display()
        )
    })?;
    fs::rename(&staging, &destination).map_err(|error| {
        format!(
            "cannot move {} to {}: {error}",
            staging.display(),
            destination.display()
        )
    })?;
    Ok(destination)
}

/// Resolves `..` lexically, so the printed path stays readable without touching the
/// file system the way `canonicalize` would.
fn without_parent_components(path: &Path) -> PathBuf {
    let mut cleaned = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir if cleaned.file_name().is_some() => {
                cleaned.pop();
            }
            other => cleaned.push(other),
        }
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    fn u16_at(bytes: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes(bytes[offset..offset + 2].try_into().expect("2 bytes"))
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("4 bytes"))
    }

    #[test]
    fn parent_components_are_resolved_lexically() {
        let cleaned =
            without_parent_components(Path::new("repo").join("xtask").join("..").as_path());
        assert_eq!(cleaned, Path::new("repo"));
    }

    #[test]
    fn install_replaces_a_stale_staging_file_and_leaves_no_tmp() {
        let dir = TempDir::new("install-stale");
        let built = dir.join("built.exe");
        fs::write(&built, b"fresh").expect("write built exe");
        let out_dir = dir.join("out");
        fs::create_dir_all(&out_dir).expect("create out dir");
        fs::write(out_dir.join("basic.exe"), b"old").expect("write old exe");
        fs::write(out_dir.join("basic.exe.tmp"), b"stale partial").expect("write stale tmp");

        let destination = install_exe(&built, &out_dir).expect("install succeeds");

        assert_eq!(
            fs::read(&destination).expect("read installed exe"),
            b"fresh"
        );
        assert!(!out_dir.join("basic.exe.tmp").exists());
    }

    #[test]
    fn install_errors_name_both_paths() {
        let dir = TempDir::new("install-missing");
        let built = dir.join("missing.exe");
        let out_dir = dir.join("out");
        let staging = out_dir.join("basic.exe.tmp");

        let message = install_exe(&built, &out_dir)
            .expect_err("a missing source must fail")
            .to_string();

        assert!(message.contains(&built.display().to_string()), "{message}");
        assert!(
            message.contains(&staging.display().to_string()),
            "{message}"
        );
    }

    #[test]
    #[ignore = "builds the test title; run with --run-ignored"]
    fn generated_test_title_is_a_pe32plus_exe_with_console_imports() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let exe = run(&root).expect("gen-test-title succeeds");
        assert!(
            !exe.components().any(|part| part == Component::ParentDir),
            "returned path has no `..`: {}",
            exe.display()
        );
        let bytes = fs::read(&exe).expect("read generated exe");

        assert_eq!(&bytes[..2], b"MZ");
        let e_lfanew = u32_at(&bytes, 0x3c) as usize;
        assert_eq!(&bytes[e_lfanew..e_lfanew + 4], b"PE\0\0");
        let optional = e_lfanew + 24;
        assert_eq!(u16_at(&bytes, optional), 0x20b, "PE32+ optional header");

        let directories = optional + 112;
        let directory = |index: usize| {
            (
                u32_at(&bytes, directories + index * 8),
                u32_at(&bytes, directories + index * 8 + 4),
            )
        };
        let (import_rva, import_size) = directory(1);
        assert_ne!(import_rva, 0, "import directory present");
        assert_ne!(import_size, 0);
        let (tls_rva, tls_size) = directory(9);
        assert_ne!(tls_rva, 0, "TLS directory present");
        assert_eq!(tls_size, 0x28, "IMAGE_TLS_DIRECTORY64 is 40 bytes");

        assert!(contains(&bytes, b"kernelx.dll"));
        assert!(contains(&bytes, b"xgameruntime.dll"));
        assert!(contains(&bytes, b"emax_synthetic_ordinals.dll"));
    }
}
