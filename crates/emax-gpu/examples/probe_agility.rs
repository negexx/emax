//! The Agility-runtime build of the probe runner: `probe.rs` plus the exports that make
//! `d3d12.dll` load `D3D12Core.dll` from `<exe dir>\D3D12\`.
//!
//! The exports are data symbols the D3D12 loader reads from the exe. Stable Rust does not export
//! statics from an executable, so the link directives travel in the object's `.drectve` section
//! and apply to this example only. `cargo xtask probe` stages `D3D12Core.dll` and
//! `d3d12SDKLayers.dll` into the `D3D12\` directory next to the built exe. Without them the
//! runtime does not fall back to the OS copy: device creation fails with
//! `DXGI_ERROR_SDK_COMPONENT_MISSING` (0x887E0003), which the example reports as
//! `Unsupported { reason: "Agility runtime not staged: ..." }`.
#![allow(non_upper_case_globals)]

#[path = "probe.rs"]
mod runner;

use emax_gpu::probe::{AGILITY_SDK_VERSION, RuntimeKind};

/// The Agility SDK version the exe asks for; the pinned package is `1.620.x`.
#[unsafe(no_mangle)]
pub static D3D12SDKVersion: u32 = AGILITY_SDK_VERSION;

/// Where to look for `D3D12Core.dll`, relative to the exe: `.\D3D12\`, NUL-terminated. The
/// loader reads a `const char*` from this symbol, so the static must itself be a pointer.
#[unsafe(no_mangle)]
pub static D3D12SDKPath: &[u8; 9] = b".\\D3D12\\\0";

const DIRECTIVES: &[u8] = b" /EXPORT:D3D12SDKVersion,DATA /EXPORT:D3D12SDKPath,DATA ";

#[unsafe(link_section = ".drectve")]
#[used]
static EXPORT_DIRECTIVES: [u8; DIRECTIVES.len()] = {
    let mut bytes = [0u8; DIRECTIVES.len()];
    let mut i = 0;
    while i < bytes.len() {
        bytes[i] = DIRECTIVES[i];
        i += 1;
    }
    bytes
};

fn main() -> std::process::ExitCode {
    runner::run_main(RuntimeKind::Agility)
}
