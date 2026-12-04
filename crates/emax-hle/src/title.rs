//! The running title's own module identity: its mapped image base and the path of the EXE the loader mapped.
//!
//! The title shares the dedicated host's process, so Windows' own answers (`GetModuleHandleW(NULL)`,
//! `GetModuleFileNameW(NULL, ..)`, `argv[0]`) describe the host executable, not the title. The loader publishes the
//! title's identity here once, after the image is mapped, bound and checked and before any title callback or entry runs;
//! the HLE entry points that must answer for the title read it back. The dependency runs loader → hle, so the loader
//! calls [`publish`] and nothing here calls into the loader.
//!
//! The path is the operator's local title path: it may be handed back to the title, never logged or reported.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Re-exported so callers of [`TitleModule`] name the same address type it stores.
pub use emax_core::TitleVa;

/// The title's mapped image range and the absolute path of its EXE.
///
/// `Debug` prints the range but never the path, so a `{:?}` in a log or panic cannot leak the operator's local title
/// path.
#[derive(Clone, PartialEq, Eq)]
pub struct TitleModule {
    base: TitleVa,
    size: u64,
    path: PathBuf,
}

impl TitleModule {
    /// The module identity for an image of `size` bytes mapped at `base` from `path`. A relative path is made absolute
    /// against the current directory without touching the file system; if that fails, the path is kept as given.
    pub fn new(base: TitleVa, size: u64, path: &Path) -> Self {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        Self { base, size, path }
    }

    /// The address the title image is mapped at: the title's `HMODULE`.
    pub fn base(&self) -> TitleVa {
        self.base
    }

    /// The mapped image's size in bytes (`SizeOfImage`).
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Whether `address` lies inside the mapped image. Windows' own module lookups (`RtlPcToFileHeader`, which
    /// `_CxxThrowException` uses) do not know the hand-mapped title, so HLE code that needs "which image holds this
    /// address" asks here.
    pub fn contains(&self, address: TitleVa) -> bool {
        address
            .checked_sub(self.base)
            .is_some_and(|offset| offset < self.size)
    }

    /// The absolute path of the title EXE.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::fmt::Debug for TitleModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TitleModule")
            .field("base", &self.base)
            .field("size", &self.size)
            .field("path", &"<local title path>")
            .finish()
    }
}

/// A write-once slot: the process holds one, tests hold their own.
#[derive(Debug, Default)]
struct Slot(OnceLock<TitleModule>);

impl Slot {
    const fn new() -> Self {
        Self(OnceLock::new())
    }

    fn publish(&self, module: TitleModule) -> bool {
        self.0.set(module).is_ok()
    }

    fn get(&self) -> Option<&TitleModule> {
        self.0.get()
    }
}

static TITLE: Slot = Slot::new();

/// Records the running title's identity. Returns `false`, keeping the first identity, when one was already published:
/// a process hosts exactly one title.
pub fn publish(module: TitleModule) -> bool {
    TITLE.publish(module)
}

/// The running title's identity, or `None` before the loader published it (and in a process that hosts no title).
pub fn module() -> Option<&'static TitleModule> {
    TITLE.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_is_empty_until_published_and_keeps_the_first_identity() {
        let slot = Slot::new();
        assert_eq!(slot.get(), None);

        let first = TitleModule::new(
            TitleVa::new(0x1_4000_0000),
            0x20_0000,
            Path::new(r"C:\titles\a\game.exe"),
        );
        assert!(slot.publish(first.clone()));
        assert_eq!(slot.get(), Some(&first));

        let second = TitleModule::new(
            TitleVa::new(0x2_0000_0000),
            0x1000,
            Path::new(r"C:\titles\b\other.exe"),
        );
        assert!(!slot.publish(second));
        assert_eq!(
            slot.get(),
            Some(&first),
            "a second publish keeps the first identity"
        );
    }

    #[test]
    fn a_relative_path_is_made_absolute_and_an_absolute_one_is_kept() {
        let absolute = TitleModule::new(
            TitleVa::new(0x1000),
            0x2000,
            Path::new(r"C:\titles\a\game.exe"),
        );
        assert_eq!(absolute.path(), Path::new(r"C:\titles\a\game.exe"));
        assert_eq!(absolute.base(), TitleVa::new(0x1000));

        let relative = TitleModule::new(TitleVa::new(0x1000), 0x2000, Path::new(r"game.exe"));
        assert!(relative.path().is_absolute(), "{:?}", relative.path());
        assert!(relative.path().ends_with("game.exe"));
    }

    #[test]
    fn contains_covers_exactly_the_mapped_range() {
        let module = TitleModule::new(
            TitleVa::new(0x1_4000_0000),
            0x2000,
            Path::new(r"C:\t\game.exe"),
        );
        assert_eq!(module.size(), 0x2000);
        assert!(!module.contains(TitleVa::new(0x1_3FFF_FFFF)));
        assert!(module.contains(TitleVa::new(0x1_4000_0000)));
        assert!(module.contains(TitleVa::new(0x1_4000_1FFF)));
        assert!(!module.contains(TitleVa::new(0x1_4000_2000)));
        assert!(!module.contains(TitleVa::new(0)));
        assert!(
            !TitleModule::new(TitleVa::new(u64::MAX - 1), 0x10, Path::new("a.exe"))
                .contains(TitleVa::new(0))
        );
    }

    #[test]
    fn debug_never_prints_the_path() {
        let module = TitleModule::new(
            TitleVa::new(0x1000),
            0x2000,
            Path::new(r"C:\secret\game.exe"),
        );
        let text = format!("{module:?}");
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("game.exe"), "{text}");
    }
}
