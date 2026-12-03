//! Walks a title folder and describes every `.exe` and `.dll` in it.
//!
//! Symbolic links are never followed. An image-named link is reported as an
//! error entry; any other link is skipped silently.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub use emax_pe::MAX_IMAGE_BYTES;
use emax_pe::PeImage;

use crate::report::{self, ImageError, ImageReport, Report, SCHEMA_VERSION};
use crate::run::file_name_only;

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
            Self::Io { path, source } => {
                write!(f, "cannot read {}: {source}", file_name_only(path))
            }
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
    use crate::report::{
        ImageOk, ImageReport, LoadConfigFeature, Outcome, ReadinessBlocker, ReadinessReport,
    };
    use crate::test_support::{
        DELAY_IAT, EXCEPTION_DIR, FUNCTION_BEGIN, HEADERS_SIZE, IMAGE_SIZE, IMPORT_IAT,
        LOAD_CONFIG, SECURITY_COOKIE, SIZE_OF_IMAGE_AT, STACK_HEAP, ScratchDir, TLS_INDEX,
        TLS_TEMPLATE, a5_prerequisite_image, bad_layout_image, data_rva,
        guard_fields_without_flags_image, guarded_a5_image, inactive_guard_image,
        malformed_exception_image, out_of_image_guard_check_image, outside_callback_image,
        over_cap_relocation_image, pe32plus_with_export_dir, prefix_overflow_image,
        short_cfg_table_image, zero_table_guard_image, zero_table_unbacked_check_image,
    };
    use emax_loader::{BindError, CarrierError, LoaderError};
    use emax_pe::{
        MAX_PREFIX_BYTES, MAX_TLS_BLOCK_BYTES, PeError, PeImage, PePrefix, UnsupportedLoadConfig,
    };
    use std::error::Error as _;
    use std::fs::File;

    fn hex(rva: u32) -> String {
        format!("{rva:#010x}")
    }

    fn paths(report: &Report) -> Vec<&str> {
        report.images.iter().map(ImageReport::path).collect()
    }

    fn ok_image(report: &Report) -> &ImageOk {
        match &report.images[0] {
            ImageReport::Ok(image) => image,
            other => panic!("expected an ok image, got {other:?}"),
        }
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
                assert_eq!(
                    image.loader_readiness,
                    ReadinessReport::StaticEligible,
                    "a directory the loader never reads cannot block readiness"
                );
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

    #[test]
    fn inspect_v2_reports_all_a5_prerequisites() {
        let dir = ScratchDir::new("a5-prerequisites");
        let bytes = a5_prerequisite_image();
        dir.write("title.exe", &bytes);

        let report = inspect_dir(dir.path()).expect("inspect succeeds");
        let image = ok_image(&report);

        assert_eq!(report.schema_version, 2);
        assert_eq!(image.path, "title.exe");
        assert_eq!(image.machine, "0x8664");
        assert_eq!(image.characteristics, "0x0022");
        assert_eq!(image.dll_characteristics, "0x0140");
        assert_eq!(image.image_base, "0x0000000140000000");
        assert_eq!(image.entry_rva, "0x00001004");
        assert_eq!(image.subsystem, "0x0003");

        let Outcome::Value(layout) = &image.layout else {
            panic!("layout should parse, got {:?}", image.layout);
        };
        assert_eq!(layout.preferred_base, "0x0000000140000000");
        assert_eq!(layout.image_size, IMAGE_SIZE);
        assert_eq!(layout.headers_size, HEADERS_SIZE);
        assert_eq!(layout.section_alignment, 0x1000);
        assert_eq!(layout.file_alignment, 0x200);
        assert_eq!(
            [
                layout.stack_reserve,
                layout.stack_commit,
                layout.heap_reserve,
                layout.heap_commit,
            ],
            STACK_HEAP,
            "the optional header's stack and heap sizing is part of the layout"
        );

        let Outcome::Value(imports) = &image.imports else {
            panic!("imports should parse, got {:?}", image.imports);
        };
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].dll, "kernelx.dll");
        assert_eq!(
            imports[0].iat_rva,
            hex(data_rva(IMPORT_IAT)),
            "the normal IAT's RVA"
        );
        assert_eq!(imports[0].entries.len(), 2);

        let Outcome::Value(delays) = &image.delay_imports else {
            panic!("delay imports should parse, got {:?}", image.delay_imports);
        };
        assert_eq!(delays.len(), 1);
        assert_eq!(delays[0].dll, "xaudio2_9.dll");
        assert_eq!(
            delays[0].iat_rva,
            hex(data_rva(DELAY_IAT)),
            "the delay IAT's RVA is reported beside the normal one"
        );
        assert_eq!(delays[0].entries.len(), 1);

        let Outcome::Value(Some(tls)) = &image.tls else {
            panic!("TLS should parse, got {:?}", image.tls);
        };
        assert_eq!(tls.template, hex(data_rva(TLS_TEMPLATE)));
        assert_eq!(tls.template_size, 16);
        assert_eq!(tls.zero_fill, 8);
        assert_eq!(tls.alignment, 8);
        assert_eq!(tls.characteristics.as_deref(), Some("0x00400000"));
        assert_eq!(
            tls.index,
            crate::report::VaReport::Rva(hex(data_rva(TLS_INDEX)))
        );
        assert_eq!(
            tls.callbacks,
            [
                crate::report::VaReport::Rva(hex(FUNCTION_BEGIN)),
                crate::report::VaReport::Rva(hex(FUNCTION_BEGIN + 8)),
            ]
        );

        let Outcome::Value(Some(table)) = &image.exception_table else {
            panic!(
                "the exception table should parse, got {:?}",
                image.exception_table
            );
        };
        assert_eq!(table.rva, hex(data_rva(EXCEPTION_DIR)));
        assert_eq!(table.functions, 1);
        assert!(
            table.entry_covered,
            "the entry point lies inside the runtime function's range"
        );

        let Outcome::Value(Some(config)) = &image.load_config else {
            panic!("the load config should parse, got {:?}", image.load_config);
        };
        assert_eq!(config.rva, hex(data_rva(LOAD_CONFIG)));
        assert_eq!(config.size, 0x70);
        assert_eq!(
            config.security_cookie,
            Some(crate::report::VaReport::Rva(hex(data_rva(SECURITY_COOKIE))))
        );
        assert!(config.security_cookie_backed);
        assert_eq!(config.guard_flags, None);

        let Outcome::Value(relocations) = &image.relocations else {
            panic!("relocations should parse, got {:?}", image.relocations);
        };
        assert_eq!(
            (relocations.blocks, relocations.entries, relocations.dir64),
            (1, 1, 1)
        );

        assert_eq!(
            image.loader_readiness,
            ReadinessReport::StaticEligible,
            "a normal image's readiness is static eligibility only"
        );
        assert!(
            static_boot_refusal(&bytes).is_none(),
            "every static check emax-loader's boot makes first must also pass"
        );
    }

    #[test]
    fn inspect_keeps_other_fields_when_a_directory_is_malformed() {
        let dir = ScratchDir::new("malformed-directory");
        dir.write("title.exe", &malformed_exception_image());

        let report = inspect_dir(dir.path()).expect("inspect succeeds");
        let image = ok_image(&report);

        let Outcome::Error { error } = &image.exception_table else {
            panic!(
                "the exception table should fail, got {:?}",
                image.exception_table
            );
        };
        assert!(!error.is_empty());
        assert!(matches!(image.layout, Outcome::Value(_)));
        assert_eq!(image.sections.len(), 2);
        let Outcome::Value(imports) = &image.imports else {
            panic!("imports should still parse, got {:?}", image.imports);
        };
        assert_eq!(imports.len(), 1);
        assert!(matches!(image.tls, Outcome::Value(Some(_))));
        assert!(matches!(image.load_config, Outcome::Value(Some(_))));
        assert_eq!(
            image.loader_readiness,
            ReadinessReport::Blocked {
                blockers: vec![ReadinessBlocker::Unwind],
            },
            "a directory the loader consumes is a typed readiness blocker, not only a field error"
        );
    }

    #[test]
    fn inspect_and_boot_agree_on_readiness() {
        let prefix_overflow = prefix_overflow_image();
        let report = assert_readiness_agrees(
            "headers-past-prefix.exe",
            &prefix_overflow,
            ReadinessBlocker::Prefix,
            |refusal| {
                matches!(
                    refusal,
                    LoaderError::Parse(PeError::Truncated { offset, .. })
                        if *offset == MAX_PREFIX_BYTES
                )
            },
        );
        assert!(
            matches!(ok_image(&report).layout, Outcome::Value(_)),
            "the complete file parses and lays out; only the fixed prefix cannot hold the headers"
        );

        let guarded = guarded_a5_image();
        assert_readiness_agrees(
            "guarded.exe",
            &guarded,
            ReadinessBlocker::LoadConfig {
                feature: Some(LoadConfigFeature::GuardFlags { flags: 0x100 }),
            },
            |refusal| {
                matches!(
                    refusal,
                    LoaderError::LoadConfig(UnsupportedLoadConfig::GuardFlags { flags: 0x100 })
                )
            },
        );

        // The approved inactive-guard profile is the same decision in inspect and boot: no load-config blocker.
        let inactive = inactive_guard_image();
        let dir = ScratchDir::new("inactive-guard");
        dir.write("inactive-guard.exe", &inactive);
        let report = inspect_dir(dir.path()).expect("inspect succeeds");
        let image = ok_image(&report);
        let Outcome::Value(Some(config)) = &image.load_config else {
            panic!("the inactive-guard load config should parse");
        };
        assert_eq!(config.guard_flags.as_deref(), Some("0x00000000"));
        assert!(
            config.guard_cf_function_table.is_some(),
            "the CFG table is reported, not interpreted"
        );
        assert!(config.guard_xfg_check_function_pointer.is_some());
        assert!(config.cast_guard_os_determined_failure_mode.is_some());
        assert_eq!(
            image.loader_readiness,
            ReadinessReport::StaticEligible,
            "the proven metadata-only profile adds no load-config blocker"
        );
        assert!(
            static_boot_refusal(&inactive).is_none(),
            "boot's static preflight accepts the same profile"
        );

        // The verified zero-table profile is the same decision: the backed CFG check/dispatch pair is complete with
        // the table absent and the count zero, so inspect and boot both accept it.
        let zero_table = zero_table_guard_image();
        let dir = ScratchDir::new("zero-table-guard");
        dir.write("zero-table-guard.exe", &zero_table);
        let report = inspect_dir(dir.path()).expect("inspect succeeds");
        let image = ok_image(&report);
        let Outcome::Value(Some(config)) = &image.load_config else {
            panic!("the zero-table load config should parse");
        };
        assert_eq!(config.guard_flags.as_deref(), Some("0x00000000"));
        assert!(
            config.guard_cf_function_table.is_none(),
            "the CF table field is absent"
        );
        assert_eq!(config.guard_cf_function_count, Some(0));
        assert!(config.guard_cf_check_function_pointer.is_some());
        assert!(config.guard_cf_dispatch_function_pointer.is_some());
        assert!(config.guard_xfg_check_function_pointer.is_some());
        assert!(config.cast_guard_os_determined_failure_mode.is_some());
        assert_eq!(
            image.loader_readiness,
            ReadinessReport::StaticEligible,
            "the verified zero-table profile adds no load-config blocker"
        );
        assert!(
            static_boot_refusal(&zero_table).is_none(),
            "boot's static preflight accepts the same zero-table profile"
        );

        // The zero-table pair with an unbacked check pointer refuses in both places.
        let zero_table_unbacked = zero_table_unbacked_check_image();
        assert_readiness_agrees(
            "zero-table-unbacked.exe",
            &zero_table_unbacked,
            ReadinessBlocker::LoadConfig {
                feature: Some(LoadConfigFeature::GuardTable {
                    field: "GuardCFCheckFunctionPointer",
                }),
            },
            |refusal| {
                matches!(
                    refusal,
                    LoaderError::LoadConfig(UnsupportedLoadConfig::GuardTable {
                        what: "GuardCFCheckFunctionPointer"
                    })
                )
            },
        );

        // The same profile with an unbacked CFG check pointer refuses in both places.
        let out_of_image = out_of_image_guard_check_image();
        assert_readiness_agrees(
            "out-of-image-guard.exe",
            &out_of_image,
            ReadinessBlocker::LoadConfig {
                feature: Some(LoadConfigFeature::GuardTable {
                    field: "GuardCFCheckFunctionPointer",
                }),
            },
            |refusal| {
                matches!(
                    refusal,
                    LoaderError::LoadConfig(UnsupportedLoadConfig::GuardTable {
                        what: "GuardCFCheckFunctionPointer"
                    })
                )
            },
        );

        // A CF table whose four-byte entries need one byte more than its section holds refuses in both places.
        let short_table = short_cfg_table_image();
        assert_readiness_agrees(
            "short-cfg-table.exe",
            &short_table,
            ReadinessBlocker::LoadConfig {
                feature: Some(LoadConfigFeature::GuardTable {
                    field: "GuardCFFunctionCount",
                }),
            },
            |refusal| {
                matches!(
                    refusal,
                    LoaderError::LoadConfig(UnsupportedLoadConfig::GuardTable {
                        what: "GuardCFFunctionCount"
                    })
                )
            },
        );

        // Guard fields without the flags that make them interpretable are a new typed refusal in both places.
        let without_flags = guard_fields_without_flags_image();
        assert_readiness_agrees(
            "guard-without-flags.exe",
            &without_flags,
            ReadinessBlocker::LoadConfig {
                feature: Some(LoadConfigFeature::GuardTable {
                    field: "GuardFlags",
                }),
            },
            |refusal| {
                matches!(
                    refusal,
                    LoaderError::LoadConfig(UnsupportedLoadConfig::GuardTable {
                        what: "GuardFlags"
                    })
                )
            },
        );

        let bad_layout = bad_layout_image();
        assert_readiness_agrees(
            "bad-layout.exe",
            &bad_layout,
            ReadinessBlocker::Layout,
            |refusal| {
                matches!(
                    refusal,
                    LoaderError::Parse(PeError::Malformed {
                        what: "size of image alignment",
                        offset,
                    }) if *offset == SIZE_OF_IMAGE_AT
                )
            },
        );

        let over_cap = over_cap_relocation_image();
        assert_readiness_agrees(
            "over-cap.exe",
            &over_cap,
            ReadinessBlocker::Relocations,
            |refusal| {
                matches!(
                    refusal,
                    LoaderError::Parse(PeError::TooManyEntries {
                        what: "relocation entries",
                        limit,
                    }) if *limit == emax_pe::MAX_RELOCATION_ENTRIES
                )
            },
        );

        let outside = outside_callback_image();
        let report = assert_readiness_agrees(
            "outside-callback.exe",
            &outside,
            ReadinessBlocker::TlsCallback,
            |refusal| {
                matches!(
                    refusal,
                    LoaderError::Parse(PeError::Malformed {
                        what: "TLS callback address",
                        ..
                    })
                )
            },
        );
        let Outcome::Value(Some(tls)) = &ok_image(&report).tls else {
            panic!("the TLS directory should parse");
        };
        assert_eq!(
            tls.callbacks,
            [
                crate::report::VaReport::Rva(hex(FUNCTION_BEGIN)),
                crate::report::VaReport::Outside {
                    va: "0x0000000140009000".to_owned(),
                },
            ],
            "a callback outside the image is kept as the raw address it names"
        );
    }

    fn assert_readiness_agrees(
        file: &str,
        bytes: &[u8],
        blocker: ReadinessBlocker,
        refused_as: impl Fn(&LoaderError) -> bool,
    ) -> Report {
        let dir = ScratchDir::new("agreement");
        dir.write(file, bytes);

        let report = inspect_dir(dir.path()).expect("inspect succeeds");

        assert_eq!(
            ok_image(&report).loader_readiness,
            ReadinessReport::Blocked {
                blockers: vec![blocker],
            },
            "{file}: inspect's readiness"
        );
        let refusal = static_boot_refusal(bytes)
            .unwrap_or_else(|| panic!("{file}: boot's static preflight must refuse the image"));
        assert!(
            refused_as(&refusal),
            "{file}: boot refused with {refusal:?}, which inspect's category does not name"
        );
        report
    }

    /// The static preflight `emax_loader::boot` runs from the image bytes, in preparation's order, before it needs the
    /// address space. `None` means every static check passed. The frozen prefix is what a boot actually reads first.
    fn static_boot_refusal(bytes: &[u8]) -> Option<LoaderError> {
        let prefix_bytes = &bytes[..bytes.len().min(MAX_PREFIX_BYTES)];
        let prefix = match PePrefix::parse(prefix_bytes) {
            Ok(prefix) => prefix,
            Err(error) => return Some(LoaderError::Parse(error)),
        };
        if let Err(error) = prefix.layout() {
            return Some(LoaderError::Parse(error));
        }
        let image = match PeImage::parse(bytes) {
            Ok(image) => image,
            Err(error) => return Some(LoaderError::Parse(error)),
        };
        let layout = match image.layout() {
            Ok(layout) => layout,
            Err(error) => return Some(LoaderError::Parse(error)),
        };
        match image.load_config() {
            Ok(Some(config)) => {
                if let Err(feature) = config.boot_support(&image) {
                    return Some(LoaderError::LoadConfig(feature));
                }
            }
            Ok(None) => {}
            Err(error) => return Some(LoaderError::Parse(error)),
        }

        // `ReservedImage::commit` walks every relocation before it commits anything.
        let entries = match image.relocation_entries() {
            Ok(entries) => entries,
            Err(error) => return Some(LoaderError::Parse(error)),
        };
        for entry in &entries {
            match entry.kind {
                0 => {}
                10 => {
                    if u64::from(entry.rva.0) + 8 > u64::from(layout.image_len) {
                        return Some(LoaderError::Parse(PeError::RvaOutOfBounds {
                            rva: entry.rva.0,
                        }));
                    }
                }
                kind => {
                    return Some(LoaderError::UnsupportedRelocation {
                        rva: entry.rva.0,
                        kind,
                    });
                }
            }
        }

        // The binder's first pass: list both tables, cap the combined rows, check every address-table span.
        let imports = match image.imports() {
            Ok(imports) => imports,
            Err(error) => return Some(LoaderError::Bind(BindError::ImportTable(error))),
        };
        let delays = match image.delay_imports() {
            Ok(delays) => delays,
            Err(error) => return Some(LoaderError::Bind(BindError::ImportTable(error))),
        };
        let rows: usize = imports
            .iter()
            .chain(&delays)
            .map(|module| module.entries.len())
            .sum();
        if rows > emax_loader::events::MAX_IMPORT_ROWS {
            return Some(LoaderError::Bind(BindError::TooManyImports {
                count: rows,
                limit: emax_loader::events::MAX_IMPORT_ROWS,
            }));
        }
        let image_size = u64::from(layout.image_len);
        let headers = u64::from(image.headers().size_of_headers).min(image_size);
        for module in imports.iter().chain(&delays) {
            let start = u64::from(module.iat_rva.0);
            let end = start + 8 * module.entries.len() as u64;
            if start == 0 || (headers != 0 && start < headers) || end > image_size {
                return Some(LoaderError::Bind(BindError::IatOutOfRange {
                    rva: module.iat_rva.0,
                }));
            }
        }

        // The TLS carrier: block cap, index slot and callbacks become addresses this process may write or call.
        let tls = match image.tls() {
            Ok(tls) => tls,
            Err(error) => return Some(LoaderError::Parse(error)),
        };
        if let Some(tls) = tls {
            let Some(total) = tls.total_size() else {
                return Some(LoaderError::Parse(PeError::Malformed {
                    what: "TLS template plus zero fill",
                    offset: tls.template_rva.0 as usize,
                }));
            };
            if total > MAX_TLS_BLOCK_BYTES {
                return Some(LoaderError::Carrier(CarrierError::TlsBlockTooLarge {
                    size: total,
                    limit: MAX_TLS_BLOCK_BYTES,
                }));
            }
            let index = tls
                .index_va
                .get()
                .checked_sub(layout.preferred_base.get())
                .filter(|offset| offset + 4 <= image_size);
            if index.is_none() {
                return Some(LoaderError::Carrier(CarrierError::NoIndex));
            }
            for &callback in &tls.callbacks {
                let rva = callback.get().wrapping_sub(layout.preferred_base.get());
                if !executable(&image, rva) {
                    return Some(LoaderError::Parse(PeError::Malformed {
                        what: "TLS callback address",
                        offset: callback.get() as usize,
                    }));
                }
            }
        }

        if let Err(error) = image.exception_table() {
            return Some(LoaderError::Parse(error));
        }
        let entry = u64::from(image.headers().entry_rva.0);
        if !executable(&image, entry) {
            return Some(LoaderError::Parse(PeError::Malformed {
                what: "entry point",
                offset: entry as usize,
            }));
        }
        None
    }

    fn executable(image: &PeImage<'_>, rva: u64) -> bool {
        const MEM_EXECUTE: u32 = 0x2000_0000;
        image.sections().iter().any(|section| {
            let start = u64::from(section.virtual_address.0);
            section.characteristics & MEM_EXECUTE != 0
                && rva >= start
                && rva < start + u64::from(section.virtual_span())
        })
    }
}
