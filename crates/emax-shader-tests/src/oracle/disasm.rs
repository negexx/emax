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
    let compiler = hlsl::pinned_compiler()?;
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
    // SAFETY: the blob is live and its pointer is valid for `GetBufferSize` bytes until it is
    // released, which is after the copy below.
    let bytes = unsafe {
        std::slice::from_raw_parts(text.GetBufferPointer().cast::<u8>(), text.GetBufferSize())
    };
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

/// Replaces host-dependent text in a disassembly so a snapshot does not pin a checkout path or a
/// DXC version: an absolute `C:\...` path becomes `<path>` and a dotted `1.2.3.4` becomes
/// `<version>`.
pub fn redact(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut index = 0;
    while index < bytes.len() {
        let found = path_end(bytes, index)
            .map(|end| ("<path>", end))
            .or_else(|| version_end(bytes, index).map(|end| ("<version>", end)));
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

/// Where the dotted version starting at `index` ends, if one starts there. Requires three dots,
/// so instruction opcodes, immediate floats and register numbers are left alone.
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
    (dots >= 3 && bytes[end - 1].is_ascii_digit()).then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(redacted.contains("rawBufferLoad.i32(i32 139"), "{redacted}");
        assert!(redacted.contains("0.5"), "{redacted}");
    }
}
