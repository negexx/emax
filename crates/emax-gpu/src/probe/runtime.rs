//! Which D3D12 runtime this process actually loaded.
//!
//! The OS runtime loads `D3D12Core.dll` from the system directory. An exe that exports
//! `D3D12SDKVersion` and `D3D12SDKPath` makes `d3d12.dll` load the Agility copy from the exe's
//! `D3D12\` subdirectory instead, if it is staged there. Exporting the symbols is not proof, so
//! the label comes from where the module really came from.

use std::path::Path;

use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows::core::w;

/// `D3D12SDKVersion` the Agility example exports; it must match the pinned package below.
pub const AGILITY_SDK_VERSION: u32 = 620;

/// Version of the pinned Agility package (`xtask/sdk-pins.txt`) that `AGILITY_SDK_VERSION`
/// belongs to.
pub const AGILITY_PACKAGE_VERSION: &str = "1.620.2";

/// Where, relative to the exe, the Agility runtime is staged. Also the `D3D12SDKPath` value.
pub const AGILITY_SUBDIR: &str = "D3D12";

fn normalised(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\").to_lowercase();
    text.trim_start_matches("\\\\?\\")
        .trim_end_matches('\\')
        .to_owned()
}

/// Whether `a` and `b` name the same directory: by canonical path when both exist, which
/// resolves `..`, links and case, else by normalised text.
fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => normalised(a) == normalised(b),
    }
}

/// `"agility <package> (SDKVersion <n>)"` if `core_path`, the loaded `D3D12Core.dll`, sits in
/// `<exe_dir>/D3D12`; `"os"` if it is loaded from anywhere else; `"unknown"` if it is not loaded
/// or its path could not be read. Never contains a path.
pub(crate) fn runtime_label(exe_dir: &Path, core_path: Option<&Path>) -> String {
    let Some(core_dir) = core_path.and_then(Path::parent) else {
        return "unknown".to_owned();
    };
    if same_dir(core_dir, &exe_dir.join(AGILITY_SUBDIR)) {
        format!("agility {AGILITY_PACKAGE_VERSION} (SDKVersion {AGILITY_SDK_VERSION})")
    } else {
        "os".to_owned()
    }
}

fn loaded_core_path() -> Option<std::path::PathBuf> {
    // SAFETY: the module name is a static NUL-terminated wide string; GetModuleHandleW does not
    // take a reference on the module, which is only used for the next call.
    let module = unsafe { GetModuleHandleW(w!("D3D12Core.dll")) }.ok()?;
    let mut buffer = [0u16; 1024];
    // SAFETY: `buffer` is writable for its whole length, which is what the slice conveys.
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buffer) } as usize;
    // A result equal to the buffer length means the path was truncated.
    (len > 0 && len < buffer.len()).then(|| String::from_utf16_lossy(&buffer[..len]).into())
}

/// The runtime this process is using, as reported in `MachineInfo::runtime`: `"os"`, the
/// Agility label, or `"unknown"` if `D3D12Core.dll` is not loaded or the lookup failed. Call it
/// after a device exists: `D3D12Core.dll` is loaded lazily.
pub fn loaded_runtime() -> String {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    match exe_dir {
        Some(dir) => runtime_label(&dir, loaded_core_path().as_deref()),
        None => "unknown".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGILITY: &str = "agility 1.620.2 (SDKVersion 620)";

    #[test]
    fn core_in_the_exe_subdirectory_is_the_agility_runtime() {
        let label = runtime_label(
            Path::new(r"C:\work\target\release\examples"),
            Some(Path::new(
                r"C:\work\target\release\examples\D3D12\D3D12Core.dll",
            )),
        );
        assert_eq!(label, AGILITY);
    }

    #[test]
    fn the_comparison_ignores_case_separators_and_the_extended_prefix() {
        let label = runtime_label(
            Path::new("C:/Work/Examples"),
            Some(Path::new(r"\\?\c:\work\examples\d3d12\D3D12Core.dll")),
        );
        assert_eq!(label, AGILITY);
    }

    #[test]
    fn core_from_the_system_directory_is_the_os_runtime() {
        let label = runtime_label(
            Path::new(r"C:\work\examples"),
            Some(Path::new(r"C:\Windows\System32\D3D12Core.dll")),
        );
        assert_eq!(label, "os");
    }

    #[test]
    fn a_core_in_a_sibling_directory_is_not_agility() {
        let label = runtime_label(
            Path::new(r"C:\work\examples"),
            Some(Path::new(r"C:\work\examples\D3D12x\D3D12Core.dll")),
        );
        assert_eq!(label, "os");
    }

    #[test]
    fn no_loaded_core_is_reported_as_unknown() {
        assert_eq!(runtime_label(Path::new(r"C:\work"), None), "unknown");
    }

    #[test]
    fn real_directories_are_compared_after_canonicalisation() {
        let root = std::env::temp_dir().join(format!("emax_runtime_{}", std::process::id()));
        let staged = root.join("exe").join(AGILITY_SUBDIR);
        std::fs::create_dir_all(&staged).expect("create staged dir");
        let core = staged.join("D3D12Core.dll");
        std::fs::write(&core, b"").expect("create stand-in dll");
        let roundabout_exe_dir = root.join("exe").join("..").join("exe");

        let label = runtime_label(&roundabout_exe_dir, Some(&core));
        std::fs::remove_dir_all(&root).expect("clean up");
        assert_eq!(label, AGILITY);
    }

    #[test]
    fn the_label_never_contains_a_path() {
        let label = runtime_label(
            Path::new(r"C:\Users\someone\proj"),
            Some(Path::new(r"C:\Users\someone\proj\D3D12\D3D12Core.dll")),
        );
        assert!(!label.contains("someone") && !label.contains('\\'));
    }
}
