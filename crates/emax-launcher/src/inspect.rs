//! Walks a title folder and describes every `.exe` and `.dll` in it.
//!
//! Symbolic links are never followed. An image-named link is reported as an
//! error entry; any other link is skipped silently.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use emax_pe::PeImage;

use crate::report::{self, ImageError, ImageReport, Report, SCHEMA_VERSION};

/// Largest image the walker reads; a bigger file becomes an error entry.
pub const MAX_IMAGE_BYTES: u64 = 2 << 30;
const MAX_DEPTH: usize = 64;
const OVERSIZE_MESSAGE: &str = "file larger than 2 GiB";

#[derive(Debug)]
pub enum InspectError {
    Io { path: PathBuf, source: io::Error },
    TooDeep { rel: String },
}

impl fmt::Display for InspectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "cannot read {}: {source}", path.display()),
            Self::TooDeep { rel } => write!(f, "{rel} nests deeper than {MAX_DEPTH} levels"),
        }
    }
}

impl std::error::Error for InspectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::TooDeep { .. } => None,
        }
    }
}

/// Describes every image under `title_dir`, sorted by relative path.
pub fn inspect_dir(title_dir: &Path) -> Result<Report, InspectError> {
    inspect_with_cap(title_dir, MAX_IMAGE_BYTES)
}

fn inspect_with_cap(title_dir: &Path, max_bytes: u64) -> Result<Report, InspectError> {
    let mut entries = walk(title_dir)?;
    entries.sort_by(|a, b| a.rel().cmp(b.rel()));
    Ok(Report {
        schema_version: SCHEMA_VERSION,
        images: entries
            .into_iter()
            .map(|entry| describe_entry(entry, max_bytes))
            .collect(),
    })
}

enum Entry {
    Image { rel: String, path: PathBuf },
    Symlink { rel: String },
    Failed { rel: String, message: String },
}

impl Entry {
    fn rel(&self) -> &str {
        match self {
            Self::Image { rel, .. } | Self::Symlink { rel } | Self::Failed { rel, .. } => rel,
        }
    }
}

/// Walks the tree with an explicit stack. Only the root listing is fatal; a
/// failure below it becomes an error entry for that directory or entry.
fn walk(root: &Path) -> Result<Vec<Entry>, InspectError> {
    let mut found = Vec::new();
    let mut pending = vec![(root.to_path_buf(), String::new(), 0_usize)];
    while let Some((dir, rel, depth)) = pending.pop() {
        let listing = match list_dir(&dir) {
            Ok(listing) => listing,
            Err(source) if depth == 0 => return Err(io_error(&dir, source)),
            Err(err) => {
                found.push(Entry::Failed {
                    rel,
                    message: format!("cannot read directory ({:?})", err.kind()),
                });
                continue;
            }
        };
        for entry in listing {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let file_type = match fs::symlink_metadata(&path) {
                Ok(meta) => meta.file_type(),
                Err(err) => {
                    found.push(Entry::Failed {
                        rel: child_rel,
                        message: format!("cannot read entry ({:?})", err.kind()),
                    });
                    continue;
                }
            };
            if file_type.is_symlink() {
                if is_image_name(&path) {
                    found.push(Entry::Symlink { rel: child_rel });
                }
            } else if file_type.is_dir() {
                if depth >= MAX_DEPTH {
                    let message = InspectError::TooDeep {
                        rel: child_rel.clone(),
                    }
                    .to_string();
                    found.push(Entry::Failed {
                        rel: child_rel,
                        message,
                    });
                } else {
                    pending.push((path, child_rel, depth + 1));
                }
            } else if file_type.is_file() && is_image_name(&path) {
                found.push(Entry::Image {
                    rel: child_rel,
                    path,
                });
            }
        }
    }
    Ok(found)
}

fn list_dir(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    fs::read_dir(dir)?.collect()
}

fn describe_entry(entry: Entry, max_bytes: u64) -> ImageReport {
    match entry {
        Entry::Image { rel, path } => describe_image(rel, &path, max_bytes),
        Entry::Symlink { rel } => error_entry(rel, "symbolic links are not followed"),
        Entry::Failed { rel, message } => error_entry(rel, message),
    }
}

fn error_entry(path: String, message: impl Into<String>) -> ImageReport {
    ImageReport::Error(ImageError {
        path,
        message: message.into(),
    })
}

fn describe_image(rel: String, path: &Path, max_bytes: u64) -> ImageReport {
    let bytes = match read_capped(path, max_bytes) {
        Ok(Capped::Bytes(bytes)) => bytes,
        Ok(Capped::TooLarge) => return error_entry(rel, OVERSIZE_MESSAGE),
        Err(err) => return error_entry(rel, format!("cannot read file ({:?})", err.kind())),
    };
    match PeImage::parse(&bytes) {
        Ok(image) => ImageReport::Ok(Box::new(report::describe(rel, &image))),
        Err(err) => error_entry(rel, err.to_string()),
    }
}

enum Capped {
    Bytes(Vec<u8>),
    TooLarge,
}

/// Reads at most `max_bytes + 1` bytes, so a file that grows after the metadata
/// check is still caught.
fn read_capped(path: &Path, max_bytes: u64) -> io::Result<Capped> {
    if fs::metadata(path)?.len() > max_bytes {
        return Ok(Capped::TooLarge);
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Ok(Capped::TooLarge);
    }
    Ok(Capped::Bytes(bytes))
}

fn is_image_name(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("dll"))
}

fn io_error(path: &Path, source: io::Error) -> InspectError {
    InspectError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{ImageReport, Outcome};
    use crate::test_support::{ScratchDir, pe32plus_with_export_dir};
    use std::error::Error as _;
    use std::fs::File;

    fn paths(report: &Report) -> Vec<&str> {
        report.images.iter().map(ImageReport::path).collect()
    }

    #[test]
    fn non_pe_dll_is_reported_not_fatal() {
        let dir = ScratchDir::new("non-pe");
        dir.write("broken.dll", b"this is not a PE image");

        let report = inspect_dir(dir.path()).expect("a bad image is not fatal");

        assert_eq!(report.images.len(), 1);
        match &report.images[0] {
            ImageReport::Error(error) => {
                assert_eq!(error.path, "broken.dll");
                assert!(!error.message.is_empty());
            }
            other => panic!("expected an error entry, got {other:?}"),
        }
    }

    #[test]
    fn nested_directories_are_walked() {
        let dir = ScratchDir::new("nested");
        dir.write("a/b/c.exe", b"x");

        let report = inspect_dir(dir.path()).expect("inspect succeeds");

        assert_eq!(paths(&report), ["a/b/c.exe"]);
    }

    #[test]
    fn paths_are_relative_with_forward_slashes() {
        let dir = ScratchDir::new("relative");
        dir.write("sub/deeper/x.dll", b"x");

        let report = inspect_dir(dir.path()).expect("inspect succeeds");

        assert_eq!(paths(&report), ["sub/deeper/x.dll"]);
        let root = dir.path().to_string_lossy().into_owned();
        assert!(!paths(&report)[0].contains('\\'));
        assert!(!paths(&report)[0].contains(root.as_str()));
    }

    #[test]
    fn unmappable_export_directory_is_reported_per_field() {
        let dir = ScratchDir::new("accessor-error");
        dir.write("packed.dll", &pe32plus_with_export_dir(0x5000, 0x40));

        let report = inspect_dir(dir.path()).expect("inspect succeeds");

        match &report.images[0] {
            ImageReport::Ok(image) => {
                let Outcome::Error { error } = &image.exports else {
                    panic!("exports should fail, got {:?}", image.exports);
                };
                assert!(!error.is_empty());
                assert_eq!(image.sections.len(), 1);
                assert!(matches!(&image.imports, Outcome::Value(modules) if modules.is_empty()));
            }
            other => panic!("expected an ok image, got {other:?}"),
        }
    }

    #[test]
    fn images_sorted_by_path() {
        let dir = ScratchDir::new("sorted");
        dir.write("b.dll", b"x");
        dir.write("sub/c.dll", b"x");
        dir.write("a.exe", b"x");

        let report = inspect_dir(dir.path()).expect("inspect succeeds");

        assert_eq!(paths(&report), ["a.exe", "b.dll", "sub/c.dll"]);
    }

    #[test]
    fn only_exe_and_dll_are_listed() {
        let dir = ScratchDir::new("extensions");
        dir.write("readme.txt", b"x");
        dir.write("UPPER.EXE", b"x");
        dir.write("lib.Dll", b"x");

        let report = inspect_dir(dir.path()).expect("inspect succeeds");

        assert_eq!(paths(&report), ["UPPER.EXE", "lib.Dll"]);
    }

    #[test]
    fn directories_nested_past_the_depth_cap_are_error_entries() {
        let dir = ScratchDir::new("deep");
        let chain = vec!["d"; 100].join("/");
        dir.write(&format!("{chain}/x.dll"), b"x");
        let too_deep = vec!["d"; 65].join("/");

        let report = inspect_dir(dir.path()).expect("a deep tree is not fatal");

        assert_eq!(report.images.len(), 1);
        match &report.images[0] {
            ImageReport::Error(error) => {
                assert_eq!(error.path, too_deep);
                assert_eq!(
                    error.message,
                    InspectError::TooDeep {
                        rel: too_deep.clone()
                    }
                    .to_string()
                );
            }
            other => panic!("expected an error entry, got {other:?}"),
        }
    }

    #[test]
    fn oversize_file_is_a_per_image_error() {
        let dir = ScratchDir::new("oversize");
        let cap: u64 = 1024 * 1024;
        let big = dir.path().join("big.dll");
        File::create(&big)
            .expect("create sparse fixture")
            .set_len(cap + 1)
            .expect("grow fixture past the cap");

        let report = inspect_with_cap(dir.path(), cap).expect("an oversize file is not fatal");

        assert_eq!(report.images.len(), 1);
        match &report.images[0] {
            ImageReport::Error(error) => {
                assert_eq!(error.path, "big.dll");
                assert_eq!(error.message, OVERSIZE_MESSAGE);
            }
            other => panic!("expected an error entry, got {other:?}"),
        }
    }

    #[test]
    fn missing_root_is_fatal_and_exposes_its_source() {
        let dir = ScratchDir::new("missing-root");
        let missing = dir.path().join("no-such-title");

        let err = inspect_dir(&missing).expect_err("a missing root is fatal");

        assert!(err.source().is_some());
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::print_stderr)]
    fn symlinks_are_not_followed() {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let dir = ScratchDir::new("symlinks");
        let target = dir.write("real/inner.dll", b"x");
        let linked_file = dir.path().join("linked.dll");
        let linked_dir = dir.path().join("linked_dir");
        let made = symlink_file(&target, &linked_file)
            .and_then(|()| symlink_dir(dir.path().join("real"), &linked_dir));
        if let Err(err) = made {
            eprintln!("skipping symlink test: cannot create symlinks ({err})");
            return;
        }

        let report = inspect_dir(dir.path()).expect("inspect succeeds");

        assert_eq!(paths(&report), ["linked.dll", "real/inner.dll"]);
        match &report.images[0] {
            ImageReport::Error(error) => {
                assert_eq!(error.message, "symbolic links are not followed");
            }
            other => panic!("expected the symlink to be reported, got {other:?}"),
        }
    }
}
