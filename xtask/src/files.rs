//! Lists the files a policy scan should read.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::policy::{display_path, with_path};

/// Files git would commit: tracked or untracked, minus ignored. Outside a repository, walks the tree.
pub fn tracked_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = match git_listing(root) {
        Ok(files) => files,
        Err(error) => {
            eprintln!(
                "policy: git listing unavailable ({error}); walking {}",
                root.display()
            );
            walk_tree(root)?
        }
    };
    files.sort();
    files.dedup();
    Ok(files)
}

fn git_listing(root: &Path) -> io::Result<Vec<PathBuf>> {
    let output = Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(root)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git ls-files exited with {}",
            output.status
        )));
    }
    output
        .stdout
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| {
            std::str::from_utf8(name).map(PathBuf::from).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "git listed a non-UTF-8 file name (lossy: {})",
                        String::from_utf8_lossy(name)
                    ),
                )
            })
        })
        .collect()
}

fn walk_tree(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    walk(root, Path::new(""), &mut files)?;
    files.sort();
    Ok(files)
}

fn walk(root: &Path, relative: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    let entries = fs::read_dir(root.join(relative)).map_err(|error| with_path(relative, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| with_path(relative, error))?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            return Err(non_utf8_name(&file_name.to_string_lossy(), relative));
        };
        if relative.as_os_str().is_empty() && (name == ".git" || name == "target") {
            continue;
        }
        let child = relative.join(name);
        let file_type = entry
            .file_type()
            .map_err(|error| with_path(&child, error))?;
        if file_type.is_dir() {
            walk(root, &child, files)?;
        } else {
            files.push(child);
        }
    }
    Ok(())
}

fn non_utf8_name(lossy: &str, dir: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "{}: non-UTF-8 file name (lossy: {lossy})",
            display_path(dir)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    #[test]
    fn walk_skips_only_root_level_target_and_git() {
        let root = TempDir::new("walk");
        for dir in ["src/target", "target/debug", ".git/objects"] {
            fs::create_dir_all(root.join(dir)).expect("create test directory");
        }
        for file in [
            "top.txt",
            "src/lib.rs",
            "src/target/keep.txt",
            "target/debug/app.exe",
            ".git/objects/pack",
        ] {
            fs::write(root.join(file), b"x").expect("write test file");
        }

        assert_eq!(
            walk_tree(&root).expect("walk the test tree"),
            vec![
                PathBuf::from("src/lib.rs"),
                PathBuf::from("src/target/keep.txt"),
                PathBuf::from("top.txt"),
            ]
        );
    }

    #[test]
    fn non_utf8_name_error_includes_lossy_name() {
        let error = non_utf8_name("bad\u{FFFD}name", Path::new("src"));
        assert!(error.to_string().contains("bad\u{FFFD}name"), "{error}");
    }
}
