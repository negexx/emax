//! High-level emulation of the console's audio hardware as a silent device.
//!
//! The title brings up the APU coprocessor during startup and treats every bring-up failure as fatal, so each entry
//! point answers the success its call sites require and produces no sound. The state is emax-owned and process-wide;
//! no title memory is touched. [`apu`] owns the APU address space, [`acphal`] the coprocessor interface and heap entry
//! points, [`xapu`] the shared buffer and result queue, and [`chad`] the DSP connection.
//!
//! No entry point may panic across its `extern "system"` boundary. Every body is panic-free rather than
//! `catch_unwind`-wrapped: it uses no `unwrap`/`expect`, and every lock recovers its state from poisoning, so an
//! internal failure becomes the documented `E_NOTIMPL` or failure HRESULT instead of an unwind into the title.
#![allow(non_snake_case)]

pub mod acphal;
pub mod apu;
pub mod chad;
pub mod xapu;

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

/// `E_NOTIMPL` (`winerror.h`): the entry point is not implemented.
pub(crate) const E_NOTIMPL: i32 = 0x8000_4001u32 as i32;

/// Reports the first call of `api` once and suppresses every later call's event, so a title's bring-up appears in the
/// log without a line per call.
fn first_call(api: &'static str) {
    // The APIs whose first call has been reported. Recovering a poisoned lock is sound: the set only grows and no
    // invariant depends on its contents.
    static SEEN: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);

    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    let seen = seen.get_or_insert_with(HashSet::new);
    if seen.insert(api) {
        tracing::info!(api, "console audio: first call");
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;

    use super::{acphal, chad, xapu};

    #[test]
    fn audio_entry_points_match_their_platform_abis() {
        // A function item coerces only to its exact signature, so this table pins every ABI the title calls.
        let _: unsafe extern "system" fn(*mut *mut c_void) -> i32 = acphal::AcpHalCreate;
        let _: unsafe extern "system" fn(*mut c_void) -> i32 = acphal::AcpHalAllocateShapeContexts;
        let _: unsafe extern "system" fn() -> i32 = acphal::AcpHalReleaseShapeContexts;
        let _: unsafe extern "system" fn(u32, u32) -> i32 = acphal::ApuCreateHeap;
        let _: unsafe extern "system" fn(*mut *mut c_void, *mut u32, u32, u32, u32) -> i32 =
            acphal::ApuAlloc;
        let _: unsafe extern "system" fn(*mut c_void) = acphal::ApuFree;
        let _: unsafe extern "system" fn(*const c_void, u32) -> i32 =
            acphal::ApuIsVirtualAddressValid;
        let _: unsafe extern "system" fn(*const c_void) -> u32 = acphal::ApuMapVirtualAddress;
        let _: unsafe extern "system" fn(u32) -> *mut c_void = acphal::ApuMapApuAddress;
        let _: unsafe extern "system" fn(*const c_void, *mut [u64; 2], *mut *mut c_void) -> i32 =
            xapu::XApuConnect;
        let _: unsafe extern "system" fn(*mut c_void, *const u32, u32) -> i32 =
            xapu::XApuEnqueueCommand;
        let _: unsafe extern "system" fn(*mut c_void, u32) -> u32 = xapu::XApuGetResultCount;
        let _: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = xapu::XApuDequeueResult;
        let _: unsafe extern "system" fn(*mut c_void) -> i32 = xapu::XApuDisconnect;
        let _: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, *mut *mut c_void) -> i32 =
            chad::XDspConnectWithMaximumStreamLimit;
        let _: unsafe extern "system" fn(
            *mut c_void,
            *mut *mut c_void,
            *mut *mut c_void,
            *mut *mut c_void,
        ) -> i32 = chad::XDspActivate;
        let _: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *mut c_void,
        ) -> i32 = chad::XDspSubmitCommand;
        let _: unsafe extern "system" fn(*mut c_void) -> i32 = chad::XDspDeactivate;
        let _: unsafe extern "system" fn(*mut c_void) -> i32 = chad::XDspDisconnect;
    }
}
