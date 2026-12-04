use std::error::Error;
use std::fmt;
use std::path::Path;

use emax_pe::PeError;

/// Why loading an image failed. Each variant names the step and the resource it failed on; `code` fields are Win32
/// error codes, taken from the failing call.
pub enum LoaderError {
    /// The image file could not be read (`path` is the path as given to `boot`; `source` is the I/O error).
    Read {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    /// The image is not a PE this loader accepts, or the image contradicts its own headers.
    Parse(PeError),
    /// A second boot was attempted in the same child. The first attempt owns the process's callback publication and
    /// address space for the rest of its life.
    AlreadyBooted,
    /// The file is larger than the loader reads, before any input-sized allocation was made. `size` is the length the
    /// handle reported, or at least `limit + 1` when the file grew past the cap after that report.
    FileTooLarge { size: u64, limit: u64 },
    /// A fallible reservation for the file bytes failed (`size` is the chunk the read was extending by).
    Allocate { size: u64 },
    /// The file's headers, section table or layout changed between the validated prefix and the full read, so
    /// nothing was committed.
    ImageChanged,
    /// A reservation or commit of `size` bytes at `base` failed (`base` is 0 when the address was left to Windows).
    Reserve { base: u64, size: u32, code: i32 },
    /// The image's preferred base is unusable — taken, unaligned, or in the kernel half — and the image has no
    /// relocations to move it with.
    PreferredBaseUnavailable { base: u64 },
    /// A base relocation of a type other than `ABSOLUTE` or `DIR64`. Nothing of the image has been written.
    UnsupportedRelocation { rva: u32, kind: u8 },
    /// Setting the protection of the section at `rva` failed.
    Protect { rva: u32, code: i32 },
    /// Making the unwind table or unwind metadata pages read-only failed.
    MetadataProtect { rva: u32, code: i32 },
    /// Giving the title its static TLS slot through the carrier DLL failed.
    Carrier(CarrierError),
    /// Binding the import table failed.
    Bind(BindError),
    /// A boot opted into an overlay and the mount, or the publication of its overlay file hooks, failed. The inner
    /// error keeps the typed detail; [`Display`](fmt::Display) names the failure kind without the operator's path. A
    /// boot without an overlay publishes read-only hooks and has no mount to fail.
    Overlay(crate::overlay::OverlayError),
    /// The image's structurally valid load config asks for a feature this loader does not support.
    LoadConfig(emax_pe::UnsupportedLoadConfig),
    /// The mapped table or unwind bytes no longer match the metadata validated before preparation (for example after a
    /// relocation fixup wrote into them).
    UnwindChanged { rva: u32 },
    /// `RtlAddFunctionTable` refused the validated table (`code` is that call's Win32 error).
    UnwindRegister { code: i32 },
}

impl fmt::Debug for LoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => f
                .debug_struct("Read")
                .field(
                    "path",
                    &Path::new(path.file_name().unwrap_or(path.as_os_str())),
                )
                .field("source", source)
                .finish(),
            Self::Parse(error) => f.debug_tuple("Parse").field(error).finish(),
            Self::AlreadyBooted => f.write_str("AlreadyBooted"),
            Self::FileTooLarge { size, limit } => f
                .debug_struct("FileTooLarge")
                .field("size", size)
                .field("limit", limit)
                .finish(),
            Self::Allocate { size } => f.debug_struct("Allocate").field("size", size).finish(),
            Self::ImageChanged => f.write_str("ImageChanged"),
            Self::Reserve { base, size, code } => f
                .debug_struct("Reserve")
                .field("base", base)
                .field("size", size)
                .field("code", code)
                .finish(),
            Self::PreferredBaseUnavailable { base } => f
                .debug_struct("PreferredBaseUnavailable")
                .field("base", base)
                .finish(),
            Self::UnsupportedRelocation { rva, kind } => f
                .debug_struct("UnsupportedRelocation")
                .field("rva", rva)
                .field("kind", kind)
                .finish(),
            Self::Protect { rva, code } => f
                .debug_struct("Protect")
                .field("rva", rva)
                .field("code", code)
                .finish(),
            Self::MetadataProtect { rva, code } => f
                .debug_struct("MetadataProtect")
                .field("rva", rva)
                .field("code", code)
                .finish(),
            Self::Carrier(error) => f.debug_tuple("Carrier").field(error).finish(),
            Self::Bind(error) => f.debug_tuple("Bind").field(error).finish(),
            Self::Overlay(error) => f.debug_tuple("Overlay").field(error).finish(),
            Self::LoadConfig(error) => f.debug_tuple("LoadConfig").field(error).finish(),
            Self::UnwindChanged { rva } => {
                f.debug_struct("UnwindChanged").field("rva", rva).finish()
            }
            Self::UnwindRegister { code } => f
                .debug_struct("UnwindRegister")
                .field("code", code)
                .finish(),
        }
    }
}

/// Why installing the TLS carrier failed. The carrier is written into the scratch directory and loaded with
/// `LoadLibraryExW`; nothing else about it can fail, because the title's own TLS directory is `emax-pe`'s to validate.
#[derive(Debug)]
pub enum CarrierError {
    /// Creating the scratch directory or writing the carrier DLL into it failed.
    Write(std::io::Error),
    /// `LoadLibraryExW` on the carrier failed (`code` is that call's Win32 error).
    Load(i32),
    /// The carrier has no TLS index: the DLL that was written has no TLS directory or no index slot, or Windows
    /// loaded it without assigning a slot and left the writer's sentinel in the slot.
    NoIndex,
    /// The title's template plus zero fill is over the per-thread TLS block cap. Nothing was written or loaded.
    TlsBlockTooLarge { size: u32, limit: u32 },
}

/// Why binding failed. A missing passthrough DLL is not one of these: it binds a reported stub instead.
pub enum BindError {
    /// The import or delay-import table does not parse.
    ImportTable(PeError),
    /// Naming the PC's System32 directory failed while resolving a system DLL, so `dll` could not even be looked for
    /// there (`code` is that call's Win32 error). A missing DLL or symbol is not this: it binds a reported stub, so
    /// this is the one passthrough failure no stub can paper over. The module name stays in `dll`; it is title text,
    /// so neither `Display` nor `Debug` repeats it.
    SystemDll { dll: String, code: i32 },
    /// An overlay boot's image imports `symbol` from `dll`, which the overlay cannot bind until slice F routes the
    /// handle contract through the file hooks. Nothing was bound.
    OverlayUnsupportedImport { dll: String, symbol: String },
    /// Reserving or protecting the thunk page failed (`code` is the Win32 error). Never a size limit: the page is
    /// sized from the thunks it must hold.
    ThunkPage(i32),
    /// The thunk set is so large that its byte span (or that span rounded up to the allocation granularity) is not a
    /// representable size. A sizing failure, never an allocation that failed: the allocation is never attempted.
    ThunkSetTooLarge { thunks: usize },
    /// An import address table slot at `rva` is outside the mapped image — including RVA 0, which a delay descriptor
    /// with `rvaIAT == 0` reports and which a range check alone would accept.
    IatOutOfRange { rva: u32 },
    /// The normal and delay-import rows together exceed the binder's cap. Nothing was written.
    TooManyImports { count: usize, limit: usize },
    /// The metadata the plan would retain — rows, names and the copies a thunk needs — is over its cap. Nothing was
    /// cloned or allocated for the plan.
    ManifestOverBudget { retained: usize, limit: usize },
    /// A fallible reservation for the plan failed. `size` is the plan's own byte estimate for that step, not a
    /// measurement from the allocator; the metadata budget was already checked, so this is the allocator refusing, not
    /// a size limit.
    Allocate { size: usize },
}

impl fmt::Debug for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ImportTable(error) => f.debug_tuple("ImportTable").field(error).finish(),
            Self::SystemDll { code, .. } => {
                f.debug_struct("SystemDll").field("code", code).finish()
            }
            Self::OverlayUnsupportedImport { .. } => f.write_str("OverlayUnsupportedImport"),
            Self::ThunkPage(code) => f.debug_tuple("ThunkPage").field(code).finish(),
            Self::ThunkSetTooLarge { thunks } => f
                .debug_struct("ThunkSetTooLarge")
                .field("thunks", thunks)
                .finish(),
            Self::IatOutOfRange { rva } => {
                f.debug_struct("IatOutOfRange").field("rva", rva).finish()
            }
            Self::TooManyImports { count, limit } => f
                .debug_struct("TooManyImports")
                .field("count", count)
                .field("limit", limit)
                .finish(),
            Self::ManifestOverBudget { retained, limit } => f
                .debug_struct("ManifestOverBudget")
                .field("retained", retained)
                .field("limit", limit)
                .finish(),
            Self::Allocate { size } => f.debug_struct("Allocate").field("size", size).finish(),
        }
    }
}

impl fmt::Display for LoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // Both variants whose source is repeated here: the host prints a single line on stderr, so the read or
            // parse detail has to be in it.
            //
            // `Read` names only the image's file name: the host's one line is what a user sees, and the A1 spec keeps
            // paths in messages relative. The full path stays in the value for callers. A path with no file name (a
            // drive root, `..`) has no directory components to hide, so it is shown as given rather than omitted.
            Self::Read { path, source } => {
                let named = path.file_name().unwrap_or(path.as_os_str());
                write!(f, "cannot read {}: {source}", Path::new(named).display())
            }
            Self::Parse(error) => write!(f, "cannot parse the image: {error}"),
            Self::AlreadyBooted => f.write_str("the title host has already attempted a boot"),
            Self::FileTooLarge { size, limit } => write!(
                f,
                "the image file is at least {size:#x} bytes, over the {limit:#x}-byte limit"
            ),
            Self::Allocate { size } => {
                write!(f, "cannot allocate {size:#x} bytes for the image")
            }
            Self::ImageChanged => f.write_str("the image changed after its prefix was validated"),
            Self::Reserve { base, size, code } => {
                if *base == 0 {
                    write!(f, "cannot reserve {size:#x} bytes (Win32 error {code})")
                } else {
                    write!(
                        f,
                        "cannot reserve {size:#x} bytes at {base:#x} (Win32 error {code})"
                    )
                }
            }
            Self::PreferredBaseUnavailable { base } => write!(
                f,
                "preferred base {base:#x} is unusable and the image has no relocations"
            ),
            Self::UnsupportedRelocation { rva, kind } => {
                write!(f, "relocation type {kind} at RVA {rva:#x} is not supported")
            }
            Self::Protect { rva, code } => write!(
                f,
                "cannot set the protection of the section at RVA {rva:#x} (Win32 error {code})"
            ),
            Self::MetadataProtect { rva, code } => write!(
                f,
                "cannot make the unwind metadata at RVA {rva:#x} read-only (Win32 error {code})"
            ),
            Self::Carrier(error) => write!(f, "cannot install the TLS carrier: {error}"),
            Self::Bind(error) => write!(f, "cannot bind the imports: {error}"),
            Self::Overlay(error) => {
                write!(
                    f,
                    "cannot mount the title overlay: {}",
                    overlay_fault(error)
                )
            }
            Self::LoadConfig(error) => {
                write!(f, "the image's load config is unsupported: {error}")
            }
            Self::UnwindChanged { rva } => write!(
                f,
                "the mapped unwind metadata at RVA {rva:#x} changed after validation"
            ),
            Self::UnwindRegister { code } => {
                write!(f, "cannot register the unwind table (Win32 error {code})")
            }
        }
    }
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ImportTable(error) => write!(f, "cannot list the import table: {error}"),
            Self::SystemDll { code, .. } => write!(
                f,
                "cannot name the System32 directory to look for a system DLL (Win32 error {code})"
            ),
            Self::OverlayUnsupportedImport { dll, symbol } => write!(
                f,
                "the overlay boot cannot import {dll}!{symbol}: slice F must route the handle contract through the file hooks first"
            ),
            Self::ThunkPage(code) => {
                write!(f, "cannot build the thunk page (Win32 error {code})")
            }
            Self::ThunkSetTooLarge { thunks } => write!(
                f,
                "{thunks} thunks cannot be sized: their span is not a representable length"
            ),
            Self::IatOutOfRange { rva } => {
                write!(
                    f,
                    "an import address table slot at RVA {rva:#x} is outside the image"
                )
            }
            Self::TooManyImports { count, limit } => {
                write!(
                    f,
                    "{count} normal and delay imports exceeds the limit of {limit}"
                )
            }
            Self::ManifestOverBudget { retained, limit } => write!(
                f,
                "the bind plan would retain {retained} bytes of rows and names, over the {limit}-byte limit"
            ),
            Self::Allocate { size } => {
                write!(f, "cannot allocate {size:#x} bytes for the bind plan")
            }
        }
    }
}

impl fmt::Display for CarrierError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Write(error) => write!(f, "cannot write the carrier DLL: {error}"),
            Self::Load(code) => write!(f, "cannot load the carrier DLL (Win32 error {code})"),
            Self::NoIndex => f.write_str("the loaded carrier DLL has no TLS index"),
            Self::TlsBlockTooLarge { size, limit } => write!(
                f,
                "the TLS template plus zero fill is {size:#x} bytes, over the {limit:#x}-byte limit"
            ),
        }
    }
}

impl Error for LoaderError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::Parse(error) => Some(error),
            Self::Carrier(error) => Some(error),
            Self::Bind(error) => Some(error),
            Self::Overlay(error) => Some(error),
            Self::LoadConfig(error) => Some(error),
            Self::AlreadyBooted
            | Self::FileTooLarge { .. }
            | Self::Allocate { .. }
            | Self::ImageChanged
            | Self::Reserve { .. }
            | Self::PreferredBaseUnavailable { .. }
            | Self::UnsupportedRelocation { .. }
            | Self::Protect { .. }
            | Self::MetadataProtect { .. }
            | Self::UnwindChanged { .. }
            | Self::UnwindRegister { .. } => None,
        }
    }
}

/// The bounded, path-free name of an overlay mount failure, for the host's single diagnostic line.
fn overlay_fault(error: &crate::overlay::OverlayError) -> &'static str {
    use crate::overlay::{BackingFault, OverlayError, PathFault};
    match error {
        OverlayError::InvalidPath {
            fault: PathFault::TooLong,
            ..
        } => "a title path is longer than Win32 accepts",
        OverlayError::InvalidPath { .. } => "a title path is not a title-relative path",
        OverlayError::UnsupportedName { .. } => {
            "a title path has a name the overlay cannot represent"
        }
        OverlayError::ShortNameAlias { .. } => "a title path resolves to a different long name",
        OverlayError::RootOverlap { .. } => {
            "the base and overlay roots are the same directory or overlap"
        }
        OverlayError::UnsupportedBacking {
            fault: BackingFault::NotDirectory,
            ..
        } => "a base or overlay root is not a directory",
        OverlayError::UnsupportedBacking {
            fault: BackingFault::ReparsePoint,
            ..
        } => "a base or overlay root traverses a reparse point",
        OverlayError::UnsupportedBacking {
            fault: BackingFault::CaseSensitive,
            ..
        } => "a base or overlay root is case-sensitive",
        OverlayError::Busy { .. } => "another session or lease holds the overlay",
        OverlayError::NotFound { .. } => "a title name is not visible in the overlay",
        OverlayError::AlreadyExists { .. } => "a title name already exists in the overlay",
        OverlayError::TargetExists { .. } => "a rename destination already exists in the overlay",
        OverlayError::DirectoryNotEmpty { .. } => "a directory still has visible children",
        OverlayError::InvalidParameter { .. } => "an overlay operation argument is not accepted",
        OverlayError::NotADirectory { .. } => "a title path component is a regular file",
        OverlayError::NotAFile { .. } => "a title path names a directory, not a file",
        OverlayError::Unsupported { .. } => "the requested overlay operation is not supported",
        OverlayError::BaseMismatch { .. } => "the overlay was created for a different base",
        OverlayError::UnsupportedFormat { .. } => "the overlay root is not this format",
        OverlayError::ReparseEntry { .. } => "a title path traverses a reparse point",
        OverlayError::MultiLink { .. } => "a file has more than one hard link",
        OverlayError::StagingEntry { .. } => {
            "the staging area holds an object this format cannot identify"
        }
        OverlayError::Io { .. } => "a filesystem operation failed",
    }
}

impl Error for BindError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ImportTable(error) => Some(error),
            Self::SystemDll { .. }
            | Self::OverlayUnsupportedImport { .. }
            | Self::ThunkPage(_)
            | Self::ThunkSetTooLarge { .. }
            | Self::IatOutOfRange { .. }
            | Self::TooManyImports { .. }
            | Self::ManifestOverBudget { .. }
            | Self::Allocate { .. } => None,
        }
    }
}

impl Error for CarrierError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Write(error) => Some(error),
            Self::Load(_) | Self::NoIndex | Self::TlsBlockTooLarge { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::events::WireError;
    use crate::overlay::{BackingFault, BaseIdentity, OverlayError, PathFault};
    use crate::run::ManifestSinkError;

    use super::*;

    /// The directory marker every path-carrying test value is built with; no formatted output may show it.
    const SECRET_DIR: &str = "zzsecret-root-4f1a";
    /// The module marker every name-carrying test value is built with; no formatted output may show it.
    const SECRET_MODULE: &str = "zzsecret-module-4f1a.dll";

    fn secret_path() -> std::path::PathBuf {
        std::path::PathBuf::from(format!(r"{SECRET_DIR}\title\entry"))
    }

    /// Walks `error`'s `Display`, its `Debug` and every `source()` node's `Display` and `Debug`, asserting that none of
    /// `markers` appears in any of them.
    #[track_caller]
    fn assert_chain_hides(error: &(dyn Error + 'static), markers: &[&str]) {
        let mut node = Some(error);
        while let Some(current) = node {
            let displayed = current.to_string();
            let debugged = format!("{current:?}");
            for marker in markers {
                assert!(
                    !displayed.contains(marker),
                    "Display leaked {marker}: {displayed}"
                );
                assert!(
                    !debugged.contains(marker),
                    "Debug leaked {marker}: {debugged}"
                );
            }
            node = current.source();
        }
    }

    fn truncated() -> PeError {
        PeError::Truncated {
            what: "headers",
            offset: 0,
        }
    }

    #[test]
    fn only_an_inner_error_variant_wraps_a_source() {
        assert!(LoaderError::Parse(truncated()).source().is_some());
        assert!(
            LoaderError::Read {
                path: std::path::PathBuf::from("basic.exe"),
                source: std::io::Error::other("no such file"),
            }
            .source()
            .is_some(),
            "a failed read keeps the I/O detail"
        );
        assert!(
            LoaderError::Bind(BindError::ImportTable(truncated()))
                .source()
                .is_some()
        );
        assert!(
            LoaderError::Carrier(CarrierError::Write(std::io::Error::other("disk full")))
                .source()
                .is_some(),
            "a carrier write failure keeps the I/O detail"
        );
        assert!(
            LoaderError::LoadConfig(emax_pe::UnsupportedLoadConfig::DynamicRelocations)
                .source()
                .is_some(),
            "an unsupported load-config feature keeps the readiness detail"
        );
        assert!(
            CarrierError::Write(std::io::Error::other("disk full"))
                .source()
                .is_some()
        );
        assert!(
            BindError::ImportTable(truncated()).source().is_some(),
            "the import-table failure keeps the parse detail"
        );
        assert!(
            BindError::ThunkPage(8).source().is_none(),
            "a Win32 code is not an inner error"
        );
        assert!(
            CarrierError::Load(126).source().is_none(),
            "a Win32 code is not an inner error"
        );
        assert!(CarrierError::NoIndex.source().is_none());
        assert!(
            CarrierError::TlsBlockTooLarge {
                size: 0x10_0000,
                limit: 0x10_0000,
            }
            .source()
            .is_none()
        );
        assert!(BindError::IatOutOfRange { rva: 0 }.source().is_none());
        assert!(
            BindError::TooManyImports {
                count: 262_145,
                limit: 262_144,
            }
            .source()
            .is_none()
        );
        assert!(
            BindError::ThunkSetTooLarge { thunks: 1 << 60 }
                .source()
                .is_none()
        );
        assert!(
            BindError::ManifestOverBudget {
                retained: 0x800_0000,
                limit: 0x400_0000,
            }
            .source()
            .is_none()
        );
        assert!(BindError::Allocate { size: 0x1000 }.source().is_none());
        assert!(
            BindError::SystemDll {
                dll: "xaudio2_9.dll".to_owned(),
                code: 2,
            }
            .source()
            .is_none()
        );
        assert!(
            BindError::OverlayUnsupportedImport {
                dll: "api-ms-win-core-handle-l1-1-0".to_owned(),
                symbol: "CloseHandle".to_owned(),
            }
            .source()
            .is_none()
        );
        for error in [
            LoaderError::AlreadyBooted,
            LoaderError::FileTooLarge {
                size: 0x8000_0001,
                limit: 0x8000_0000,
            },
            LoaderError::Allocate { size: 0x8000_0000 },
            LoaderError::ImageChanged,
            LoaderError::Reserve {
                base: 0x1_4000_0000,
                size: 0x1000,
                code: 5,
            },
            LoaderError::PreferredBaseUnavailable {
                base: 0x1_4000_0000,
            },
            LoaderError::UnsupportedRelocation {
                rva: 0x1010,
                kind: 3,
            },
            LoaderError::Protect {
                rva: 0x1000,
                code: 5,
            },
            LoaderError::MetadataProtect {
                rva: 0x2000,
                code: 5,
            },
            LoaderError::UnwindChanged { rva: 0x2000 },
            LoaderError::UnwindRegister { code: 5 },
        ] {
            assert!(error.source().is_none(), "{error:?}");
        }
    }

    #[test]
    fn display_names_the_failing_resource_and_its_code() {
        assert_eq!(
            LoaderError::Parse(truncated()).to_string(),
            format!("cannot parse the image: {}", truncated())
        );
        let anywhere = LoaderError::Reserve {
            base: 0,
            size: 0x1000,
            code: 487,
        };
        assert!(anywhere.to_string().contains("487"), "{anywhere}");
        assert!(!anywhere.to_string().contains(" at "), "{anywhere}");
        let at_base = LoaderError::Reserve {
            base: 0x1_4000_0000,
            size: 0x1000,
            code: 487,
        };
        assert!(at_base.to_string().contains("0x140000000"), "{at_base}");
        let unavailable = LoaderError::PreferredBaseUnavailable {
            base: 0x1_4000_0000,
        };
        assert!(unavailable.to_string().contains("0x140000000"));
        let unsupported = LoaderError::UnsupportedRelocation {
            rva: 0x1010,
            kind: 3,
        };
        assert!(unsupported.to_string().contains("0x1010"), "{unsupported}");
        assert!(unsupported.to_string().contains('3'), "{unsupported}");
        let protect = LoaderError::Protect {
            rva: 0x1000,
            code: 5,
        };
        assert!(protect.to_string().contains("0x1000"), "{protect}");
        assert!(protect.to_string().contains('5'), "{protect}");
        let file = LoaderError::FileTooLarge {
            size: 0x8000_0001,
            limit: 0x8000_0000,
        };
        assert!(file.to_string().contains("0x80000001"), "{file}");
        let changed = LoaderError::ImageChanged;
        assert!(changed.to_string().contains("changed"), "{changed}");
        let metadata = LoaderError::MetadataProtect {
            rva: 0x2000,
            code: 5,
        };
        assert!(metadata.to_string().contains("0x2000"), "{metadata}");
        assert!(metadata.to_string().contains("read-only"), "{metadata}");
        let unwind_changed = LoaderError::UnwindChanged { rva: 0x2000 };
        assert!(
            unwind_changed.to_string().contains("0x2000"),
            "{unwind_changed}"
        );
        let register = LoaderError::UnwindRegister { code: 5 };
        assert!(register.to_string().contains('5'), "{register}");
        let config =
            LoaderError::LoadConfig(emax_pe::UnsupportedLoadConfig::GuardFlags { flags: 0x100 });
        assert!(config.to_string().contains("guard flags"), "{config}");
    }

    #[test]
    fn a_read_error_names_only_the_images_file_name() {
        let full = std::path::PathBuf::from(r"C:\games\title\basic.exe");
        let error = LoaderError::Read {
            path: full.clone(),
            source: std::io::Error::other("no such file"),
        };

        let message = error.to_string();
        assert!(message.contains("basic.exe"), "{message}");
        assert!(
            !message.contains("games"),
            "the message names the image, not where the user keeps it: {message}"
        );
        assert!(!message.contains(r"C:\"), "{message}");
        assert!(
            message.contains("no such file"),
            "the read detail stays in the one line: {message}"
        );
        assert!(
            matches!(&error, LoaderError::Read { path, .. } if *path == full),
            "the value keeps the full path for callers: {error:?}"
        );
    }

    #[test]
    fn a_read_error_for_a_path_with_no_file_name_shows_the_path() {
        // `C:\` is absolute, so the host's own argument check accepts it as `--image`, but a root has no file name.
        // It also has no directory components below it, so showing the path as given hides nothing; the alternative
        // would be a message that names no resource at all.
        let root = LoaderError::Read {
            path: std::path::PathBuf::from(r"C:\"),
            source: std::io::Error::other("access denied"),
        };
        let message = root.to_string();
        assert!(message.contains(r"C:\"), "{message}");
        assert!(message.contains("access denied"), "{message}");

        // A directory path does have a last component, and only that component is shown — never its parents.
        let directory = LoaderError::Read {
            path: std::path::PathBuf::from(r"C:\games\title"),
            source: std::io::Error::other("access denied"),
        };
        let message = directory.to_string();
        assert!(message.contains("title"), "{message}");
        assert!(!message.contains("games"), "{message}");
    }

    #[test]
    fn an_overlay_mount_failure_is_one_bounded_line_without_the_root() {
        // The host prints exactly this one line, so it must name the failure kind without repeating the operator's
        // path (the run report and stderr must not carry private locations).
        let error = LoaderError::Overlay(crate::overlay::OverlayError::Busy {
            path: std::path::PathBuf::from(r"C:\private\operator\overlay"),
        });

        let message = error.to_string();
        assert!(message.contains("overlay"), "{message}");
        assert!(
            message.contains("holds the overlay") || message.contains("session"),
            "{message}"
        );
        assert!(!message.contains("private"), "{message}");
        assert!(!message.contains(r"C:\"), "{message}");
        assert!(
            !message.contains('\n'),
            "the diagnostic is one line: {message}"
        );
        assert!(
            error.source().is_some(),
            "the typed overlay failure stays the source for callers"
        );
    }

    #[test]
    fn bind_errors_name_the_failing_resource() {
        let table = BindError::ImportTable(truncated());
        assert!(table.to_string().contains("headers"), "{table}");
        let dll = BindError::SystemDll {
            dll: "xaudio2_9.dll".to_owned(),
            code: 126,
        };
        assert!(
            !dll.to_string().contains("xaudio2_9.dll"),
            "the module name is title text and stays in the field: {dll}"
        );
        assert!(dll.to_string().contains("126"), "{dll}");
        assert!(
            dll.to_string().contains("System32"),
            "the message says what failed (naming System32), not that the DLL is missing: {dll}"
        );
        assert!(
            !dll.to_string().starts_with("cannot load"),
            "a missing DLL is a reported stub, so this message must not read as a load failure: {dll}"
        );
        let page = BindError::ThunkPage(8);
        assert!(page.to_string().contains('8'), "{page}");
        assert!(
            !page.to_string().contains("thunks cannot be sized"),
            "{page}"
        );
        let oversized = BindError::ThunkSetTooLarge { thunks: 1 << 60 };
        assert!(
            oversized.to_string().contains("too large")
                || oversized.to_string().contains("cannot be sized"),
            "{oversized}"
        );
        let slot = BindError::IatOutOfRange { rva: 0 };
        assert!(slot.to_string().contains("0x0"), "{slot}");
        let wrapped = LoaderError::Bind(slot);
        assert!(wrapped.to_string().contains("0x0"), "{wrapped}");
        let rows = BindError::TooManyImports {
            count: 262_145,
            limit: 262_144,
        };
        assert!(rows.to_string().contains("262145"), "{rows}");
        let retained = BindError::ManifestOverBudget {
            retained: 0x800_0000,
            limit: 0x400_0000,
        };
        assert!(retained.to_string().contains("134217728"), "{retained}");
        assert!(retained.to_string().contains("67108864"), "{retained}");
        let plan = BindError::Allocate { size: 0x1000 };
        assert!(plan.to_string().contains("0x1000"), "{plan}");
        let overlay = BindError::OverlayUnsupportedImport {
            dll: "api-ms-win-core-handle-l1-1-0".to_owned(),
            symbol: "CloseHandle".to_owned(),
        };
        assert!(overlay.to_string().contains("CloseHandle"), "{overlay}");
        assert!(overlay.to_string().contains("overlay"), "{overlay}");
        assert!(overlay.to_string().contains("slice F"), "{overlay}");
    }

    #[test]
    fn carrier_errors_name_the_failing_resource() {
        let write = CarrierError::Write(std::io::Error::other("disk full"));
        assert!(write.to_string().contains("disk full"), "{write}");
        let load = CarrierError::Load(126);
        assert!(load.to_string().contains("126"), "{load}");
        assert!(load.to_string().contains("carrier"), "{load}");
        let no_index = CarrierError::NoIndex;
        assert!(no_index.to_string().contains("TLS index"), "{no_index}");
        let wrapped = LoaderError::Carrier(load);
        assert!(wrapped.to_string().contains("carrier"), "{wrapped}");
        assert!(wrapped.to_string().contains("126"), "{wrapped}");
        let too_large = CarrierError::TlsBlockTooLarge {
            size: 0x10_0010,
            limit: 0x10_0000,
        };
        assert!(too_large.to_string().contains("0x100010"), "{too_large}");
    }

    #[test]
    fn a_read_error_formats_name_only_the_images_file_name() {
        let error = LoaderError::Read {
            path: secret_path(),
            source: std::io::Error::other("no such file"),
        };

        assert_chain_hides(&error, &[SECRET_DIR]);
        assert!(
            error.to_string().contains("entry"),
            "the file name stays in the message: {error}"
        );
        assert!(
            format!("{error:?}").contains("entry"),
            "the file name stays in the debug: {error:?}"
        );
        assert!(
            matches!(&error, LoaderError::Read { path, .. } if *path == secret_path()),
            "the value keeps the full path for callers"
        );
    }

    #[test]
    fn a_system_dll_failure_formats_without_the_module_name() {
        let error = BindError::SystemDll {
            dll: SECRET_MODULE.to_owned(),
            code: 5,
        };

        assert_chain_hides(&error, &[SECRET_MODULE]);
        assert!(
            matches!(&error, BindError::SystemDll { dll, .. } if dll == SECRET_MODULE),
            "the value keeps the module name for the binder's diagnosis"
        );
        assert!(error.to_string().contains("System32"), "{error}");
        assert!(error.to_string().contains('5'), "{error}");
    }

    #[test]
    fn every_overlay_error_formats_without_its_paths() {
        let expected = BaseIdentity {
            volume_serial: 0x4f1a,
            file_id: 0x4f1a,
        };
        let actual = BaseIdentity {
            volume_serial: 0x4f1b,
            file_id: 0x4f1b,
        };
        for error in [
            OverlayError::InvalidPath {
                path: secret_path(),
                fault: PathFault::Rooted,
            },
            OverlayError::UnsupportedName {
                path: secret_path(),
            },
            OverlayError::ShortNameAlias {
                path: secret_path(),
                resolved: secret_path(),
            },
            OverlayError::RootOverlap {
                base: secret_path(),
                overlay: secret_path(),
            },
            OverlayError::UnsupportedBacking {
                path: secret_path(),
                fault: BackingFault::ReparsePoint,
            },
            OverlayError::Busy {
                path: secret_path(),
            },
            OverlayError::NotFound {
                path: secret_path(),
            },
            OverlayError::AlreadyExists {
                path: secret_path(),
            },
            OverlayError::TargetExists {
                path: secret_path(),
            },
            OverlayError::DirectoryNotEmpty {
                path: secret_path(),
            },
            OverlayError::InvalidParameter {
                path: secret_path(),
                detail: "the argument",
            },
            OverlayError::NotADirectory {
                path: secret_path(),
            },
            OverlayError::NotAFile {
                path: secret_path(),
            },
            OverlayError::Unsupported {
                path: secret_path(),
                detail: "the requested operation",
            },
            OverlayError::BaseMismatch { expected, actual },
            OverlayError::UnsupportedFormat {
                path: secret_path(),
                detail: "the root record",
            },
            OverlayError::ReparseEntry {
                path: secret_path(),
            },
            OverlayError::MultiLink {
                path: secret_path(),
                links: 2,
            },
            OverlayError::StagingEntry {
                path: secret_path(),
                detail: "the staged entry",
            },
            OverlayError::Io {
                operation: "open",
                path: secret_path(),
                code: 2,
            },
        ] {
            assert_chain_hides(&error, &[SECRET_DIR]);
        }
    }

    #[test]
    fn a_loader_error_chain_hides_its_inner_paths_and_names() {
        let overlay = LoaderError::Overlay(OverlayError::RootOverlap {
            base: secret_path(),
            overlay: secret_path(),
        });
        assert_chain_hides(&overlay, &[SECRET_DIR]);

        let bind = LoaderError::Bind(BindError::SystemDll {
            dll: SECRET_MODULE.to_owned(),
            code: 5,
        });
        assert_chain_hides(&bind, &[SECRET_MODULE]);

        let carrier = LoaderError::Carrier(CarrierError::Write(std::io::Error::other("disk full")));
        assert_chain_hides(&carrier, &[SECRET_DIR, SECRET_MODULE]);
    }

    #[test]
    fn every_public_loader_error_enum_formats_without_a_marker() {
        let markers = [SECRET_DIR, SECRET_MODULE];
        for error in [
            LoaderError::Parse(truncated()),
            LoaderError::AlreadyBooted,
            LoaderError::FileTooLarge {
                size: 0x8000_0001,
                limit: 0x8000_0000,
            },
            LoaderError::Allocate { size: 0x1000 },
            LoaderError::ImageChanged,
            LoaderError::Reserve {
                base: 0x1_4000_0000,
                size: 0x1000,
                code: 5,
            },
            LoaderError::PreferredBaseUnavailable {
                base: 0x1_4000_0000,
            },
            LoaderError::UnsupportedRelocation {
                rva: 0x1010,
                kind: 3,
            },
            LoaderError::Protect {
                rva: 0x1000,
                code: 5,
            },
            LoaderError::MetadataProtect {
                rva: 0x2000,
                code: 5,
            },
            LoaderError::LoadConfig(emax_pe::UnsupportedLoadConfig::DynamicRelocations),
            LoaderError::UnwindChanged { rva: 0x2000 },
            LoaderError::UnwindRegister { code: 5 },
        ] {
            assert_chain_hides(&error, &markers);
        }
        for error in [
            CarrierError::Write(std::io::Error::other("disk full")),
            CarrierError::Load(126),
            CarrierError::NoIndex,
            CarrierError::TlsBlockTooLarge {
                size: 0x10_0010,
                limit: 0x10_0000,
            },
        ] {
            assert_chain_hides(&error, &markers);
        }
        for error in [
            BindError::ImportTable(truncated()),
            BindError::ThunkPage(8),
            BindError::ThunkSetTooLarge { thunks: 1 << 60 },
            BindError::IatOutOfRange { rva: 0 },
            BindError::TooManyImports {
                count: 262_145,
                limit: 262_144,
            },
            BindError::ManifestOverBudget {
                retained: 0x800_0000,
                limit: 0x400_0000,
            },
            BindError::Allocate { size: 0x1000 },
        ] {
            assert_chain_hides(&error, &markers);
        }
        for error in [
            WireError::UnsupportedVersion { version: 3 },
            WireError::StringTooLong {
                field: "a string",
                len: 1 << 20,
            },
            WireError::FrameTooLarge { len: 1 << 20 },
            WireError::ImportCountOutOfRange { count: u32::MAX },
            WireError::InconsistentMapping,
        ] {
            assert_chain_hides(&error, &markers);
        }
        for error in [
            ManifestSinkError::Encode(WireError::InconsistentMapping),
            ManifestSinkError::WireOverflow {
                sent: 1,
                limit: 2,
                frame: 3,
            },
            ManifestSinkError::Closed,
        ] {
            assert_chain_hides(&error, &markers);
        }
    }
}
