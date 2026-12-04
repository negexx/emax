# Phase 1 console audio hardware, silent device (slice H) — design

**Date** 2026-12-04 · **Plan** [2026-12-04-phase1-console-audio.md](../plans/2026-12-04-phase1-console-audio.md) · **Runs alongside** [slice F, file I/O](2026-12-04-phase1-file-io-design.md) and [slice M, xmem](2026-12-04-phase1-xmem-design.md), after [slice S](2026-12-04-phase1-system-dlls-design.md) merged (#37)

## Intent

The 2026-12-04 census shows 19 trapping imports from the console's audio hardware libraries: `AcpHal.dll` (9), `chad.dll` (5) and `xapu.dll` (5). The title's audio middleware brings these up during startup, and it blocks there. The call sites show that every bring-up failure is fatal to the title. The owner decided on 2026-12-04 that the title gets a **silent device**: every call succeeds and behaves as the hardware would toward the title, and no sound is produced. Real audio, meaning XMA decoding and mixing out through WASAPI, is a later slice.

## Status

**Revised from call-site facts (2026-12-04), awaiting owner approval.** A first draft followed a third-party mirror of Leonida, whose audio code comes from VIctory. Both upstreams are DMCA-blocked on GitHub, so the owner decided that this slice ports nothing from them and trusts none of their hypotheses. Everything below is derived from the title's own call sites with `tools/research/audio_callsites.py` (30 sites, 19 imports), plus a local cross-reference pass over the globals those sites use. Where the call sites do not settle a behaviour, the spec says so.

## Sources

- **Call-site facts.** The shareable `audio-callsites.summary.txt` and the owner's local disassembly windows. No instruction bytes, addresses or title code are committed. The spec records only derived facts: argument counts and constants, which results are checked and how, which out-parameter offsets are read, and what is waited on.
- **No upstream code or text.** Nothing from VIctory, Leonida or their mirrors is ported, quoted or paraphrased.

## What the title does (derived)

**Bring-up runs once, in one init function, and every failure in it is fatal** (the caller reaches `int3`):
1. Zero a status dword of its own, then fill a 0x60-byte contexts struct (count 350 at the XMA slot) and call `AcpHalAllocateShapeContexts(&struct)`. A negative result is fatal. It then zeroes `count * 64` bytes at the XMA array pointer it reads back from the struct, so each XMA context is 64 bytes and the array must be at least that large.
2. Call `ApuCreateHeap(cached_bytes, 0x226E00)`, where `cached_bytes` is a MiB count shifted left by 20. A negative result is fatal.
3. For each of 350 voices, call `ApuAlloc(&va, NULL, size, 0x800, flags)` for a 0x1700-byte and a 0x200-byte buffer, then zero both itself. The result is not checked in the window; the title uses `va` straight away, so `va` must be valid memory.
4. Call `AcpHalCreate(&iface)` (1 argument). A negative result is fatal.
5. Call `iface->vtbl[0](iface, 0x1000, 0x1000)` (Connect). A negative result is fatal.
6. Create a manual-reset event of its own, then spin `Sleep(10)` while its status dword is negative. The only write to that dword anywhere in the image is the zeroing in step 1, so the loop never runs and **the HLE has nothing to produce for it**.
7. Call `iface->vtbl[2](iface, 2, id, 0xFFFFFFFF, &data, 0)` with `data = 0xC0` (Submit). The init function returns `result >= 0`; a negative result is fatal.

**Later Submits** through the same interface, results ignored: command 5 with `data = {voice}`, command 7 with `data = {voice}`, command 0x12 with two dwords. The title never reads a message or a message count through this interface: no call site uses slots 3 or 4, so **no completion message is needed** for the title to proceed.

**Shutdown:** slot 1 (Disconnect), then a call on its event, then `Sleep(10)` while its status dword is positive (it is 0, so no wait), then slot 5 (Release), then `AcpHalReleaseShapeContexts()` (result unused), then `ApuFree` on all 700 voice buffers.

**Address helpers, called per voice and per buffer:** `ApuIsVirtualAddressValid(va, align)` with align 0x40, 0x80 or 0x800, result tested as a byte (`al`). `ApuMapVirtualAddress(va)` returns a 32-bit APU address that the title stores. `ApuMapApuAddress(apu)` returns a pointer that the title null-checks.

**`xapu`:**
- `XApuConnect(config, out, handle*)` takes three pointers to title globals, and the init returns `result >= 0`.
  - `config` is a 24-byte block the title zeroes at startup and never reads or writes again, so it is input only.
  - `out` is a 16-byte block. The title reads a buffer base from its first 8 bytes and writes per-slot output at `base + 0x14000 + slot * 0x1E00`. It never reads the second 8 bytes.
  - `handle*` receives the handle that every other xapu call takes first.
  - Slots come from a 256-entry free list, so the buffer must hold `0x14000 + 256 * 0x1E00` bytes.
- `XApuEnqueueCommand(handle, cmd*, 0)`, result unused. Command type 1 opens a slot, 2 closes it and 5 carries `{slot, 0x4_0000_0000}`. A larger command carries an output pointer at +0x38 and a size of 0x3C0 at +0x24.
- `XApuGetResultCount(handle, 0)`: a zero count skips dequeueing.
- `XApuDequeueResult(handle, out)` into a zeroed 0x50-byte buffer. A negative result skips the entry. The title reads the type at +0, the slot at +4 and a dword at +0x34. Its per-slot state machine:
  - An open waits for a type-1 result.
  - A slot is freed only after a type-2 result.
  - A type-3 result on an open slot stores the +0x34 value.

  **A silent device must queue one type-1 result per open and one type-2 result per close**, or the title leaks slots and runs out after 256 opens.
- `XApuDisconnect(handle)`.

**`chad`:**
- `XDspConnectWithMaximumStreamLimit(buf, u32, u32, 0x80, 1, handle*)`: 6 arguments, 0 is success.
- `XDspActivate(handle, a, b, c)`: 4 arguments, 0 is success; any other value makes the caller return -1.
- `XDspSubmitCommand(a, b, c, d)`: 4 arguments, 0 is success.
- `XDspDeactivate(handle, …)` and `XDspDisconnect(handle)` are tail calls whose results nobody reads.
- What `XDspActivate`'s three outputs point at, and what the title reads there, is not established by the call sites. They are pointed at zeroed emax-owned blocks, and a first read is logged when the census run reaches it.

## Behaviour

**`acphal` (9):**
- `AcpHalCreate(void** out) -> HRESULT`. It writes a `#[repr(C)]` object whose first field points at a 6-slot table, and returns `S_OK`. A null `out` gives `E_POINTER`.
  - Slot 0 Connect `(self, u32, u32)`: `S_OK`.
  - Slot 1 Disconnect `(self)`: `S_OK`.
  - Slot 2 Submit `(self, u32 command, u64 id, u32 frame, const void* data, u32 flags)`: `S_OK`. One counted event per command kind.
  - Slots 3 and 4 are unused by the title: `E_NOTIMPL`, counted.
  - Slot 5 Release `(self)`: frees the object.
- `ApuCreateHeap(u32 cached, u32 noncached) -> HRESULT`: reserves and commits both parts. A second call returns a failure HRESULT and leaves the first heap alone.
- `ApuAlloc(void** va, u32* apu, u32 size, u32 align, u32 flags) -> HRESULT`: zeroed, aligned blocks; `apu` may be null; `E_OUTOFMEMORY` when full; `E_INVALIDARG` for a null `va` or an align that is not a power of two. Without a prior `ApuCreateHeap`, it fails (the title always creates one first).
- `ApuFree(void*)`: returns the block; unknown pointers are ignored with a counted event.
- `ApuIsVirtualAddressValid(void*, u32 align) -> BOOL`: true when inside a live block and aligned.
- `ApuMapVirtualAddress(void*) -> u32` and `ApuMapApuAddress(u32) -> void*` translate through the heap's base; out of range gives 0 or null.
- `AcpHalAllocateShapeContexts(*mut Contexts) -> HRESULT`: for each of the six counts it allocates a zeroed array, writes the pointer and its APU address into the struct, and returns `S_OK`. The XMA element is 64 bytes. Other element sizes are not observable from the title; each is given 256 bytes, which bounds any use. A second call before release gives `E_FAIL`.
- `AcpHalReleaseShapeContexts() -> HRESULT`: frees the arrays.

**`xapu` (5):** connect allocates the zeroed `0x14000 + 256 * 0x1E00` buffer, writes `{base, size}` into `out`, leaves `config` untouched, writes the handle, and returns `S_OK`. Enqueue of type 1 or 2 queues one result `{type, slot}` in the first 8 bytes and returns `S_OK`; other types queue nothing. Get-result-count returns the queue length. Dequeue writes one result and returns `S_OK`, or `E_FAIL` when empty. Disconnect frees the buffer.

**`chad` (5):** connect returns 0 and a handle. Activate returns 0 and points its three outputs at zeroed 256-byte blocks owned by the handle. Submit returns 0. Deactivate returns 0. Disconnect frees the handle.

## Goals

1. All 19 rows bind as `Rule::Hle`. They sit in a new family file `imports/console_audio.rs`, which owns `acphal`, `xapu` and `chad`. The `platform` predicate in `imports/mod.rs` excludes them, the way slice S excluded the system DLLs.
2. The HLE lives in a new `crates/emax-hle/src/audio/` module (`acphal.rs`, `xapu.rs`, `chad.rs`), declared in `lib.rs`. It is written fresh from the confirmed spec.
3. The coprocessor's state and the APU heap are process-wide and live for the whole process. A failed allocation returns `E_OUTOFMEMORY` and never unwinds into the title. Every entry point is `extern "system"`, and none panics across the boundary.
4. One counted `tracing` event per first call of each API and per first command kind. Events carry the API name and numbers only.

## Non-goals

- XMA decoding, PCM/SRC/EQ/filter units, flowgraph processing, WASAPI output. Commands for them are acknowledged and not carried out.
- Opus (`MSOpusDecoder.dll`) and XAudio2. Those are passthrough slices.
- Routing APU memory through the title-memory registry. These are emax-owned buffers, not title `VirtualAlloc`s.

## Anti-goals

- A title wait that never ends, or an xapu slot that is never freed, because a result was not produced.
- Porting, quoting or paraphrasing code from VIctory, Leonida or any mirror of them.
- A panic or C++-style unwind crossing an HLE entry point.

## Approaches

| Approach | Verdict |
|---|---|
| **Silent coprocessor, APU heap and queues, written fresh from the title's call sites** (chosen) | Satisfies what the title waits on, with no dependency on DMCA-blocked code. |
| Port from VIctory/Leonida | Rejected 2026-12-04: both upstreams are DMCA-blocked, and their xapu/chad behaviour is unmeasured hypothesis. |
| Fail creation ("no audio hardware") | Rejected: the call sites show every bring-up failure ends in `int3`. |
| Port the XMA decoder too | Deferred: it is large, and it belongs with `emax-formats`' XMA2 work and a real output path. |

## File ownership (parallel with F and M)

H owns `crates/emax-hle/src/imports/mod.rs`, a new `crates/emax-hle/src/imports/console_audio.rs`, `crates/emax-hle/src/lib.rs`, a new `crates/emax-hle/src/audio/**`, new files under `crates/emax-hle/tests/`. H does not touch `imports/platform.rs` (M), any other family file, `crt.rs`, `title.rs`, `kernelx*` (F, M) or the loader (F). Win32 calls go through `windows::core::link!`. `Cargo.toml` is not edited.

## Acceptance

1. Roster tests pin all 19 rows as `Hle`, with negative controls: `acphal!ApuAllocEx`, an ordinal and `xapu!VirtualAlloc` trap. The family-ownership tests cover `AcpHal.dll`, `xapu`, `CHAD.DLL`.
2. A bring-up test replays the title's derived order: allocate contexts (350 XMA), zero `350 * 64` bytes at the returned XMA array, create a heap, allocate 350 × (0x1700, 0x200) at 0x800 alignment, create, connect(0x1000, 0x1000), submit(2, data 0xC0). Every result is `>= 0`, every block is aligned and writable, and address translation round-trips.
3. Shutdown in the derived order succeeds: disconnect, release, release contexts, free all blocks. Allocate-contexts then succeeds again.
4. Heap tests: second create fails; alignment; out of memory; invalid align; unknown free ignored; validity for 0x40, 0x80 and 0x800.
5. xapu tests: 300 open/close pairs never exhaust results (each yields exactly one type-1 then one type-2); dequeue on empty gives `E_FAIL`; the buffer is `0x14000 + 256 * 0x1E00` bytes and writable at the last slot.
6. chad tests: connect, activate, submit, deactivate and disconnect each return 0; activate's outputs point at zeroed blocks.
7. Census on `main` after merge: the 19 rows bind (93 traps left).
8. The project's "done" list, plus a `reviewer` pass.

## Left to the builder

- Rust shapes of the interface object: `#[repr(C)]` with the vtable pointer first. Locking granularity.
