//! The bounded, versioned bootstrap descriptor the launcher hands `emax-host`.
//!
//! The launcher passes the host nothing but one environment variable, `EMAX_BOOT`, naming a private descriptor file
//! in the run's scratch directory. Everything else about the run — the title image, the scratch directory, the base
//! policy and the inherited IPC handles — is in that file, so the child's own command line belongs to the title.
//!
//! The file is bounded at [`DESCRIPTOR_BUDGET`] bytes and versioned: [`DESCRIPTOR_SCHEMA_VERSION`] for a run with no
//! overlay, [`DESCRIPTOR_OVERLAY_SCHEMA_VERSION`] for one with an overlay root. An unknown version, a version and
//! overlay root that disagree, an unknown field, a relative path or a zero handle is refused before anything is
//! opened. The host reads it once, scrubs `EMAX_BOOT` from its environment and only then prepares title code.

use emax_loader::BasePolicy;
use emax_loader::exit::SNAPSHOT_BYTES;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::run::file_name_only;

/// The one registered launch-protocol variable: the path to this run's descriptor. The host deletes it before native code.
pub const BOOTSTRAP_VARIABLE: &str = emax_core::switches::BOOT;
/// The descriptor's file name inside the run's private scratch directory.
pub const DESCRIPTOR_FILE_NAME: &str = "emax-boot.json";
/// The cap on the descriptor's encoding. It carries four paths and four numbers, so this is generous.
pub const DESCRIPTOR_BUDGET: u64 = 64 * 1024;
/// The descriptor schema for a run with no overlay. It does not write the `overlay_root` field at all.
pub const DESCRIPTOR_SCHEMA_VERSION: u32 = 1;
/// The descriptor schema for a run with an overlay root: version 1 plus the required `overlay_root` field.
pub const DESCRIPTOR_OVERLAY_SCHEMA_VERSION: u32 = 2;

/// What the launcher tells the host about one run. Everything here is host-only: none of it is the title's command
/// line or the title's environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootDescriptor {
    pub schema_version: u32,
    /// The title image, absolute.
    pub image: PathBuf,
    /// The run's own scratch directory, absolute.
    pub scratch: PathBuf,
    /// The operator's overlay root, absolute and in the spelling it was given. `None` for a run with no overlay.
    pub overlay_root: Option<PathBuf>,
    /// Where the loader may place the image.
    pub base_policy: BasePolicy,
    /// The inherited write end of the dedicated manifest pipe, as the value the child sees.
    pub manifest_handle: u64,
    /// The inherited page-file section holding the fixed runtime snapshot.
    pub snapshot_handle: u64,
    /// The section's length; it must be the fixed snapshot layout.
    pub snapshot_bytes: u64,
}

impl BootDescriptor {
    /// Builds a descriptor for one run. It is not validated until it is written or read.
    pub fn new(
        image: &Path,
        scratch: &Path,
        base_policy: BasePolicy,
        manifest_handle: u64,
        snapshot_handle: u64,
    ) -> Self {
        Self {
            schema_version: DESCRIPTOR_SCHEMA_VERSION,
            image: image.to_path_buf(),
            scratch: scratch.to_path_buf(),
            overlay_root: None,
            base_policy,
            manifest_handle,
            snapshot_handle,
            snapshot_bytes: SNAPSHOT_BYTES as u64,
        }
    }

    /// Adds the operator's overlay root and moves the descriptor to [`DESCRIPTOR_OVERLAY_SCHEMA_VERSION`]. The root is
    /// kept in the spelling it was given, never canonicalised: the core's mount checks must see every component.
    pub fn with_overlay_root(mut self, root: &Path) -> Self {
        self.schema_version = DESCRIPTOR_OVERLAY_SCHEMA_VERSION;
        self.overlay_root = Some(root.to_path_buf());
        self
    }

    /// Where a run's descriptor lives: the private scratch directory the launcher created for it.
    pub fn path_in(scratch: &Path) -> PathBuf {
        scratch.join(DESCRIPTOR_FILE_NAME)
    }

    /// Structural checks the host can make before using any field. A relative path would name a different file in the
    /// child, a zero handle names no object, and a snapshot of the wrong length is not the fixed layout.
    pub fn validate(&self) -> Result<(), BootError> {
        let overlay_required = match self.schema_version {
            DESCRIPTOR_SCHEMA_VERSION => false,
            DESCRIPTOR_OVERLAY_SCHEMA_VERSION => true,
            other => {
                return Err(BootError::Schema {
                    message: format!("schema version {other}"),
                });
            }
        };
        if self.overlay_root.is_some() != overlay_required {
            return Err(BootError::Schema {
                message: if overlay_required {
                    "version 2 without an overlay root".to_owned()
                } else {
                    "version 1 with an overlay root".to_owned()
                },
            });
        }
        for (what, path) in [("image", &self.image), ("scratch", &self.scratch)] {
            check_path(what, path)?;
        }
        if let Some(root) = &self.overlay_root {
            check_path("overlay root", root)?;
        }
        for (what, handle) in [
            ("manifest handle", self.manifest_handle),
            ("snapshot handle", self.snapshot_handle),
        ] {
            if handle == 0 || handle == u64::MAX {
                return Err(BootError::Invalid { what });
            }
        }
        if self.snapshot_bytes != SNAPSHOT_BYTES as u64 {
            return Err(BootError::Invalid {
                what: "snapshot length",
            });
        }
        Ok(())
    }

    /// Encodes and writes the descriptor into `scratch`, creating the file only if it does not exist. One run owns one
    /// scratch directory, so an existing descriptor is another run's and is never replaced.
    pub fn write(&self, scratch: &Path) -> Result<PathBuf, BootError> {
        self.validate()?;
        let wire = Wire::from_descriptor(self)?;
        let encoded = serde_json::to_vec(&wire).map_err(|error| BootError::Malformed {
            message: error.to_string(),
        })?;
        if encoded.len() as u64 > DESCRIPTOR_BUDGET {
            return Err(BootError::OverBudget {
                size: encoded.len() as u64,
                limit: DESCRIPTOR_BUDGET,
            });
        }
        let path = Self::path_in(scratch);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|source| BootError::Io {
                path: path.clone(),
                source,
            })?;
        file.write_all(&encoded)
            .and_then(|()| file.flush())
            .map_err(|source| BootError::Io {
                path: path.clone(),
                source,
            })?;
        Ok(path)
    }

    /// Reads and validates a descriptor. The read itself is bounded, so a file that grew past the budget is refused
    /// without being read in full or parsed.
    pub fn read(path: &Path) -> Result<Self, BootError> {
        let file = std::fs::File::open(path).map_err(|source| BootError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let size = file
            .metadata()
            .map_err(|source| BootError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .len();
        if size > DESCRIPTOR_BUDGET {
            return Err(BootError::OverBudget {
                size,
                limit: DESCRIPTOR_BUDGET,
            });
        }
        let mut bytes = Vec::new();
        file.take(DESCRIPTOR_BUDGET + 1)
            .read_to_end(&mut bytes)
            .map_err(|source| BootError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        if bytes.len() as u64 > DESCRIPTOR_BUDGET {
            return Err(BootError::OverBudget {
                size: bytes.len() as u64,
                limit: DESCRIPTOR_BUDGET,
            });
        }
        let wire: Wire = serde_json::from_slice(&bytes).map_err(|error| BootError::Malformed {
            message: bounded_message(&error),
        })?;
        let descriptor = wire.into_descriptor()?;
        descriptor.validate()?;
        Ok(descriptor)
    }

    /// The descriptor named by this process's `EMAX_BOOT`, if the variable is set. Reading does not remove it: the
    /// host scrubs the variable once it has the descriptor, and a caller that never runs native code may read it
    /// freely.
    pub fn read_from_environment() -> Result<Option<Self>, BootError> {
        let Some(value) = std::env::var_os(BOOTSTRAP_VARIABLE) else {
            return Ok(None);
        };
        Self::read(Path::new(&value)).map(Some)
    }
}

/// Why a descriptor is not the contract this build speaks.
#[derive(Debug)]
pub enum BootError {
    /// Opening, creating or writing the descriptor failed.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The encoding is over [`DESCRIPTOR_BUDGET`].
    OverBudget { size: u64, limit: u64 },
    /// The declared schema version is not this build's.
    Schema { message: String },
    /// The bytes are not the descriptor's JSON object, or it lacks a field or has an unlisted one.
    Malformed { message: String },
    /// A path that must be absolute is not.
    Relative { what: &'static str, path: PathBuf },
    /// A path cannot be carried as text without loss.
    NotUnicode { what: &'static str },
    /// A field is present but not usable (a zero handle, a NUL in a path, the wrong snapshot length).
    Invalid { what: &'static str },
}

impl fmt::Display for BootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "cannot use {}: {source}", file_name_only(path))
            }
            Self::OverBudget { size, limit } => {
                write!(f, "the bootstrap descriptor is {size} bytes, over {limit}")
            }
            Self::Schema { message } => {
                write!(
                    f,
                    "the bootstrap descriptor schema is unsupported: {message}"
                )
            }
            Self::Malformed { message } => {
                write!(f, "the bootstrap descriptor is malformed: {message}")
            }
            Self::Relative { what, path } => {
                write!(
                    f,
                    "the bootstrap {what} is not absolute: {}",
                    file_name_only(path)
                )
            }
            Self::NotUnicode { what } => {
                write!(f, "the bootstrap {what} is not Unicode")
            }
            Self::Invalid { what } => write!(f, "the bootstrap {what} is not usable"),
        }
    }
}

impl std::error::Error for BootError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::OverBudget { .. }
            | Self::Schema { .. }
            | Self::Malformed { .. }
            | Self::Relative { .. }
            | Self::NotUnicode { .. }
            | Self::Invalid { .. } => None,
        }
    }
}

/// The on-disk shape. `deny_unknown_fields` makes a future field a refusal instead of a silent default; `overlay_root`
/// is omitted when absent, so a version 1 descriptor keeps its exact pre-overlay encoding.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    schema_version: u32,
    image: String,
    scratch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    overlay_root: Option<String>,
    base_policy: String,
    manifest_handle: u64,
    snapshot_handle: u64,
    snapshot_bytes: u64,
}

impl Wire {
    fn from_descriptor(descriptor: &BootDescriptor) -> Result<Self, BootError> {
        Ok(Self {
            schema_version: descriptor.schema_version,
            image: text("image", &descriptor.image)?,
            scratch: text("scratch", &descriptor.scratch)?,
            overlay_root: descriptor
                .overlay_root
                .as_deref()
                .map(|root| text("overlay root", root))
                .transpose()?,
            base_policy: base_policy_token(descriptor.base_policy).to_owned(),
            manifest_handle: descriptor.manifest_handle,
            snapshot_handle: descriptor.snapshot_handle,
            snapshot_bytes: descriptor.snapshot_bytes,
        })
    }

    fn into_descriptor(self) -> Result<BootDescriptor, BootError> {
        let base_policy = parse_base_policy(&self.base_policy).ok_or(BootError::Schema {
            message: "unknown base policy token".to_owned(),
        })?;
        Ok(BootDescriptor {
            schema_version: self.schema_version,
            image: PathBuf::from(self.image),
            scratch: PathBuf::from(self.scratch),
            overlay_root: self.overlay_root.map(PathBuf::from),
            base_policy,
            manifest_handle: self.manifest_handle,
            snapshot_handle: self.snapshot_handle,
            snapshot_bytes: self.snapshot_bytes,
        })
    }
}

/// A serde error as a short diagnostic: the field name or position, never the input value, and never more than 200
/// characters.
fn bounded_message(error: &serde_json::Error) -> String {
    const LIMIT: usize = 200;
    let text = error.to_string();
    let mut message: String = text.chars().take(LIMIT).collect();
    if text.chars().nth(LIMIT).is_some() {
        message.push('…');
    }
    message
}

fn text(what: &'static str, path: &Path) -> Result<String, BootError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or(BootError::NotUnicode { what })
}

/// One carried path must be absolute, expressible as text and free of a NUL, whichever field it belongs to.
fn check_path(what: &'static str, path: &Path) -> Result<(), BootError> {
    if !path.is_absolute() {
        return Err(BootError::Relative {
            what,
            path: path.to_path_buf(),
        });
    }
    if path.to_str().is_none() {
        return Err(BootError::NotUnicode { what });
    }
    if path.to_string_lossy().contains('\0') {
        return Err(BootError::Invalid { what });
    }
    Ok(())
}

/// The base-policy token the descriptor carries.
pub const fn base_policy_token(policy: BasePolicy) -> &'static str {
    match policy {
        BasePolicy::AllowRelocate => "allow_relocate",
        BasePolicy::RequirePreferred => "require_preferred",
        BasePolicy::ForceRelocate => "force_relocate",
    }
}

/// Parses a base-policy token. An unknown token is refused, so a descriptor cannot smuggle in a policy this build
/// does not implement.
pub fn parse_base_policy(token: &str) -> Option<BasePolicy> {
    match token {
        "allow_relocate" => Some(BasePolicy::AllowRelocate),
        "require_preferred" => Some(BasePolicy::RequirePreferred),
        "force_relocate" => Some(BasePolicy::ForceRelocate),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use emax_loader::BasePolicy;
    use emax_loader::exit::SNAPSHOT_BYTES;

    use super::*;
    use crate::test_support::ScratchDir;

    fn descriptor(image: &Path, scratch: &Path) -> BootDescriptor {
        BootDescriptor::new(image, scratch, BasePolicy::AllowRelocate, 0x104, 0x108)
    }

    fn with_title(name: &str) -> ScratchDir {
        let dir = ScratchDir::new(name);
        dir.write("title/basic.exe", b"MZ");
        dir
    }

    #[test]
    fn descriptor_is_bounded_and_uses_private_scratch() {
        let dir = with_title("descriptor");
        let title = dir.path().join("title");
        let scratch = dir.path().join("run");
        std::fs::create_dir_all(&scratch).expect("create the run scratch");

        let descriptor = descriptor(&title.join("basic.exe"), &scratch);
        let path = descriptor
            .write(&scratch)
            .expect("the descriptor is written");

        assert_eq!(path, scratch.join(DESCRIPTOR_FILE_NAME));
        assert!(path.starts_with(&scratch), "{path:?}");
        assert!(
            !path.starts_with(&title),
            "the descriptor never lands in the title folder"
        );
        assert!(
            !title.join(DESCRIPTOR_FILE_NAME).exists(),
            "no descriptor is written into the title folder"
        );
        let raw = std::fs::read(&path).expect("read the descriptor back");
        assert!(
            raw.len() as u64 <= DESCRIPTOR_BUDGET,
            "{} bytes is over the budget",
            raw.len()
        );
        assert!(descriptor.validate().is_ok());
        assert_eq!(
            BootDescriptor::read(&path).expect("the descriptor round-trips"),
            descriptor
        );

        // The scratch holds one run's descriptor: a second write of the same name is refused rather than overwritten.
        assert!(
            matches!(descriptor.write(&scratch), Err(BootError::Io { .. })),
            "a descriptor that already exists is not replaced"
        );

        // A path that would push the encoding over the budget is refused before anything is written.
        let huge = dir.path().join("x".repeat(DESCRIPTOR_BUDGET as usize));
        let oversized = BootDescriptor::new(&huge, &scratch, BasePolicy::AllowRelocate, 1, 2);
        assert!(
            matches!(
                oversized.write(dir.path()),
                Err(BootError::OverBudget { .. })
            ),
            "{:?}",
            oversized.write(dir.path())
        );
        assert!(!dir.path().join(DESCRIPTOR_FILE_NAME).exists());
    }

    #[test]
    fn a_descriptor_off_the_contract_is_a_typed_error() {
        let dir = ScratchDir::new("descriptor-schema");
        let scratch = dir.path().join("run");
        std::fs::create_dir_all(&scratch).expect("create the run scratch");
        let title = dir.path().join("title");
        std::fs::create_dir_all(&title).expect("create the title folder");
        let image = title.join("basic.exe");
        std::fs::write(&image, b"MZ").expect("write the image");

        let write = |name: &str, text: &str| -> PathBuf {
            let path = scratch.join(name);
            std::fs::write(&path, text).expect("write a malformed descriptor");
            path
        };
        let image = image
            .to_str()
            .expect("the fixture path is Unicode")
            .replace('\\', "\\\\");
        let scratch_text = scratch
            .to_str()
            .expect("the fixture path is Unicode")
            .replace('\\', "\\\\");
        let valid = format!(
            r#"{{"schema_version":1,"image":"{image}","scratch":"{scratch_text}","base_policy":"allow_relocate","manifest_handle":260,"snapshot_handle":264,"snapshot_bytes":{SNAPSHOT_BYTES}}}"#
        );

        assert!(
            BootDescriptor::read(&write("valid.json", &valid)).is_ok(),
            "the generated contract parses"
        );

        let unknown = valid.replace("\"schema_version\":1", "\"schema_version\":2");
        assert!(matches!(
            BootDescriptor::read(&write("version.json", &unknown)),
            Err(BootError::Schema { .. })
        ));

        let extra = valid.replace(
            "\"schema_version\":1",
            "\"schema_version\":1,\"extra\":true",
        );
        assert!(matches!(
            BootDescriptor::read(&write("extra.json", &extra)),
            Err(BootError::Malformed { .. })
        ));

        let missing = valid.replace("\"manifest_handle\":260,", "");
        assert!(matches!(
            BootDescriptor::read(&write("missing.json", &missing)),
            Err(BootError::Malformed { .. })
        ));

        let relative = BootDescriptor::new(
            Path::new("basic.exe"),
            &scratch,
            BasePolicy::AllowRelocate,
            1,
            2,
        );
        assert!(matches!(
            relative.validate(),
            Err(BootError::Relative { .. })
        ));

        let zero = BootDescriptor::new(
            &path_from_json(&image),
            &scratch,
            BasePolicy::AllowRelocate,
            0,
            2,
        );
        assert!(matches!(zero.validate(), Err(BootError::Invalid { .. })));

        let invalid_handle = BootDescriptor::new(
            &path_from_json(&image),
            &scratch,
            BasePolicy::AllowRelocate,
            u64::MAX,
            2,
        );
        assert!(
            matches!(invalid_handle.validate(), Err(BootError::Invalid { .. })),
            "u64::MAX is INVALID_HANDLE_VALUE, not an object"
        );

        let mut wrong_bytes = BootDescriptor::new(
            &path_from_json(&image),
            &scratch,
            BasePolicy::AllowRelocate,
            1,
            2,
        );
        wrong_bytes.snapshot_bytes = 1;
        assert!(matches!(
            wrong_bytes.validate(),
            Err(BootError::Invalid { .. })
        ));

        // A descriptor that only names a relative path is refused on read, before anything opens it.
        let relative_text = valid.replace(&format!("\"{image}\""), "\"basic.exe\"");
        assert!(matches!(
            BootDescriptor::read(&write("relative.json", &relative_text)),
            Err(BootError::Relative { .. })
        ));

        // An oversized file is refused before it is parsed.
        let oversized = scratch.join("oversized.json");
        std::fs::write(&oversized, vec![b' '; DESCRIPTOR_BUDGET as usize + 1])
            .expect("write an oversized descriptor");
        assert!(matches!(
            BootDescriptor::read(&oversized),
            Err(BootError::OverBudget { .. })
        ));
    }

    #[test]
    fn descriptor_io_and_relative_errors_name_the_file_not_its_directory() {
        let dir = ScratchDir::new("zzsecret-boot-error");
        let missing = dir.path().join("emax-boot.json");
        let source =
            std::fs::File::open(&missing).expect_err("the fixture descriptor does not exist");
        let io = BootError::Io {
            path: missing.clone(),
            source,
        };
        let shown = io.to_string();
        assert!(shown.contains("emax-boot.json"), "{shown}");
        assert!(
            !shown.contains("zzsecret"),
            "the descriptor's directory leaked: {shown}"
        );

        let relative = BootError::Relative {
            what: "image",
            path: dir.path().join("nested").join("basic.exe"),
        };
        let shown = relative.to_string();
        assert!(shown.contains("basic.exe"), "{shown}");
        assert!(
            !shown.contains("zzsecret"),
            "the relative path's directory leaked: {shown}"
        );
    }

    #[test]
    fn descriptor_overlay_schema_round_trips() {
        let dir = with_title("descriptor-overlay");
        let image = dir.path().join("title").join("basic.exe");
        let plain_scratch = dir.path().join("run-plain");
        let overlay_scratch = dir.path().join("run-overlay");
        std::fs::create_dir_all(&plain_scratch).expect("create the plain run scratch");
        std::fs::create_dir_all(&overlay_scratch).expect("create the overlay run scratch");

        // No overlay: still version 1, and the field is not written at all.
        let plain = descriptor(&image, &plain_scratch);
        assert_eq!(plain.schema_version, DESCRIPTOR_SCHEMA_VERSION);
        assert_eq!(plain.overlay_root, None);
        let plain_path = plain
            .write(&plain_scratch)
            .expect("the version 1 descriptor is written");
        let plain_raw =
            std::fs::read_to_string(&plain_path).expect("read the version 1 descriptor");
        assert!(
            !plain_raw.contains("overlay_root"),
            "version 1 does not write the field: {plain_raw}"
        );
        let plain_value: serde_json::Value =
            serde_json::from_str(&plain_raw).expect("the version 1 descriptor is JSON");
        assert_eq!(plain_value["schema_version"], 1);
        assert!(plain_value.get("overlay_root").is_none(), "{plain_raw}");
        assert_eq!(
            BootDescriptor::read(&plain_path).expect("the version 1 descriptor round-trips"),
            plain
        );

        // Version 1 with the field explicitly null still decodes as no overlay.
        let null_path = plain_scratch.join("null-overlay.json");
        let null_raw = plain_raw.replacen('{', "{\"overlay_root\":null,", 1);
        std::fs::write(&null_path, &null_raw)
            .expect("write a version 1 descriptor with a null root");
        let null = BootDescriptor::read(&null_path).expect("a null overlay root is no overlay");
        assert_eq!(null.overlay_root, None);
        assert_eq!(null, plain);

        // An overlay root moves the descriptor to version 2 and round-trips a path with spaces in the spelling given.
        let root = dir.path().join("Overlay Root");
        std::fs::create_dir_all(&root).expect("create the overlay root");
        let overlayed = descriptor(&image, &overlay_scratch).with_overlay_root(&root);
        assert_eq!(overlayed.schema_version, DESCRIPTOR_OVERLAY_SCHEMA_VERSION);
        assert_eq!(overlayed.overlay_root.as_deref(), Some(root.as_path()));
        let overlay_path = overlayed
            .write(&overlay_scratch)
            .expect("the version 2 descriptor is written");
        let overlay_raw =
            std::fs::read_to_string(&overlay_path).expect("read the version 2 descriptor");
        let overlay_value: serde_json::Value =
            serde_json::from_str(&overlay_raw).expect("the version 2 descriptor is JSON");
        assert_eq!(overlay_value["schema_version"], 2);
        assert_eq!(
            overlay_value["overlay_root"],
            root.to_str().expect("the fixture path is Unicode")
        );
        let read =
            BootDescriptor::read(&overlay_path).expect("the version 2 descriptor round-trips");
        assert_eq!(read, overlayed);
        assert_eq!(
            read.overlay_root.as_deref().and_then(Path::to_str),
            root.to_str()
        );
    }

    #[test]
    fn descriptor_rejects_invalid_overlay_schema_pairings() {
        let dir = with_title("descriptor-overlay-invalid");
        let image = dir.path().join("title").join("basic.exe");
        let scratch = dir.path().join("run");
        std::fs::create_dir_all(&scratch).expect("create the run scratch");
        let valid_path = descriptor(&image, &scratch)
            .write(&scratch)
            .expect("write a valid version 1 descriptor");
        let valid = std::fs::read_to_string(&valid_path).expect("read the valid descriptor");
        let write = |name: &str, text: &str| -> PathBuf {
            let path = dir.path().join(name);
            std::fs::write(&path, text).expect("write a descriptor");
            path
        };
        let quote = |text: &str| serde_json::to_string(text).expect("text is JSON");

        let root = dir.path().join("Overlay Root");
        std::fs::create_dir_all(&root).expect("create the overlay root");
        let root_field = format!(
            "\"overlay_root\":{}",
            quote(root.to_str().expect("the fixture path is Unicode"))
        );

        // Version 1 never carries a root.
        let v1_root = valid.replacen('{', &format!("{{{root_field},"), 1);
        let error = BootDescriptor::read(&write("v1-root.json", &v1_root))
            .expect_err("version 1 with an overlay root is refused");
        assert!(matches!(&error, BootError::Schema { .. }), "{error:?}");

        // Version 2 always carries one.
        let v2 = valid.replace("\"schema_version\":1", "\"schema_version\":2");
        let error = BootDescriptor::read(&write("v2-absent.json", &v2))
            .expect_err("version 2 without an overlay root is refused");
        assert!(matches!(&error, BootError::Schema { .. }), "{error:?}");
        let v2_null = valid.replace(
            "\"schema_version\":1",
            "\"schema_version\":2,\"overlay_root\":null",
        );
        let error = BootDescriptor::read(&write("v2-null.json", &v2_null))
            .expect_err("a version 2 null overlay root is refused");
        assert!(matches!(&error, BootError::Schema { .. }), "{error:?}");

        // Only versions 1 and 2 are spoken.
        let v3 = valid.replace(
            "\"schema_version\":1",
            &format!("\"schema_version\":3,{root_field}"),
        );
        let error = BootDescriptor::read(&write("v3.json", &v3))
            .expect_err("an unsupported schema version is refused");
        assert!(matches!(&error, BootError::Schema { .. }), "{error:?}");

        // A version 2 root must be absolute, on the wire and in memory.
        let relative = valid.replace(
            "\"schema_version\":1",
            "\"schema_version\":2,\"overlay_root\":\"relative root\"",
        );
        assert!(matches!(
            BootDescriptor::read(&write("relative.json", &relative)),
            Err(BootError::Relative {
                what: "overlay root",
                ..
            })
        ));
        assert!(matches!(
            descriptor(&image, &scratch)
                .with_overlay_root(Path::new("relative root"))
                .validate(),
            Err(BootError::Relative {
                what: "overlay root",
                ..
            })
        ));

        // A root with an embedded NUL cannot name a directory.
        let nul_root = dir.path().join("overlay\0root");
        let nul = valid.replace(
            "\"schema_version\":1",
            &format!(
                "\"schema_version\":2,\"overlay_root\":{}",
                quote(nul_root.to_str().expect("the fixture path is Unicode"))
            ),
        );
        assert!(matches!(
            BootDescriptor::read(&write("nul.json", &nul)),
            Err(BootError::Invalid {
                what: "overlay root"
            })
        ));
        let unusable_scratch = dir.path().join("run-unusable");
        std::fs::create_dir_all(&unusable_scratch).expect("create the unusable run scratch");
        assert!(matches!(
            descriptor(&image, &unusable_scratch)
                .with_overlay_root(&nul_root)
                .write(&unusable_scratch),
            Err(BootError::Invalid {
                what: "overlay root"
            })
        ));
        assert!(
            !unusable_scratch.join(DESCRIPTOR_FILE_NAME).exists(),
            "a refused root writes no descriptor"
        );

        // A path that cannot be carried as text without loss is refused.
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;

            let wide: Vec<u16> = r"C:\".encode_utf16().chain([0xD800u16]).collect();
            let unpaired = PathBuf::from(std::ffi::OsString::from_wide(&wide));
            assert!(
                unpaired.is_absolute() && unpaired.to_str().is_none(),
                "the fixture is an absolute path that is not Unicode"
            );
            assert!(matches!(
                descriptor(&image, &scratch)
                    .with_overlay_root(&unpaired)
                    .validate(),
                Err(BootError::NotUnicode {
                    what: "overlay root"
                })
            ));
        }

        // A root that would push the encoding over the budget is refused before anything is written.
        let oversized_scratch = dir.path().join("run-oversized");
        std::fs::create_dir_all(&oversized_scratch).expect("create the oversized run scratch");
        let oversized_root = dir.path().join("z".repeat(DESCRIPTOR_BUDGET as usize));
        assert!(matches!(
            descriptor(&image, &oversized_scratch)
                .with_overlay_root(&oversized_root)
                .write(&oversized_scratch),
            Err(BootError::OverBudget { .. })
        ));
        assert!(
            !oversized_scratch.join(DESCRIPTOR_FILE_NAME).exists(),
            "an over-budget descriptor is not written"
        );
    }

    /// The image path from its doubled-backslash JSON form.
    fn path_from_json(quoted: &str) -> PathBuf {
        PathBuf::from(quoted.replace("\\\\", "\\"))
    }
}
