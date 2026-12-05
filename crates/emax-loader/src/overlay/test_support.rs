//! Synthetic filesystem fixtures shared by the overlay unit tests.
//!
//! Every fixture is a unique directory under the system temp directory. Cleanup is best-effort and never follows a
//! reparse point, so a junction to an off-root sentinel cannot make the drop delete the sentinel's tree.

#![allow(dead_code)] // Shared by the overlay unit tests; each test uses only the fixtures it needs.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Debug;
use std::fs;
use std::io::Write;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, GetShortPathNameW};
use windows::core::PCWSTR;

/// A unique temporary tree, removed recursively when it is dropped.
pub(crate) struct TempTree {
    root: PathBuf,
}

impl TempTree {
    /// Creates a unique empty tree under the system temp directory.
    pub(crate) fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let name = format!(
            "emax-overlay-{label}-{}-{nanos}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let root = env::temp_dir().join(name);
        fixture(fs::create_dir_all(&root), "create the fixture tree");
        Self { root }
    }

    /// The tree's absolute root.
    pub(crate) fn path(&self) -> &Path {
        &self.root
    }

    /// An absolute path inside the tree; the empty string is the tree root itself.
    pub(crate) fn join(&self, relative: &str) -> PathBuf {
        if relative.is_empty() {
            self.root.clone()
        } else {
            self.root.join(relative)
        }
    }

    /// Creates a directory inside the tree and returns its absolute path.
    pub(crate) fn dir(&self, relative: &str) -> PathBuf {
        let path = self.join(relative);
        fixture(fs::create_dir_all(&path), "create a fixture directory");
        path
    }

    /// Writes a file inside the tree, creating its parents, and returns its absolute path.
    pub(crate) fn file(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.join(relative);
        self.dir("");
        if let Some(parent) = path.parent() {
            fixture(fs::create_dir_all(parent), "create a fixture parent");
        }
        fixture(fs::write(&path, bytes), "write a fixture file");
        path
    }

    /// Reads a file inside the tree.
    pub(crate) fn read(&self, relative: &str) -> Vec<u8> {
        fixture(fs::read(self.join(relative)), "read a fixture file")
    }

    /// Creates a hard link to an existing fixture file.
    pub(crate) fn hard_link(&self, existing: &str, link: &str) {
        let existing = self.join(existing);
        let link = self.join(link);
        if let Some(parent) = link.parent() {
            fixture(fs::create_dir_all(parent), "create a fixture parent");
        }
        fixture(
            fs::hard_link(&existing, &link),
            "create a fixture hard link",
        );
    }

    /// Creates a directory junction at `link` that points at the directory `target`.
    pub(crate) fn junction(&self, target: &str, link: &str) {
        let target = self.join(target);
        let link = self.join(link);
        if let Some(parent) = link.parent() {
            fixture(fs::create_dir_all(parent), "create a fixture parent");
        }
        let link_text = link.to_string_lossy().replace('/', "\\");
        let target_text = target.to_string_lossy().replace('/', "\\");
        let output = fixture(
            Command::new("cmd")
                .args(["/c", "mklink", "/J", &link_text, &target_text])
                .output(),
            "run mklink",
        );
        assert!(
            output.status.success(),
            "mklink /J {link_text} {target_text} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Enables case-sensitive name resolution on an empty fixture directory; returns whether this volume allowed it.
    pub(crate) fn set_case_sensitive(&self, relative: &str) -> bool {
        self.change_case_sensitivity(relative, "enable")
    }

    /// Restores ordinary case-insensitive name resolution on a fixture directory.
    pub(crate) fn clear_case_sensitive(&self, relative: &str) -> bool {
        self.change_case_sensitivity(relative, "disable")
    }

    fn change_case_sensitivity(&self, relative: &str, value: &str) -> bool {
        let path = self.join(relative);
        let text = path.to_string_lossy().replace('/', "\\");
        Command::new("fsutil")
            .args(["file", "setCaseSensitiveInfo", &text, value])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    /// Tries to create a file symlink; returns whether this account may create one.
    pub(crate) fn try_symlink_file(&self, target: &str, link: &str) -> bool {
        let target = self.join(target);
        let link = self.join(link);
        if let Some(parent) = link.parent() {
            let _ = fs::create_dir_all(parent);
        }
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }

    /// Creates `outside/sentinel.txt` beyond any overlay root and returns its bytes.
    pub(crate) fn off_root_sentinel(&self) -> Vec<u8> {
        let bytes = b"off-root sentinel".to_vec();
        self.file("outside/sentinel.txt", &bytes);
        bytes
    }

    /// The manifest of a subtree inside the tree.
    pub(crate) fn manifest(&self, relative: &str) -> Vec<(String, Option<Vec<u8>>)> {
        manifest(&self.join(relative))
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        remove_tree(&self.root);
    }
}

/// Returns `path` in its 8.3 short spelling, or `None` when the volume has no short name for it.
pub(crate) fn short_path(path: &Path) -> Option<PathBuf> {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a null-terminated UTF-16 buffer that outlives both calls; a null destination with a zero
    // length asks for the required buffer size.
    let needed = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), None::<&mut [u16]>) };
    if needed == 0 {
        return None;
    }
    let mut buffer = vec![0u16; usize::try_from(needed).ok()?];
    // SAFETY: `buffer` holds `needed` units, the size the first call reported.
    let written = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buffer)) };
    let written = usize::try_from(written).ok()?;
    if written == 0 || written > buffer.len() {
        return None;
    }
    buffer.truncate(written);
    Some(PathBuf::from(OsString::from_wide(&buffer)))
}

/// Records every path under `root` with a file's bytes, without following reparse points.
pub(crate) fn manifest(root: &Path) -> Vec<(String, Option<Vec<u8>>)> {
    let mut entries = Vec::new();
    collect(root, root, &mut entries);
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

fn collect(root: &Path, directory: &Path, entries: &mut Vec<(String, Option<Vec<u8>>)>) {
    let Ok(children) = fs::read_dir(directory) else {
        return;
    };
    for child in children.flatten() {
        let path = child.path();
        let attributes = fs::symlink_metadata(&path)
            .map(|metadata| metadata.file_attributes())
            .unwrap_or(0);
        let relative = path.strip_prefix(root).unwrap_or(path.as_path());
        let name = relative.to_string_lossy().replace('/', "\\");
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            entries.push((name, None));
        } else if path.is_dir() {
            entries.push((name, None));
            collect(root, &path, entries);
        } else {
            entries.push((name, fs::read(&path).ok()));
        }
    }
}

fn remove_tree(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    let reparse = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
    if metadata.is_dir() && !reparse {
        if let Ok(children) = fs::read_dir(path) {
            for child in children.flatten() {
                remove_tree(&child.path());
            }
        }
        let _ = fs::remove_dir(path);
    } else if metadata.is_dir() {
        let _ = fs::remove_dir(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

fn fixture<T, E: Debug>(result: Result<T, E>, what: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{what}: {error:?}"),
    }
}

/// Stops the process when the test-only crash phase names `phase`.
///
/// R9: this is a fixture, not a production switch. It exists only in a test build and is never read by a release
/// build. The marker line is flushed before the abort so the parent can prove the child reached the intended boundary
/// rather than failing its test normally.
pub(crate) fn crash_point(phase: &str) {
    if env::var_os("EMAX_TEST_A3_CRASH_PHASE").as_deref() != Some(OsStr::new(phase)) {
        return;
    }
    let _ = writeln!(std::io::stderr(), "EMAX_A3_CRASH_POINT={phase}");
    std::process::abort();
}
