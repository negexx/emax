# Phase 1 Bink video, no video (slice V, "bink") — design

**Date** 2026-12-04 · **Plan** [2026-12-04-phase1-bink.md](../plans/2026-12-04-phase1-bink.md) · **Runs alongside** [slice F, file I/O](2026-12-04-phase1-file-io-design.md), [slice M, xmem](2026-12-04-phase1-xmem-design.md) and slice N (libHttpClient offline, designed in parallel), after [slice H](2026-12-04-phase1-console-audio-design.md) merged (#38, `3eb94df`)

## Intent

The census on `origin/main` (`3eb94df`) shows 23 trapping imports from `Bink2Scarlett.dll`, RAD's video middleware, which the title ships in its own folder (census bucket `other`). The owner decided that this slice answers all 23 as HLE in `emax-hle`, under a new import family, and gives the title **no video**. Like slice H's silent device, the title must carry on as if every video is unavailable. It must not crash or hang, and nothing is decoded. Loading the shipped DLL is a separate, later slice, and so is real video playback.

## Status

**Derived from call-site facts (2026-12-04); approved by the owner on 2026-12-04.**

## Inputs

- **Call-site facts.** The shareable `target/research/bink2scarlett/audio-callsites.summary.txt`, produced by `tools/research/audio_callsites.py --dlls bink2scarlett` (43 sites, 23 imports). Also the owner's local disassembly windows, widened by a local-only pass over the title's video player, its command worker, its startup and its shutdown functions. That pass stays under `target/research/` and is never committed. This spec records derived facts only: argument counts and constants, which results are checked and how, which fields are read, and which states guard which calls. It records no instruction bytes, addresses or title code.
- **Public documentation.** The [MultimediaWiki page on the RAD Bink API](https://wiki.multimedia.cx/index.php/RAD_Game_Tools_Bink_API), a community reverse-engineering page, was read for orientation only. Its field order for the video struct (width, height, frame count, current frame, last frame, then frame rate and divisor) agrees with the reads the title makes. It notes that `BinkSetSoundSystem` returns non-zero on success. Nothing is copied from it. No RAD SDK header, sample or leaked SDK is used, and none enters the tree.

## What the title does (derived)

**Startup: one init function, run once, before any video.**
1. `BinkSetOSFileCallbacks` with four pointers to the title's own functions. The result is not read.
2. `BinkSetMemory` with two pointers to the title's own allocate and free functions. The result is not read.
3. It clamps a requested thread count to the range 1–4. For each index `i`, it calls `BinkStartAsyncThread(i, 0)` and checks the result. A non-zero result records `i` as a started thread. **The first zero result stops the loop and sets the title's async-thread count to the number started so far.**
4. It creates its own video command worker, then calls a helper that tail-calls `BinkSetSoundSystem(<title function>, 0)`. The init function discards that result.

**Startup: thread placement.** A second startup function runs only when the async-thread count is non-zero. For each started thread, it calls `BinkGetPlatformInfo(<query>, &out)` and checks the result. On a zero result, it lowers the count to the threads placed so far and returns. Otherwise it reads a thread id from `out`, then opens that thread and sets its affinity.

**Per video.** The title's video player is an object with a one-byte state. A command worker opens videos, and a manager reads the state each frame.
- **Metadata probe (open site 1).** `BinkOpenWithOptions(name, options, flags)`, with the result null-checked straight away. Only on a non-null handle does it call `BinkGetFrameBuffersInfo`, read the handle's frame count and frame-rate pair, and then `BinkClose` it. On null it skips all of that and leaves no handle stored. The worker then moves the player on, unless the player is already in its terminal state.
- **Playback open (open site 2).** The opening function stores the result without checking it, but its only caller null-checks the stored handle immediately afterwards:
  - **Null:** the player enters its **terminal state, with reason code 3**, and the open reports failure. The title uses the same terminal state and reason code on one of its own non-open paths. The manager's per-frame check treats the terminal state as "finished".
  - **Non-null:** `BinkGetFrameBuffersInfo` is called, and the player enters its "opening" state.
- **Every other per-video call** is reachable only in one of three ways:
  - in the playing state, which is entered only from the opened state, which is entered only after a non-null handle check (`BinkDoFrame`, `BinkDoFrameAsyncMulti`, `BinkDoFrameAsyncWait`, `BinkNextFrame`, `BinkGoto`, `BinkPause`, `BinkSetWillLoop`, `BinkShouldSkip`, `BinkWait`, `BinkRegisterFrameBuffers`, `BinkSetVolume`, `BinkGetFrameBuffersInfo`);
  - behind an explicit null check of the handle;
  - behind a flag that is set only after a non-null handle check (`BinkSetVolume` loops over the handle's audio track count only when that flag is set).

  **Two calls can see a null handle:**
  - `BinkClose`. The close command carries the player's handle, and closing is allowed from the terminal state, so it can arrive with null.
  - `BinkGetKeyFrame`. A seek path is allowed while the player is queued for open, so it can run before any open succeeds. The title compares the result with 2 and with its stored frame count, and on a small result it keeps the frame it asked for.
- **Fields the title reads from an open handle**, recorded for the later playback slice: the frame count (+0x08), the current and last frame (+0x0C, +0x10), the frame-rate numerator and divisor (+0x14, +0x18), the audio track count (+0x38) and a dword at +0x11C. It also copies a 0x108-byte frame-buffers info block filled by `BinkGetFrameBuffersInfo`. **No-video never produces a handle, so none of these is read.**

**Shutdown.** If the async-thread count is non-zero, the title calls `BinkRequestStopAsyncThreadsMulti(threads, count)` and then `BinkWaitStopAsyncThreadsMulti(threads, count)`, without reading either result. Then it calls `BinkFreeGlobals()` unconditionally, again without reading the result.

**Retries.** The playback open runs once per open command, and the manager marks the request as issued. No call site in the player loops on a failed open. The only loop near Bink is the close command, which retries on a lock of the title's own. It does not depend on a Bink result.

## Behaviour

**No Bink entry point dereferences any argument, calls any title function pointer it is given, or allocates title memory.** No file is opened, so the title's file callbacks never run. No path or name is read, and the game folder is never touched.

| Import | Args | Returns | Reached | Why this value |
|---|---|---|---|---|
| `BinkSetOSFileCallbacks` | 4 | `0` | startup | Result unread. The callbacks are dropped, never called. |
| `BinkSetMemory` | 2 | `0` | startup | Result unread. The allocators are dropped, never called. |
| `BinkStartAsyncThread` | 2 | `0` | startup | "No thread started." The title records 0 async threads, which skips the placement loop and the shutdown stop/wait. |
| `BinkSetSoundSystem` | 2 | `0` | startup | Result discarded. 0 is the honest "not installed". The title function passed in is never called. |
| `BinkGetPlatformInfo` | 2 | `0` | not with 0 threads | On failure the title lowers its count and stops. `out` is never written. |
| `BinkRequestStopAsyncThreadsMulti` | 2 | `1` | not with 0 threads | Result unread. With no threads, the stop has vacuously succeeded. |
| `BinkWaitStopAsyncThreadsMulti` | 2 | `1` | not with 0 threads | As above. A non-zero "stopped" can never make a caller wait. |
| `BinkFreeGlobals` | 0 | `0` | shutdown | Result unread. Repeatable. |
| `BinkOpenWithOptions` | 3 | null | per video | **The no-video contract.** Both open sites handle null (see above). |
| `BinkClose` | 1 | `0` | per video, may be null | Accepts null and any other value. |
| `BinkGetKeyFrame` | 3 | `0` | seek, may be null | "No key frame." The title then keeps its requested frame. |
| `BinkGetFrameBuffersInfo` | 2 | `0` | only with a handle | `out` is never written. |
| `BinkRegisterFrameBuffers` | 2 | `0` | only with a handle | — |
| `BinkDoFrame` | 1 | `0` | only with a handle | — |
| `BinkDoFrameAsyncMulti` | 3 | `0` | only with a handle | "Not started." |
| `BinkDoFrameAsyncWait` | 2 | `1` | only with a handle | "Nothing pending", so a caller polling for completion never spins. |
| `BinkNextFrame` | 1 | `0` | only with a handle | — |
| `BinkGoto` | 3 | `0` | only with a handle | — |
| `BinkPause` | 2 | `0` | only with a handle | — |
| `BinkSetVolume` | 3 | `0` | only with a handle | — |
| `BinkSetWillLoop` | 2 | `0` | only with a handle | — |
| `BinkShouldSkip` | 1 | `0` | only with a handle | "Do not skip." |
| `BinkWait` | 1 | `0` | only with a handle | "Do not wait", so nothing blocks. |

Several of these are `void` in the real library. **Every entry point here returns a defined integer anyway, so `rax` is never left undefined for a caller.**

## Goals

1. All 23 rows bind as `Rule::Hle` under DLL key `bink2scarlett`, matched case-insensitively and with or without `.dll`, as `lookup` already does. They live in a new family file, `imports/bink.rs`.
2. A new family `bink` owns `bink2scarlett` in the family-ownership tests, and `platform` no longer claims it.
3. The HLE lives in a new `crates/emax-hle/src/bink.rs`, declared with one `pub mod bink;` line in `lib.rs`. Each of the 23 entry points is a safe `extern "system" fn` with the argument count above and returns the value in the table, whatever its arguments are. A null handle, a null name, or a non-null pointer to anything are all accepted, and none is read or written.
4. No entry point calls a pointer it is given. A test passes counting callbacks to `BinkSetOSFileCallbacks`, `BinkSetMemory` and `BinkSetSoundSystem`, then exercises every entry point, and finds the counters still at 0.
5. No entry point writes through any pointer argument. A test passes 0x200-byte guard buffers as every handle, name and out argument, and finds them byte-identical afterwards.
6. The derived startup, per-video and shutdown order, replayed through the production import table, ends with 0 async threads, no handle, and no callback invoked.
7. One `tracing` `info` event the first time each API is called, with the fixed message `bink: first call` and the field `api` (the API's name). Events carry nothing else: no video names, paths, flags or handle values.
8. No `unsafe` in `bink.rs` or `imports/bink.rs`. Each test's `transmute` of a `Rule::Hle` address carries a `// SAFETY:` comment.
9. No entry point can panic. Bodies are panic-free rather than wrapped in `catch_unwind`: the only work is the first-call log, whose lock recovers from poisoning, as `audio::first_call` does.

## Non-goals

- Decoding, presenting or playing any video or its audio, and creating any texture.
- Loading the shipped `Bink2Scarlett.dll` (the later "title's own DLL" slice).
- A fake `BINK` struct (see Approaches).
- Reading, honouring or forwarding the title's file or memory callbacks.
- Census bucket changes in `emax-launcher`. The census still lists the DLL under `other`, and only its trap count changes.

## Anti-goals

- A title wait that never ends because a Bink call reported work pending.
- A Bink entry point that dereferences a title pointer, calls a title callback, or opens a file.
- Any SDK header text, constant table or struct definition copied from RAD material.
- An event that names a video, a path or the title.

## Approaches considered

| Approach | Verdict |
|---|---|
| **Open fails (null) and every other call is an inert, defined no-op** (chosen) | Both open sites handle null on a path the title already uses: the probe skips, and playback ends in the terminal state with a reason code the title uses itself, which the manager treats as finished. Every other per-video call sits behind a non-null-handle gate, except `BinkClose` and `BinkGetKeyFrame`, which accept null. It needs the least surface and touches no title memory. |
| Fake "ended video" handle: frame count 1, `BinkWait` 0, `BinkShouldSkip` 1, … | Rejected. A handle moves the player into opened and then playing. The title then reads at least seven fields and copies a 0x108-byte frame-buffers block whose contents drive texture creation and `BinkRegisterFrameBuffers`. That puts the GPU path and decode loop in play for no gain. |
| `Rule::Stub { ret }` rows instead of HLE functions | Rejected. The owner chose an HLE family. A stub row reports the call as an unimplemented logging stub in `report.json`, and these calls have a defined, tested contract. |
| `BinkStartAsyncThread` returns non-zero (threads "started") | Rejected. It claims threads that do not exist. The title would then run its placement loop (`BinkGetPlatformInfo`, then opening a thread id we would have to invent or refuse) and its shutdown stop/wait. Returning 0 takes the title's own fewer-threads path and makes three imports unreachable. |
| Load the shipped DLL now | Out of scope. It is a separate slice with its own loader work. |

## Decisions

- **D1. No video is `BinkOpenWithOptions` → null.** Justified by both open sites (see What the title does).
- **D2. Startup reports no async threads** (`BinkStartAsyncThread` → 0). `BinkGetPlatformInfo` → 0 and the stop/wait calls → 1 remain defined for robustness, even though they are unreachable.
- **D3. Every entry point is stateless.** There is no registry and no handle table, because no handle is ever issued.
- **D4. Defined integer returns everywhere,** including the APIs that are `void` in the real library.
- **D5. Family name `bink`, DLL list `BINK_DLLS = ["bink2scarlett"]`.** The name is the middleware's own and is generic across titles.

## Known deviations / open items

1. **Runtime confirmation is pending.** The no-video path is derived statically. The first A5 observation that reaches a video should show the `bink: first call` events for `BinkOpenWithOptions`, and then for `BinkClose` or nothing else, with the title moving past it. If the title stalls on a video, re-open this design. The fallback is a fake ended handle, already analysed above.
2. Reason code 3 may make the title show or log a "video unavailable" condition of its own. That is acceptable for no-video.
3. The title's media loader may still check whether a video file exists before it asks Bink to open it. That goes through the file I/O hooks (slice F), not Bink, and only reads.
4. `kernelx/module.rs` resolves every HLE-owned name on each forwarded `GetProcAddress` query, so 23 more names add 23 lookups per query. This is not changed here, because that file belongs to slice F.

## File ownership

V owns:
- new `crates/emax-hle/src/imports/bink.rs`
- new `crates/emax-hle/src/bink.rs`
- one `pub mod bink;` line in `crates/emax-hle/src/lib.rs`
- new `crates/emax-hle/tests/bink_no_video.rs`
- these minimal shared edits in `crates/emax-hle/src/imports/mod.rs`:
  - the `mod bink;` declaration
  - the family name in the module doc list
  - one `FAMILIES` entry and its array length
  - in the tests module: `BINK_DLLS` and `is_bink_dll`, the `platform` predicate's exclusion, one `families()` entry and its array length, ownership-table samples, and a `bink_family_owns_its_dlls` test

V does **not** touch any of the following:
- the other family files (`platform.rs` belongs to slice M, plus `system.rs`, `api_core.rs`, `api_crt.rs`, `msvc_runtime.rs`, `ext_ms.rs`, `console_audio.rs`)
- slice N's planned `imports/http_client.rs` and `src/http_client.rs`
- `kernelx.rs`, `kernelx/**` (M and F), `crt.rs`, `title.rs`, `offline.rs`, `audio*`
- any `emax-loader` file (F), any `Cargo.toml`, `Cargo.lock`, or any `insta` snapshot

None of these needs to change. **Merge note:** slice N adds a sibling line to `FAMILIES` and `families()` (both array lengths), a sibling `mod` line, and probably a sibling `pub mod` in `lib.rs`. Whichever of V and N merges second resolves a trivial conflict: keep both entries and set each array length to the sum.

## Acceptance

1. Roster test: all 23 `(bink2scarlett, name)` pairs resolve to `Rule::Hle` at the matching `crate::bink` address, under the spellings `bink2scarlett`, `Bink2Scarlett.dll` and `BINK2SCARLETT.DLL`.
2. Negative controls keep the trap:
   - `bink2scarlett!BinkOpen`, a name the title does not import
   - `bink2scarlett` ordinal `#1`
   - `bink2!BinkOpenWithOptions`, a different DLL
   - `kernelx!BinkClose`
3. Family ownership: `bink2scarlett` and `Bink2Scarlett.dll` belong to `bink` alone, and `platform` no longer claims them. The table-wide tests stay green: duplicates, one HLE address per name, and the memory-mutation invariant.
4. Unit tests in `bink.rs`:
   - an ABI pin for all 23 entry points
   - every return value in the Behaviour table, with a null handle and with a guard-buffer handle
   - guard buffers unchanged (Goal 5)
   - callbacks never invoked (Goal 4)
   - `BinkStartAsyncThread` returns 0 for indices 0–3
   - `BinkFreeGlobals` can be called twice
5. Integration test `tests/bink_no_video.rs` replays the derived order through `lookup` addresses (Goal 6):
   - startup: callbacks, memory, and the thread loop, which stops at index 0 with count 0
   - the sound system, with its result discarded
   - the placement loop skipped because the count is 0
   - three videos, each a probe open then a playback open, both null, followed by `BinkClose(null)` and `BinkGetKeyFrame(null, 1, 2) == 0`
   - shutdown: stop/wait skipped because the count is 0, then `BinkFreeGlobals`

   Every callback counter ends at 0.
6. The project's "done" list (CLAUDE.md), plus a `reviewer` pass. The nextest pass count rises by exactly the new tests, with no new skips.
7. **Post-merge census on `main`:** the 23 `bink2scarlett` traps drop to 0, and the total trap count falls by exactly 23 from the count on the merge's first parent.

## Left to the builder

- The parameter types of each opaque argument (`*const c_void`, `*mut c_void`, `u32` or `i32`). They must keep the argument count in the table, and the ABI pin test fixes the final choice.
- Whether `first_call` is a local helper in `bink.rs` (preferred) or shared. It must not edit `audio.rs`.
