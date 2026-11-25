# Xbox Series → PC compatibility layers: architecture audit

Nov 25, 2026 · @Negexx

All four projects reviewed here chose the right skeleton. The best design keeps it, takes XCL's unified-memory model and multi-title breadth, and takes VIctory's crate boundaries and SSA compiler.

## Verdict

No project has the best architecture on its own. They share the same correct skeleton: the game's x64 code runs natively, a custom PE loader binds its imports, the console libraries are reimplemented, RDNA2 shaders are recompiled to DXIL, and D3D12 does the drawing. They differ in four decisions that matter. XCL wins the most important one, the memory model.

Both run the same retail title's 3D world at low frame rates: about 7–12 fps on an RTX 4070 for the VIctory fork with its speed switches on (2.5–4 fps by default), and about 5 fps on an RTX 5090 for XCL, but only on an unmerged NVIDIA integration branch; XCL's main branch stops at the settings menus. Those numbers are not from the same scene or settings, so neither proves the other's design faster yet.

Five Star Recomp and Leonida, added to this audit later, have not reached a lit world frame. Five Star Recomp independently chose XCL's in-place memory model, and Leonida is the only one of the four on Vulkan. The scorecard below compares VIctory and XCL; the other two are covered in their own section.

| Axis | Better today | Why |
| --- | --- | --- |
| Memory model | **XCL** | Title memory is opened as a GPU heap, so the GPU reads it with no copies. VIctory copies, watches and copies back, and is retrofitting the XCL approach (`VICTORY_INPLACE`). |
| Breadth and validation | **XCL** | Four titles playable or working (Minecraft Preview, Unicorn Overlord, Fortnite, XDefiant), plus the retail title. VIctory targets one title on one GPU. |
| Reusing the game's own console DLLs | **XCL** | Runs the game's Bink 2, ray-tracing BVH builder and FSR 4 DLLs on the PC instead of reimplementing them. |
| Shader coverage | **XCL** | All 26,698 programs of the retail pack translate. Upstream VIctory (2026-11-23) translated 8,191 of 8,506 mesh, 10,617 of 12,346 vertex/pixel and 1,643 of 2,539 compute programs. |
| Shader compiler design | **VIctory** | Straight to DXIL bitcode from SSA, with per-lane control flow and no DXC at run time. XCL's main path emits HLSL and compiles it with DXC, and its new direct-DXIL backend is converging on VIctory's design. |
| Code structure | **VIctory** | Eleven crates with clear roles, and title-specific code isolated in `victory-game`. XCL is one 8.6 MB crate of 185 files. |
| Performance instrumentation | **VIctory fork** | A frame log, GPU card meter, sampling profiler and driver-event watch, all built in. |
| Configuration discipline | Neither | Both depend on dozens of environment switches, many off by default and some unsafe to combine. |

## Side by side

The two layers agree on almost every subsystem's approach. They part ways on memory, file hooks, the shader backend and how much of the game's own code they reuse.

| Subsystem | VIctory fork | XCL | Assessment |
| --- | --- | --- | --- |
| Process | Game mapped into `victory.exe` | Game mapped into a child `xcl.exe` with the game's command line | Equivalent; XCL's child process keeps the launcher's state out of the game |
| Import resolution | Own HLE → allowed host DLL → game's DLL → logging stub | Config aliases → HLE (with fallback to system) → game's DLL → allowlisted system DLL → stub with a return-value database | XCL's is data-driven, so new titles need config rather than code |
| Static TLS | Loader redirects TLS loads of DLL-mapped images | A generated "TLS carrier" DLL that Windows loads, with the game's template copied in per thread | XCL's lets Windows manage slots for every thread, including pool threads |
| File system | Binds path-taking imports (kernel32 and the C runtime) and rewrites virtual drives | Global hooks in KERNELBASE, a copy-on-write overlay, whiteouts; the game folder is never written | XCL's catches calls from system DLLs too, and guarantees an unmodified install |
| System runtime | Own runtime objects via `QueryApiImpl`; strictly offline | A table of all 396 GDK runtime functions; task queues, networking and dialogs passed to the PC's own XGameRuntime | XCL reuses more of Windows, so it writes less |
| Title memory | Host shadow copies, refreshed by write-watch and page guards, copied back after GPU writes | Opened as D3D12 heaps in 4 GiB windows (up to 16 GB), read by the GPU in place | **The decisive difference** (next section) |
| Render targets | Host textures per title texture, with card-memory budgeting | 64 KiB VRAM pages per 64 KiB of title address, tiled resources mapped onto them, so aliased targets share memory like on the console | XCL models the console; VIctory approximates it |
| Shaders | RDNA2 → SSA → per-lane structured IR → DXIL bitcode written directly | RDNA2 → structured HLSL, with a dispatcher fallback (`switch (pc)`) → DXC; direct DXIL behind `XCL_DIRECT_DXIL` | VIctory's backend is the better design; XCL's covers more today |
| Wave64 on 32-lane GPUs | Some compute needs 64-lane hardware; the fork gates a wave64 barrier form behind a switch | Documented split into two 32-lane halves that exchange masks and lane values | XCL has a general answer for NVIDIA |
| Ray tracing | Translates the game's BVH builder shaders; emulates the ray/box and ray/triangle tests in DXIL; 59 of 64 trace programs translate, nothing lit yet | Runs the game's own `XboxBvhBuilder.dll`; intersection emulated in shaders; traversal checked against a brute-force reference | XCL is further along; both pay for emulated intersection |
| Indirect execution | Every record copied and clamped on the GPU before it runs | Not described in the parts read | VIctory's clamp is a symptom of mistranslation, not a design feature |
| Pipelines | Built by worker threads, kept on disk | Non-blocking: a stand-in is used at once and the real one is built in the background | XCL's avoids stalls on a cache miss |
| Storage | Archives and streams; zlib and BCPack decoded in parallel | DirectStorage queues, file and memory sources; zlib and BCPack | Equivalent; XCL's BCPack decoder is ported from VIctory's |
| Audio | XMA voices and Opus streams decoded | Console XAudio2 passed to the system XAudio2.9; Opus via Windows' `MSOpusDecoder.dll`; XMA in Rust | XCL reuses more of Windows |
| Video and upscaling | Intro video plays with sound; no upscaler | Game's Bink 2 DLL decodes movies; game's FSR 4 DLL runs on a PC GPU | XCL, by running the game's own libraries |

## Five Star Recomp and Leonida

Two more projects target the same game build (the Xbox Series release, version 1.0.2.1) with the same skeleton. Neither has drawn a lit world frame yet. They matter here for two design data points: Five Star Recomp hosts the game in a managed language, and Leonida draws through Vulkan.

|  | VIctory fork | XCL | Five Star Recomp | Leonida |
| --- | --- | --- | --- | --- |
| Language | Rust | Rust | C# (.NET 10) | Python build tools, C++ runtime |
| Graphics API | D3D12 | D3D12 | D3D12 | **Vulkan** |
| Shader path | SSA → DXIL, written directly | HLSL → DXC; direct DXIL in progress | Structured HLSL compiled by DXC; own DXIL backend behind a flag | LLVM disassembly → SPIR-V |
| When shaders translate | First use | First use | First use, in a separate compile process | Ahead of time, in a build step of hours |
| Shader coverage | Partial (upstream, 2026-11-23) | 26,698 of 26,698 | All 25,908 programs compile | 26,503 of 26,503 translate and pass `spirv-val` |
| Title memory on the GPU | Shadow copies | In place (`OpenExistingHeapFromAddress`) | In place (`OpenExistingHeapFromAddress`) plus an address map | Shadow copies; an address arena for resources the layer creates |
| Furthest point | World renders at 7–12 fps with switches; shadows black | World at about 5 fps; picture incomplete | Opening cutscene's art, dialogue and sound at 30 fps; 3D reaches the G-buffer but no lighting on screen | Story load finishes and the world phase starts; no world frame verified |
| Platforms | Windows | Windows | Windows | Windows; Linux and macOS through Wine or Proton |
| Licence | GPL-3.0-or-later | GPL-2.0-only | GPL-3.0-or-later | GPL-3.0-or-later |

**Five Star Recomp: same design, a managed host.**

- It independently chose XCL's memory model: the game's own pages are opened as D3D12 heaps, and a table maps console GPU addresses to PC ones.
- Its numbers back the compiler direction in this audit. Structured `if`/`else` output is 39% smaller than its older dispatch loop. Its own DXIL backend compiles 5 to 20 times faster than DXC, though it sits behind a flag and DXC is still the default.
- The game's native code runs inside a .NET process on the JIT; its docs say a NativeAOT build cannot run the game. A forward into a managed shim measured 12.2 ns. Garbage collection and JIT warm-up in the frame path are a risk for frame pacing, not measured in what was read.

**Leonida: the Vulkan data point.**

- Shaders are translated ahead of time from LLVM's disassembly text. That removes compile stalls at run time, but needs a build of hours, about 30 GB of work files to run, and is tied to one game version.
- It has the widest hardware testing of the four: more than 30 GPU and driver combinations across NVIDIA, AMD, Intel, Apple and llvmpipe.
- What it shows about Vulkan is in the Vulkan or D3D12 section.

## Memory model

XCL's unified-memory design is the right foundation. VIctory's shadow-copy design is the main reason its frame time is dominated by copying, and the fork is already moving toward XCL's model.

On the console, CPU and GPU share one 16 GB pool. A GPU address is a CPU address, and shaders read memory through plain pointers held in scalar registers. A PC with a discrete graphics card has two pools, so every layer has to choose where each byte lives.

**VIctory: shadow copies.** Each title buffer a draw uses gets a persistent host buffer. Before each submission, the ranges it reads are refreshed from title memory. Dirty pages are found by Windows write-watch (a dirty bit per 4 KiB page) or, for physical-page views that write-watch can't see, by read-only guards and a fault handler. Ranges that shaders write are copied back afterwards.

- Measured cost (fork, RTX 4070): the submit thread works 118 ms of a 136 ms frame, of which 41 ms is copying title memory and 40 ms is copying back.
- Correctness cost: one physical page mapped at several addresses left copies stale. The fork counted 0.8–1.0 million such writes in a five-minute run before adding guards across every view.
- A documented shortcut: buffers read through directly indexed heaps keep whatever their first use copied. That is a stale-data hazard in a bindless engine.

**XCL: memory the GPU reads in place.** Title graphics memory is a fully committed `VirtualAlloc` region opened as a D3D12 heap (`OpenExistingHeapFromAddress`). A heap must be under 4 GiB (XCL measured 4,095 MiB as the maximum on an RX 9070; Microsoft documents no limit), so memory is split into 4 GiB windows, 4 by default and up to 16. Shaders pick the window from the address's high 32 bits. Render targets and other GPU-owned textures live in video memory as 64 KiB pages, one per 64 KiB of title address, with tiled resources mapped onto them so that aliased targets share memory as on the console.

- What remains: a write-watch scan per submission over sparse windows, about 0.8 ms per submit at about 800 submits a second in XDefiant's menu.
- The limit: in-place memory is system RAM, so the GPU reads it across PCIe, roughly 32 GB/s on PCIe 4.0 x16 against several hundred GB/s from video memory. Hot GPU-only data must not live there.

**The best model is a per-resource split.** Memory the CPU writes stays in place in a system-memory heap (XCL). Memory only the GPU writes lives in video memory, paged like the console (XCL's render-target pages). Memory both sides write is the hard residue: track it per resource, not per page, and move it at fence boundaries.

Both codebases hit the same behaviour, measured rather than documented: Microsoft describes this call only as a special-purpose diagnostic heap in system memory. Any new design must plan around it. An opened heap pins its pages, and the title can then no longer decommit or reprotect them. VIctory found that a tile mapping into such a heap removes the device.

## Shader translation

VIctory has the better compiler architecture and XCL has the better coverage and verification. XCL's own roadmap is converging on VIctory's design, which settles which backend the target should use.

**VIctory: SSA to DXIL, written directly.** Each RDNA2 program becomes SSA, one instruction per machine instruction. A structuring pass removes the EXEC mask: lane masks become per-lane booleans, wave-wide mask tests become per-lane branches, and an instruction keeps a guard only where a disabled lane can reach it. Descriptor addresses are traced back to their root parameter, and waterfall loops are recognised and turned into non-uniform heap indexing. The backend writes LLVM 3.7 bitcode itself, so no compiler runs at load time. Clean-up passes cut the instruction count by about 43%, worth about 20 ms of GPU time a frame on the test machine.

**XCL: structured HLSL with a dispatcher fallback, compiled by DXC.** About 90% of programs are emitted as structured HLSL. The rest become a `switch (pc)` loop over basic blocks, with scalar registers as uniform variables and EXEC applied as a mask. This form is exact by construction, which is why it reached 100% of the pack quickly. It leans on DXC's optimiser and costs a lot:

- DXC takes hundreds of milliseconds to seconds, and gigabytes, on large programs. XCL caps precompiling at 8 MiB of DXIL.
- Output size depends on the DXC version: DXC 1.7's DXIL was 2–2.7 times the size of 1.9's, and drivers took 1.4–2.2 times as long to build pipelines from it.
- A dispatcher loop hides control flow from the driver, so code quality on the GPU is worse than structured code.

XCL's direct-DXIL backend (design of 2026-11-24) adopts SSA, per-lane mask lowering and a reducible CFG, and says VIctory's public architecture informed it. Phases 1–3 (ALU, memory, cross-lane) are done; live routing is behind `XCL_DIRECT_DXIL=1`.

**What XCL does better and the target should keep:**

- The decoder is generated from AMD's machine-readable ISA specification, validated against 23,812 LLVM test instructions, and decodes all 28.97 million instructions of the retail corpus.
- Per-instruction GPU tests, and differential tests that run the same program through both backends and compare final registers and memory.
- Whole-wave regions (reductions and prefix sums written with DPP and permlane) are recognised and emitted as native wave operations. That makes wave64 code correct on 32-lane NVIDIA GPUs.

The best compiler is VIctory's direct SSA backend, plus XCL's generated decoder, whole-wave recognition and differential test harness. An exact dispatcher-style path should stay as a debugging oracle, not as the shipping path.

## Where the frame time goes

Three structural costs explain most of the gap between about 136 ms and the console's 33 ms budget at 30 fps. Two of them are architecture choices, not missing optimisations.

The VIctory fork measured a typical frame in the first room (RTX 4070, draw windows off):

| Where | Time per frame | Cause |
| --- | --- | --- |
| GPU: the title's own command lists | 102 ms | Mostly the per-record clamp before each of about 6,700 indirect draws |
| GPU: refreshing card copies | 16 ms | Shadow-copy memory model |
| GPU: compare lists (finding shader writes) | 10 ms | Shadow-copy memory model |
| CPU submit thread: copying title memory | 41 ms | Shadow-copy memory model |
| CPU submit thread: copying back | 40 ms | Shadow-copy memory model |
| CPU render thread: waiting in present | 77 ms | Waiting for the submit thread above |

Frame time scales with draws at about 32 microseconds a draw, all costs included. Frames where the title draws twice as much are the long ones.

1. **The memory model.** About 81 ms of CPU and 26 ms of GPU time per frame exist only because title memory is copied. Unified heaps remove most of it; see Memory model.
2. **The indirect clamp is a correctness patch.** It exists because a dropped or wrong compute pass leaves garbage arguments, and a draw of four billion vertices resets the display driver. Once the passes that write the arguments translate correctly, clamping can be limited to records from passes known to be dropped, plus a cheap debug check. Removing most of it is the largest single gain available.
3. **Serial submission.** A profile showed the title's render thread inside the submit path for 257 of 292 ms. Recording and submission need their own threads from the start, which the fork added later (`VICTORY_ASYNC_SUBMIT`).

XCL's measured costs are of the same kind but smaller in the parts read: a write-watch scan per submit, pipeline builds on cache misses (mitigated by stand-ins), and wave64 programs split in halves on NVIDIA. Ray tracing will add cost in both, because the console's intersection instructions are emulated in shader code instead of using the PC's RT hardware.

## Code organization, testing and scope

VIctory is better organised and XCL is better tested and broader. Both are accumulating configuration debt quickly.

|  | VIctory fork | XCL |
| --- | --- | --- |
| Layout | 11 crates; GPU 2.2 MB, shaders 1.6 MB, HLE 0.6 MB of Rust; title-specific code isolated in `victory-game` | One crate, 8.6 MB of Rust in 185 files; the largest hand-written file is 416 KB (`hle/d3d12x/real.rs`) |
| Titles exercised | One title, one GPU (RTX 4070) | Five titles; developed on AMD RDNA4, with an NVIDIA branch |
| Tests | Loader tests on a stand-in title, shader differential and instruction tests | 370+ tests: GPU per-instruction tests, a test title whose import table looks like a console game's, and a check that the game folder is byte-identical after a run |
| Bring-up loop | Logs and crash reports | `xcl inspect` and `report.json`: missing imports, called stubs, unmapped paths, shader formats |
| Asset hygiene | Pre-commit allowlist (`cargo xtask policy`) that rejects binaries and long hex or base64 runs | Stated non-goals, plus no SDK headers or keys |
| Switch sprawl | 215 distinct `VICTORY_*` switches, many off by default, some unsafe together | Dozens of `XCL_*` switches |

VIctory's crate split is the right shape: it keeps the platform layer reusable and makes the title-specific part small and visible. XCL's single crate will slow builds and blur boundaries as it grows past 8 MB.

XCL's multi-title scope is what validates a platform layer. A fix that only one title exercises can't be told apart from a title-specific hack. XCL's report-driven loop also lets users without a debugger send actionable data.

XCL's repository was created on 2026-11-20 and already holds 8.6 MB of Rust, and VIctory's status reports date from the same week. At that pace, switch sprawl is the largest maintainability risk. Each switch should either become a default within a release or be deleted, and the supported combinations should be a handful of tested profiles.

## Licensing and legal posture

The two designs carry the same core legal exposure. The architecture changes it in three places: generality, shipped tables and licence compatibility. This is a general reading, not legal advice.

- **Shared exposure: the input files.** Both work only on files the user supplies, and neither ships decryption. But both need unpacked, decrypted game files, and making those means getting around the console's copy protection. That is where anti-circumvention law (US DMCA §1201, EU InfoSoc Directive Art. 6) applies, and it falls on whoever makes the dump.
- **Generality is a legal asset.** Courts have protected reverse engineering for interoperability (*Sega v. Accolade*, *Sony v. Connectix*). XCL describes itself as a general layer and runs five titles. Upstream VIctory describes itself as "An attempt at running GTA VI on PC", which reads as targeting one publisher's game, and Take-Two has taken down and sued GTA reverse-engineering projects before (re3/reVC).
- **BCPack tables are the weakest point in both.** VIctory ships a 78 KB table file that its docs say cannot be derived and that its licence does not cover. XCL ships a 282 KB Rust file generated from that same file. The target design should load these tables at run time from a file the user supplies, and ship none.
- **The licences don't mix.** VIctory is GPL-3.0-or-later and XCL is GPL-2.0-only, so neither can take the other's code without the author's permission. XCL's BCPack decoder came over that way, and the VIctory fork rewrote XCL-inspired fixes from scratch. A new project can take code from one of them, not both, without permission. XCL chose GPL-2.0-only in order to port code from AnyPS5, which is GPL-2.0-only. Five Star Recomp and Leonida are GPL-3.0-or-later like VIctory, so those three can share code; XCL is the odd one out.

## Recommended architecture

The target keeps the shared skeleton and takes each layer from whichever project got it right. Only memory ownership, submission and the tooling are new.

&#91;embedded content: target architecture · layers by origin\]

Read it top down: the game's code calls the loader-bound services, and its graphics calls go straight to the GPU layer. That layer decides where each resource lives and compiles shaders without DXC. D3D12 stays the host API. XCL's `OpenExistingHeapFromAddress` gives it the in-place memory that was the main argument for Vulkan, so Vulkan is an option, not a requirement.

## Vulkan or D3D12

Vulkan fits this kind of layer slightly better on paper, but both projects should stay on D3D12. Neither API is faster in a way that matters here.

| What the layer needs | D3D12 | Vulkan | Edge |
| --- | --- | --- | --- |
| Match the console's API (D3D12.X) | Nearly 1:1: root signatures, descriptor heaps, pipelines, `ExecuteIndirect` | Needs a translation step; vkd3d-proton shows it can be done well | D3D12 |
| Raw memory addresses in shaders | No pointers in DXIL; XCL selects a 4 GiB heap window from the address's top bits | Buffer device address gives real pointers, so a console address becomes one add | Vulkan |
| Descriptors as plain bytes | Opaque heaps; both projects mirror tens of thousands of records a frame | Descriptor buffers keep descriptors as bytes in the layer's own memory | Vulkan |
| GPU reads game memory in place | `OpenExistingHeapFromAddress` | `VK_EXT_external_memory_host` | Tie |
| Shader format to generate | DXIL: LLVM 3.7 bitcode plus signing | SPIR-V: simpler, well specified, with a validator and optimiser | Vulkan |
| 64-lane waves | `[WaveSize(64)]`, Shader Model 6.6+ | Subgroup size control | Vulkan: D3D12's WaveSize works only in compute shaders, while Vulkan can request a size per stage (AMD Windows support for graphics stages unverified) |
| Mesh shaders, ray tracing | Yes (DXR) | Yes (`VK_EXT_mesh_shader`, `VK_KHR_ray_tracing`) | Tie |
| Windows drivers | The main path for NVIDIA, AMD and Intel game drivers | Good on NVIDIA and AMD, weaker on Intel | D3D12 |
| Linux and Steam Deck | Through Proton and vkd3d-proton | Native, though the game's code still needs Wine | Slight Vulkan |
| Debugging tools | PIX, debug layer, GPU-based validation | Validation layers, RenderDoc | Tie |

The driver picks a Vulkan buffer's GPU address, so console addresses still need a base offset added in shaders. That costs one instruction, against a window selection on D3D12.

**Leonida tests this in practice.** Its shaders use buffer device address as expected: a host address is `heap_base + console_va`, one add. Two console details still constrain it:

- Most shaders (25,865 of 26,503) zero the high half of descriptor-table pointers, so shader-visible heaps must sit in the arena's first 4 GB.
- A buffer descriptor's base field is 48 bits. Reaching buffers outside the arena with a negative offset faulted the GPU, so every buffer a descriptor can name has to live in the arena.

It doesn't use descriptor buffers: image descriptors are hashed into a bindless table. It also still keeps shadow copies of the game's own memory, refreshed by write-watch, because those pages aren't imported into Vulkan. On the evidence so far, Vulkan made addressing cheaper but did not remove the copy problem; in-place memory did that on D3D12 for XCL and Five Star Recomp.

**Performance is not the deciding factor.** Both are thin, explicit APIs. In games that ship both backends, results usually land within a few percent, and which one wins varies by game and GPU vendor (general benchmark experience, not measured for this audit). In the VIctory fork's 136 ms frame, nearly all the time goes to memory copies, the indirect clamp and shader quality, at about 32 microseconds a draw all-in. The API call is a small part of that.

- **Starting from scratch:** Vulkan, narrowly, if Linux matters: buffer device address, descriptor buffers and SPIR-V. For Windows with AMD first, D3D12; see Starting from scratch.
- **For XCL and VIctory:** stay on D3D12. Each has megabytes of D3D12 and DXIL code, XCL has already solved in-place memory on D3D12, and vkd3d-proton gives a route to Vulkan and Linux.
- **Either way:** keep the GPU backend behind an interface. A Vulkan backend can then be added if profiling shows descriptor mirroring or address translation costs real time.

## Migration path

Start from XCL. Its memory model is the expensive decision to change later, and it has it right. Its shader backend is already being replaced with the VIctory-style design. VIctory's code can't be copied in without its authors' permission, so its ideas have to be reimplemented.

1. **Finish direct DXIL to parity and make it the default.** Keep the HLSL dispatcher as a test oracle, compared against it in the differential harness.
2. **Split the crate along VIctory's boundaries:** core, PE, loader, HLE, GPU, shader, formats, and a small per-title crate. This is mechanical, with no change in behaviour, and best done before the code grows further.
3. **Move to per-resource memory ownership.** CPU-written memory stays in place, GPU-only memory goes to video-memory pages, and shared resources move at fence boundaries. Drop the per-submit write-watch scans wherever ownership is known.
4. **Build frame capture and replay.** Record one frame's command lists plus the memory they touch, and replay it offline. That gives deterministic speed and picture regressions in CI without loading a game.
5. **Stop clamping indirect arguments by default.** Clamp only records written by passes known to be dropped, and keep a full validator as a debug switch.
6. **Replace switches with profiles.** Each switch either becomes a default within a release or is deleted.
7. **Take the BCPack tables out of the repository** and load them from a user-supplied file.
8. **Prototype native ray tracing.** Keep running the game's BVH builder for correctness, and measure a path that rebuilds acceleration structures with DXR from the same geometry and rewrites traces as `RayQuery`.

From VIctory instead, the order changes. Steps 3 and 4 come first, finishing `VICTORY_INPLACE`, and a second title has to be brought up before any title-specific speed work.

Licensing can change the choice of base. VIctory, Five Star Recomp and Leonida can share code under GPL-3.0-or-later, while XCL can take none of theirs without permission. If reusing code matters more than XCL's lead, start from VIctory and port Five Star Recomp's in-place memory work and structured shader output directly.

## Starting from scratch (Windows, AMD first)

For a new layer targeting Windows on AMD first, with NVIDIA later: Rust, D3D12, in-place memory and shader output written directly as DXIL. The GPU backend sits behind an interface so that Vulkan or Linux can be added later.

**Why D3D12 rather than Vulkan for this target:**

1. Vulkan's Linux advantage doesn't apply.
2. AMD's Windows Vulkan driver reports a 2 GiB maximum allocation (Leonida, RX 6800), so Leonida caps its address arena at 2 GiB. If that limit also applies to imported host memory (untested), the single-range design needs windows anyway, as XCL already uses on D3D12.
3. D3D12 in-place memory is proven on AMD: XCL on RDNA4, VIctory upstream on an RX 6700 XT. Leonida hit an AMD Windows Vulkan driver crash on emulated LDS code.
4. WARP, Microsoft's software renderer, gives CI a second, vendor-neutral GPU on any Windows machine. Five Star Recomp checks instruction behaviour on it.
5. The console API is a D3D12 variant, so no D3D12.X-to-Vulkan translation has to be written.

| Layer | Choice |
| --- | --- |
| Language | Rust for everything that runs; Python only for one-off research scripts |
| Loader | Own PE loader in a child process, a generated TLS carrier DLL, a data-driven import table, KERNELBASE hooks with a copy-on-write overlay |
| System services | Pass through to the PC's XGameRuntime, XAudio2.9 and Opus decoder; run the game's own Bink, BVH builder and FSR 4 DLLs |
| Title memory | Opened in place with `OpenExistingHeapFromAddress` in 4 GiB windows; GPU-only data in VRAM as 64 KiB pages; ownership tracked per resource |
| Buffer descriptors | Decoded in the shader from the game's own bytes: high bits pick the heap window, low bits give the offset into its raw buffer. No mirroring |
| Texture descriptors | A hash from console descriptor to heap slot, updated by watching the small region where they live |
| Shader compiler | Decoder generated from AMD's ISA spec → SSA → per-lane structured control flow → DXIL written directly; first-use compile with a disk cache, background builds and stand-in pipelines |
| Indirect draws | Native `ExecuteIndirect`; argument checks in debug builds only |
| Ray tracing | The game's own BVH builder with emulated intersection first; a native DXR path prototyped later |
| Submission | Recording and submitting on their own threads from the start |
| Licence | GPL-3.0-or-later, so code from VIctory, Five Star Recomp and Leonida can be reused with credit |

**Changes after independent verification (2026-11-25):**

- **Memory is a hybrid, not in place everywhere.** In-place reads cross PCIe at about 31.5 GB/s per direction (PCIe 4.0 x16), against 560 GB/s for the Series X's fast memory. No project has shown in-place memory beating VRAM copies yet. Keep CPU-written and streamed data in place, and GPU-written or GPU-hot data in VRAM.
- **Evaluate `OpenExistingHeapFromFileMapping`.** VIctory measured that it doesn't pin pages (0.2 ms for 256 MiB) and lets the title unmap or reprotect views. Its catch is that it needs sections made with `SEC_COMMIT`.
- **GPU upload heaps** (Agility SDK 1.613+, Windows 11 build 26080+, ReBAR on) let the CPU write straight into VRAM. They fit descriptor records, constants and upload arenas, not memory the CPU reads back. No project uses them yet.
- **AMD AGS intrinsics** give real raw-address loads in D3D12 (`AmdExtD3DShaderIntrinsics_LoadDwordAtAddr`), plus 64-bit atomics and wave intrinsics. Loads only, no stores; AMD only, behind vendor detection.
- **Keep a cheap bound on indirect arguments in release builds.** VIctory's unbounded variant lost the device on records of 2^24 vertices.
- **Minimum 16 GB of VRAM.** A 12 GB card is full from the first world frame in the VIctory fork.
- **AMD CPU first, too.** The game uses SSE4a, CLZERO and MONITORX/MWAITX, which no Intel CPU has, plus CLWB, which only some do; Five Star Recomp emulates them on fault. GTA VI is CPU-bound in crowds even on console, so use a modern Zen 3 or Zen 4 desktop part.

**What AMD first buys:** RDNA runs 64-lane waves natively. In D3D12 only compute shaders can request wave64, so vertex, pixel and native mesh shaders run at the size the driver picks; translating geometry work as compute plus mesh, as XCL does, keeps more of it in wave64. The full wave64-on-32 work waits for NVIDIA. RDNA2 (RX 6000) or newer is the minimum: RDNA2 is the console's own generation, and RDNA1 lacks mesh shaders and ray tracing. Radeon GPU Profiler, Radeon GPU Detective and PIX cover profiling and crash analysis.

**Keeping NVIDIA cheap to add:**

- Keep wave-size assumptions in one compiler pass that recognises whole-wave reductions, so 32-lane support is a pass added later, not a rewrite.
- Emit the barriers shader semantics require. RDNA runs a wave in lockstep and tolerates some missing ones; NVIDIA does not.
- Run WARP in CI from day one.
- Keep DXIL lean: XCL found NVIDIA's driver took 1.4–2.2 times as long to build pipelines from larger DXIL.
- Expect cross-lane operations in vertex and pixel shaders to be the hard part; XCL and Leonida both still call them approximate on 32-lane GPUs.

From the first month: frame capture and replay in CI, an `inspect` command and `report.json`, at least two titles, a few tested profiles instead of switches, and crates split by layer with a small crate per title.

## Roadmap

Seven phases, each closed by a gate that is measured, not judged. The objective is the gates of phases 4 and 5: GTA VI at a steady 30 fps on Windows with an AMD GPU, stable over long sessions. The phases have no dates, because no project has reached this yet and any duration would be a guess.

&#91;embedded content: roadmap · 7 phases, each closed by a measured gate\]

Read it top down: each phase starts only when the gate above it passes. The highlighted phases are the objective, and the dashed one comes after it.

**Reference machine.** Windows 11 build 26080 or newer with Resizable BAR on (for GPU upload heaps); an AMD RDNA2 or newer GPU with at least 16 GB of VRAM; a Zen 3 or Zen 4 desktop CPU with 8 cores, which runs the game's AMD-only instructions natively; 32 GB of RAM. CI adds WARP as a second, vendor-neutral GPU.

### Phase 0: Foundations

- Probe on the reference card: `OpenExistingHeapFromAddress` at 4,095 MiB; `OpenExistingHeapFromFileMapping` with `SEC_COMMIT` sections; GPU upload heap creation; AGS `LoadDwordAtAddr`; `[WaveSize(64)]` in compute; which Shader Model and stages WARP offers on your Windows build.
- Set up crates by layer, a test title with console-shaped imports, `inspect` and `report.json`, a no-game-data check on every commit, and CI on WARP.
- The BCPack tables come from a file the user supplies; none are shipped.

### Phase 1: Boot to menus

- PE loader in a child process, TLS carrier DLL, data-driven import table with a stub database, KERNELBASE hooks with a copy-on-write overlay.
- kernelx memory and threads; XGameRuntime, XAudio2 and Opus passed to the PC's own; an emulation fallback for the AMD-only instructions.
- A logging null D3D12.X device first, then the real one, `PresentX` and frame pacing.
- Shader compiler v1: decoder generated from AMD's ISA spec, SSA, per-lane structuring, direct DXIL, with differential tests on WARP and AMD.
- Pipelines compiled on first use in a separate process, with a disk cache and stand-ins. Use DXC 1.8 or newer for any HLSL fallback.

### Phase 2: Memory and replay

- Memory by owner: CPU-written and streamed data in place; GPU-only and GPU-hot data in VRAM as 64 KiB pages; descriptor records and constants through GPU upload heaps; remaining copies on a copy queue.
- Frame capture and replay, with speed and picture regressions in CI.
- A frame log and GPU timers from the start of this phase.

### Phase 3: A correct world

- Mesh and NGG programs as compute plus mesh, which keeps them in wave64; geometry shaders.
- Shared memory above 32 KB: the console allows 64 KB, HLSL caps it at 32 KB, and XCL caps it too. Split such programs, or use Shader Model 6.10's variable group-shared memory once it ships.
- Native `ExecuteIndirect` with a cheap batched bound in release builds.
- Texture detiling, BCPack, render targets aliased like the console; audio, input, and the game's own Bink DLL.
- Ray tracing through the game's BVH builder with emulated intersection, then measured.

### Phase 4: 30 fps

- Profile with Radeon GPU Profiler against a 33.3 ms budget, copy-back first.
- Recording and submission on their own threads; a pipeline cache built ahead of time; shader clean-up passes; AGS intrinsics where they pay.
- If emulated ray tracing is over budget, prototype rebuilding acceleration structures with native DXR.
- The gate is measured on a fixed route on the reference machine. Digital Foundry measured the console dipping to the upper 20s, worst about 20 fps, in CPU-heavy crowds; the PC build should be no worse.

### Phase 5: Stable

- 4-hour soak sessions; crash and device-loss capture with Radeon GPU Detective; VRAM within 16 GB and RAM measured against 32 GB.
- Saves survive a kill at any point.
- A driver matrix: RDNA2, RDNA3 and RDNA4, two driver versions each. The emulated-LDS crash Leonida hit affected RDNA2 drivers only.
- Switches folded into a few tested profiles.

### Phase 6: NVIDIA (later)

- Wave64 programs split across 32-lane waves, including cross-lane operations in vertex and pixel shaders.
- Lean DXIL, because NVIDIA's driver takes longer to build pipelines from large programs.
- Phases 4 and 5's gates are run again on NVIDIA hardware.

### Top risks

| Risk | Evidence | Caught at |
| --- | --- | --- |
| Memory copies eat the frame | 81 ms a frame in the VIctory fork; 150–230 ms copy-back in an AMD fork (ezbyDev/victory-amd) | Phase 2 |
| In-place memory is slow over PCIe | 31.5 GB/s against 560 GB/s on console; no project has shown it winning | Phase 2 |
| Device loss from bad indirect arguments | VIctory's unbounded variant lost the device | Phase 3 |
| AMD shader compiler crashes or hangs | Leonida's #857; five programs crash or hang in an AMD fork | Phases 1 and 5 |
| Ray tracing lighting never lands | No project has lit the world with it yet | Phases 3 and 4 |
| CPU-bound crowds | The console itself dips there | Phase 4 |
| Legal takedown | Take-Two sued the re3/reVC developers; that case was dismissed with prejudice in 2023 | Every phase: ship no game data, no decryption |

## Sources and limits

This audit reads each project's documentation and module headers, not every line of code. All performance figures are the projects' own measurements; none were reproduced here.

- [fxceless/victory-fork](https://github.com/fxceless/victory-fork): README, `docs/architecture.md`, `docs/asset-policy.md`, module headers of `victory-gpu` (`shadow.rs`, `watch.rs`, `inplace.rs`, `indirect.rs`) and `victory-shader`
- [Marvisak/VIctory](https://github.com/Marvisak/VIctory): upstream status, as quoted in the fork's README
- [xcl-dev/xcl](https://github.com/xcl-dev/xcl): README, `docs/specs/2026-11-20-xcl-design.md`, `docs/specs/2026-11-24-direct-dxil.md`, `HANDOFF.md` (headings and performance notes), module headers of `gpu/uma.rs`, `hle/d3d12x/vram.rs` and `hle/bcpack/`
- [ThatRecompDev/five-star-recomp](https://github.com/ThatRecompDev/five-star-recomp): README, `docs/loader.md`, `docs/d3d12x-shim.md` (game memory on the GPU), source sizes by project
- [ubiquitarianism/leonida](https://github.com/ubiquitarianism/leonida): README, `docs/design.md`, `docs/d3d12_vulkan.md` (the GPU address space and record-and-replay sections)
- Independent verification pass, 2026-11-25: [DirectX-Specs WaveSize](https://github.com/microsoft/DirectX-Specs/blob/master/d3d/HLSL_SM_6_6_WaveSize.md) (compute only), [AMD AGS SDK shader intrinsics](https://github.com/GPUOpen-LibrariesAndSDKs/AGS_SDK) (`LoadDwordAtAddr`), [AMDVLK `vk_physical_device.cpp`](https://github.com/GPUOpen-Drivers/xgl/blob/dev/icd/api/vk_physical_device.cpp) (2 GiB allocation limit), [OpenExistingHeapFromAddress docs](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12device3-openexistingheapfromaddress), [Five Star Recomp `docs/cpu.md`](https://github.com/ThatRecompDev/five-star-recomp/blob/main/docs/cpu.md) (AMD-only instructions), [Digital Foundry's GTA VI console analysis](https://www.youtube.com/watch?v=F3lxGD8HX2k), and the [Take-Two v. re3 docket](https://www.courtlistener.com/docket/60335180/)
- Other projects checked: [Marvisak/VIctory](https://github.com/Marvisak/VIctory), [myokex/victory-amd](https://github.com/myokex/victory-amd), [ezbyDev/victory-amd](https://github.com/ezbyDev/victory-amd), [R0Y00/Xbox2Windows](https://github.com/R0Y00/Xbox2Windows), [pablogonz12/Scarlight](https://github.com/pablogonz12/Scarlight), [WinDurango](https://github.com/WinDurango/WinDurango); none reports a better frame rate in GTA VI's world than the VIctory fork

Open questions: how XCL bounds indirect arguments, and how the two compare on the same scene and GPU.
