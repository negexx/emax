//! Slice V's no-video gate: the title's derived Bink startup, per-video and shutdown order, called through the
//! production import table.
//!
//! Every entry point is resolved with [`emax_hle::imports::lookup`] and called through its `Rule::Hle` address, never
//! through the Rust function directly. The order is the title's own: it starts async threads until one is refused, so a
//! zero answer skips its thread placement and its shutdown stop and wait, and both open sites turn a null handle into
//! the player's terminated state. The callback counter proves the title's file, allocator and sound functions never
//! run, and the guard buffers prove no argument is written.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};

use emax_hle::imports::{ImportKey, Rule, lookup};

/// The number of calls the entry points have made into a title callback. nextest gives each test its own process, so
/// the counter never carries a count from one test into another.
static CALLS: AtomicUsize = AtomicUsize::new(0);

/// A title callback of the shape the startup calls receive: it counts one call and answers `0`.
extern "system" fn counting() -> usize {
    CALLS.fetch_add(1, Ordering::SeqCst);
    0
}

/// The thread count the title requests before clamping to 1–4; refusing the first thread makes the clamp moot.
const REQUESTED_THREADS: i32 = 4;

/// The query the title's thread placement passes for a thread's platform info.
const PLATFORM_QUERY: i32 = 0x400;

/// The fill byte of the guard buffers standing in for the title's video name and options; any other byte means an
/// entry point wrote through a pointer.
const GUARD: u8 = 0xA5;

/// The guard buffers' length, so a plausible name or options block lies inside the region that must stay unchanged.
const GUARD_LEN: usize = 0x200;

/// The 23 Bink imports the census found, in the order the family table lists them.
const BINK_IMPORTS: [&str; 23] = [
    "BinkClose",
    "BinkDoFrame",
    "BinkDoFrameAsyncMulti",
    "BinkDoFrameAsyncWait",
    "BinkFreeGlobals",
    "BinkGetFrameBuffersInfo",
    "BinkGetKeyFrame",
    "BinkGetPlatformInfo",
    "BinkGoto",
    "BinkNextFrame",
    "BinkOpenWithOptions",
    "BinkPause",
    "BinkRegisterFrameBuffers",
    "BinkRequestStopAsyncThreadsMulti",
    "BinkSetMemory",
    "BinkSetOSFileCallbacks",
    "BinkSetSoundSystem",
    "BinkSetVolume",
    "BinkSetWillLoop",
    "BinkShouldSkip",
    "BinkStartAsyncThread",
    "BinkWait",
    "BinkWaitStopAsyncThreadsMulti",
];

/// The address the production import table binds `name` to, under the DLL spelling the title imports.
fn bink(name: &str) -> *const () {
    match lookup("Bink2Scarlett.dll", ImportKey::Name(name)) {
        Some(source) => match source.rule {
            Rule::Hle(address) => address,
            other => panic!("bink2scarlett!{name} must bind to own HLE, not {other:?}"),
        },
        None => panic!("bink2scarlett!{name} must have a rule"),
    }
}

/// The `BinkSetOSFileCallbacks` ABI.
type SetOsFileCallbacksFn =
    extern "system" fn(*const c_void, *const c_void, *const c_void, *const c_void) -> i32;
/// The `BinkSetMemory` ABI.
type SetMemoryFn = extern "system" fn(*const c_void, *const c_void) -> i32;
/// The `BinkStartAsyncThread` ABI.
type StartAsyncThreadFn = extern "system" fn(i32, usize) -> i32;
/// The `BinkSetSoundSystem` ABI.
type SetSoundSystemFn = extern "system" fn(*const c_void, usize) -> i32;
/// The `BinkGetPlatformInfo` ABI.
type GetPlatformInfoFn = extern "system" fn(i32, *mut c_void) -> i32;
/// The `BinkOpenWithOptions` ABI.
type OpenWithOptionsFn = extern "system" fn(*const c_void, *const c_void, u32) -> *mut c_void;
/// The `BinkClose` ABI.
type CloseFn = extern "system" fn(*mut c_void) -> i32;
/// The `BinkGetKeyFrame` ABI.
type GetKeyFrameFn = extern "system" fn(*mut c_void, u32, i32) -> u32;
/// The `BinkRequestStopAsyncThreadsMulti` ABI.
type RequestStopAsyncThreadsMultiFn = extern "system" fn(*const u32, i32) -> i32;
/// The `BinkWaitStopAsyncThreadsMulti` ABI.
type WaitStopAsyncThreadsMultiFn = extern "system" fn(*const u32, i32) -> i32;
/// The `BinkFreeGlobals` ABI.
type FreeGlobalsFn = extern "system" fn() -> i32;

#[test]
fn no_video_replay_takes_the_titles_own_failure_paths() {
    // SAFETY: the address is a `Rule::Hle` row's entry point, whose signature is pinned by
    // `bink_entry_points_match_their_abis` to this type.
    let set_os_file_callbacks: SetOsFileCallbacksFn =
        unsafe { std::mem::transmute(bink("BinkSetOSFileCallbacks")) };
    // SAFETY: the address is a `Rule::Hle` row's entry point, whose signature is pinned by
    // `bink_entry_points_match_their_abis` to this type.
    let set_memory: SetMemoryFn = unsafe { std::mem::transmute(bink("BinkSetMemory")) };
    // SAFETY: the address is a `Rule::Hle` row's entry point, whose signature is pinned by
    // `bink_entry_points_match_their_abis` to this type.
    let start_async_thread: StartAsyncThreadFn =
        unsafe { std::mem::transmute(bink("BinkStartAsyncThread")) };
    // SAFETY: the address is a `Rule::Hle` row's entry point, whose signature is pinned by
    // `bink_entry_points_match_their_abis` to this type.
    let set_sound_system: SetSoundSystemFn =
        unsafe { std::mem::transmute(bink("BinkSetSoundSystem")) };
    // SAFETY: the address is a `Rule::Hle` row's entry point, whose signature is pinned by
    // `bink_entry_points_match_their_abis` to this type.
    let get_platform_info: GetPlatformInfoFn =
        unsafe { std::mem::transmute(bink("BinkGetPlatformInfo")) };
    // SAFETY: the address is a `Rule::Hle` row's entry point, whose signature is pinned by
    // `bink_entry_points_match_their_abis` to this type.
    let open_with_options: OpenWithOptionsFn =
        unsafe { std::mem::transmute(bink("BinkOpenWithOptions")) };
    // SAFETY: the address is a `Rule::Hle` row's entry point, whose signature is pinned by
    // `bink_entry_points_match_their_abis` to this type.
    let close: CloseFn = unsafe { std::mem::transmute(bink("BinkClose")) };
    // SAFETY: the address is a `Rule::Hle` row's entry point, whose signature is pinned by
    // `bink_entry_points_match_their_abis` to this type.
    let get_key_frame: GetKeyFrameFn = unsafe { std::mem::transmute(bink("BinkGetKeyFrame")) };
    // SAFETY: the address is a `Rule::Hle` row's entry point, whose signature is pinned by
    // `bink_entry_points_match_their_abis` to this type.
    let request_stop: RequestStopAsyncThreadsMultiFn =
        unsafe { std::mem::transmute(bink("BinkRequestStopAsyncThreadsMulti")) };
    // SAFETY: the address is a `Rule::Hle` row's entry point, whose signature is pinned by
    // `bink_entry_points_match_their_abis` to this type.
    let wait_stop: WaitStopAsyncThreadsMultiFn =
        unsafe { std::mem::transmute(bink("BinkWaitStopAsyncThreadsMulti")) };
    // SAFETY: the address is a `Rule::Hle` row's entry point, whose signature is pinned by
    // `bink_entry_points_match_their_abis` to this type.
    let free_globals: FreeGlobalsFn = unsafe { std::mem::transmute(bink("BinkFreeGlobals")) };

    // Startup: the title hands over its file and allocator callbacks before any video, and reads neither result.
    let callback = counting as *const c_void;
    let _ = set_os_file_callbacks(callback, callback, callback, callback);
    let _ = set_memory(callback, callback);

    // Every index is asked for a thread; the first refusal stops the loop and leaves the title's count at zero.
    let mut started = 0;
    for index in 0..REQUESTED_THREADS {
        if start_async_thread(index, 0) == 0 {
            break;
        }
        started += 1;
    }
    assert_eq!(
        started, 0,
        "no async thread may report started, so the title records zero"
    );

    // The sound system is installed after the worker is created; its result is discarded like the two above.
    let _ = set_sound_system(callback, 0);

    // The placement loop runs only for started threads, so it must not run at all here.
    let mut placements = 0;
    if started > 0 {
        for _ in 0..started {
            placements += 1;
            let mut out = [GUARD; 8];
            if get_platform_info(PLATFORM_QUERY, out.as_mut_ptr().cast()) == 0 {
                break;
            }
        }
    }
    assert_eq!(
        placements, 0,
        "the placement loop must not run with zero async threads"
    );

    // Three videos: the metadata probe, the playback open, and the close and seek the player still issues.
    let name = [GUARD; GUARD_LEN];
    let options = [GUARD; GUARD_LEN];
    for video in 0..3 {
        assert!(
            open_with_options(name.as_ptr().cast(), options.as_ptr().cast(), 0).is_null(),
            "video {video}: the metadata probe must refuse the video"
        );
        assert!(
            open_with_options(name.as_ptr().cast(), options.as_ptr().cast(), 0).is_null(),
            "video {video}: the playback open must refuse the video and terminate the player"
        );
        assert_eq!(
            close(ptr::null_mut()),
            0,
            "video {video}: closing the null handle must succeed"
        );
        assert_eq!(
            get_key_frame(ptr::null_mut(), 1, 2),
            0,
            "video {video}: the null handle has no key frame"
        );
    }

    // Shutdown: the stop and wait run only for started threads; the globals are freed unconditionally.
    let threads = [0u32; REQUESTED_THREADS as usize];
    let mut shutdowns = 0;
    if started > 0 {
        shutdowns += 1;
        let _ = request_stop(threads.as_ptr(), started);
        let _ = wait_stop(threads.as_ptr(), started);
    }
    assert_eq!(
        shutdowns, 0,
        "the stop and wait must not run with zero async threads"
    );
    assert_eq!(free_globals(), 0, "BinkFreeGlobals must succeed");

    assert_eq!(
        CALLS.load(Ordering::SeqCst),
        0,
        "no entry point may call a callback the title handed it"
    );
    assert!(
        name.iter().all(|&byte| byte == GUARD),
        "the video name must not be written"
    );
    assert!(
        options.iter().all(|&byte| byte == GUARD),
        "the video options must not be written"
    );
}

#[test]
fn every_bink_import_resolves_to_hle() {
    for name in BINK_IMPORTS {
        let mut addresses: [*const (); 2] = [ptr::null(); 2];
        for (index, dll) in ["bink2scarlett", "BINK2SCARLETT.DLL"]
            .into_iter()
            .enumerate()
        {
            let source = lookup(dll, ImportKey::Name(name))
                .unwrap_or_else(|| panic!("{dll}!{name} must resolve"));
            match source.rule {
                Rule::Hle(address) => addresses[index] = address,
                other => panic!("{dll}!{name} must bind to own HLE, not {other:?}"),
            }
        }
        assert_eq!(
            addresses[0], addresses[1],
            "{name} must resolve to one address under both spellings"
        );
    }
}
