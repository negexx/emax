# ADR 0002 — Base architecture and stack

**Status:** Accepted
**Date:** 2026-11-25

## Context

emax is a new Xbox Series → PC compatibility layer targeting Windows on AMD first, NVIDIA later. The audit `Xbox Series → PC compatibility layers architecture audit.md` (2026-11-25) compared VIctory (fork), XCL, Five Star Recomp and Leonida. All share one skeleton (native x64, custom PE loader, reimplemented console libraries, RDNA2 → DXIL, D3D12) and differ on memory model, file hooks, shader backend and reuse of the title's own DLLs.

## Decision

- **Language:** Rust, Cargo workspace split by layer (VIctory's crate boundaries) with small per-title crates. Python only for research scripts.
- **Host API:** D3D12, behind a backend interface so Vulkan can be added later. Bindings: `windows` crate.
- **Memory:** hybrid, ownership per resource — CPU-written/streamed data in place via `OpenExistingHeapFromAddress` (XCL, Five Star Recomp) in <4 GiB windows; GPU-only/hot data in VRAM 64 KiB pages; shared data moved at fences. `OpenExistingHeapFromFileMapping` to be evaluated in phase 0.
- **Shaders:** decoder generated from AMD's ISA spec → SSA → per-lane structured IR → DXIL written directly (VIctory's design), with XCL-style whole-wave recognition and differential tests; HLSL dispatcher only as an oracle.
- **Loader:** child process, TLS carrier DLL, data-driven import table, KERNELBASE hooks with COW overlay (XCL's design).
- **Reuse:** pass through to XGameRuntime, XAudio2.9, Opus; run the title's own Bink 2, BVH builder and FSR 4 DLLs.
- **Submission:** recording and submission on their own threads from the start.
- **Indirect:** native `ExecuteIndirect` with a cheap release-build bound.
- **Diagnostics:** `tracing`, with a Tracy layer and an in-memory ring-buffer layer for crash reports.
- **Tests/CI:** cargo-nextest + insta; GitHub Actions on hosted Windows (WARP) plus a hardened self-hosted AMD runner (`.claude/docs/ci-runner.md`).
- **Licence:** GPL-3.0-or-later.

## Alternatives considered

- **Vulkan:** buffer device address, descriptor buffers and SPIR-V are nicer on paper, but the Linux advantage doesn't apply, AMD's Windows Vulkan driver reports a 2 GiB max allocation, and Leonida still needed shadow copies. Rejected for now; kept possible through the backend interface.
- **Shadow-copy memory (VIctory):** 81 ms CPU + 26 ms GPU per frame spent copying in the fork. Rejected.
- **HLSL + DXC at run time (XCL main path):** slow on large programs, output size varies by DXC version, dispatcher loops hide control flow. Kept only as a test oracle.
- **Single crate (XCL):** blurs boundaries and slows builds past 8 MB. Rejected.
- **GPL-2.0-only:** would allow XCL code but block VIctory, Five Star Recomp and Leonida code. Rejected.
- **Managed host (Five Star Recomp, .NET):** GC and JIT warm-up risk frame pacing. Rejected.
- **Ahead-of-time shader translation (Leonida):** hours-long builds, ~30 GB work files, tied to one game version. Rejected.

## Consequences

- Positive: no copies for CPU-written data; no DXC dependency at run time; reusable platform crates; code can be borrowed with credit from three GPL-3.0 projects.
- Negative: in-place memory crosses PCIe (~31.5 GB/s vs 560 GB/s on console), so ownership tracking is mandatory; we must write a DXIL bitcode writer; XCL's code can't be reused, only its ideas.
- Neutral: Windows-only until a Vulkan backend exists; AMD-only CPU instructions need a fault-emulation path on other CPUs.

## How to revisit

ADRs are immutable once committed. If this decision turns out wrong, write a new ADR that supersedes this one — don't edit this in place.
