// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/emit/validator.rs @ 4c60466140f4. Changes: `dxil.dll` is loaded only from the pinned `target/sdks/dxc-<pin>/bin/x64` by absolute path (no environment variable, Windows SDK search or bare-name fallback), error dialogs are suppressed, and the GUIDs are compared as `Guid` values.

//! The DXIL validator in `dxil.dll` (`IDxcValidator`), for tests only (ADR 0005).
//!
//! Shipping DXIL carries the container hash we compute (`container::hash`); this module exists
//! to check emitted modules against the same validator D3D12 uses, from `crates/emax-shader-tests`
//! behind the `shader-oracle` feature. Nothing here is linked into a shipping crate.
//!
//! `dxil.dll` is loaded from the directory `cargo xtask fetch-sdks` unpacks (`target/sdks/
//! dxc-<pin>/bin/x64`) by absolute path, with `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR |
//! LOAD_LIBRARY_SEARCH_SYSTEM32` and error dialogs suppressed. There is no `PATH`, current
//! directory or Windows SDK fallback.

use std::ffi::c_void;
use std::fmt;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetErrorMode, THREAD_ERROR_MODE,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{PCSTR, PCWSTR};

type Hresult = i32;

/// Why the pinned validator could not give a verdict.
#[derive(Debug)]
pub enum ValidateError {
    /// `dxil.dll` or its validator object could not be loaded.
    Load(String),
    /// A call failed; `call` names it and `hr` is the failing HRESULT.
    Call { call: &'static str, hr: Hresult },
    /// The validator rejected the container; the text is its message.
    Rejected(String),
}

impl fmt::Display for ValidateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(message) => f.write_str(message),
            Self::Call { call, hr } => write!(f, "{call} failed: {hr:#x}"),
            Self::Rejected(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for ValidateError {}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Guid(u32, u16, u16, [u8; 8]);

const CLSID_DXC_VALIDATOR: Guid = Guid(
    0x8ca3_e215,
    0xf728,
    0x4cf3,
    [0x8c, 0xdd, 0x88, 0xaf, 0x91, 0x75, 0x87, 0xa1],
);
const IID_IDXC_VALIDATOR: Guid = Guid(
    0xa6e8_2bd2,
    0x1fd7,
    0x4826,
    [0x98, 0x11, 0x28, 0x57, 0xe7, 0x97, 0xf4, 0x9a],
);
/// `DxcValidatorFlags_InPlaceEdit`: sign the container we pass.
const IN_PLACE_EDIT: u32 = 1;

type CreateInstance =
    unsafe extern "system" fn(*const Guid, *const Guid, *mut *mut c_void) -> Hresult;

/// COM object: a pointer to a table of method pointers.
type Object = *mut *const usize;

unsafe fn method<F: Copy>(obj: Object, slot: usize) -> F {
    // SAFETY: the caller names a slot of the object's interface.
    unsafe { std::mem::transmute_copy(&*(*obj).add(slot)) }
}

unsafe fn release(obj: Object) {
    if !obj.is_null() {
        // SAFETY: slot 2 of every COM interface is Release.
        unsafe { method::<unsafe extern "system" fn(Object) -> u32>(obj, 2)(obj) };
    }
}

/// An `IDxcBlob` over our bytes: QueryInterface, AddRef, Release, GetBufferPointer,
/// GetBufferSize. Lives on the caller's stack.
#[repr(C)]
struct Blob {
    vtable: *const BlobVtable,
    data: *mut u8,
    len: usize,
}

/// IUnknown and IDxcBlob, as GUIDs.
const IUNKNOWN: Guid = Guid(0, 0, 0, [0, 0, 0, 0, 0xc0, 0, 0, 0x46]);
const IDXC_BLOB: Guid = Guid(
    0x8ba5_fb08,
    0x5195,
    0x40e2,
    [0xac, 0x58, 0x0d, 0x98, 0x9c, 0x3a, 0x01, 0x02],
);

unsafe extern "system" fn blob_qi(
    this: *mut Blob,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the validator passes valid pointers.
    unsafe {
        if *iid == IUNKNOWN || *iid == IDXC_BLOB {
            *out = this.cast();
            0
        } else {
            *out = std::ptr::null_mut();
            0x8000_4002_u32 as i32 // E_NOINTERFACE
        }
    }
}
unsafe extern "system" fn blob_ref(_: *mut Blob) -> u32 {
    1
}
unsafe extern "system" fn blob_ptr(this: *mut Blob) -> *mut u8 {
    // SAFETY: `this` is our blob.
    unsafe { (*this).data }
}
unsafe extern "system" fn blob_len(this: *mut Blob) -> usize {
    // SAFETY: `this` is our blob.
    unsafe { (*this).len }
}

#[repr(C)]
struct BlobVtable {
    qi: unsafe extern "system" fn(*mut Blob, *const Guid, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(*mut Blob) -> u32,
    release: unsafe extern "system" fn(*mut Blob) -> u32,
    ptr: unsafe extern "system" fn(*mut Blob) -> *mut u8,
    len: unsafe extern "system" fn(*mut Blob) -> usize,
}

static BLOB_VTABLE: BlobVtable = BlobVtable {
    qi: blob_qi,
    add_ref: blob_ref,
    release: blob_ref,
    ptr: blob_ptr,
    len: blob_len,
};

struct Validator {
    object: Object,
}

impl Validator {
    /// Loads `path`'s validator. `path` must be absolute.
    fn load(path: &Path) -> Result<Self, ValidateError> {
        let module = load_dll(path).map_err(ValidateError::Load)?;
        // SAFETY: `module` is a live module handle (never freed) and the name is a
        // NUL-terminated byte string.
        let create = unsafe { GetProcAddress(module, PCSTR(c"DxcCreateInstance".as_ptr().cast())) }
            .ok_or_else(|| {
                ValidateError::Load(format!("{} lacks DxcCreateInstance", path.display()))
            })?;
        // SAFETY: the export is `DxcCreateInstance` with the classic COM signature; the
        // function pointer is only called with valid GUID pointers and an out pointer.
        let create: CreateInstance = unsafe { std::mem::transmute(create) };
        let mut object = std::ptr::null_mut();
        // SAFETY: the GUIDs are static and `object` is a writable out pointer.
        let hr = unsafe { create(&CLSID_DXC_VALIDATOR, &IID_IDXC_VALIDATOR, &mut object) };
        if hr < 0 || object.is_null() {
            return Err(ValidateError::Call {
                call: "DxcCreateInstance(validator)",
                hr,
            });
        }
        Ok(Self {
            object: object.cast(),
        })
    }

    /// Validates `container` and signs it in place; the error if it is rejected.
    fn validate(&mut self, container: &mut [u8]) -> Result<(), ValidateError> {
        let mut blob = Blob {
            vtable: &BLOB_VTABLE,
            data: container.as_mut_ptr(),
            len: container.len(),
        };
        // SAFETY: IDxcValidator::Validate (slot 3) with our blob; then IDxcOperationResult
        // GetStatus (3) and GetErrorBuffer (5), and IDxcBlob GetBufferPointer (3) /
        // GetBufferSize (4).
        unsafe {
            let mut result: Object = std::ptr::null_mut();
            let validate: unsafe extern "system" fn(
                Object,
                *mut Blob,
                u32,
                *mut Object,
            ) -> Hresult = method(self.object, 3);
            let hr = validate(self.object, &mut blob, IN_PLACE_EDIT, &mut result);
            if hr < 0 || result.is_null() {
                return Err(ValidateError::Call {
                    call: "IDxcValidator::Validate",
                    hr,
                });
            }
            let mut status = 0;
            let get_status: unsafe extern "system" fn(Object, *mut Hresult) -> Hresult =
                method(result, 3);
            let status_hr = get_status(result, &mut status);
            if status_hr < 0 {
                release(result);
                return Err(ValidateError::Call {
                    call: "IDxcOperationResult::GetStatus",
                    hr: status_hr,
                });
            }
            let mut text = String::new();
            if status < 0 {
                let mut errors: Object = std::ptr::null_mut();
                let get_errors: unsafe extern "system" fn(Object, *mut Object) -> Hresult =
                    method(result, 5);
                if get_errors(result, &mut errors) >= 0 && !errors.is_null() {
                    let ptr: unsafe extern "system" fn(Object) -> *const u8 = method(errors, 3);
                    let len: unsafe extern "system" fn(Object) -> usize = method(errors, 4);
                    let bytes = std::slice::from_raw_parts(ptr(errors), len(errors));
                    text = String::from_utf8_lossy(bytes)
                        .trim_end_matches('\0')
                        .trim()
                        .into();
                    release(errors);
                }
                if text.is_empty() {
                    text = format!("rejected ({status:#x})");
                }
            }
            release(result);
            if status < 0 {
                Err(ValidateError::Rejected(text))
            } else {
                Ok(())
            }
        }
    }
}

impl Drop for Validator {
    fn drop(&mut self) {
        // SAFETY: we own one reference.
        unsafe { release(self.object) };
    }
}

/// Validates `container` with the pinned `dxil.dll` and returns the validator-signed copy. A
/// rejected container is the [`ValidateError::Rejected`] message.
pub fn validate(container: &[u8]) -> Result<Vec<u8>, ValidateError> {
    let path = pinned_dxil().map_err(ValidateError::Load)?;
    let mut validator = Validator::load(&path)?;
    // Validate signs the container in place; the caller keeps the signed copy.
    let mut owned = container.to_vec();
    validator.validate(&mut owned)?;
    Ok(owned)
}

/// The `dxil.dll` the `dxc` pin in `xtask/sdk-pins.txt` names.
fn pinned_dxil() -> Result<PathBuf, String> {
    let path = pinned_bin_dir()?.join("dxil.dll");
    if !path.is_file() {
        return Err(format!(
            "{} is missing; run `cargo xtask fetch-sdks`",
            path.display()
        ));
    }
    Ok(path)
}

/// The directory `cargo xtask fetch-sdks` unpacks the pinned DXC into, by absolute path.
pub(crate) fn pinned_bin_dir() -> Result<PathBuf, String> {
    let root = workspace_root()?;
    let pins = root.join("xtask/sdk-pins.txt");
    let text = std::fs::read_to_string(&pins)
        .map_err(|error| format!("cannot read {}: {error}", pins.display()))?;
    let version = text
        .lines()
        .find_map(|line| {
            let mut fields = line.split('\t');
            (fields.next() == Some("dxc"))
                .then(|| fields.next())
                .flatten()
        })
        .ok_or_else(|| format!("{} has no dxc pin", pins.display()))?;
    let dir = root
        .join("target/sdks")
        .join(format!("dxc-{version}"))
        .join("bin/x64");
    if !dir.is_dir() {
        return Err(format!(
            "{} is missing; run `cargo xtask fetch-sdks`",
            dir.display()
        ));
    }
    Ok(dir)
}

/// Loads `path` by absolute path with the pinned-load rules described in the module docs.
pub(crate) fn load_dll(path: &Path) -> Result<HMODULE, String> {
    if !path.is_absolute() {
        return Err(format!("{} is not an absolute path", path.display()));
    }
    suppress_error_dialogs();
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated wide string that outlives the call; the path is
    // absolute, as `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR` requires, and no file handle is passed
    // (it must be null).
    unsafe {
        LoadLibraryExW(
            PCWSTR(wide.as_ptr()),
            None,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }
    .map_err(|error| format!("cannot load {}: {error}", path.display()))
}

/// The workspace root, two directories above this crate's manifest.
fn workspace_root() -> Result<PathBuf, String> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(Path::to_path_buf)
        .ok_or_else(|| "this crate's manifest has no workspace root".to_owned())
}

fn suppress_error_dialogs() {
    // SAFETY: SetErrorMode takes a plain flags value and only changes this process's error
    // mode; the previous mode it returns is not needed.
    let _ = unsafe {
        SetErrorMode(THREAD_ERROR_MODE(
            SEM_FAILCRITICALERRORS.0 | SEM_NOOPENFILEERRORBOX.0,
        ))
    };
}

#[cfg(test)]
mod tests {
    use windows::Win32::Graphics::Direct3D::Dxc::IDxcBlob;
    use windows::core::Interface;

    use super::*;

    /// The blob we hand the validator must answer the GUID the pinned `dxil.dll` asks for;
    /// windows 0.62's binding names the canonical value.
    #[test]
    fn idxc_blob_guid_matches_the_windows_binding() {
        assert_eq!(
            Guid(IDXC_BLOB.0, IDXC_BLOB.1, IDXC_BLOB.2, IDXC_BLOB.3,),
            Guid(
                <IDxcBlob as Interface>::IID.data1,
                <IDxcBlob as Interface>::IID.data2,
                <IDxcBlob as Interface>::IID.data3,
                <IDxcBlob as Interface>::IID.data4,
            ),
        );
    }
}
