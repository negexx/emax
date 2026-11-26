use std::error::Error;
use std::fmt;

use emax_pe::PeError;

/// Why loading an image failed. Each variant names the step and the resource it failed on; `code` fields are Win32
/// error codes, taken from the failing call.
#[derive(Debug)]
pub enum LoaderError {
    /// The image is not a PE this loader accepts, or the image contradicts its own headers.
    Parse(PeError),
    /// A reservation or commit of `size` bytes at `base` failed (`base` is 0 when the address was left to Windows).
    Reserve { base: u64, size: u32, code: i32 },
    /// The image's preferred base is unusable — taken, unaligned, or in the kernel half — and the image has no
    /// relocations to move it with.
    PreferredBaseUnavailable { base: u64 },
    /// A base relocation of a type other than `ABSOLUTE` or `DIR64`. Nothing of the image has been written.
    UnsupportedRelocation { rva: u32, kind: u8 },
    /// Setting the protection of the section at `rva` failed.
    Protect { rva: u32, code: i32 },
}

impl fmt::Display for LoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // The one variant whose source is repeated here: the host prints a single line on stderr, so the
            // parse detail has to be in it.
            Self::Parse(error) => write!(f, "cannot parse the image: {error}"),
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
        }
    }
}

impl Error for LoaderError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Parse(error) => Some(error),
            Self::Reserve { .. }
            | Self::PreferredBaseUnavailable { .. }
            | Self::UnsupportedRelocation { .. }
            | Self::Protect { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn truncated() -> PeError {
        PeError::Truncated {
            what: "headers",
            offset: 0,
        }
    }

    #[test]
    fn only_the_parse_variant_wraps_an_inner_error() {
        assert!(LoaderError::Parse(truncated()).source().is_some());
        for error in [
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
    }
}
