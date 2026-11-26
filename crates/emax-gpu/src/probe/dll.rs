//! Loading tool DLLs (`dxil.dll`, `dxcompiler.dll`, `amd_ags_x64.dll`) for the shader probes.
//!
//! What is guaranteed: the DLL itself is loaded by absolute path from the directory of the
//! running exe, so a copy elsewhere (current directory, `PATH`) is never picked instead. It is
//! loaded with `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32`, so its own
//! static imports are resolved from the exe directory or System32 only. Error dialogs are
//! suppressed first, so a missing DLL is an ordinary `Err`, not a message box.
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

/// `name` placed next to `exe`. `None` when `name` is not a bare file name, so this can never
/// be used to reach a file outside the exe directory.
pub(crate) fn sibling_of(exe: &Path, name: &str) -> Option<PathBuf> {
    let bare = !name.is_empty() && !name.contains(['\\', '/', ':']) && name != "..";
    bare.then(|| exe.parent().map(|dir| dir.join(name)))
        .flatten()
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

/// A DLL loaded from the exe directory (see the module docs). It is never unloaded: the probe processes are short
/// lived, and COM objects created from the library must not outlive it.
pub(crate) struct Library {
    name: &'static str,
    module: HMODULE,
}

impl Library {
    pub(crate) fn load(name: &'static str) -> Result<Self, GpuError> {
        suppress_error_dialogs();
        let wrap = |e| GpuError::Library(name, e);
        let exe = current_exe_path().map_err(wrap)?;
        let path = sibling_of(&exe, name).ok_or_else(|| {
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
    fn a_bare_name_is_placed_next_to_the_exe() {
        let path = sibling_of(
            Path::new(r"C:\work\target\release\examples\probe.exe"),
            "a.dll",
        );
        assert_eq!(
            path,
            Some(PathBuf::from(r"C:\work\target\release\examples\a.dll"))
        );
    }

    #[test]
    fn names_that_could_leave_the_exe_directory_are_rejected() {
        let exe = Path::new(r"C:\work\probe.exe");
        for name in ["", "..", r"..\a.dll", "sub/a.dll", r"C:\a.dll", "c:a.dll"] {
            assert_eq!(sibling_of(exe, name), None, "{name:?}");
        }
    }

    #[test]
    fn a_missing_dll_is_a_library_error() {
        let Err(error) = Library::load("emax-no-such-library.dll") else {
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
