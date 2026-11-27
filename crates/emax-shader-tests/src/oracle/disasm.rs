//! DXIL disassembly with the pinned DXC (`IDxcCompiler3::Disassemble`), for the snapshot tests
//! `.claude/rules/shader-compiler.md` requires. Test-only (ADR 0005): nothing on the shipping
//! path loads `dxcompiler.dll`.

use windows::Win32::Graphics::Direct3D::Dxc::{
    DXC_OUT_DISASSEMBLY, DxcBuffer, IDxcBlobEncoding, IDxcResult,
};

use crate::oracle::OracleError;
use crate::oracle::hlsl;

/// The pinned DXC's textual disassembly of a DXIL container.
pub fn disassemble(container: &[u8]) -> Result<String, OracleError> {
    // A missing or unloadable pinned DLL reaches us as a compile error; the disassembler did
    // not compile anything, so re-tag it.
    let compiler = hlsl::pinned_compiler().map_err(|error| match error {
        OracleError::Compile(message) => OracleError::Disassemble(message),
        other => other,
    })?;
    let buffer = DxcBuffer {
        Ptr: container.as_ptr().cast(),
        Size: container.len(),
        // A binary container: DXC reads the bytes themselves, not an encoded text.
        Encoding: 0,
    };
    // SAFETY: `buffer` points at `container`, which outlives the call, and names its full
    // length; the disassembler only reads those bytes. `Disassemble` accepts only `IDxcResult`
    // (or `IDxcOperationResult`) as its result type, which the windows 0.62 binding requests
    // from the type it is told to produce.
    let result: IDxcResult = unsafe { compiler.Disassemble(&buffer) }.map_err(|error| {
        OracleError::Disassemble(format!(
            "the pinned DXC could not disassemble the container: {error}"
        ))
    })?;
    let mut text: Option<IDxcBlobEncoding> = None;
    // SAFETY: `text` is a valid out slot for the disassembly blob; a null name pointer is
    // allowed by the API.
    unsafe { result.GetOutput(DXC_OUT_DISASSEMBLY, std::ptr::null_mut(), &mut text) }.map_err(
        |error| OracleError::Disassemble(format!("the disassembly output is unavailable: {error}")),
    )?;
    let text = text.ok_or_else(|| {
        OracleError::Disassemble("the pinned DXC returned no disassembly".to_owned())
    })?;
    // DXC terminates its text blob with a NUL. A snapshot keeps the text verbatim, and a NUL
    // would make it binary, which `cargo xtask policy` refuses to have in the tree. A zero-size
    // blob yields a pointer that need not be dereferenceable, which `blob_bytes` guards.
    // SAFETY: `text` is a live blob; both calls only read its fields.
    let (ptr, len) = unsafe { (text.GetBufferPointer().cast::<u8>(), text.GetBufferSize()) };
    let bytes = blob_bytes(ptr, len);
    Ok(String::from_utf8_lossy(&bytes)
        .trim_end_matches('\0')
        .to_owned())
}

/// A copy of the `len` bytes at `ptr`. A zero-length blob yields an empty vector without
/// dereferencing `ptr`, which the API does not promise is valid when the size is zero.
fn blob_bytes(ptr: *const u8, len: usize) -> Vec<u8> {
    if len == 0 {
        return Vec::new();
    }
    // SAFETY: the caller passes a live blob's buffer pointer, valid for `len` bytes until the
    // blob is released, which is after this copy.
    unsafe { std::slice::from_raw_parts(ptr, len).to_vec() }
}

/// The shortest hex run the policy scanner calls a possible key or hash (32 digits).
const HASH_RUN_MIN: usize = 32;

/// Replaces host-dependent text in a disassembly so a snapshot does not pin a checkout path, a
/// DXC version or a shader hash: an absolute `C:\...` path becomes `<path>`, a dotted version
/// such as `1.9.2609.5` or `1.9.2609` becomes `<version>`, and a run of 32 or more hex digits
/// (DXC's `; shader hash:` value) becomes `<masked>`.
pub fn redact(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut index = 0;
    while index < bytes.len() {
        let found = path_end(bytes, index)
            .map(|end| ("<path>", end))
            .or_else(|| version_end(bytes, index).map(|end| ("<version>", end)))
            .or_else(|| hash_end(bytes, index).map(|end| ("<masked>", end)));
        if let Some((replacement, end)) = found {
            out.push_str(&text[copied..index]);
            out.push_str(replacement);
            index = end;
            copied = end;
        } else {
            index += 1;
        }
    }
    out.push_str(&text[copied..]);
    // The scan masks every `X:\` run it sees; a leftover one means the text carries a host path
    // the snapshots must not pin.
    assert!(
        !out.contains(":\\"),
        "the redaction left an absolute path in the disassembly"
    );
    out
}

/// Where the absolute path starting at `index` ends, if one starts there.
fn path_end(bytes: &[u8], index: usize) -> Option<usize> {
    if !bytes.get(index)?.is_ascii_alphabetic() || *bytes.get(index + 1)? != b':' {
        return None;
    }
    if !matches!(bytes.get(index + 2), Some(b'\\' | b'/')) {
        return None;
    }
    let mut end = index + 2;
    while end < bytes.len() && !bytes[end].is_ascii_whitespace() && bytes[end] != b'"' {
        end += 1;
    }
    Some(end)
}

/// Where the dotted version starting at `index` ends, if one starts there. Requires two dots
/// (three components), so instruction opcodes, immediate floats (one dot) and register numbers
/// are left alone.
fn version_end(bytes: &[u8], index: usize) -> Option<usize> {
    if !bytes.get(index)?.is_ascii_digit() {
        return None;
    }
    if index > 0 && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'.') {
        return None;
    }
    let mut end = index;
    let mut dots = 0;
    while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
        if bytes[end] == b'.' {
            dots += 1;
        }
        end += 1;
    }
    (dots >= 2 && bytes[end - 1].is_ascii_digit()).then_some(end)
}

/// Where the hex run starting at `index` ends, if it carries at least `HASH_RUN_MIN` digits. A
/// single `_` between two digits stays inside the run, matching the policy scanner; a run that
/// starts inside another run is left to the position that starts it, so a long run is masked
/// once.
fn hash_end(bytes: &[u8], index: usize) -> Option<usize> {
    if !bytes.get(index)?.is_ascii_hexdigit() {
        return None;
    }
    if index > 0 && bytes[index - 1].is_ascii_hexdigit() {
        return None;
    }
    let mut end = index;
    let mut digits = 0;
    while end < bytes.len() {
        if bytes[end].is_ascii_hexdigit() {
            digits += 1;
            end += 1;
        } else if bytes[end] == b'_' && bytes.get(end + 1).is_some_and(u8::is_ascii_hexdigit) {
            end += 1;
        } else {
            break;
        }
    }
    (digits >= HASH_RUN_MIN).then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_length_blob_is_an_empty_copy() {
        // A zero-length blob's pointer need not be dereferenceable: the guard must not touch it.
        assert!(blob_bytes(std::ptr::null(), 0).is_empty());
        let bytes = b"disassembly\0";
        assert_eq!(blob_bytes(bytes.as_ptr(), bytes.len()), bytes.to_vec());
    }

    #[test]
    fn redaction_masks_paths_and_versions_and_keeps_opcodes() {
        let text = "; built from C:\\work\\emax\\target\\dxc.dll version 1.9.2609.5\n\
                    %1 = call i32 @dx.op.rawBufferLoad.i32(i32 139, i32 %2, i32 4)\n\
                    ; float 0.5 stays\n";

        let redacted = redact(text);

        assert!(redacted.contains("<path>"), "{redacted}");
        assert!(redacted.contains("<version>"), "{redacted}");
        assert!(!redacted.contains("C:\\work"), "{redacted}");
        assert!(!redacted.contains("1.9.2609.5"), "{redacted}");
        assert!(!redacted.contains(":\\"), "{redacted}");
        assert!(redacted.contains("rawBufferLoad.i32(i32 139"), "{redacted}");
        assert!(redacted.contains("0.5"), "{redacted}");
    }

    #[test]
    fn redaction_masks_a_two_dot_version_and_a_forward_slash_path() {
        let redacted = redact("; version 1.9.2609, built from D:/build/x.dll\n");

        assert!(redacted.contains("<version>"), "{redacted}");
        assert!(redacted.contains("<path>"), "{redacted}");
        assert!(!redacted.contains("1.9.2609"), "{redacted}");
        assert!(!redacted.contains("D:/build"), "{redacted}");
        assert!(!redacted.contains(":\\"), "{redacted}");
    }

    #[test]
    #[should_panic(expected = "left an absolute path")]
    fn redaction_refuses_a_path_it_cannot_mask() {
        let _ = redact("odd :\\ fragment that is not a drive path\n");
    }

    /// Any run of 32 or more hex digits, allowing a single `_` between digits, as the policy
    /// scanner counts them.
    fn has_long_hex_run(text: &str) -> bool {
        text.split(|character: char| !character.is_ascii_hexdigit() && character != '_')
            .any(|run| run.chars().filter(char::is_ascii_hexdigit).count() >= 32)
    }

    #[test]
    fn redaction_masks_the_shader_hash_and_keeps_the_line_shape() {
        // Built at run time: a 32-hex literal in this file is exactly what the policy refuses.
        let hash = "0123456789abcdef".repeat(2);
        let zeros = "0".repeat(32);
        let underscored = ["deadbeef"; 4].join("_");
        let text = format!(
            "; shader hash: {hash}\n; shader hash: {zeros}\n; key: {underscored}\n\
             ; Input signature:\n"
        );
        let redacted = redact(&text);

        assert!(redacted.contains("; shader hash: <masked>"), "{redacted}");
        assert!(redacted.contains("; key: <masked>"), "{redacted}");
        assert!(
            !has_long_hex_run(&redacted),
            "no 32-hex run may reach a snapshot: {redacted}"
        );
        assert!(!redacted.contains("0123456789abcdef"), "{redacted}");
        assert!(!redacted.contains(&underscored), "{redacted}");
        assert_eq!(
            redacted.lines().next(),
            Some("; shader hash: <masked>"),
            "the label and comment marker survive"
        );
        assert!(redacted.contains("; Input signature:"), "{redacted}");
    }
}
