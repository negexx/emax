//! High-level emulation of the Bink video middleware as a no-video source.
//!
//! [`BinkOpenWithOptions`] answers null for every video, and both of the title's open sites already handle a null
//! handle: the metadata probe skips its reads, and playback enters the terminal state its manager treats as finished.
//! No entry point reads, writes or calls any argument it is given, so no file is opened, the title's file and memory
//! callbacks never run, and the game folder is never touched.
//!
//! No entry point may panic across its `extern "system"` boundary. Every body is panic-free rather than
//! `catch_unwind`-wrapped: the only work is the first-call log, whose lock recovers from poisoning, so no unwind can
//! reach the title.
#![allow(non_snake_case)]

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::{Mutex, PoisonError};

/// Reports the first call of `api` once and suppresses every later call's event, so a title's use of each entry point
/// appears in the log without a line per call.
fn first_call(api: &'static str) {
    // The APIs whose first call has been reported. Recovering a poisoned lock is sound: the set only grows and no
    // invariant depends on its contents.
    static SEEN: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);

    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    let seen = seen.get_or_insert_with(HashSet::new);
    if seen.insert(api) {
        tracing::info!(api, "bink: first call");
    }
}

/// Accepts the title's four file callbacks and answers success; the result is unread. The callbacks are dropped and
/// never called, because no entry point opens a file.
pub extern "system" fn BinkSetOSFileCallbacks(
    _open: *const c_void,
    _read: *const c_void,
    _close: *const c_void,
    _extra: *const c_void,
) -> i32 {
    first_call("BinkSetOSFileCallbacks");
    0
}

/// Accepts the title's allocator pair and answers success; the result is unread. The allocators are dropped and never
/// called, because the HLE allocates no title memory.
pub extern "system" fn BinkSetMemory(_alloc: *const c_void, _free: *const c_void) -> i32 {
    first_call("BinkSetMemory");
    0
}

/// Reports that no decode thread was started. The title's loop stops at its first zero result and records zero async
/// threads, which skips its thread placement and its shutdown stop and wait.
pub extern "system" fn BinkStartAsyncThread(_thread: i32, _param: usize) -> i32 {
    first_call("BinkStartAsyncThread");
    0
}

/// Reports that the video sound system is not installed; the title discards the result. The title function passed in
/// is never called, and no audio is decoded.
pub extern "system" fn BinkSetSoundSystem(_open: *const c_void, _param: usize) -> i32 {
    first_call("BinkSetSoundSystem");
    0
}

/// Reports that the platform query failed and writes nothing to `out`. The title lowers its async-thread count and
/// stops placing threads; nothing is ever started, so this path is unreachable.
pub extern "system" fn BinkGetPlatformInfo(_kind: i32, _out: *mut c_void) -> i32 {
    first_call("BinkGetPlatformInfo");
    0
}

/// Reports the stop as vacuously successful, because no thread was ever started. The title does not read the result.
pub extern "system" fn BinkRequestStopAsyncThreadsMulti(_threads: *const u32, _count: i32) -> i32 {
    first_call("BinkRequestStopAsyncThreadsMulti");
    1
}

/// Reports the threads as already stopped, because none were started. A non-zero answer can never make a caller wait.
pub extern "system" fn BinkWaitStopAsyncThreadsMulti(_threads: *const u32, _count: i32) -> i32 {
    first_call("BinkWaitStopAsyncThreadsMulti");
    1
}

/// Reports the global teardown as done. The title calls it unconditionally on shutdown and does not read the result;
/// there is no global state, so a repeat call is as valid as the first.
pub extern "system" fn BinkFreeGlobals() -> i32 {
    first_call("BinkFreeGlobals");
    0
}

/// Refuses every video: the no-video contract itself, and the reason this module exists. Both of the title's open
/// sites handle a null handle on a path the title already uses, so no handle is ever issued.
pub extern "system" fn BinkOpenWithOptions(
    _name: *const c_void,
    _options: *const c_void,
    _flags: u32,
) -> *mut c_void {
    first_call("BinkOpenWithOptions");
    std::ptr::null_mut()
}

/// Accepts a null handle, which the title's close path can carry, and reports success. Nothing was open, so there is
/// nothing to release.
pub extern "system" fn BinkClose(_bink: *mut c_void) -> i32 {
    first_call("BinkClose");
    0
}

/// Reports that there is no key frame, so the title keeps the frame it asked for. The title's seek can arrive before
/// any open succeeds, so a null handle is accepted.
pub extern "system" fn BinkGetKeyFrame(_bink: *mut c_void, _frame: u32, _flags: i32) -> u32 {
    first_call("BinkGetKeyFrame");
    0
}

/// Reports that there are no frame buffers and writes nothing to `out`. This is reachable only with a handle, which is
/// never issued.
pub extern "system" fn BinkGetFrameBuffersInfo(_bink: *mut c_void, _out: *mut c_void) -> i32 {
    first_call("BinkGetFrameBuffersInfo");
    0
}

/// Accepts frame buffers and reports success without storing or touching them. This is reachable only with a handle,
/// which is never issued.
pub extern "system" fn BinkRegisterFrameBuffers(
    _bink: *mut c_void,
    _buffers: *const c_void,
) -> i32 {
    first_call("BinkRegisterFrameBuffers");
    0
}

/// Decodes nothing and reports success, so the title's frame advance does not stall. This is reachable only in the
/// playing state, which needs a handle.
pub extern "system" fn BinkDoFrame(_bink: *mut c_void) -> i32 {
    first_call("BinkDoFrame");
    0
}

/// Starts no asynchronous decode and reports success. This is reachable only with a handle, which is never issued.
pub extern "system" fn BinkDoFrameAsyncMulti(
    _bink: *mut c_void,
    _threads: *const u32,
    _count: i32,
) -> i32 {
    first_call("BinkDoFrameAsyncMulti");
    0
}

/// Reports that nothing is pending, so a caller polling for a frame's completion never spins. This is reachable only
/// with a handle, which is never issued.
pub extern "system" fn BinkDoFrameAsyncWait(_bink: *mut c_void, _us: i32) -> i32 {
    first_call("BinkDoFrameAsyncWait");
    1
}

/// Advances nothing and reports success. This is reachable only with a handle, which is never issued.
pub extern "system" fn BinkNextFrame(_bink: *mut c_void) -> i32 {
    first_call("BinkNextFrame");
    0
}

/// Seeks nowhere and reports success. This is reachable only with a handle, which is never issued.
pub extern "system" fn BinkGoto(_bink: *mut c_void, _frame: u32, _flags: i32) -> i32 {
    first_call("BinkGoto");
    0
}

/// Changes no pause state and reports success. This is reachable only with a handle, which is never issued.
pub extern "system" fn BinkPause(_bink: *mut c_void, _pause: i32) -> i32 {
    first_call("BinkPause");
    0
}

/// Sets no volume and reports success. This is reachable only with a handle, and no audio track exists to set.
pub extern "system" fn BinkSetVolume(_bink: *mut c_void, _track: u32, _volume: i32) -> i32 {
    first_call("BinkSetVolume");
    0
}

/// Records no loop preference and reports success. This is reachable only with a handle, which is never issued.
pub extern "system" fn BinkSetWillLoop(_bink: *mut c_void, _on: i32) -> i32 {
    first_call("BinkSetWillLoop");
    0
}

/// Reports that the frame must not be skipped. This is reachable only with a handle, which is never issued.
pub extern "system" fn BinkShouldSkip(_bink: *mut c_void) -> i32 {
    first_call("BinkShouldSkip");
    0
}

/// Reports that there is nothing to wait for, so the caller never blocks. This is reachable only with a handle, which
/// is never issued.
pub extern "system" fn BinkWait(_bink: *mut c_void) -> i32 {
    first_call("BinkWait");
    0
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        BinkClose, BinkDoFrame, BinkDoFrameAsyncMulti, BinkDoFrameAsyncWait, BinkFreeGlobals,
        BinkGetFrameBuffersInfo, BinkGetKeyFrame, BinkGetPlatformInfo, BinkGoto, BinkNextFrame,
        BinkOpenWithOptions, BinkPause, BinkRegisterFrameBuffers, BinkRequestStopAsyncThreadsMulti,
        BinkSetMemory, BinkSetOSFileCallbacks, BinkSetSoundSystem, BinkSetVolume, BinkSetWillLoop,
        BinkShouldSkip, BinkStartAsyncThread, BinkWait, BinkWaitStopAsyncThreadsMulti,
    };

    /// The number of calls the entry points have made into a title callback. nextest gives each test its own process,
    /// so this process-wide counter never carries a count from one test into another.
    static CALLS: AtomicUsize = AtomicUsize::new(0);

    /// A title callback of the shape the startup calls receive: it counts one call and answers `0`.
    extern "system" fn counting() -> usize {
        CALLS.fetch_add(1, Ordering::SeqCst);
        0
    }

    /// The fill byte of every guard buffer; a byte of any other value means an entry point wrote through a pointer.
    const GUARD: u8 = 0xA5;

    /// The length of every guard buffer, the size of the frame-buffers block the title copies out of a real handle.
    const GUARD_LEN: usize = 0x200;

    #[test]
    fn bink_entry_points_match_their_abis() {
        // A function item coerces only to its exact signature, so this table pins every ABI the title calls.
        let _: extern "system" fn(*mut c_void) -> i32 = super::BinkClose;
        let _: extern "system" fn(*mut c_void) -> i32 = super::BinkDoFrame;
        let _: extern "system" fn(*mut c_void, *const u32, i32) -> i32 =
            super::BinkDoFrameAsyncMulti;
        let _: extern "system" fn(*mut c_void, i32) -> i32 = super::BinkDoFrameAsyncWait;
        let _: extern "system" fn() -> i32 = super::BinkFreeGlobals;
        let _: extern "system" fn(*mut c_void, *mut c_void) -> i32 = super::BinkGetFrameBuffersInfo;
        let _: extern "system" fn(*mut c_void, u32, i32) -> u32 = super::BinkGetKeyFrame;
        let _: extern "system" fn(i32, *mut c_void) -> i32 = super::BinkGetPlatformInfo;
        let _: extern "system" fn(*mut c_void, u32, i32) -> i32 = super::BinkGoto;
        let _: extern "system" fn(*mut c_void) -> i32 = super::BinkNextFrame;
        let _: extern "system" fn(*const c_void, *const c_void, u32) -> *mut c_void =
            super::BinkOpenWithOptions;
        let _: extern "system" fn(*mut c_void, i32) -> i32 = super::BinkPause;
        let _: extern "system" fn(*mut c_void, *const c_void) -> i32 =
            super::BinkRegisterFrameBuffers;
        let _: extern "system" fn(*const u32, i32) -> i32 = super::BinkRequestStopAsyncThreadsMulti;
        let _: extern "system" fn(*const c_void, *const c_void) -> i32 = super::BinkSetMemory;
        let _: extern "system" fn(
            *const c_void,
            *const c_void,
            *const c_void,
            *const c_void,
        ) -> i32 = super::BinkSetOSFileCallbacks;
        let _: extern "system" fn(*const c_void, usize) -> i32 = super::BinkSetSoundSystem;
        let _: extern "system" fn(*mut c_void, u32, i32) -> i32 = super::BinkSetVolume;
        let _: extern "system" fn(*mut c_void, i32) -> i32 = super::BinkSetWillLoop;
        let _: extern "system" fn(*mut c_void) -> i32 = super::BinkShouldSkip;
        let _: extern "system" fn(i32, usize) -> i32 = super::BinkStartAsyncThread;
        let _: extern "system" fn(*mut c_void) -> i32 = super::BinkWait;
        let _: extern "system" fn(*const u32, i32) -> i32 = super::BinkWaitStopAsyncThreadsMulti;
    }

    #[test]
    fn bink_open_refuses_every_video() {
        let guard = [GUARD; GUARD_LEN];
        assert!(
            BinkOpenWithOptions(ptr::null(), ptr::null(), 0).is_null(),
            "a null name opens nothing"
        );
        assert!(
            BinkOpenWithOptions(guard.as_ptr().cast(), guard.as_ptr().cast(), 0).is_null(),
            "a readable name and options block open nothing"
        );
        assert!(
            BinkOpenWithOptions(guard.as_ptr().cast(), ptr::null(), u32::MAX).is_null(),
            "every flag value opens nothing"
        );
        assert!(
            guard.iter().all(|&byte| byte == GUARD),
            "the name and options are never written"
        );
    }

    #[test]
    fn bink_startup_reports_no_async_threads() {
        let callback = counting as *const c_void;
        for index in 0..4 {
            assert_eq!(
                BinkStartAsyncThread(index, 0),
                0,
                "thread {index} reports no thread started"
            );
        }
        let mut out = [GUARD; GUARD_LEN];
        assert_eq!(
            BinkGetPlatformInfo(0x400, out.as_mut_ptr().cast()),
            0,
            "platform info fails"
        );
        assert!(
            out.iter().all(|&byte| byte == GUARD),
            "the platform-info result is never written"
        );
        assert_eq!(
            BinkSetSoundSystem(callback, 0),
            0,
            "the sound system is not installed"
        );
        assert_eq!(
            BinkSetMemory(callback, callback),
            0,
            "the allocators are not installed"
        );
        assert_eq!(
            BinkSetOSFileCallbacks(callback, callback, callback, callback),
            0,
            "the file callbacks are not installed"
        );
    }

    #[test]
    fn bink_stop_threads_succeed_vacuously() {
        let threads = [0u32, 1, 2, 3];
        assert_eq!(
            BinkRequestStopAsyncThreadsMulti(ptr::null(), 0),
            1,
            "stopping no threads succeeds"
        );
        assert_eq!(
            BinkRequestStopAsyncThreadsMulti(threads.as_ptr(), 4),
            1,
            "stopping the reported threads succeeds"
        );
        assert_eq!(
            BinkWaitStopAsyncThreadsMulti(ptr::null(), 0),
            1,
            "waiting for no threads succeeds"
        );
        assert_eq!(
            BinkWaitStopAsyncThreadsMulti(threads.as_ptr(), 4),
            1,
            "waiting for the reported threads succeeds"
        );
        assert_eq!(
            threads,
            [0u32, 1, 2, 3],
            "the thread array is never written"
        );
    }

    #[test]
    fn bink_per_video_calls_accept_a_null_handle() {
        let handle = ptr::null_mut();
        assert_eq!(BinkClose(handle), 0, "closing a null handle succeeds");
        assert_eq!(
            BinkGetKeyFrame(handle, 1, 2),
            0,
            "a null handle has no key frame"
        );
        assert_eq!(
            BinkGetFrameBuffersInfo(handle, ptr::null_mut()),
            0,
            "a null handle has no frame buffers"
        );
        assert_eq!(
            BinkRegisterFrameBuffers(handle, ptr::null()),
            0,
            "a null handle registers no buffers"
        );
        assert_eq!(BinkDoFrame(handle), 0, "a null handle decodes no frame");
        assert_eq!(
            BinkDoFrameAsyncMulti(handle, ptr::null(), 0),
            0,
            "a null handle starts no frame"
        );
        assert_eq!(
            BinkDoFrameAsyncWait(handle, -1),
            1,
            "a null handle has nothing pending"
        );
        assert_eq!(BinkNextFrame(handle), 0, "a null handle advances no frame");
        assert_eq!(BinkGoto(handle, 1, 0), 0, "a null handle seeks nowhere");
        assert_eq!(BinkPause(handle, 1), 0, "a null handle pauses for no one");
        assert_eq!(
            BinkSetVolume(handle, 0, 0x8000),
            0,
            "a null handle has no tracks"
        );
        assert_eq!(BinkSetWillLoop(handle, 1), 0, "a null handle cannot loop");
        assert_eq!(BinkShouldSkip(handle), 0, "a null handle skips nothing");
        assert_eq!(BinkWait(handle), 0, "a null handle has nothing to wait for");
    }

    #[test]
    fn bink_never_writes_through_any_pointer() {
        let mut guard = [GUARD; GUARD_LEN];
        let out = guard.as_mut_ptr().cast::<c_void>();
        let input = guard.as_ptr().cast::<c_void>();
        let threads = guard.as_ptr().cast::<u32>();

        assert_eq!(BinkSetOSFileCallbacks(input, input, input, input), 0);
        assert_eq!(BinkSetMemory(input, input), 0);
        assert_eq!(BinkStartAsyncThread(0, 0), 0);
        assert_eq!(BinkSetSoundSystem(input, 0), 0);
        assert_eq!(BinkGetPlatformInfo(0, out), 0);
        assert_eq!(BinkRequestStopAsyncThreadsMulti(threads, 1), 1);
        assert_eq!(BinkWaitStopAsyncThreadsMulti(threads, 1), 1);
        assert_eq!(BinkFreeGlobals(), 0);
        assert!(BinkOpenWithOptions(input, input, u32::MAX).is_null());
        assert_eq!(BinkClose(out), 0);
        assert_eq!(BinkGetKeyFrame(out, 0, 0), 0);
        assert_eq!(BinkGetFrameBuffersInfo(out, out), 0);
        assert_eq!(BinkRegisterFrameBuffers(out, input), 0);
        assert_eq!(BinkDoFrame(out), 0);
        assert_eq!(BinkDoFrameAsyncMulti(out, threads, 1), 0);
        assert_eq!(BinkDoFrameAsyncWait(out, 0), 1);
        assert_eq!(BinkNextFrame(out), 0);
        assert_eq!(BinkGoto(out, 0, 0), 0);
        assert_eq!(BinkPause(out, 0), 0);
        assert_eq!(BinkSetVolume(out, 0, 0), 0);
        assert_eq!(BinkSetWillLoop(out, 0), 0);
        assert_eq!(BinkShouldSkip(out), 0);
        assert_eq!(BinkWait(out), 0);

        assert!(
            guard.iter().all(|&byte| byte == GUARD),
            "no entry point writes through a handle, name, options, out, buffers or threads pointer"
        );
    }

    #[test]
    fn bink_never_calls_a_title_callback() {
        let callback = counting as *const c_void;
        let guard = [GUARD; GUARD_LEN];
        assert_eq!(
            BinkSetOSFileCallbacks(callback, callback, callback, callback),
            0
        );
        assert_eq!(BinkSetMemory(callback, callback), 0);
        assert_eq!(BinkSetSoundSystem(callback, 0), 0);
        assert!(BinkOpenWithOptions(guard.as_ptr().cast(), ptr::null(), 0).is_null());
        assert_eq!(BinkClose(ptr::null_mut()), 0);
        assert_eq!(BinkGetKeyFrame(ptr::null_mut(), 1, 2), 0);
        assert_eq!(BinkFreeGlobals(), 0);
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            0,
            "no entry point calls a callback it was given"
        );
    }

    #[test]
    fn bink_free_globals_is_repeatable() {
        assert_eq!(BinkFreeGlobals(), 0, "the first free succeeds");
        assert_eq!(BinkFreeGlobals(), 0, "the second free succeeds");
    }
}
