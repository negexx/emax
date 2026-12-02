# Phase 1 Track B synthetic title-side graphics entry

**Status** Draft for owner approval. **Planning baseline** `origin/main` at `84f13e15c18e` (full SHA in the execution ledger), after the host-side first-frame merge.

## Goal

Prove that a generated title can call a named Xbox Series graphics entry through emax's real Windows child host, receive an explicit unsupported HRESULT, and leave a verified call count in the existing run report. This is the title-side counterpart to the merged host-side clear and DXGI smoke. It gives later Track B work a tested import boundary while C2b and the Phase 2 memory budget continue independently. [Phase 1 roadmap](2026-11-26-phase1-scope-and-slice-a1-design.md#phase-1-decomposition-agreed-order) · [Host-side first-frame design](2026-11-29-phase1-track-b-first-frame-design.md)

## Approaches

| Approach | Tradeoff |
| --- | --- |
| Keep the current unresolved-import trap | The report identifies the first call that stopped the title. A fixture cannot exercise the graphics entry's failure return or show that the caller continued. |
| Reuse the returning diagnostic stub for one named entry | The child executes the real import path, receives a failing HRESULT and records exactly one call. The existing binder, thunk, and report are sufficient. **Proposed.** |
| Return a fake or host-backed device | The title can continue into COM calls. This requires a separately verified interface layout, lifetime contract, and resource model. |

## Evidence and scope

Microsoft's Xbox GDK sample calls `D3D12XboxCreateDevice` with adapter, parameters, interface ID, and output arguments, and reads an `HRESULT`. SDL 3.4.0 selects `d3d12_xs.dll` for Xbox Series and looks up that function by name before calling it with the GDK function-pointer type. Together these sources support the exact named pair and the fixture's four pointer arguments with a 32-bit return. The fixture uses opaque pointer types. It asserts nothing about an SDK structure layout, an IID's value, other symbol spellings, or which import a particular retail title uses. [Microsoft Xbox GDK sample](https://github.com/microsoft/Xbox-GDK-Samples/blob/main/Samples/Live/InGameStore/DeviceResources.cpp) · [SDL 3.4.0 Series DLL](https://github.com/libsdl-org/SDL/blob/release-3.4.0/src/gpu/d3d12/SDL_gpu_d3d12.c#L76-L86) · [SDL named lookup](https://github.com/libsdl-org/SDL/blob/release-3.4.0/src/gpu/d3d12/SDL_gpu_d3d12.c#L8262-L8276) · [SDL call shape](https://github.com/libsdl-org/SDL/blob/release-3.4.0/src/gpu/d3d12/SDL_gpu_d3d12.c#L8334-L8342)

This slice ends at a diagnostic refusal. Device objects, parameter decoding, queue and `PresentX` work, and real-title observation have separate acceptance. The exact rule applies to every title that calls the named import. A5's D6 gate still requires a verified unresolved-import trap and a matching host status. If the operator wants to observe this exact pair as an unresolved trap, use the pre-change candidate for that observation. [A5 observation runbook](../../runbooks/a5-observation.md#d6-predicate)

## Design

- Add one `Rule::Stub { ret: E_NOTIMPL }` row in `emax-hle` for the module stem `d3d12_xs` and exact by-name symbol `D3D12XboxCreateDevice`. DLL spelling keeps the current ASCII-case and `.dll` suffix normalization. Other DLLs, export spellings, and ordinals take their existing lookup paths. The Windows x64 thunk returns the low 32 bits `0x80004001` as a signed `HRESULT`. It reads and writes zero bytes through the title's argument pointers, including the output slot, and produces no interface. Reuse the existing bounded import counter and `stub` report rule. Per-name evidence lives in the local run report. The existing sanitized summary keeps its current module buckets.
- Add a third generated variant, feature `graphics-fixture`, installed at `target/test-titles/graphics/basic.exe` from `target/test-titles-build-graphics`. The baseline and overlay variants keep their paths and import inventories. Declare the two graphics imports with the fixture's existing `raw-dylib` pattern. The second name, `EmaxSyntheticUnknownGraphicsImport`, is a test-only named import intentionally absent from the production table.
- When the first title argument is exactly `--emax-mode=graphics-entry`, call the known name once and return fixture status `0x55` only when the HRESULT exactly equals `E_NOTIMPL` and the output slot retains its fixture canary. Return `0x56` for a different HRESULT and `0x57` for a changed output. The canary is a pointer to a live fixture-local value. It is checked only for equality and is never used as a device. Adapter, parameters, and IID are opaque to the stub. When the first title argument is exactly `--emax-mode=graphics-unknown`, call only the unknown import. A return from that call is a fixture failure (`0x58`). Other first arguments use the fixture's existing entry path.

## Acceptance

- Parse the generated PE import tables. Only the graphics variant has the named graphics module and its two entries. Baseline and overlay fixtures continue to pass their existing generated-title tests, including the baseline inspect snapshot.
- On `AllowRelocate` and on `ForceRelocate`, the graphics-entry run maps the image, completes the existing report protocol, and returns fixture status `0x55` from the child. The report has one known `stub` call, an uncalled unknown `trap` row, and no terminal trap. The forced run records relocation.
- A normal launcher CLI invocation persists the same positive evidence through `--out` and returns `0x55` as the process status.
- The unknown mode produces a verified `unresolved_import` terminal event whose ID points to the unknown graphics row, with the reserved unresolved-import exit status from both host and launcher. The known graphics stub's count stays zero. A bound row by itself never satisfies an executed result.
- An extended mode spelling or a marker embedded in another argument leaves both graphics call counts at zero and takes the fixture's ordinary path.
- Use synthetic inputs only. The gate runs on the existing Windows generated-title CI selection without a window, GPU device, SDK install, title data, or new runtime configuration. Deliver the result with the existing report schema and dependencies.
