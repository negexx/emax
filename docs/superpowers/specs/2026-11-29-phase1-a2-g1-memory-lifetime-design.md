# A2–G1 title-memory lifetime design

**Date** 2026-11-29

**Status** Proposed. [Implementation plan](../plans/2026-11-29-phase1-a2-g1-memory-lifetime.md)

## Goal

A synthetic title allocation made through the bound kernelx path can back a shipping G1 window. While the window or GPU work holds it, the title's free, decommit and reprotect calls must fail. After the window closes, the GPU completes, and the last window reference releases the heap and pin, those calls can succeed. Prove that path on WARP with a real copy and the production registry. This delivers the memory lifetime slice of A2 and G1.

Today `kernelx::VirtualAlloc` forwards directly to Win32. `WindowTable` acquires a `TitleMemory` pin before opening the heap, but only tests and measurements supply providers. Window close snapshots submitted fence values and depends on callers having enqueued every recording that names the buffer. `Touch` and `Claim` are currently visible only after the submit worker reaches their steps.

## Design choices

- Use the existing `TitleMemory` contract. Store allocation state in `emax-hle`, the crate that owns the actual kernelx mutation entry points. A loader-side registry would need a new callback interface back into the loader and would still have to make the HLE mutations atomic with pins.
- Hold a whole-window pin from heap open through final teardown. A registry based on write claims alone would leave reads and the record-before-submit gap uncovered. Fence-based per-submission ownership supplements the window pin.
- Admit window-backed recordings through a window-aware API. A recording admitted before close can still submit safely because it owns a window reference. Close removes the window from discovery immediately. A caller racing after close cannot start a new recording through that window. This avoids waiting for a worker or adding an admission lock across driver calls.

## Supported title memory and binding

Use one registry per child host process, matching its one-title lifetime. The registry implements `TitleMemory` in the normal `emax-hle` build and exposes the same provider used by the HLE entry points. Preserve the existing Win32 ABI and behavior for ordinary unpinned allocations and mutations through the supported bindings. Bind `kernelx!VirtualAlloc`, `kernelx!VirtualFree` and `kernelx!VirtualProtect` through the HLE table. Audit other currently reachable bindings for the same mutations and route any existing alias through the same provider. Statically unsupported aliases, direct native calls, and additional memory APIs stay outside the supported title path. Admit only allocations whose mutations are controlled by this path.

The initial eligible shape is one whole private `VirtualAlloc` reservation created with `MEM_RESERVE | MEM_COMMIT` and `PAGE_READWRITE`. Register only after native success. Check the actual page-rounded committed extent and allocation base before publishing it. A pin requires a matching base and whole eligible extent, with checked arithmetic. Multiple pins on one allocation are independent. Unsupported shapes and partial ranges cannot acquire a G1 pin. For an eligible allocation without pins, a successful partial commit, decommit or protection change may conservatively remove its eligibility for the rest of that allocation's lifetime. A failing native operation leaves its eligibility intact. Releasing an allocation clears its registry entry. Reusing the same address creates a fresh entry.

Serialize title memory mutations, and publish a mutation in progress under the same registry lock that admits pins. A mutation touching a pinned allocation fails immediately with `ERROR_BUSY` via the normal API return shape, including `MEM_RELEASE` with size zero and an unaligned address/length which rounds onto the allocation. Preserve the caller's `VirtualProtect` output on refusal. The registry may refuse a concurrent pin while it cannot certify the range. A successful native mutation publishes its metadata result before the reservation clears. Do not hold the registry state lock across a native memory call. `unpin` only updates registry state, and never enters GPU code or waits on the title's mutation lock. Preserve the native result and last error for forwarded calls.

## Window-backed recording and retirement

`WindowTable::record_window` admits one open window on the same device and gives its buffer to a recording job on the existing worker pool. A tracked recording may only submit to its originating spine. A wrong queue or spine rejects the entire enqueue before private fence assignment. Keep unmanaged window buffer and GPU-address helpers as test/measurement access. The shipping path obtains the buffer through the worker callback, and every unsafe use of a native handle or GPU address derived there must stay within the tracked recording.

The window reference travels through the queued recording request, the finished recording, and the accepted submission's existing allocator retirement. Rejection, abandoned recording, or local recording failure can release a reference once the worker is done and no GPU execution can reach it. Transfer successful allocators to retirement before the first queue operation. A valid list in a mixed failed submission keeps its reference through its private fence. A failed queue operation or unwind after dispatch follows the existing conservative leak path when GPU state is unknown, including ownership added during a concurrent failure. Canceling a completion wait or dropping a ticket does not release a live window.

Close removes the window from lookup and preserves the existing retirement for test callers that use the raw helpers. The closed range remains reserved against overlap and counts toward the existing window cap until the last reference releases the buffer, heap, view if any, and pin, in that order. Drop the last reference outside the table lock. A stable window identity, including while closing, prevents stale bookkeeping from clearing a different window's reservation. Open or close never waits for recording or GPU execution while holding a table or registry lock.

## Submit-time ledger visibility

Publish declared `Item::Touch` and `Item::Claim` as part of enqueue acceptance. A blocked submit worker must not hide accepted writes or last use. The ledger must expose neither a partial batch nor bookkeeping from a rejected enqueue. The submit worker must not issue queue work before the accepted batch's metadata exists. Keep the ordinary workload's fast path for submissions with no ledger items. Existing ticket, callback, queue ordering and mixed-recording behavior continue. Keep conservative declarations for an accepted submission even if some of its lists later fail. The registry bases mutation refusal on pins, so ordinary CPU/GPU read hazards remain covered when no write claim exists.

## Acceptance and scope

- On WARP, invoke the kernelx function pointers returned by the import rule table, open a `WindowPolicy::SHIPPING` window with their production registry, and record a real copy into it. Keep GPU work behind a fixture fence, close the window, and demonstrate refusal of free, decommit and reprotect. Release the fence, verify the copied bytes and wait for retirement before demonstrating that reprotect and release succeed. Separately verify that the loader writes those same entry points into a synthetic image's IAT. The GPU fixture runs in its own test process with the production provider.
- Use barriers to prove close racing recording admission, refusal after close, abandoned and failed record cleanup, and accepted work held through device failure. Verify that a second observer cannot see a phantom write from a rejected enqueue. Preserve the existing synthetic-title, G1 correctness and 50 µs p99 enqueue gates.
- Keep Rust on Windows x64 with the existing `windows` bindings. Use synthetic memory and synthetic titles only. Keep the existing 50 µs p99 G1 enqueue threshold and report WARP and AMD separately.
- Whole private allocations only. Section views, partial windows, general kernelx thread/memory emulation, real-title launch, 32-bit shader ABI, G2 migration, and general wait/watchdog redesign stay in their respective follow-up slices. Keep ADR 0006 approval separate from implementation. Closing this slice does not by itself close the Phase 1 or Phase 2 phase gate.
