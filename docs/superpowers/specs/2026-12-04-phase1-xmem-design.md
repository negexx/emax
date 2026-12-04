# Phase 1 xmem (slice M) — design

**Date** 2026-12-04 · **Plan** [2026-12-04-phase1-xmem.md](../plans/2026-12-04-phase1-xmem.md) · **Runs alongside** [slice F, file I/O](2026-12-04-phase1-file-io-design.md) and [slice S, system DLLs](2026-12-04-phase1-system-dlls-design.md)

## Intent

The 2026-12-04 census on `main` shows the real title importing 12 functions from `xmem.dll`, and all 12 trap. Engine allocators run in static initialisers, before `WinMain`, so XMem is very likely on the earliest boot path of everything still trapping. The G1 design notes record the target title keeping its constants ring in 185 MB of graphics memory through one `XMemAllocatePhysicalPages` and five `XMemMapPhysicalPages`. Those five views must alias the same physical pages. This slice implements the 12 as HLE on top of the title-memory registry, using page-file sections for physical pages. That is the A2 shape `emax-gpu` already names as `Backing::SectionView`.

## Inputs

- The census and trap list from 2026-12-04 (owner paste). Committed rows carry public API names only.
- `crates/emax-hle/src/kernelx/title_memory.rs`: the registry, its pin/mutation linearisation, and today's eligibility (whole private `MEM_RESERVE|MEM_COMMIT`, `PAGE_READWRITE`).
- `crates/emax-gpu/src/memory/range.rs` `Backing::SectionView { section, offset }`: "`section` is borrowed (A2 owns it)".
- ADR 0003 (in-place windows ≤ 4,294,901,760 bytes, one contiguous allocation per stride) and the rule "never tile-map into a heap opened with `OpenExistingHeapFromAddress`".
- Public GDK documentation on learn.microsoft.com for each function's signature, flags and return convention. SDK headers are never copied into the tree (`cargo xtask policy`).

## The 12 imports

| Group | Imports |
|---|---|
| Allocator | `XMemAlloc`, `XMemFree`, `XMemAllocDefault`, `XMemFreeDefault` |
| Virtual | `XMemVirtualAlloc` |
| Physical pages | `XMemAllocatePhysicalPages`, `XMemFreePhysicalPages`, `XMemMapPhysicalPages`, `XMemMapPhysicalPagesScatter` |
| Queries and misc | `XMemGetWorkingSetStatistics`, `XMemIsToolsMemAvailable`, `XMemTransferMemory` |

## Goals

1. **Allocator.** `XMemAllocDefault`/`XMemFreeDefault` honour the alignment and page-size fields of the 64-bit allocation-attributes word, per its public layout. Small, plain allocations come from a private heap and large or page-aligned ones from `VirtualAlloc`. Memory-type and allocator-id fields are accepted and recorded in a counted event, not acted on. The title imports no `XMemSetAllocationHooks`, so `XMemAlloc`/`XMemFree` call the default pair directly. A free with attributes that do not match the allocation is answered the way the default allocator documents. If that is undocumented, it is refused with a counted event and no free.
2. **`XMemVirtualAlloc`** goes through the registry's `virtual_alloc`, so title mutations keep their one entry point. Console-only allocation and protection bits are translated before the native call:
   - large/64 KiB page requests become ordinary pages, aligned to the documented page size;
   - graphics and GPU-protection bits are stripped and kept as registry metadata for phase 2;
   - write-combine becomes `PAGE_READWRITE`.

   Any bit the public docs do not describe is refused with `ERROR_INVALID_PARAMETER` and a counted event that carries the flag value. A reservation the title marks for physical-page mapping is made with `VirtualAlloc2(MEM_RESERVE | MEM_RESERVE_PLACEHOLDER)` and registered as a placeholder range.
3. **Physical pages are sections.** `XMemAllocatePhysicalPages` creates one page-file-backed section (`CreateFileMapping2`, `SEC_COMMIT`) per call and fills the title's page array. Each page number encodes the allocation's id and page index, so a forged or stale number is detected. `XMemFreePhysicalPages` refuses pages that are still mapped. It closes the section once all its pages are freed.
4. **Mapping.** `XMemMapPhysicalPages` splits the target placeholder and maps the section range with `MapViewOfFile3(MEM_REPLACE_PLACEHOLDER)`. Several maps of the same pages therefore alias, and a write through one view is visible through all of them. Mapping with a null page array unmaps and restores the placeholder, per the public contract. `XMemMapPhysicalPagesScatter` maps runs of consecutive pages as one view each. Each mapped view is registered with `Backing::SectionView { section, offset }`. The registry owns the section handle and `emax-gpu` borrows it, as `range.rs` says. Pins and unmaps linearise the same way pins and frees do today.
5. **Page-size floor.** Windows maps section views only at 64 KiB allocation granularity. 64 KiB pages are supported. 2 MiB clusters can be allocated, but mapping one is refused with `ERROR_NOT_SUPPORTED`, because this layer creates no 2 MiB-aligned reservation; `MEM_2MB_PAGES` reservations are refused for the same reason. A 4 KiB physical-page request that cannot be laid out on 64 KiB boundaries is refused with a counted event, not emulated by copying. The first observation will show whether the title needs either.
6. **Queries.** `XMemIsToolsMemAvailable` returns false. `XMemGetWorkingSetStatistics` refuses with the documented failure code (`ERROR_NOT_SUPPORTED` for any non-null out-pointer, `ERROR_INVALID_PARAMETER` for null) and a counted event: the `XMEM_WORKING_SET_STATISTICS` structure page is authorization-restricted, so its field layout is not publicly documented, and writing a guessed layout would hand the title invented numbers. The call never writes through the buffered-out pointer, which stays untouched. Filling the structure is deferred until Microsoft publishes the layout.
7. **`XMemTransferMemory`** is implemented only if its public documentation fully specifies the behaviour. Otherwise it is a counted stub that returns the documented failure code, and the spec records it as a deliberate stop. The builder does not guess semantics.
8. **Rows.** All 12 rows sit in `imports/platform.rs` under `dll: "xmem"` as `Rule::Hle`. The HLE code lives in a new `kernelx/xmem.rs`, which `kernelx.rs` declares.

## Non-goals

- Opening GPU heaps over these ranges, VRAM placement and ownership tracking (phase 2).
- `XMemSetAllocationHooks`, allocator tracking for tools, and title memory accounting beyond the statistics call.
- `D3D12ConfigureVirtualMemoryX` (`d3d12_xs`, track B).
- Changing ADR 0003 (ADR 0009 decision 1 probes come first).

## Anti-goals

- A copy-based emulation of physical pages. Aliased views must alias.
- A mutation of title memory that bypasses the registry.
- Any tile mapping into a range a heap may be opened over.
- Guessed flag semantics. Unknown bits are refused, never ignored.

## Approaches

| Approach | Verdict |
|---|---|
| **Page-file sections + placeholder mapping** (chosen) | Real aliasing, matches `Backing::SectionView`, and fits ADR 0003's in-place model. Costs: 64 KiB granularity, and placeholder bookkeeping in the registry. |
| `VirtualAlloc` per map plus copy on remap | Rejected: the five constants-ring views would diverge silently. |
| Reserved D3D12 tiled resources as "physical pages" | Rejected: needs the GPU layer at boot, and tile mapping is the device-removal trap the project rules forbid. |

## File ownership (parallel with F and S)

M owns `crates/emax-hle/src/imports/platform.rs`, `crates/emax-hle/src/kernelx.rs`, `crates/emax-hle/src/kernelx/title_memory.rs` and a new `crates/emax-hle/src/kernelx/xmem.rs`, plus `crates/emax-hle/tests/` files it adds. It touches `crates/emax-gpu/src/memory/range.rs` only if `SectionView` needs a doc or field change, and that needs a note in the PR. M does not touch `imports/mod.rs`, `lib.rs`, `crt.rs`, `title.rs`, `kernelx/module.rs` or the loader. Win32 calls the `windows` crate's enabled features lack go through `windows::core::link!`. `Cargo.toml` is not edited.

## Acceptance

1. Roster test: the 12 `xmem` rows are `Hle`. A misspelled name, an ordinal and `xmem!VirtualAlloc` still trap.
2. Allocator tests: alignment from the attributes word is honoured (property test over the documented alignment range); alloc/free round-trips; a mismatched free is refused.
3. Section tests: allocate N pages, map them at two placeholder addresses, write through one view and read through the other; unmap restores the placeholder; free while mapped is refused; a forged page number is refused; scatter with two runs maps two views.
4. Registry tests: a pinned mapped range refuses unmap with `ERROR_BUSY`; pin and unmap linearise (same shape as `title_memory_linearizes_pin_and_mutation`); `try_pin` on a mapped view returns `Backing::SectionView` with the right offset.
5. Flag tests: each translated bit; an undocumented bit is refused.
6. **Deliberate stops.** Working-set statistics and `XMemTransferMemory` are counted refusals returning the failure code, writing no caller memory (goals 6 and 7); no test asserts registry-derived statistics.
7. Census on `main` after merge: the 12 `xmem` rows bind.
8. The project's "done" list, plus a `reviewer` pass. Physical-page and registry changes count as complex (Sonnet).

## Left to the builder

- Page-number encoding, as long as it detects forged and stale numbers.
- Whether placeholders are tracked inside `TitleMemoryRegistry` or in a sibling table under the same state lock. Pin/mutation linearisation must cover both.
- The heap-versus-`VirtualAlloc` threshold in the default allocator.

## First observation

- Every `MEM_RESERVE | MEM_64K_PAGES` reservation becomes a placeholder. A title that later commits such a range with plain `VirtualAlloc(MEM_COMMIT)` fails natively and visibly. If the census shows that pattern, the fix is `MEM_REPLACE_PLACEHOLDER | MEM_COMMIT` in the kernelx `VirtualAlloc` for a registered placeholder.
- Mapping into a graphics-only (`PAGE_NOACCESS`) placeholder is covered by `map_into_readonly_and_graphics_only_placeholders`, which maps and unmaps one page in each kind of placeholder.
