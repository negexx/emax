//! The bounded, versioned bootstrap descriptor the launcher hands `emax-host`.
//!
//! The launcher passes the host nothing but one environment variable, `EMAX_BOOT`, naming a private descriptor file
//! in the run's scratch directory. Everything else about the run — the title image, the scratch directory, the base
//! policy and the inherited IPC handles — is in that file, so the child's own command line belongs to the title.
//!
//! The file is bounded at [`DESCRIPTOR_BUDGET`] bytes and versioned at [`DESCRIPTOR_SCHEMA_VERSION`]; an unknown
//! version, an unknown field, a relative path or a zero handle is refused before anything is opened. The host reads it
//! once, scrubs `EMAX_BOOT` from its environment and only then prepares title code.

use emax_loader::BasePolicy;
use emax_loader::exit::SNAPSHOT_BYTES;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// The one registered bootstrap switch: the path to this run's descriptor. The host deletes it before native code.
pub const BOOTSTRAP_VARIABLE: &str = emax_core::switches::BOOT;
/// The descriptor's file name inside the run's private scratch directory.
pub const DESCRIPTOR_FILE_NAME: &str = "emax-boot.json";
/// The cap on the descriptor's encoding. It carries four paths and four numbers, so this is generous.
pub const DESCRIPTOR_BUDGET: u64 = 64 * 1024;
/// The only descriptor schema this launcher and host speak.
pub const DESCRIPTOR_SCHEMA_VERSION: u32 = 1;

/// What the launcher tells the host about one run. Everything here is host-only: none of it is the title's command
/// line or the title's environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootDescriptor {
    pub schema_version: u32,
    /// The title image, absolute.
    pub image: PathBuf,
    /// The run's own scratch directory, absolute.
    pub scratch: PathBuf,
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
            base_policy,
            manifest_handle,
            snapshot_handle,
            snapshot_bytes: SNAPSHOT_BYTES as u64,
        }
    }

    /// Where a run's descriptor lives: the private scratch directory the launcher created for it.
    pub fn path_in(scratch: &Path) -> PathBuf {
        scratch.join(DESCRIPTOR_FILE_NAME)
    }

    /// Structural checks the host can make before using any field. A relative path would name a different file in the
    /// child, a zero handle names no object, and a snapshot of the wrong length is not the fixed layout.
    pub fn validate(&self) -> Result<(), BootError> {
        if self.schema_version != DESCRIPTOR_SCHEMA_VERSION {
            return Err(BootError::Schema {
                message: format!("schema version {}", self.schema_version),
            });
        }
        for (what, path) in [("image", &self.image), ("scratch", &self.scratch)] {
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
            Self::Io { path, source } => write!(f, "cannot use {}: {source}", path.display()),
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
                    path.display()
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

/// The on-disk shape. `deny_unknown_fields` makes a future field a refusal instead of a silent default.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    schema_version: u32,
    image: String,
    scratch: String,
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

    /// The image path from its doubled-backslash JSON form.
    fn path_from_json(quoted: &str) -> PathBuf {
        PathBuf::from(quoted.replace("\\\\", "\\"))
    }
}
