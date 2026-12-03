//! DXC as a probe tool: compiles HLSL source to a signed DXIL container.
//!
//! This exists only for the hardware probes (feature `probe-shaders`); DXC is never part of the
//! shipping path. Both `dxil.dll` (the validator that signs the output) and `dxcompiler.dll` must
//! be staged in the one directory [`compile`] is given (the exe directory when it is given none).
//!
//! `dxcompiler.dll` finds the validator by loading `dxil.dll` by bare name. To keep that off the
//! default search path, [`compile`] first loads `dxil.dll` itself from that directory (see
//! `dll`); Windows then hands the already-loaded module to DXC's later by-name request. That is
//! the guarantee: a missing `dxil.dll` is a [`GpuError::Library`] naming it, and the copy in the
//! given directory is the one in the process when DXC asks for it. Nothing here proves DXC would
//! not fall back to a search if the module were not loaded, because it always is.

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D::Dxc::{
    CLSID_DxcCompiler, CLSID_DxcUtils, DXC_CP_UTF8, DXC_OUT_ERRORS, DXC_OUT_OBJECT, DxcBuffer,
    IDxcBlob, IDxcBlobUtf8, IDxcCompiler3, IDxcIncludeHandler, IDxcResult, IDxcUtils,
};
use windows::core::{GUID, HRESULT, Interface, PCWSTR};

use super::dll::Library;
use crate::error::GpuError;

const DXC_DLL: &str = "dxcompiler.dll";
const DXIL_DLL: &str = "dxil.dll";
const NO_LOG: &str = "compilation failed and the compiler gave no log";

/// # Safety
/// `ptr` is null or points at `len` readable bytes. The returned slice is valid for `'a`, and
/// `'a` must not outlive the blob that owns `ptr`.
pub(crate) unsafe fn blob_slice<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the caller guarantees `ptr` points at `len` readable bytes that stay valid for
    // `'a`.
    unsafe { std::slice::from_raw_parts(ptr, len) }
}

/// The blob's bytes; empty when DXC returned no buffer.
fn blob_bytes(blob: &IDxcBlob) -> &[u8] {
    // SAFETY: `blob` is live for the borrow, and its buffer pointer is valid for
    // `GetBufferSize` bytes for at least that long, which bounds the returned slice.
    unsafe { blob_slice(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) }
}

/// The UTF-8 blob's bytes; empty when DXC returned no string.
fn blob_utf8_bytes(blob: &IDxcBlobUtf8) -> &[u8] {
    // SAFETY: `blob` is live for the borrow, and its string pointer is valid for
    // `GetStringLength` bytes for at least that long, which bounds the returned slice.
    unsafe { blob_slice(blob.GetStringPointer().0, blob.GetStringLength()) }
}

type CreateInstanceFn =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;

/// The command line DXC gets, in order: entry, profile, strictness, include dirs, defines.
/// `-Ges` is required by the AMD intrinsics header and harmless otherwise.
pub(crate) fn build_arguments(
    entry: &str,
    profile: &str,
    defines: &[(&str, &str)],
    include_dirs: &[PathBuf],
) -> Vec<String> {
    let mut arguments = vec![
        "-E".to_owned(),
        entry.to_owned(),
        "-T".to_owned(),
        profile.to_owned(),
        "-Ges".to_owned(),
    ];
    for dir in include_dirs {
        arguments.push("-I".to_owned());
        arguments.push(dir.to_string_lossy().into_owned());
    }
    for (name, value) in defines {
        arguments.push("-D".to_owned());
        arguments.push(if value.is_empty() {
            (*name).to_owned()
        } else {
            format!("{name}={value}")
        });
    }
    arguments
}

fn create<T: Interface>(create_instance: CreateInstanceFn, class: &GUID) -> Result<T, GpuError> {
    let wrap = |e| GpuError::Library(DXC_DLL, e);
    let mut raw: *mut c_void = std::ptr::null_mut();
    // SAFETY: `create_instance` is DxcCreateInstance (checked at load); the class id and the
    // interface id are valid for the call and `raw` is a valid out slot.
    unsafe { create_instance(class, &T::IID, &mut raw) }
        .ok()
        .map_err(wrap)?;
    if raw.is_null() {
        return Err(wrap(windows::core::Error::from_hresult(E_POINTER)));
    }
    // SAFETY: DxcCreateInstance succeeded and returned a non-null pointer to an interface of
    // type `T` (the IID requested) holding one reference, which the wrapper now owns.
    Ok(unsafe { T::from_raw(raw) })
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Compiles `source` for `entry` and `profile` (for example `cs_6_6`) and returns the DXIL
/// container bytes. A compile error carries DXC's own log text. `dll_dir` is the absolute
/// directory holding both DLLs, or `None` for the exe directory.
pub(crate) fn compile(
    source: &str,
    entry: &str,
    profile: &str,
    defines: &[(&str, &str)],
    include_dirs: &[PathBuf],
    dll_dir: Option<&Path>,
) -> Result<Vec<u8>, GpuError> {
    // Pinned first, and never unloaded; see the module docs.
    let _validator = Library::load(dll_dir, DXIL_DLL)?;
    let library = Library::load(dll_dir, DXC_DLL)?;
    let address = library.symbol(b"DxcCreateInstance\0")?;
    // SAFETY: `DxcCreateInstance` has exactly this prototype (dxcapi.h `DxcCreateInstanceProc`),
    // and `extern "system"` is the x64 calling convention of the export.
    let create_instance = unsafe { std::mem::transmute::<*const (), CreateInstanceFn>(address) };

    let compiler: IDxcCompiler3 = create(create_instance, &CLSID_DxcCompiler)?;
    let utils: IDxcUtils = create(create_instance, &CLSID_DxcUtils)?;
    // SAFETY: `utils` is live; the call only creates a new include handler object.
    let includes: IDxcIncludeHandler = unsafe { utils.CreateDefaultIncludeHandler() }
        .map_err(|e| GpuError::ShaderCompile(format!("include handler: {e}")))?;

    let arguments: Vec<Vec<u16>> = build_arguments(entry, profile, defines, include_dirs)
        .iter()
        .map(|argument| wide(argument))
        .collect();
    let pointers: Vec<PCWSTR> = arguments.iter().map(|a| PCWSTR(a.as_ptr())).collect();
    let buffer = DxcBuffer {
        Ptr: source.as_ptr().cast(),
        Size: source.len(),
        Encoding: DXC_CP_UTF8.0,
    };
    // SAFETY: `buffer` points at `source`, which outlives the call; every argument is a
    // NUL-terminated wide string kept alive by `arguments`; the include handler is live.
    let result: IDxcResult = unsafe { compiler.Compile(&buffer, Some(&pointers), &includes) }
        .map_err(|e| GpuError::ShaderCompile(format!("compiler call failed: {e}")))?;

    // SAFETY: `result` is a live IDxcResult; GetStatus only reads its state.
    let status = unsafe { result.GetStatus() }
        .map_err(|e| GpuError::ShaderCompile(format!("status unavailable: {e}")))?;
    if status.is_err() {
        return Err(GpuError::ShaderCompile(error_log(&result)));
    }
    let mut object: Option<IDxcBlob> = None;
    // SAFETY: `object` is a valid out slot for the IDxcBlob interface; a null name pointer is
    // allowed by the API.
    unsafe { result.GetOutput(DXC_OUT_OBJECT, std::ptr::null_mut(), &mut object) }
        .map_err(|e| GpuError::ShaderCompile(format!("no object output: {e}")))?;
    let object =
        object.ok_or_else(|| GpuError::ShaderCompile("compiler returned no object".to_owned()))?;
    Ok(blob_bytes(&object).to_vec())
}

/// `Unsupported` reason for a missing or unusable tool DLL: its name and the HRESULT, no path.
pub(crate) fn library_reason(error: &GpuError) -> String {
    let name = match error {
        GpuError::Library(name, _) => name,
        _ => "a shader tool DLL",
    };
    format!(
        "{name} could not be used (hresult {})",
        super::hresult_hex(error.hresult())
    )
}

fn error_log(result: &IDxcResult) -> String {
    let mut errors: Option<IDxcBlobUtf8> = None;
    // SAFETY: `errors` is a valid out slot for IDxcBlobUtf8; a null name pointer is allowed.
    let fetched = unsafe { result.GetOutput(DXC_OUT_ERRORS, std::ptr::null_mut(), &mut errors) };
    match (fetched, errors) {
        (Ok(()), Some(blob)) => strip_paths(String::from_utf8_lossy(blob_utf8_bytes(&blob)).trim()),
        _ => NO_LOG.to_owned(),
    }
}

/// If an absolute path starts at byte `at` of `text` (a drive, `C:\` or `C:/`, or the extended
/// prefix `\\?\` followed by a drive), the byte index where its body begins.
fn path_start(text: &str, at: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let rest = &bytes[at..];
    let is_drive = |b: &[u8]| {
        b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
    };
    if rest.starts_with(b"\\\\?\\") {
        return is_drive(&rest[4..]).then_some(at + 7);
    }
    let after_word = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
    (is_drive(rest) && after_word).then_some(at + 3)
}

/// Replaces every absolute path in `log` (`X:\...`, `X:/...` or `\\?\X:\...`) by `<path>\`
/// followed by the file name, so a compiler log never carries a user name or a directory.
///
/// A path is taken to run to the end of the line, to the next path, or to the point where
/// `:<digit>` (a line number) begins; everything up to its last separator is replaced. Text
/// after the file name that contains a separator is cut too, which over-redacts and is safe.
pub(crate) fn strip_paths(log: &str) -> String {
    let bytes = log.as_bytes();
    let mut out = String::with_capacity(log.len());
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        let Some(body) = path_start(log, at) else {
            at += 1;
            continue;
        };
        let mut end = body;
        while end < bytes.len() {
            let ends_line = matches!(bytes[end], b'\n' | b'\r');
            let line_number =
                bytes[end] == b':' && bytes.get(end + 1).is_some_and(u8::is_ascii_digit);
            if ends_line || line_number || path_start(log, end).is_some() {
                break;
            }
            end += 1;
        }
        let name_start = log[body..end]
            .rfind(['\\', '/'])
            .map_or(body, |index| body + index + 1);
        out.push_str(&log[copied..at]);
        out.push_str("<path>\\");
        copied = name_start;
        at = end.max(at + 1);
    }
    out.push_str(&log[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::super::context::test_tool_dirs;
    use super::*;

    const TRIVIAL: &str = "RWByteAddressBuffer o : register(u0);\n\
        [numthreads(1,1,1)] void main() { o.Store(0, 42u); }\n";

    #[test]
    fn a_null_or_zero_length_blob_pointer_is_an_empty_slice() {
        // SAFETY: a null pointer or a zero length is never dereferenced, and the dangling
        // pointer is only paired with a zero length.
        unsafe {
            assert!(blob_slice(std::ptr::null(), 0).is_empty());
            assert!(blob_slice(std::ptr::null(), 4).is_empty());
            assert!(blob_slice(std::ptr::NonNull::<u8>::dangling().as_ptr(), 0).is_empty());
        }
    }

    #[test]
    fn a_non_empty_blob_pointer_returns_its_bytes() {
        let bytes = [0x11, 0x22, 0x33];
        // SAFETY: `bytes` is a live local array, and the returned slice is not used past it.
        let slice = unsafe { blob_slice(bytes.as_ptr(), bytes.len()) };
        assert_eq!(slice, &bytes);
    }

    #[test]
    fn arguments_put_entry_profile_includes_then_defines() {
        let arguments = build_arguments(
            "main",
            "cs_6_6",
            &[("A", "1"), ("FLAG", "")],
            &[PathBuf::from(r"C:\inc")],
        );
        assert_eq!(
            arguments,
            [
                "-E", "main", "-T", "cs_6_6", "-Ges", "-I", r"C:\inc", "-D", "A=1", "-D", "FLAG"
            ]
        );
    }

    /// `compile` with the DLL directory the test setup stages into.
    fn compile_staged(source: &str) -> Result<Vec<u8>, GpuError> {
        let dirs = test_tool_dirs();
        compile(source, "main", "cs_6_0", &[], &[], dirs.dlls.as_deref())
    }

    #[test]
    #[ignore = "needs fetch-sdks and cargo xtask probe --stage-tests"]
    fn dxc_compiles_a_trivial_compute_shader() {
        let dxil = compile_staged(TRIVIAL).expect("compile");
        assert_eq!(&dxil[..4], b"DXBC", "a DXIL container starts with DXBC");
    }

    #[test]
    #[ignore = "needs fetch-sdks and cargo xtask probe --stage-tests"]
    fn dxc_reports_a_syntax_error_with_the_compiler_log() {
        let Err(GpuError::ShaderCompile(log)) = compile_staged("this is not hlsl") else {
            panic!("invalid HLSL must not compile");
        };
        assert!(log.contains("error"), "{log}");
    }

    fn staged(name: &str) -> bool {
        test_tool_dirs()
            .dlls
            .and_then(|dir| super::super::dll::in_dir(&dir, name))
            .is_some_and(|path| path.exists())
    }

    #[test]
    fn a_missing_dxil_dll_is_a_library_error_named_dxil_before_the_compiler_is_loaded() {
        // dxil.dll is pinned first, so even with dxcompiler.dll absent the error names dxil.dll.
        if staged(DXIL_DLL) {
            return;
        }
        assert!(matches!(
            compile_staged(TRIVIAL),
            Err(GpuError::Library(DXIL_DLL, _))
        ));
    }

    #[test]
    fn a_missing_compiler_dll_is_a_library_error() {
        // Needs dxil.dll present and dxcompiler.dll absent, which no normal layout has; skip
        // unless the staging directory happens to look like that.
        if !staged(DXIL_DLL) || staged(DXC_DLL) {
            return;
        }
        assert!(matches!(
            compile_staged(TRIVIAL),
            Err(GpuError::Library(DXC_DLL, _))
        ));
    }

    #[test]
    fn a_relative_dll_directory_is_rejected_before_anything_is_loaded() {
        let Err(GpuError::Library(DXIL_DLL, error)) = compile(
            TRIVIAL,
            "main",
            "cs_6_0",
            &[],
            &[],
            Some(std::path::Path::new("probe-dlls")),
        ) else {
            panic!("a relative directory must be an error naming dxil.dll");
        };
        assert_eq!(error.code(), windows::Win32::Foundation::E_INVALIDARG);
    }

    #[test]
    #[ignore = "needs fetch-sdks and cargo xtask probe --stage-tests"]
    fn dxc_empty_source_is_a_compile_error_with_a_log() {
        let Err(GpuError::ShaderCompile(log)) = compile_staged("") else {
            panic!("an empty source must not compile");
        };
        let branch = if log == NO_LOG {
            "no error blob"
        } else if log.is_empty() {
            "present but empty error blob"
        } else {
            "non-empty error log"
        };
        let _ = writeln!(std::io::stderr(), "dxc empty source: {branch}");
        assert!(
            !log.is_empty(),
            "DXC returned a live error blob with an empty buffer: the compile error carries no log"
        );
    }

    #[test]
    fn a_library_reason_names_the_dll_and_no_path() {
        let error = GpuError::Library(
            DXIL_DLL,
            windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL),
        );
        assert_eq!(
            library_reason(&error),
            "dxil.dll could not be used (hresult 0x80004005)"
        );
    }

    #[test]
    fn drive_paths_in_a_log_are_reduced_to_the_file_name() {
        assert_eq!(
            strip_paths("C:\\Users\\someone\\proj\\t.hlsl:3:5: error: bad"),
            "<path>\\t.hlsl:3:5: error: bad"
        );
        assert_eq!(
            strip_paths("see C:/Users/someone/proj/t.hlsl:3:5"),
            "see <path>\\t.hlsl:3:5"
        );
    }

    #[test]
    fn extended_length_paths_are_reduced_too() {
        assert_eq!(
            strip_paths("\\\\?\\C:\\Users\\someone\\inc\\a.hlsl:1:1: error"),
            "<path>\\a.hlsl:1:1: error"
        );
    }

    #[test]
    fn quoted_paths_with_spaces_do_not_leak_their_directories() {
        assert_eq!(
            strip_paths("couldn't open 'C:\\Program Files\\Some One\\inc.hlsl' for reading"),
            "couldn't open '<path>\\inc.hlsl' for reading"
        );
    }

    #[test]
    fn several_paths_on_one_line_are_each_reduced() {
        assert_eq!(
            strip_paths("C:\\a\\x.hlsl includes D:\\b\\c\\y.hlsl"),
            "<path>\\x.hlsl includes <path>\\y.hlsl"
        );
    }

    #[test]
    fn text_without_paths_is_unchanged() {
        let log = "hlsl.hlsl:1:2: error: attribute is valid only on functions\n[WaveSize(64)]\n ^";
        assert_eq!(strip_paths(log), log);
    }
}
