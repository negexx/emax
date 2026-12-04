---
paths:
  - "crates/emax-gpu/**"
  - "crates/emax-hle/src/d3d12x/**"
---

# GPU backend — D3D12

- Title memory ownership is per resource, never per page: CPU-written and streamed data in place (`OpenExistingHeapFromAddress` heaps), GPU-only and GPU-hot data in VRAM as 64 KiB pages, shared resources moved only at fence boundaries.
- Opened heaps are split into windows under 4 GiB (measured: 4,294,901,760 bytes, i.e. 4,096 MiB − 64 KiB, on RDNA2 — ADR 0003; re-probe per adapter with `cargo xtask probe`). Each window is one whole allocation placed at its 4 GiB boundary, with the stride's last 64 KiB reserved as a separate allocation (ADR 0009). The address's high 32 bits pick a candidate window; the exact window base decides, and offsets subtract that base. Title addresses below 4 GiB need a separately validated mapping (ADR 0009).
- An opened heap pins its pages: the title can no longer decommit or reprotect them. Track that state; don't open ranges the title will later reprotect.
- Section views must not be enabled in any shipping policy until the unmap moves to the last pin owner (for example, the view moves into `RangePin`, or the unmap is deferred until the final lease drops).
- Never map tiles into a heap opened from an address — it removes the device.
- Do not use `OpenExistingHeapFromFileMapping` for title memory: on the probed Windows build it leaks the section's commit until reboot (ADR 0003). The `file_mapping_commit_leak` probe is the re-check gate.
- GPU upload heaps are for descriptor records, constants and upload arenas only — never for memory the CPU reads back.
- Indirect execution: native `ExecuteIndirect`, plus a cheap batched bound on arguments in release builds. A full argument validator exists only behind a debug profile. The first `ExecuteIndirect` or `CreateCommandSignature` call must land together with that release-build bound and its test.
- Recording and submission run on their own threads; the title's render thread never blocks inside submit.
- Pipelines: first-use compile in a background worker with a disk cache; a stand-in pipeline is bound on a miss instead of stalling.
- AGS intrinsics (`LoadDwordAtAddr`) only behind AMD vendor detection, with a non-AGS path that WARP tests exercise.
- Every GPU test runs on WARP by default with the debug layer and GPU-based validation on; `EMAX_TEST_ADAPTER=hw` switches to the real card.
- On device removal, log `GetDeviceRemovedReason` and DRED breadcrumbs through `tracing` before tearing down; the ring-buffer layer dumps the last frames into the crash report.
