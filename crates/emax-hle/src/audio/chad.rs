//! The five `chad` exports: the DSP connection the title opens beside the APU coprocessor.
//!
//! [`XDspConnectWithMaximumStreamLimit`] boxes a [`Dsp`] and registers it under the box's address, which becomes the
//! handle. Every later entry point looks that address up in the process-wide registry, so a null or stale handle is
//! never dereferenced. The three blocks `XDspActivate` publishes are zeroed, emax-owned and distinct.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::{E_INVALIDARG, E_POINTER, first_call};

/// The blocks `XDspActivate` publishes: three distinct zeroed 256-byte allocations owned by the handle.
struct Dsp {
    blocks: [Box<[u8; 256]>; 3],
}

impl Dsp {
    fn new() -> Dsp {
        Dsp {
            blocks: [
                Box::new([0u8; 256]),
                Box::new([0u8; 256]),
                Box::new([0u8; 256]),
            ],
        }
    }
}

/// The live DSP connections, keyed by the boxed object's address: that address is the handle the title holds.
static DSPS: Mutex<Option<HashMap<usize, Box<Dsp>>>> = Mutex::new(None);

fn lock() -> MutexGuard<'static, Option<HashMap<usize, Box<Dsp>>>> {
    // Recovering a poisoned lock is sound: the registry is a plain address-to-owner map, and every entry point
    // only looks up the key it was given.
    DSPS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `f` on the DSP object `handle` names, under the registry lock.
fn with_dsp<T>(handle: *mut c_void, f: impl FnOnce(&Dsp) -> T) -> Option<T> {
    let registry = lock();
    let dsp = registry.as_ref()?.get(&(handle as usize))?;
    Some(f(dsp))
}

/// Connects to the DSP with a maximum stream limit and writes the connection handle.
///
/// # Safety
/// The `XDspConnectWithMaximumStreamLimit` ABI: `buffer` is null or a pointer the HLE never touches, the next four
/// arguments are integers the HLE ignores, and `handle` is null or a writable handle slot.
pub unsafe extern "system" fn XDspConnectWithMaximumStreamLimit(
    _buffer: *mut c_void,
    _a: u32,
    _b: u32,
    _max_streams: u32,
    _flags: u32,
    handle: *mut *mut c_void,
) -> i32 {
    first_call("XDspConnectWithMaximumStreamLimit");
    if handle.is_null() {
        return E_POINTER;
    }
    let dsp = Box::new(Dsp::new());
    let address = std::ptr::from_ref(&*dsp) as usize;
    lock().get_or_insert_with(HashMap::new).insert(address, dsp);
    // SAFETY: `handle` is non-null and writable for one pointer per the ABI; the null case returned above.
    unsafe { handle.write(address as *mut c_void) };
    0
}

/// Activates the DSP and points its three outputs at the connection's zeroed blocks.
///
/// # Safety
/// The `XDspActivate` ABI: `handle` is null or a live DSP handle, and `a`, `b` and `c` are null or writable pointer
/// slots. The handle is validated before the three slots are checked, and no slot is written unless all are valid.
pub unsafe extern "system" fn XDspActivate(
    handle: *mut c_void,
    a: *mut *mut c_void,
    b: *mut *mut c_void,
    c: *mut *mut c_void,
) -> i32 {
    first_call("XDspActivate");
    let pointers = {
        let mut registry = lock();
        let Some(dsp) = registry
            .as_mut()
            .and_then(|dsps| dsps.get_mut(&(handle as usize)))
        else {
            return E_INVALIDARG;
        };
        if a.is_null() || b.is_null() || c.is_null() {
            return E_POINTER;
        }
        [
            dsp.blocks[0].as_mut_ptr(),
            dsp.blocks[1].as_mut_ptr(),
            dsp.blocks[2].as_mut_ptr(),
        ]
    };
    // SAFETY: all three out-pointers are non-null and the ABI guarantees each is writable for one pointer. The
    // blocks are live allocations owned by the connection and are never read or written by the HLE.
    unsafe {
        a.write(pointers[0].cast());
        b.write(pointers[1].cast());
        c.write(pointers[2].cast());
    }
    0
}

/// Submits one DSP command; the call always answers 0.
///
/// The title's call sites do not show what the first argument is, so it is only looked up in the registry to report an
/// unknown value, never dereferenced. The other three arguments are never touched.
///
/// # Safety
/// The `XDspSubmitCommand` ABI: the HLE dereferences none of the four arguments; each is null or a pointer it never
/// reads or writes.
pub unsafe extern "system" fn XDspSubmitCommand(
    first: *mut c_void,
    _a: *mut c_void,
    _b: *mut c_void,
    _c: *mut c_void,
) -> i32 {
    first_call("XDspSubmitCommand");
    if with_dsp(first, |_| ()).is_none() {
        first_call("XDspSubmitCommand unknown handle");
    }
    0
}

/// Deactivates the DSP connection.
///
/// # Safety
/// The `XDspDeactivate` ABI: `handle` is null or a live DSP handle.
pub unsafe extern "system" fn XDspDeactivate(handle: *mut c_void) -> i32 {
    first_call("XDspDeactivate");
    with_dsp(handle, |_| 0).unwrap_or(E_INVALIDARG)
}

/// Disconnects from the DSP, dropping the connection and freeing its blocks.
///
/// # Safety
/// The `XDspDisconnect` ABI: `handle` is null or a live DSP handle.
pub unsafe extern "system" fn XDspDisconnect(handle: *mut c_void) -> i32 {
    first_call("XDspDisconnect");
    if handle.is_null() {
        return E_INVALIDARG;
    }
    let Some(_dsp) = lock()
        .as_mut()
        .and_then(|dsps| dsps.remove(&(handle as usize)))
    else {
        return E_INVALIDARG;
    };
    0
}

#[cfg(test)]
mod tests {
    // These tests share process-wide audio state (the heap, SHAPE, and the xapu and DSP registries); they need
    // nextest's process-per-test isolation, because plain `cargo test` interleaves them.
    use std::ffi::c_void;
    use std::ptr;

    use crate::audio::{E_INVALIDARG, E_POINTER};

    use super::{
        XDspActivate, XDspConnectWithMaximumStreamLimit, XDspDeactivate, XDspDisconnect,
        XDspSubmitCommand,
    };

    const BLOCK_LEN: usize = 256;

    fn connect() -> *mut c_void {
        let mut buffer = [0u8; 0x100];
        let mut handle = ptr::null_mut();
        // SAFETY: `buffer` is a readable block and `handle` is a writable out-pointer; the call ignores both
        // values.
        let result = unsafe {
            XDspConnectWithMaximumStreamLimit(
                buffer.as_mut_ptr().cast(),
                0,
                0,
                0x80,
                1,
                &mut handle,
            )
        };
        assert_eq!(result, 0, "connect");
        assert!(!handle.is_null(), "connect writes a handle");
        handle
    }

    fn activate(handle: *mut c_void) -> (i32, *mut c_void, *mut c_void, *mut c_void) {
        let mut a = ptr::null_mut();
        let mut b = ptr::null_mut();
        let mut c = ptr::null_mut();
        // SAFETY: all three out-pointers are valid and writable.
        let result = unsafe { XDspActivate(handle, &mut a, &mut b, &mut c) };
        (result, a, b, c)
    }

    fn submit(handle: *mut c_void) -> i32 {
        // SAFETY: `handle` is a value; the HLE ignores the argument block.
        unsafe { XDspSubmitCommand(handle, ptr::null_mut(), ptr::null_mut(), ptr::null_mut()) }
    }

    #[test]
    fn dsp_lifecycle() {
        let handle = connect();

        let (result, a, b, c) = activate(handle);
        assert_eq!(result, 0, "activate");
        assert!(!a.is_null() && !b.is_null() && !c.is_null());
        assert_ne!(a, b, "the three blocks are distinct");
        assert_ne!(a, c, "the three blocks are distinct");
        assert_ne!(b, c, "the three blocks are distinct");
        for (index, pointer) in [a, b, c].into_iter().enumerate() {
            // SAFETY: the pointer names a live 256-byte block owned by the handle.
            let block = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), BLOCK_LEN) };
            assert!(
                block.iter().all(|&byte| byte == 0),
                "block {index} starts zeroed"
            );
        }
        for (index, pointer) in [a, b, c].into_iter().enumerate() {
            let pattern = 0x5A + index as u8;
            // SAFETY: the pointer names a live 256-byte block owned by the handle.
            unsafe { ptr::write_bytes(pointer.cast::<u8>(), pattern, BLOCK_LEN) };
            // SAFETY: as above; the HLE never reads these bytes.
            let block = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), BLOCK_LEN) };
            assert!(
                block.iter().all(|&byte| byte == pattern),
                "block {index} is writable"
            );
        }

        assert_eq!(submit(handle), 0, "submit");
        // SAFETY: `handle` is live.
        assert_eq!(unsafe { XDspDeactivate(handle) }, 0, "deactivate");
        // SAFETY: `handle` is live and is disconnected once here.
        assert_eq!(unsafe { XDspDisconnect(handle) }, 0, "disconnect");

        assert_eq!(
            submit(handle),
            0,
            "submit succeeds whatever its first argument is"
        );
        // SAFETY: the stale handle value is only used as a registry key.
        assert_eq!(
            unsafe { XDspDeactivate(handle) },
            E_INVALIDARG,
            "a stale handle is unknown"
        );
        // SAFETY: the stale handle value is only used as a registry key.
        assert_eq!(
            unsafe { XDspDisconnect(handle) },
            E_INVALIDARG,
            "a stale handle is unknown"
        );
        assert_eq!(activate(handle).0, E_INVALIDARG);
    }

    #[test]
    fn dsp_submit_ignores_its_arguments() {
        assert_eq!(submit(ptr::null_mut()), 0, "a null first argument");
        assert_eq!(
            submit(0x1234_5678_usize as *mut c_void),
            0,
            "an unrecognised first argument"
        );
    }

    #[test]
    fn dsp_null_out_pointers() {
        let handle = connect();
        let sentinel = 0x1234_5678_usize as *mut c_void;
        let mut a = sentinel;
        let mut b = sentinel;
        let mut c = sentinel;

        // SAFETY: each call passes one null out-pointer (the invalid case) and two valid writable slots; the HLE
        // must validate all three before writing any.
        unsafe {
            assert_eq!(
                XDspActivate(handle, ptr::null_mut(), &mut b, &mut c),
                E_POINTER
            );
        }
        assert_eq!((b, c), (sentinel, sentinel), "no partial write");
        // SAFETY: as above.
        unsafe {
            assert_eq!(
                XDspActivate(handle, &mut a, ptr::null_mut(), &mut c),
                E_POINTER
            );
        }
        assert_eq!((a, c), (sentinel, sentinel), "no partial write");
        // SAFETY: as above.
        unsafe {
            assert_eq!(
                XDspActivate(handle, &mut a, &mut b, ptr::null_mut()),
                E_POINTER
            );
        }
        assert_eq!((a, b), (sentinel, sentinel), "no partial write");

        // The handle is validated before the out-pointers.
        // SAFETY: a null handle is the invalid case under test; every out-pointer is valid and must stay unwritten.
        unsafe {
            assert_eq!(
                XDspActivate(ptr::null_mut(), &mut a, &mut b, &mut c),
                E_INVALIDARG
            );
        }
        assert_eq!((a, b, c), (sentinel, sentinel, sentinel));
        // SAFETY: an unknown handle is the invalid case under test; every out-pointer is valid and must stay
        // unwritten.
        unsafe {
            assert_eq!(
                XDspActivate(
                    handle.cast::<u8>().wrapping_add(1).cast(),
                    &mut a,
                    &mut b,
                    &mut c
                ),
                E_INVALIDARG
            );
        }
        assert_eq!((a, b, c), (sentinel, sentinel, sentinel));

        // SAFETY: `handle` is live and is disconnected once here.
        assert_eq!(unsafe { XDspDisconnect(handle) }, 0);
    }
}
