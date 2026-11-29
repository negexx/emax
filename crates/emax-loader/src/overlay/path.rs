//! The one validated identity a title-relative path has inside the overlay.
//!
//! Validation runs on the components as the caller wrote them, before any path normalization can hide a `.`, a
//! repeated separator or a trailing dot. The accepted path is stored with `\` separators, and every component gets
//! the same Windows case-insensitive uppercase mapping, so leases, whiteout markers and enumeration all key on one
//! name identity. Equality and hashing use that mapped key; [`CompareStringOrdinal`] with case ignored is the
//! Windows ordinal comparison the key follows.

use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::LPARAM;
use windows::Win32::Globalization::{
    CSTR_EQUAL, CompareStringOrdinal, LCMAP_UPPERCASE, LCMapStringEx, LOCALE_NAME_INVARIANT,
};

use crate::overlay::error::{OverlayError, PathFault};

const SEPARATOR: u16 = b'\\' as u16;
const ALT_SEPARATOR: u16 = b'/' as u16;
const DOT: u16 = b'.' as u16;
const SPACE: u16 = b' ' as u16;
const COLON: u16 = b':' as u16;

/// NTFS and Win32 reject a file name longer than 255 UTF-16 code units.
const MAX_COMPONENT_UNITS: usize = 255;
/// The longest path the Win32 wide-character API addresses.
const MAX_PATH_UNITS: usize = 32_767;

/// A validated title-relative path, normalized to `\` separators; the empty path is the title root.
#[derive(Clone, Debug)]
pub struct OverlayPath {
    normalized: PathBuf,
    wide: Vec<u16>,
    identity: String,
}

impl OverlayPath {
    /// Validates `path` as a title-relative path made of Win32 file-name components.
    ///
    /// The original components are checked before anything normalizes them: rooted, UNC, drive and device forms,
    /// `.` and `..`, empty components, alternate streams, reserved device names, trailing dots or spaces, forbidden
    /// characters and over-long names are all refused. Ordinary Unicode and spaces are accepted.
    pub fn parse(path: &Path) -> Result<Self, OverlayError> {
        let original: Vec<u16> = path.as_os_str().encode_wide().collect();
        if original.is_empty() {
            return Err(invalid(path, PathFault::Empty));
        }
        if original.len() > MAX_PATH_UNITS {
            return Err(invalid(path, PathFault::TooLong));
        }
        if is_separator(original[0]) {
            return Err(invalid(path, PathFault::Rooted));
        }

        let components = split_components(&original);
        let mut wide = Vec::with_capacity(original.len());
        let mut identity = String::new();
        for (index, component) in components.iter().enumerate() {
            validate_component(component).map_err(|fault| invalid(path, fault))?;
            let mapped = uppercase(component).ok_or_else(|| OverlayError::UnsupportedName {
                path: path.to_path_buf(),
            })?;
            if index > 0 {
                wide.push(SEPARATOR);
                identity.push('\\');
            }
            wide.extend_from_slice(component);
            identity.push_str(&mapped);
        }

        Ok(Self {
            normalized: PathBuf::from(OsString::from_wide(&wide)),
            wide,
            identity,
        })
    }

    /// The title root: the empty relative path, which enumerates the top level of the title namespace.
    pub fn root() -> Self {
        Self {
            normalized: PathBuf::new(),
            wide: Vec::new(),
            identity: String::new(),
        }
    }

    /// Whether this path is the title root rather than a named entry.
    pub fn is_root(&self) -> bool {
        self.wide.is_empty()
    }

    /// The normalized path relative to the title root: `\` separators, empty for the root itself.
    pub fn as_relative_path(&self) -> &Path {
        self.normalized.as_path()
    }

    /// The case-mapped key shared by leases, whiteout markers and enumeration.
    #[allow(dead_code)] // Consumed by the lease, marker and enumeration tasks.
    pub(crate) fn identity(&self) -> &str {
        &self.identity
    }

    /// The longest path Win32's wide-character API addresses, exposed for the file hook's bounded NUL scan.
    #[cfg(test)] // Consumed by the file-hook bridge before this gate is removed.
    pub(crate) const MAX_PATH_UNITS: usize = MAX_PATH_UNITS;
}

impl PartialEq for OverlayPath {
    fn eq(&self, other: &Self) -> bool {
        // Equality is the same mapped key `Hash` uses, so the map contract cannot split one key across two names.
        self.identity == other.identity
    }
}

impl Eq for OverlayPath {}

impl Hash for OverlayPath {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Equality uses this key, and the invariant uppercase mapping follows the Windows ordinal comparison, so
        // case aliases cannot hash to different buckets.
        self.identity.hash(state);
    }
}

fn invalid(path: &Path, fault: PathFault) -> OverlayError {
    OverlayError::InvalidPath {
        path: path.to_path_buf(),
        fault,
    }
}

fn is_separator(unit: u16) -> bool {
    unit == SEPARATOR || unit == ALT_SEPARATOR
}

/// Splits the original wide path on both Win32 separators without collapsing repeated ones.
fn split_components(wide: &[u16]) -> Vec<&[u16]> {
    let mut components = Vec::new();
    let mut start = 0;
    for (index, unit) in wide.iter().enumerate() {
        if is_separator(*unit) {
            components.push(&wide[start..index]);
            start = index + 1;
        }
    }
    components.push(&wide[start..]);
    components
}

fn validate_component(component: &[u16]) -> Result<(), PathFault> {
    if component.is_empty() {
        return Err(PathFault::EmptyComponent);
    }
    if component == [DOT] {
        return Err(PathFault::DotComponent);
    }
    if component == [DOT, DOT] {
        return Err(PathFault::ParentComponent);
    }
    if let Some(index) = component.iter().position(|unit| *unit == COLON) {
        // `C:name` is a drive-relative path; any other colon is an alternate data stream.
        if index == 1 && component[0] < 0x80 && (component[0] as u8).is_ascii_alphabetic() {
            return Err(PathFault::Rooted);
        }
        return Err(PathFault::Colon);
    }
    if component.len() > MAX_COMPONENT_UNITS {
        return Err(PathFault::TooLong);
    }
    let last = component[component.len() - 1];
    if last == DOT || last == SPACE {
        return Err(PathFault::TrailingDotOrSpace);
    }
    for unit in component {
        if *unit < 0x20 || matches!(*unit, 0x22 | 0x2A | 0x3C | 0x3E | 0x3F | 0x7C) {
            return Err(PathFault::InvalidCharacter);
        }
    }
    if is_reserved_name(component) {
        return Err(PathFault::ReservedName);
    }
    Ok(())
}

/// Whether the component names a DOS device before its first dot, e.g. `CON`, `con.txt` or `LPT9.log`.
fn is_reserved_name(component: &[u16]) -> bool {
    let mut stem_length = component
        .iter()
        .position(|unit| *unit == DOT)
        .unwrap_or(component.len());
    // Win32 ignores spaces before a following dot, so `NUL .txt` still names the NUL device.
    while stem_length > 0 && component[stem_length - 1] == SPACE {
        stem_length -= 1;
    }
    let mut stem = String::with_capacity(stem_length);
    for unit in &component[..stem_length] {
        match char::from_u32(u32::from(*unit)) {
            Some(character) => stem.push(character.to_ascii_uppercase()),
            None => return false,
        }
    }
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "COM\u{b9}"
            | "COM\u{b2}"
            | "COM\u{b3}"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "LPT\u{b9}"
            | "LPT\u{b2}"
            | "LPT\u{b3}"
    )
}

/// The invariant-locale uppercase of one component, or `None` when the result is not representable as text.
///
/// Windows ordinal comparison and NTFS's upcase table do not case-fold supplementary-plane code points, while
/// `LCMapStringEx` performs full Unicode casing (for example Deseret U+10428 to U+10400). Mapping only the BMP runs
/// and copying surrogate pairs verbatim keeps the key aligned with the comparison Windows actually performs.
fn uppercase(component: &[u16]) -> Option<String> {
    if component.is_empty() {
        return Some(String::new());
    }
    let mut mapped = Vec::with_capacity(component.len());
    let mut start = 0;
    let mut index = 0;
    while index < component.len() {
        if is_high_surrogate(component[index])
            && index + 1 < component.len()
            && is_low_surrogate(component[index + 1])
        {
            if start < index {
                mapped.extend(uppercase_bmp(&component[start..index])?);
            }
            mapped.extend_from_slice(&component[index..index + 2]);
            index += 2;
            start = index;
        } else {
            index += 1;
        }
    }
    if start < component.len() {
        mapped.extend(uppercase_bmp(&component[start..])?);
    }
    String::from_utf16(&mapped).ok()
}

fn is_high_surrogate(unit: u16) -> bool {
    (0xD800..=0xDBFF).contains(&unit)
}

fn is_low_surrogate(unit: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&unit)
}

/// The invariant-locale uppercase of a nonempty BMP run.
fn uppercase_bmp(units: &[u16]) -> Option<Vec<u16>> {
    if units.is_empty() {
        return Some(Vec::new());
    }
    // SAFETY: `units` is a live slice of UTF-16 code units and the call reads only its stated length.
    let needed = unsafe {
        LCMapStringEx(
            LOCALE_NAME_INVARIANT,
            LCMAP_UPPERCASE,
            units,
            None,
            None,
            None,
            LPARAM(0),
        )
    };
    if needed <= 0 {
        return None;
    }
    let mut mapped = vec![0u16; usize::try_from(needed).ok()?];
    // SAFETY: `mapped` holds exactly `needed` units, the destination size the first call reported.
    let written = unsafe {
        LCMapStringEx(
            LOCALE_NAME_INVARIANT,
            LCMAP_UPPERCASE,
            units,
            Some(&mut mapped),
            None,
            None,
            LPARAM(0),
        )
    };
    if written <= 0 || usize::try_from(written).ok()? > mapped.len() {
        return None;
    }
    mapped.truncate(usize::try_from(written).ok()?);
    Some(mapped)
}

/// Windows ordinal comparison with case ignored; an empty string equals only an empty string.
pub(crate) fn ordinal_eq(left: &[u16], right: &[u16]) -> bool {
    if left.is_empty() || right.is_empty() {
        return left.is_empty() && right.is_empty();
    }
    // SAFETY: both slices are live UTF-16 spans and the call reads only their stated lengths.
    unsafe { CompareStringOrdinal(left, right, true) == CSTR_EQUAL }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn parse(input: &str) -> Result<OverlayPath, OverlayError> {
        OverlayPath::parse(Path::new(input))
    }

    fn accepted(input: &str) -> OverlayPath {
        match parse(input) {
            Ok(path) => path,
            Err(error) => panic!("{input:?} should be an accepted title path: {error}"),
        }
    }

    #[test]
    fn relative_path_rejects_win32_aliases_that_change_resolution() {
        let rejected: &[(&str, PathFault)] = &[
            ("", PathFault::Empty),
            (r"\rooted", PathFault::Rooted),
            ("/rooted", PathFault::Rooted),
            (r"\\server\share", PathFault::Rooted),
            (r"\\?\C:\title", PathFault::Rooted),
            (r"\\.\PhysicalDrive0", PathFault::Rooted),
            (r"C:\title\data.bin", PathFault::Rooted),
            ("C:data.bin", PathFault::Rooted),
            (r"..\escape", PathFault::ParentComponent),
            (r"data\..\escape", PathFault::ParentComponent),
            ("./data", PathFault::DotComponent),
            (r"data\.\file", PathFault::DotComponent),
            (r"data\\file", PathFault::EmptyComponent),
            (r"data\", PathFault::EmptyComponent),
            (r"data\file.txt:stream", PathFault::Colon),
            (":stream", PathFault::Colon),
            ("CON", PathFault::ReservedName),
            ("con.txt", PathFault::ReservedName),
            ("Lpt9.log", PathFault::ReservedName),
            ("NUL", PathFault::ReservedName),
            ("com1", PathFault::ReservedName),
            ("CONIN$", PathFault::ReservedName),
            ("CONOUT$", PathFault::ReservedName),
            ("COM\u{b9}", PathFault::ReservedName),
            ("LPT\u{b3}", PathFault::ReservedName),
            ("NUL .txt", PathFault::ReservedName),
            ("CON  .txt", PathFault::ReservedName),
            ("COM1 .txt", PathFault::ReservedName),
            ("name.", PathFault::TrailingDotOrSpace),
            ("name ", PathFault::TrailingDotOrSpace),
            (r"dir\file.", PathFault::TrailingDotOrSpace),
            (r"dir\file ", PathFault::TrailingDotOrSpace),
            ("file<name", PathFault::InvalidCharacter),
            ("file|name", PathFault::InvalidCharacter),
            ("file?name", PathFault::InvalidCharacter),
            ("file*name", PathFault::InvalidCharacter),
            ("file\"name", PathFault::InvalidCharacter),
            ("file\u{1}name", PathFault::InvalidCharacter),
        ];
        for (input, fault) in rejected {
            match OverlayPath::parse(Path::new(input)) {
                Err(OverlayError::InvalidPath { fault: actual, .. }) => {
                    assert_eq!(actual, *fault, "{input:?}");
                }
                Err(other) => panic!("{input:?} returned {other:?}"),
                Ok(path) => panic!("{input:?} was accepted as {path:?}"),
            }
        }

        let accepted_paths = [
            "file.bin",
            r"data\file.bin",
            r"Data\Sub Dir\Ünïcode ✓.bin",
            "name with spaces.txt",
            "a.b.c",
            "COM10",
            "console.txt",
            "nul_data.bin",
            r"nested\dir\file.pak",
        ];
        for input in accepted_paths {
            let path = accepted(input);
            assert_eq!(
                path.as_relative_path(),
                Path::new(input),
                "{input:?} keeps its accepted spelling"
            );
            assert!(!path.is_root(), "{input:?} is not the root");
        }

        let mixed = accepted("a/b");
        assert_eq!(
            mixed.as_relative_path(),
            Path::new(r"a\b"),
            "the normalized path uses backslashes"
        );

        let root = OverlayPath::root();
        assert!(root.is_root());
        assert_eq!(root.as_relative_path(), Path::new(""));
        assert_eq!(root, OverlayPath::root());

        let lower = accepted(r"data\file.bin");
        let upper = accepted(r"DATA\File.BIN");
        assert_eq!(lower, upper, "case aliases compare equal");
        assert_eq!(
            lower.identity(),
            upper.identity(),
            "case aliases share one key"
        );
        let unicode = accepted("École.bin");
        assert_eq!(
            unicode,
            accepted("école.BIN"),
            "ordinary Unicode case variants are one name"
        );
        let mut keys = HashSet::new();
        keys.insert(lower);
        assert!(
            keys.contains(&upper),
            "the map key and the comparison agree for case aliases"
        );
        assert_ne!(accepted(r"data\file.bin"), accepted(r"data\file.bin2"));

        let longest_component = "a".repeat(MAX_COMPONENT_UNITS);
        assert!(
            parse(&longest_component).is_ok(),
            "a 255-unit component is the longest Win32 accepts"
        );
        let too_long_component = "a".repeat(MAX_COMPONENT_UNITS + 1);
        match parse(&too_long_component) {
            Err(OverlayError::InvalidPath {
                fault: PathFault::TooLong,
                ..
            }) => {}
            other => panic!("a 256-unit component must be TooLong, got {other:?}"),
        }
        let too_long_path = "a".repeat(MAX_PATH_UNITS + 1);
        match parse(&too_long_path) {
            Err(OverlayError::InvalidPath {
                fault: PathFault::TooLong,
                ..
            }) => {}
            other => panic!("a 32768-unit path must be TooLong, got {other:?}"),
        }
    }

    #[test]
    fn name_identity_agrees_with_case_insensitive_equality() {
        let pairs = [
            ("straße.bin", "STRASSE.BIN"),
            ("straße.bin", "STRAßE.BIN"),
            ("İstanbul.bin", "istanbul.bin"),
            ("İstanbul.bin", "İSTANBUL.bin"),
            (r"data\École.bin", r"DATA\école.BIN"),
        ];
        for (left, right) in pairs {
            let left = accepted(left);
            let right = accepted(right);
            let ordinal = ordinal_eq(&left.wide, &right.wide);
            assert_eq!(
                left == right,
                ordinal,
                "equality must agree with the Windows ordinal comparison for {left:?} and {right:?}"
            );
            let mut keys = HashSet::new();
            keys.insert(left.clone());
            assert_eq!(
                keys.contains(&right),
                ordinal,
                "hash and equality must agree with the Windows ordinal comparison for {left:?} and {right:?}"
            );
        }

        let distinct = [
            ("straße.bin", "strasse.bin"),
            ("\u{10428}.bin", "\u{10400}.bin"),
            (r"data\file.bin", r"data\file.bin2"),
        ];
        for (left, right) in distinct {
            let left = accepted(left);
            let right = accepted(right);
            assert!(
                !ordinal_eq(&left.wide, &right.wide),
                "{left:?} and {right:?} are distinct under the Windows ordinal comparison"
            );
            assert_ne!(left, right, "{left:?} and {right:?} must not be one name");
        }
    }
}
