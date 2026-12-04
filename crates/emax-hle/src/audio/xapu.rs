//! The five `xapu` exports: the shared audio buffer and the coprocessor result queue.
//!
//! [`XApuConnect`] boxes a [`Connection`] and registers it under the box's address, which becomes the handle. Every
//! later entry point looks that address up in the process-wide registry, so a null or stale handle is never
//! dereferenced. The buffer is emax-owned and zeroed, and the result queue answers the open/close handshake the
//! title waits on.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::apu::Region;
use super::{E_FAIL, E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, S_OK, first_call, first_value};

/// The zeroed shared buffer the title's 256-slot free list requires: a 0x14000-byte prefix and 256 slots of
/// 0x1E00 bytes.
const BUFFER_LEN: usize = 0x14000 + 256 * 0x1E00;

/// The most results one connection queues; past this the enqueue is counted and dropped.
const RESULT_CAP: usize = 4_096;

/// One live connection: the shared buffer and the outstanding open/close results.
struct Connection {
    buffer: Region,
    results: Mutex<VecDeque<[u32; 2]>>,
}

impl Connection {
    fn new() -> Option<Box<Connection>> {
        let buffer = Region::allocate(BUFFER_LEN, 0)?;
        Some(Box::new(Connection {
            buffer,
            results: Mutex::new(VecDeque::new()),
        }))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.buffer.free();
    }
}

/// The live connections, keyed by the boxed object's address: that address is the handle the title holds.
static CONNECTIONS: Mutex<Option<HashMap<usize, Box<Connection>>>> = Mutex::new(None);

fn lock() -> MutexGuard<'static, Option<HashMap<usize, Box<Connection>>>> {
    // Recovering a poisoned lock is sound: the registry is a plain address-to-owner map, and every entry point
    // only looks up the key it was given.
    CONNECTIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `f` on the connection `handle` names, under the registry lock.
fn with_connection<T>(handle: *mut c_void, f: impl FnOnce(&Connection) -> T) -> Option<T> {
    let registry = lock();
    let connection = registry.as_ref()?.get(&(handle as usize))?;
    Some(f(connection))
}

/// Connects to the coprocessor: allocates the shared buffer, publishes its base and size, and writes the handle.
///
/// # Safety
/// The `XApuConnect` ABI: `config` may be any value and is never read, `out` is null or a writable 16-byte block,
/// and `handle` is null or a writable handle slot.
pub unsafe extern "system" fn XApuConnect(
    config: *const c_void,
    out: *mut [u64; 2],
    handle: *mut *mut c_void,
) -> i32 {
    first_call("XApuConnect");
    let _ = config;
    if out.is_null() || handle.is_null() {
        return E_POINTER;
    }
    let Some(connection) = Connection::new() else {
        return E_OUTOFMEMORY;
    };
    let address = std::ptr::from_ref(&*connection) as usize;
    let base = connection.buffer.va as u64;
    let size = connection.buffer.len as u64;
    lock()
        .get_or_insert_with(HashMap::new)
        .insert(address, connection);
    // SAFETY: `out` and `handle` are non-null and writable for one array and one pointer per the ABI; the null
    // cases returned above.
    unsafe {
        out.write([base, size]);
        handle.write(address as *mut c_void);
    }
    S_OK
}

/// Queues the result a command produces: one `{type, slot}` result for command types 1 and 2, nothing otherwise.
///
/// # Safety
/// The `XApuEnqueueCommand` ABI: `handle` is null or a live connection handle, `command` is null or a readable
/// command block whose first 8 bytes hold the type and slot, and `flags` is an integer.
pub unsafe extern "system" fn XApuEnqueueCommand(
    handle: *mut c_void,
    command: *const u32,
    _flags: u32,
) -> i32 {
    first_call("XApuEnqueueCommand");
    if command.is_null() {
        return E_POINTER;
    }
    // SAFETY: `command` is non-null, and the ABI guarantees the first 8 bytes are readable and hold the type and
    // slot. No other command byte is read.
    let (kind, slot) = unsafe { (command.read_unaligned(), command.add(1).read_unaligned()) };
    first_value("XApuEnqueueCommand type", kind);
    let found = with_connection(handle, |connection| {
        if kind == 1 || kind == 2 {
            let mut results = connection
                .results
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if results.len() < RESULT_CAP {
                results.push_back([kind, slot]);
            } else {
                first_call("XApuEnqueueCommand queue full");
            }
        }
    });
    if found.is_none() {
        return E_INVALIDARG;
    }
    S_OK
}

/// Reports how many results are waiting to be dequeued, or 0 for a null or unknown handle.
///
/// # Safety
/// The `XApuGetResultCount` ABI: `handle` is null or a live connection handle, and `flags` is an integer.
pub unsafe extern "system" fn XApuGetResultCount(handle: *mut c_void, _flags: u32) -> u32 {
    first_call("XApuGetResultCount");
    with_connection(handle, |connection| {
        connection
            .results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len() as u32
    })
    .unwrap_or(0)
}

/// Dequeues one result into the first eight bytes of `out`, leaving the rest of the buffer alone.
///
/// # Safety
/// The `XApuDequeueResult` ABI: `handle` is null or a live connection handle, and `out` is null or a writable
/// 0x50-byte result buffer.
pub unsafe extern "system" fn XApuDequeueResult(handle: *mut c_void, out: *mut u32) -> i32 {
    first_call("XApuDequeueResult");
    if out.is_null() {
        return E_POINTER;
    }
    let result = with_connection(handle, |connection| {
        connection
            .results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    });
    match result {
        Some(Some([kind, slot])) => {
            // SAFETY: `out` is non-null and the ABI guarantees a writable 0x50-byte result buffer. Only the first
            // 8 bytes are written, as two possibly unaligned dwords.
            unsafe {
                out.write_unaligned(kind);
                out.add(1).write_unaligned(slot);
            }
            S_OK
        }
        Some(None) => E_FAIL,
        None => E_INVALIDARG,
    }
}

/// Disconnects from the coprocessor, dropping the connection and freeing its shared buffer.
///
/// # Safety
/// The `XApuDisconnect` ABI: `handle` is null or a live connection handle.
pub unsafe extern "system" fn XApuDisconnect(handle: *mut c_void) -> i32 {
    first_call("XApuDisconnect");
    if handle.is_null() {
        return E_INVALIDARG;
    }
    let Some(_connection) = lock()
        .as_mut()
        .and_then(|connections| connections.remove(&(handle as usize)))
    else {
        return E_INVALIDARG;
    };
    S_OK
}

#[cfg(test)]
mod tests {
    // These tests share process-wide audio state (the heap, SHAPE, and the xapu and DSP registries); they need
    // nextest's process-per-test isolation, because plain `cargo test` interleaves them.
    use std::ffi::c_void;
    use std::ptr;

    use crate::audio::{E_FAIL, E_INVALIDARG, E_POINTER, S_OK};

    use super::{
        XApuConnect, XApuDequeueResult, XApuDisconnect, XApuEnqueueCommand, XApuGetResultCount,
    };

    const SLOT_LEN: usize = 0x1E00;
    const BUFFER_LEN: usize = 0x14000 + 256 * SLOT_LEN;
    const RESULT_BUFFER_LEN: usize = 0x50;
    const GUARD: u8 = 0xA5;

    struct Xapu {
        handle: *mut c_void,
        base: *mut u8,
        size: u64,
    }

    impl Xapu {
        fn disconnect(&self) -> i32 {
            // SAFETY: `handle` is the live connection this test opened once.
            unsafe { XApuDisconnect(self.handle) }
        }
    }

    fn connect() -> Xapu {
        let mut config = [GUARD; 24];
        let mut out = [0u64; 2];
        let mut handle = ptr::null_mut();
        // SAFETY: `config` is a readable 24-byte block the call must treat as input only, and `out` and `handle`
        // are writable out-pointers.
        let result = unsafe { XApuConnect(config.as_mut_ptr().cast(), &mut out, &mut handle) };
        assert_eq!(result, S_OK, "connect");
        assert_eq!(config, [GUARD; 24], "config is never written");
        assert!(!handle.is_null(), "connect publishes a handle");
        assert_eq!(
            out[1], BUFFER_LEN as u64,
            "connect publishes the buffer size"
        );
        assert_ne!(out[0], 0, "connect publishes the buffer base");
        Xapu {
            handle,
            base: out[0] as usize as *mut u8,
            size: out[1],
        }
    }

    fn enqueue(handle: *mut c_void, kind: u32, slot: u32) -> i32 {
        let mut command = [GUARD; 0x40];
        command[0..4].copy_from_slice(&kind.to_ne_bytes());
        command[4..8].copy_from_slice(&slot.to_ne_bytes());
        // SAFETY: `command` is a readable block whose first 8 bytes hold the command type and slot.
        unsafe { XApuEnqueueCommand(handle, command.as_ptr().cast(), 0) }
    }

    fn count(handle: *mut c_void) -> u32 {
        // SAFETY: `XApuGetResultCount` takes the handle as a value and touches no caller memory.
        unsafe { XApuGetResultCount(handle, 0) }
    }

    fn dequeue(handle: *mut c_void) -> (i32, [u8; RESULT_BUFFER_LEN]) {
        let mut out = [GUARD; RESULT_BUFFER_LEN];
        // SAFETY: `out` is a writable result buffer of the size the ABI documents.
        let result = unsafe { XApuDequeueResult(handle, out.as_mut_ptr().cast()) };
        (result, out)
    }

    fn read_u32(buffer: &[u8; RESULT_BUFFER_LEN], offset: usize) -> u32 {
        u32::from_ne_bytes([
            buffer[offset],
            buffer[offset + 1],
            buffer[offset + 2],
            buffer[offset + 3],
        ])
    }

    #[test]
    fn xapu_connect_publishes_buffer() {
        let xapu = connect();
        assert_eq!(xapu.size, BUFFER_LEN as u64);
        // SAFETY: `base` and `size` are the live, zeroed buffer the connection owns.
        let bytes = unsafe { std::slice::from_raw_parts_mut(xapu.base, xapu.size as usize) };
        assert!(
            bytes.iter().all(|&byte| byte == 0),
            "the buffer starts zeroed"
        );
        let last = 0x14000 + 255 * SLOT_LEN;
        bytes[last..].fill(0x5A);
        assert!(
            bytes[last..].iter().all(|&byte| byte == 0x5A),
            "the last slot is writable"
        );
        assert_eq!(xapu.disconnect(), S_OK);
    }

    #[test]
    fn xapu_open_close_results() {
        let xapu = connect();
        for pair in 0..300u32 {
            let slot = pair % 256;
            assert_eq!(enqueue(xapu.handle, 1, slot), S_OK, "open {pair}");
            assert_eq!(count(xapu.handle), 1, "open {pair}");
            let (result, out) = dequeue(xapu.handle);
            assert_eq!(result, S_OK, "open {pair}");
            assert_eq!(read_u32(&out, 0), 1, "open {pair}");
            assert_eq!(read_u32(&out, 4), slot, "open {pair}");
            assert_eq!(count(xapu.handle), 0, "open {pair}");

            assert_eq!(enqueue(xapu.handle, 2, slot), S_OK, "close {pair}");
            assert_eq!(count(xapu.handle), 1, "close {pair}");
            let (result, out) = dequeue(xapu.handle);
            assert_eq!(result, S_OK, "close {pair}");
            assert_eq!(read_u32(&out, 0), 2, "close {pair}");
            assert_eq!(read_u32(&out, 4), slot, "close {pair}");
            assert_eq!(count(xapu.handle), 0, "close {pair}");
        }
        assert_eq!(xapu.disconnect(), S_OK);
    }

    #[test]
    fn xapu_other_types_queue_nothing() {
        let xapu = connect();
        for kind in [3u32, 5] {
            assert_eq!(enqueue(xapu.handle, kind, 0x40), S_OK, "type {kind}");
            assert_eq!(count(xapu.handle), 0, "type {kind} queues nothing");
            assert_eq!(dequeue(xapu.handle).0, E_FAIL, "type {kind}");
        }
        assert_eq!(xapu.disconnect(), S_OK);
    }

    #[test]
    fn xapu_dequeue_empty_fails() {
        let xapu = connect();
        assert_eq!(count(xapu.handle), 0);
        assert_eq!(dequeue(xapu.handle).0, E_FAIL);
        // A null result buffer is a pointer error, not an empty-queue failure.
        // SAFETY: a null out-pointer is the invalid case under test; the handle is live.
        assert_eq!(
            unsafe { XApuDequeueResult(xapu.handle, ptr::null_mut()) },
            E_POINTER
        );
        // A null command is equally a pointer error.
        // SAFETY: a null command is the invalid case under test; the handle is live.
        assert_eq!(
            unsafe { XApuEnqueueCommand(xapu.handle, ptr::null(), 0) },
            E_POINTER
        );
        assert_eq!(xapu.disconnect(), S_OK);
    }

    #[test]
    fn xapu_dequeue_writes_eight_bytes() {
        let xapu = connect();
        assert_eq!(enqueue(xapu.handle, 1, 7), S_OK);
        let mut out = [GUARD; RESULT_BUFFER_LEN];
        // SAFETY: `out` is a writable 0x50-byte result buffer.
        assert_eq!(
            unsafe { XApuDequeueResult(xapu.handle, out.as_mut_ptr().cast()) },
            S_OK
        );
        assert_eq!(read_u32(&out, 0), 1);
        assert_eq!(read_u32(&out, 4), 7);
        assert!(
            out[8..].iter().all(|&byte| byte == GUARD),
            "bytes 8..0x50 stay untouched"
        );
        assert_eq!(xapu.disconnect(), S_OK);
    }

    #[test]
    fn xapu_result_cap() {
        let xapu = connect();
        for index in 0..4_097u32 {
            assert_eq!(enqueue(xapu.handle, 1, index % 256), S_OK, "open {index}");
        }
        assert_eq!(
            count(xapu.handle),
            4_096,
            "the queue holds at most 4,096 results"
        );
        for index in 0..4_096u32 {
            let (result, out) = dequeue(xapu.handle);
            assert_eq!(result, S_OK, "dequeue {index}");
            assert_eq!(read_u32(&out, 0), 1, "dequeue {index}");
            assert_eq!(read_u32(&out, 4), index % 256, "dequeue {index}");
        }
        assert_eq!(count(xapu.handle), 0);
        assert_eq!(
            dequeue(xapu.handle).0,
            E_FAIL,
            "the 4,097th open was dropped"
        );
        assert_eq!(xapu.disconnect(), S_OK);
    }

    #[test]
    fn xapu_disconnect_then_null_handle() {
        let xapu = connect();
        assert_eq!(xapu.disconnect(), S_OK);
        assert_eq!(xapu.disconnect(), E_INVALIDARG, "a stale handle is unknown");
        assert_eq!(enqueue(xapu.handle, 1, 0), E_INVALIDARG);
        assert_eq!(enqueue(ptr::null_mut(), 1, 0), E_INVALIDARG);
        assert_eq!(count(xapu.handle), 0);
        assert_eq!(count(ptr::null_mut()), 0);
        let mut result_buffer = [0u8; RESULT_BUFFER_LEN];
        // SAFETY: the buffer is writable; the stale handle is only used as a registry key, never dereferenced.
        assert_eq!(
            unsafe { XApuDequeueResult(xapu.handle, result_buffer.as_mut_ptr().cast()) },
            E_INVALIDARG
        );
        // SAFETY: as above, with a null handle.
        assert_eq!(
            unsafe { XApuDequeueResult(ptr::null_mut(), result_buffer.as_mut_ptr().cast()) },
            E_INVALIDARG
        );
        // SAFETY: null and stale handle values are only used as keys, never dereferenced.
        unsafe {
            assert_eq!(XApuDisconnect(ptr::null_mut()), E_INVALIDARG);
        }

        let guard = u64::from_ne_bytes([GUARD; 8]);
        let mut out = [guard; 2];
        let mut handle = ptr::null_mut();
        // SAFETY: a null out-pointer is the invalid case under test; `handle` is a writable slot.
        assert_eq!(
            unsafe { XApuConnect(ptr::null(), ptr::null_mut(), &mut handle) },
            E_POINTER
        );
        assert!(handle.is_null(), "a failed connect writes no handle");
        // SAFETY: a null handle slot is the invalid case under test; `out` is a writable block.
        assert_eq!(
            unsafe { XApuConnect(ptr::null(), &mut out, ptr::null_mut()) },
            E_POINTER
        );
        assert_eq!(out, [guard; 2], "a failed connect writes no buffer");
    }
}
