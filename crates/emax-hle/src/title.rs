//! The running title's own module identity: its mapped image base and the path of the EXE the loader mapped.
//!
//! The title shares the dedicated host's process, so Windows' own answers (`GetModuleHandleW(NULL)`,
//! `GetModuleFileNameW(NULL, ..)`, `argv[0]`) describe the host executable, not the title. The loader publishes the
//! title's identity here once, after the image is mapped, bound and checked and before any title callback or entry runs;
//! the HLE entry points that must answer for the title read it back. The dependency runs loader → hle, so the loader
//! calls [`publish`] and nothing here calls into the loader.
//!
//! The path is the operator's local title path: it may be handed back to the title, never logged or reported.

use std::ffi::c_void;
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

/// The loader's hooked file entry points, so the CRT streams in [`crate::crt`] and the module queries in
/// [`crate::kernelx`] open, close and query title files through the same copy-on-write or read-only policy as every
/// other file call.
///
/// All four pointers take and return the Win32 x64 ABI's raw handle or path shapes; the loader installs its hook
/// wrappers here before it binds the image. `overlay` records which boot published the table, for diagnostics and
/// tests; no entry point changes behaviour on it. `GetProcAddress("CloseHandle")` answers the hook in both boot modes
/// because a read-only boot still owns registry handles, so nothing should start branching on `overlay` without
/// revisiting that decision.
#[derive(Clone, Copy)]
pub struct FileApi {
    /// The hooked `CreateFileW`: `(name, access, share, security, disposition, flags, template)`.
    pub create_file_w: unsafe extern "system" fn(
        *const u16,
        u32,
        u32,
        *const c_void,
        u32,
        u32,
        *mut c_void,
    ) -> *mut c_void,
    /// The hooked `CloseHandle`, which releases a hooked file handle's lease.
    pub close_handle: unsafe extern "system" fn(*mut c_void) -> i32,
    /// The hooked `DeleteFileW`.
    pub delete_file_w: unsafe extern "system" fn(*const u16) -> i32,
    /// The hooked `GetFileAttributesExW` at `GetFileExInfoStandard`.
    pub get_file_attributes_ex_w: unsafe extern "system" fn(*const u16, i32, *mut c_void) -> i32,
    /// Whether this boot mounted a copy-on-write overlay rather than a read-only title tree. Informational: it records
    /// which boot published the table, for diagnostics and tests, and no entry point changes behaviour on it.
    pub overlay: bool,
}

static FILE_API: OnceLock<FileApi> = OnceLock::new();

/// Publishes the loader's file entry points. Returns `false`, keeping the first table, when one was already published:
/// a process hosts one boot's hooks.
pub fn publish_file_api(api: FileApi) -> bool {
    FILE_API.set(api).is_ok()
}

/// The published file entry points, or `None` before the loader publishes them.
pub fn file_api() -> Option<&'static FileApi> {
    FILE_API.get()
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

    #[test]
    fn publish_file_api_keeps_the_first_publication() {
        unsafe extern "system" fn create(
            _name: *const u16,
            _access: u32,
            _share: u32,
            _security: *const std::ffi::c_void,
            _disposition: u32,
            _flags: u32,
            _template: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void {
            std::ptr::null_mut()
        }
        unsafe extern "system" fn close(_handle: *mut std::ffi::c_void) -> i32 {
            0
        }
        unsafe extern "system" fn delete(_name: *const u16) -> i32 {
            0
        }
        unsafe extern "system" fn attributes(
            _name: *const u16,
            _level: i32,
            _info: *mut std::ffi::c_void,
        ) -> i32 {
            0
        }

        assert!(
            file_api().is_none(),
            "this test process has published no file API"
        );

        let first = FileApi {
            create_file_w: create,
            close_handle: close,
            delete_file_w: delete,
            get_file_attributes_ex_w: attributes,
            overlay: true,
        };
        assert!(publish_file_api(first), "the first publication is accepted");
        let second = FileApi {
            overlay: false,
            ..first
        };
        assert!(!publish_file_api(second), "a second publication is refused");

        let published = file_api().expect("the first API is published");
        assert!(published.overlay, "the first publication wins");
        assert_eq!(
            published.close_handle as usize, first.close_handle as usize,
            "the slot keeps the first function table"
        );
    }
}
