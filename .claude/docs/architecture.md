# Architecture — emax

> A map for AI agents and humans. Update when the shape of the system changes, not for every leaf-level edit. Source: the audit `Xbox Series → PC compatibility layers architecture audit.md` (repo root), section "Starting from scratch (Windows, AMD first)" and "Roadmap".

## One-paragraph overview

emax runs an Xbox Series title's own x64 code natively on Windows. A launcher starts a child process, a custom PE loader maps the title and binds its imports from a data-driven table (own HLE, pass-through to the PC's XGameRuntime/XAudio2/Opus, the title's own DLLs such as Bink 2, the BVH builder and FSR 4, or logged stubs), and file access is redirected through a copy-on-write overlay so the install is never modified. The title's D3D12.X calls go to a GPU layer that decides where every resource lives (in place in system memory, or in VRAM pages), recompiles RDNA2 shaders straight to DXIL, and submits on dedicated threads. Everything is instrumented with `tracing` (Tracy for frames, a ring buffer for crash reports), and frame capture/replay lets CI check speed and picture without loading a game.

## System diagram

```
 emax-launcher (parent) ── spawns ──► child process
                                       │
            emax-loader ───────────────┤  PE map (emax-pe), TLS carrier DLL,
                                       │  import table, KERNELBASE hooks + COW overlay
                                       ▼
                               title x64 code (native)
                     ┌─────────────────┼────────────────────────┐
                     ▼                 ▼                        ▼
            emax-hle: kernelx,   emax-hle: D3D12.X        title's own DLLs
            XGameRuntime, audio  front end                (Bink 2, BVH builder, FSR 4)
            (pass-through)             │
                                       ▼
                                   emax-gpu ─────────► emax-shader
               memory ownership · heaps · descriptors   decoder → SSA → structured IR → DXIL
               record thread · submit thread · pipelines (first-use, cached, stand-ins)
                                       │
                                       ▼
                                 D3D12 (Agility SDK)
  emax-diag (tracing: Tracy layer, ring-buffer layer, frame log) is installed in both processes.
  emax-formats (zlib, BCPack w/ user-supplied tables, detiling, XMA2) serves HLE and GPU.
```

## Major modules

| Module | Path | Purpose |
|--------|------|---------|
| core | `crates/emax-core` | `TitleVa`/`GpuVa` newtypes, address windows, config profiles, switch registry |
| diag | `crates/emax-diag` | `tracing` subscriber: Tracy layer, in-memory ring buffer dumped on crash, frame log, GPU timer plumbing |
| pe | `crates/emax-pe` | PE/COFF parsing, no OS calls |
| loader | `crates/emax-loader` | child process, mapping, import binding, TLS carrier, file hooks, overlay, AMD-only instruction fallback |
| hle | `crates/emax-hle` | kernelx memory/threads, XGameRuntime passthrough, audio, DirectStorage-style request queues, D3D12.X front end, `PresentX`/pacing |
| gpu | `crates/emax-gpu` | per-resource memory ownership, heap windows, VRAM pages, descriptors, submission threads, pipelines, capture/replay |
| shader | `crates/emax-shader` | generated RDNA2 decoder, SSA, structuring, wave-region recognition, DXIL writer, HLSL oracle (tests only) |
| formats | `crates/emax-formats` | console hardware data formats: zlib, BCPack, texture detiling, XMA2 |
| title crates | `crates/emax-title-*` | per-title quirks only; small and visible |
| launcher | `crates/emax-launcher` | CLI: run, `inspect`, `report.json` |
| xtask | `xtask/` | `policy` (no game data), decoder/test-title codegen, replay runner |

Crate boundaries are fixed early (the audit's lesson from XCL's single 8.6 MB crate). Exact sub-module layout inside each crate is TBD — decide during implementation.

## Data flow

1. **Boot:** launcher → child process → loader maps PE, generates/loads the TLS carrier, binds imports, installs file hooks → title entry point.
2. **Memory:** title allocates through kernelx HLE → system-memory ranges opened as D3D12 heaps (`OpenExistingHeapFromAddress` only; file-mapping heaps leak commit on the probed Windows build) in windows of at most 4,294,901,760 bytes (measured on RDNA2, ADR 0003) on a 4 GiB stride, each window one whole allocation placed at its stride boundary (opened at 16 GiB and copy-verified on RDNA2, ADR 0009); GPU-heavy buffers move to VRAM at fences once G2's replay measurements set the threshold (in-place copies measured at 14.18 GB/s, VRAM at 121.38 GB/s, ADR 0009); GPU-only allocations get VRAM 64 KiB pages with tiled resources; ownership is recorded per resource.
3. **Frame:** title records D3D12.X command lists → GPU layer translates on the record thread → submit thread executes; shared resources move only at fences; `PresentX` paces to 30 fps.
4. **Shaders:** first use → decode → SSA → structure → DXIL → background pipeline build → stand-in until ready → disk cache.
5. **Diagnostics:** `tracing` spans per frame/submit → Tracy live; ring buffer keeps the last N seconds and is written into the crash report on panic, fault or device removal.
6. **Replay:** capture one frame's command lists plus touched memory → replay offline in CI for speed and picture regressions (captures from real games stay on the reference machine).

## External dependencies

| Dependency | Purpose | Failure mode |
|------------|---------|--------------|
| D3D12 Agility SDK | graphics, SM 6.6+ features, GPU upload heaps (1.613+) | missing feature → probe in phase 0, fall back or refuse to start with a clear message |
| WARP | vendor-neutral CI GPU | lacks a feature → test marked hardware-only |
| PC XGameRuntime, XAudio2.9, `MSOpusDecoder.dll` | pass-through services | absent on the PC → loader reports it in `report.json` |
| Title's own DLLs (Bink 2, BVH builder, FSR 4) | reused instead of reimplemented | DLL missing in the dump → stub + report |
| AMD AGS | raw-address loads (64-bit atomics are native SM 6.6 on the probed card and WARP, ADR 0004) | non-AMD → generic path |
| Tracy | frame analysis | not connected → layer is a no-op |

## Cross-cutting concerns

- **Configuration:** a few named, tested profiles in `emax-core`; every `EMAX_*` switch is in the registry with an owner and an expiry.
- **Logging/observability:** `tracing` everywhere; Tracy for frames; ring buffer for crashes; frame log + GPU timers from roadmap phase 2.
- **Error reporting:** crash report = ring buffer + DRED breadcrumbs + device-removed reason + `report.json`; never contains title memory or file contents.
- **Legal posture:** general layer, ships no game data, no decryption, BCPack tables from a user file, GPL-3.0-or-later, no XCL code.

## Roadmap (each phase closes on a measured gate)

| Phase | Content | Gate |
|-------|---------|------|
| 0 Foundations | probes (`OpenExistingHeapFromAddress` 4,095 MiB, `FromFileMapping` + `SEC_COMMIT`, upload heaps, AGS, `[WaveSize(64)]`, WARP SM); crates, test title, `inspect`, policy check, WARP CI | probes recorded in ADRs; CI green on WARP |
| 1 Boot to menus | loader, TLS carrier, imports, hooks/overlay, kernelx, passthroughs, null then real D3D12.X device, shader compiler v1, pipeline cache | title reaches its menus |
| 2 Memory and replay | per-resource ownership, VRAM pages, upload heaps, copy queue; capture/replay in CI; frame log + GPU timers | copy time per frame measured and trending down |
| 3 Correct world | mesh/NGG as compute+mesh, GS, >32 KB LDS, native ExecuteIndirect with release bound, detiling, BCPack, aliased RTs, audio/input/Bink, RT via title's BVH builder | lit world frame matches reference |
| 4 30 fps | RGP profiling vs 33.3 ms, threaded submission, AOT pipeline cache, clean-up passes, AGS, native DXR prototype if needed | steady 30 fps on a fixed route on the reference machine |
| 5 Stable | 4-hour soaks, RGD crash capture, VRAM ≤16 GB, RAM vs 32 GB, kill-safe saves, RDNA2/3/4 driver matrix, switches → profiles | soak passes on the matrix |
| 6 NVIDIA (later) | wave64 split over wave32, lean DXIL, re-run phase 4/5 gates | gates pass on NVIDIA |

**Reference machine:** Windows 11 build 26080+, Resizable BAR on; AMD RDNA2+ GPU with ≥16 GB VRAM; Zen 3/Zen 4 8-core desktop CPU; 32 GB RAM.

## What this doc is NOT

- Not an exhaustive file list — that's discoverable through the codebase-memory graph
- Not API documentation — that lives near the code
- Not the audit — read the audit for evidence and the comparison with VIctory, XCL, Five Star Recomp and Leonida
