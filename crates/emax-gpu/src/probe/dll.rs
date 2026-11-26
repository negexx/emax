//! Loading tool DLLs (`dxil.dll`, `dxcompiler.dll`, `amd_ags_x64.dll`) for the shader probes.
//!
//! What is guaranteed: the DLL itself is loaded by absolute path from one directory, so a copy
//! elsewhere (current directory, `PATH`) is never picked instead. That directory is the one the
//! caller passes, which must be absolute (a relative one is an error, never resolved against the
//! current directory), or, when the caller passes none, the directory of the running exe. There
//! is no list of fallback directories. The DLL is loaded with
//! `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32`, so its own static imports
//! are resolved from that directory or System32 only. Error dialogs are suppressed first, so a
//! missing DLL is an ordinary `Err`, not a message box.
//!
//! What is not: a DLL that later loads another one by bare name (DXC does that for `dxil.dll`)
//! uses that library's own search. Callers that care load the second DLL themselves first,
//! through [`Library::load`]; Windows then reuses the module already in the process for the
//! later by-name request.

use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{PCSTR, PCWSTR};

use super::suppress_error_dialogs;
use crate::error::GpuError;

/// The longest exe path `GetModuleFileNameW` can return (the extended-length limit).
const MAX_EXE_PATH_UTF16: usize = 32_768;

/// `name` placed in `dir`. `None` when `name` is not a bare file name, so this can never be used
/// to reach a file outside `dir`, or when `dir` is not absolute, so the result never depends on
/// the current directory.
pub(crate) fn in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let bare = !name.is_empty() && !name.contains(['\\', '/', ':']) && name != "..";
    (bare && dir.is_absolute()).then(|| dir.join(name))
}

/// Path of the running exe, from `GetModuleFileNameW(None)`.
fn current_exe_path() -> windows::core::Result<PathBuf> {
    let mut buffer = vec![0u16; 1024];
    loop {
        // SAFETY: `buffer` is writable for its whole length, which is what the slice conveys;
        // a null module means the exe that started the process.
        let len = unsafe { GetModuleFileNameW(None, &mut buffer) } as usize;
        if len == 0 {
            return Err(windows::core::Error::from_thread());
        }
        if len < buffer.len() {
            return Ok(PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len])));
        }
        // A result equal to the buffer length means the path was truncated: grow and retry.
        if buffer.len() >= MAX_EXE_PATH_UTF16 {
            return Err(windows::core::Error::from_hresult(
                windows::core::HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0),
            ));
        }
        buffer.resize(buffer.len() * 2, 0);
    }
}

/// A DLL loaded from one pinned directory (see the module docs). It is never unloaded: the probe
/// processes are short lived, and COM objects created from the library must not outlive it.
pub(crate) struct Library {
    name: &'static str,
    module: HMODULE,
}

impl Library {
    /// Loads `name` from `dir`, which must be absolute; `None` means the directory of the
    /// running exe.
    pub(crate) fn load(dir: Option<&Path>, name: &'static str) -> Result<Self, GpuError> {
        suppress_error_dialogs();
        let wrap = |e| GpuError::Library(name, e);
        let path = match dir {
            Some(dir) => in_dir(dir, name),
            None => current_exe_path()
                .map_err(wrap)?
                .parent()
                .and_then(|exe_dir| in_dir(exe_dir, name)),
        }
        .ok_or_else(|| {
            wrap(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_INVALIDARG,
            ))
        })?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated wide string that outlives the call; the path is
        // absolute, as `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR` requires, and no file handle is
        // passed (it must be null).
        let module = unsafe {
            LoadLibraryExW(
                PCWSTR(wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map_err(wrap)?;
        Ok(Self { name, module })
    }

    /// Address of the export `symbol` (a NUL-terminated byte string).
    pub(crate) fn symbol(&self, symbol: &'static [u8]) -> Result<*const (), GpuError> {
        debug_assert_eq!(symbol.last(), Some(&0), "symbol must be NUL-terminated");
        // SAFETY: `self.module` is a live module handle (never freed) and `symbol` is a
        // NUL-terminated byte string.
        match unsafe { GetProcAddress(self.module, PCSTR(symbol.as_ptr())) } {
            Some(address) => Ok(address as *const ()),
            None => Err(GpuError::Library(
                self.name,
                windows::core::Error::from_thread(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_name_is_placed_in_the_given_absolute_directory() {
        let path = in_dir(Path::new(r"C:\work\target\sdks\probe-dlls"), "a.dll");
        assert_eq!(
            path,
            Some(PathBuf::from(r"C:\work\target\sdks\probe-dlls\a.dll"))
        );
    }

    #[test]
    fn names_that_could_leave_the_directory_are_rejected() {
        let dir = Path::new(r"C:\work\dlls");
        for name in ["", "..", r"..\a.dll", "sub/a.dll", r"C:\a.dll", "c:a.dll"] {
            assert_eq!(in_dir(dir, name), None, "{name:?}");
        }
    }

    #[test]
    fn a_relative_directory_is_never_resolved() {
        for dir in [r"dlls", r".\dlls", r"..\dlls", r"\dlls", r"C:dlls", ""] {
            assert_eq!(in_dir(Path::new(dir), "a.dll"), None, "{dir:?}");
        }
    }

    #[test]
    fn a_relative_directory_is_an_invalid_argument_error_not_a_search() {
        let Err(error) = Library::load(Some(Path::new("dlls")), "a.dll") else {
            panic!("a relative directory must not load anything");
        };
        let GpuError::Library("a.dll", inner) = error else {
            panic!("expected a library error naming the DLL");
        };
        assert_eq!(inner.code(), windows::Win32::Foundation::E_INVALIDARG);
    }

    #[test]
    fn a_missing_dll_in_an_explicit_directory_is_a_library_error() {
        let dir = std::env::temp_dir();
        let Err(error) = Library::load(Some(&dir), "emax-no-such-library.dll") else {
            panic!("a library that does not exist must not load");
        };
        assert!(matches!(
            error,
            GpuError::Library("emax-no-such-library.dll", _)
        ));
    }

    #[test]
    fn a_missing_dll_next_to_the_exe_is_a_library_error() {
        let Err(error) = Library::load(None, "emax-no-such-library.dll") else {
            panic!("a library that does not exist must not load");
        };
        assert!(matches!(
            error,
            GpuError::Library("emax-no-such-library.dll", _)
        ));
    }

    #[test]
    fn the_exe_path_is_absolute() {
        let exe = current_exe_path().expect("exe path");
        assert!(exe.is_absolute(), "{exe:?}");
    }
}
