//! The opt-in graphics-entry workload: two modes that drive the Series device-create import through the loader.
//!
//! Compiled only with the `graphics-fixture` feature and built by `cargo xtask gen-test-title` into
//! `target/test-titles/graphics`, so the baseline and overlay artifacts keep their import tables.
//!
//! `--emax-mode=graphics-entry` calls the known `d3d12_xs` name once and accepts only the loader stub's refusal
//! HRESULT with an untouched output slot. `--emax-mode=graphics-unknown` calls the test-only name that deliberately
//! has no production rule, so the loader's unresolved-import trap ends the process. Every other argument takes the
//! fixture's ordinary entry path, because the mode must be the token immediately after a standalone `--`.

use core::ffi::c_void;
use core::hint::black_box;
use core::ptr::null_mut;

use crate::{command_line, matches_at, next_argument};

// The named Series entry: Microsoft's Xbox GDK sample calls it with adapter, parameters, interface ID and output
// arguments and reads an HRESULT, and SDL 3.4.0 looks the same name up in `d3d12_xs.dll` with the same shape. The
// pointers are opaque here: this fixture asserts nothing about the SDK structures or the IID.
//
// The second name is synthetic and exists only for this project's tests. It is intentionally absent from the
// production rule table, so the loader's trap proves an unknown graphics import is still fatal.
#[link(name = "d3d12_xs", kind = "raw-dylib")]
unsafe extern "system" {
    // source: public GDK sample (microsoft/Xbox-GDK-Samples, DeviceResources.cpp) and SDL 3.4.0's Series lookup.
    fn D3D12XboxCreateDevice(
        adapter: *mut c_void,
        parameters: *const c_void,
        interface: *const c_void,
        device: *mut *mut c_void,
    ) -> i32;

    fn EmaxSyntheticUnknownGraphicsImport() -> u32;
}

/// The two modes this feature adds.
const ENTRY_MODE: &[u8] = b"--emax-mode=graphics-entry";
const UNKNOWN_MODE: &[u8] = b"--emax-mode=graphics-unknown";
/// The launcher's separator between its own arguments and the title's.
const SEPARATOR: &[u8] = b"--";

/// `E_NOTIMPL`, the low 32 bits the loader's returning diagnostic stub writes as the HRESULT.
const E_NOTIMPL: i32 = 0x8000_4001u32 as i32;
/// The known mode's success status, and its failure codes, all clear of every other fixture mode.
const ENTRY_STATUS: u32 = 0x55;
const HRESULT_MISMATCH: u32 = 0x56;
const OUTPUT_MUTATED: u32 = 0x57;
/// The unknown mode returned, so its import was not a trap.
const UNKNOWN_RETURNED: u32 = 0x58;

/// The fixture-local value the known mode's output slot points at. Only its identity and bytes are checked; it is
/// never used as a device.
const CANARY: u64 = 0xCAFE_F00D_DEAD_BEEF;
/// The widest single command-line argument this parser accepts, matching the fixture's other argument reader.
const TOKEN_UNITS: usize = 512;

/// Runs the mode this title argument selects, or `None` when neither graphics mode is named.
pub(crate) fn selected_mode() -> Option<u32> {
    let line = command_line();
    let mut at = after_executable(line);
    let mut token = [0u16; TOKEN_UNITS];
    while let Some(len) = next_argument(line, &mut at, &mut token) {
        if token_matches(&token[..len], SEPARATOR) {
            // Exactly the next token selects a mode: an extended spelling, a marker inside another argument, or an
            // absent token all fall through to the ordinary entry path.
            let len = next_argument(line, &mut at, &mut token)?;
            if token_matches(&token[..len], ENTRY_MODE) {
                return Some(entry_run());
            }
            if token_matches(&token[..len], UNKNOWN_MODE) {
                return Some(unknown_run());
            }
            return None;
        }
    }
    None
}

/// The offset just past the executable token. It is skipped without decoding it: a quoted executable ends at its
/// closing quote, and an unquoted one at the first space or tab.
fn after_executable(line: &[u16]) -> usize {
    let quote = u16::from(b'"');
    let mut at = 0usize;
    if line.first() == Some(&quote) {
        at += 1;
        while at < line.len() && line[at] != quote {
            at += 1;
        }
        if at < line.len() {
            at += 1;
        }
    } else {
        while at < line.len() && line[at] != u16::from(b' ') && line[at] != u16::from(b'\t') {
            at += 1;
        }
    }
    at
}

/// True when `token` is exactly `needle`: the length check rejects a longer argument that merely starts with it.
fn token_matches(token: &[u16], needle: &[u8]) -> bool {
    token.len() == needle.len() && matches_at(token, 0, needle)
}

/// One known-entry call with a null adapter, opaque local parameters and IID, and an output slot naming a live
/// canary. The status distinguishes a wrong HRESULT from an output the stub wrote.
fn entry_run() -> u32 {
    let parameters = 0u64;
    let interface = 0u64;
    let canary = CANARY;
    let canary_pointer = (&raw const canary).cast_mut().cast::<c_void>();
    let mut output = canary_pointer;
    // SAFETY: the declaration has the Xbox GDK's observed shape (four pointers, an `i32` return). The adapter is
    // null, `parameters` and `interface` are live locals the stub only reads, and `output` is a live local slot that
    // starts by naming the live `canary`.
    let hresult = unsafe {
        D3D12XboxCreateDevice(
            null_mut(),
            (&raw const parameters).cast::<c_void>(),
            (&raw const interface).cast::<c_void>(),
            &mut output,
        )
    };
    if hresult != E_NOTIMPL {
        return HRESULT_MISMATCH;
    }
    // SAFETY: `canary` is this frame's live local; its own address is valid for the read, and the volatile access
    // keeps the compiler from folding in the initial value the stub must leave alone.
    let canary_value = unsafe { core::ptr::read_volatile(&raw const canary) };
    if output != canary_pointer || canary_value != CANARY {
        return OUTPUT_MUTATED;
    }
    ENTRY_STATUS
}

/// One call to the test-only name with no production rule. The loader's trap ends the process instead of returning,
/// so a value here is the failure this mode reports.
fn unknown_run() -> u32 {
    // SAFETY: the declaration matches the loader's no-argument thunk shape. The binding is a trap, so this call does
    // not return unless the loader failed to trap the unresolved import.
    unsafe {
        black_box(EmaxSyntheticUnknownGraphicsImport());
    }
    UNKNOWN_RETURNED
}
