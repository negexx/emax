# ID3D12Device3::OpenExistingHeapFromFileMapping permanently leaks the section's commit charge (until reboot), even after the heap is released and the process exits

Suggested Feedback Hub category: Developer Platform > DirectX (also suitable for the DirectX Discord or the DirectX-Specs / DirectX-Graphics-Samples GitHub issue trackers).

## Summary

Opening a heap with `ID3D12Device3::OpenExistingHeapFromFileMapping` over a pagefile-backed `SEC_COMMIT` section leaves roughly the section's size permanently charged against system commit. The charge is not returned when the heap is released, after a fence round trip on a direct queue, after `UnmapViewOfFile` and `CloseHandle`, or after the process exits; only a reboot recovers it. The same sequence using `VirtualAlloc` + `OpenExistingHeapFromAddress`, and a plain `SEC_COMMIT` mapping with no D3D12 calls, both return to baseline immediately, so the leak is specific to `OpenExistingHeapFromFileMapping`. It reproduces on both the WARP software adapter and an AMD GPU (the AMD result is from the original application's probe), with the debug layer off in this repro and both on and off in the original application's probe runs (the repro's `debug` mode was not run), and with both the OS built-in D3D12 runtime and the Agility SDK 1.620.2 runtime; the lost commit was still missing 5 minutes after the process exited.

## Environment

- Windows 11 build 10.0.26300.9974 (Insider/preview), x64
- D3D12 runtime: tested both with the OS built-in runtime and with the Agility SDK 1.620.2 runtime (D3D12Core.dll and d3d12SDKLayers.dll loaded from a `D3D12\` folder next to the exe; the repro prints which one actually loaded)
- Adapters tested:
  - AMD Radeon RX 6650 XT (vendor 0x1002, device 0x73EF), driver 32.0.21045.29003 (measured in the original application, not with the repro below)
  - Microsoft Basic Render Driver (WARP), 10.0.26100.9818 (vendor 0x1414, device 0x008C; used for the repro run below)
- 16 GB RAM, system-managed pagefile, commit limit about 31 GB (CommitLimit = 32,671,580,160 bytes = 31,160 MiB at the time of the repro runs)
- Toolchain for the repro: MSVC 14.52 (x64, C++17) with the matching Windows SDK; links only d3d12.lib, dxgi.lib, kernel32.lib
- Repro meter readings (from `repro.exe meter`, bytes; "free" = `GlobalMemoryStatusEx().ullAvailPageFile`, CommitTotal/CommitLimit from `GetPerformanceInfo`):

| Reading | When | free | CommitTotal | CommitLimit |
|---|---|---|---|---|
| meter 0 | before run (a) | 20,140,478,464 | 12,531,101,696 | 32,671,580,160 |
| meter 1 | after run (a) | 20,159,016,960 | 12,512,563,200 | 32,671,580,160 |
| meter 2 | after run (b) | 20,140,462,080 | 12,531,118,080 | 32,671,580,160 |
| meter 3 | after run (c), process already exited | 19,845,062,656 | 12,826,517,504 | 32,671,580,160 |

## Steps to reproduce

The full source of the repro is at the end of this report and in `docs/reports/2026-11-26-d3d12-openexistingheapfromfilemapping-commit-leak/repro.cpp` (single file, `repro.cpp`, about 200 lines, no dependencies beyond the Windows SDK).

1. Build, from an "x64 Native Tools Command Prompt" (or after running `VsDevCmd.bat -arch=x64`):

   ```
   cl /nologo /std:c++17 /EHsc /W4 /O2 repro.cpp /link d3d12.lib dxgi.lib kernel32.lib
   ```

   Optional, to test the Agility SDK runtime: build a second exe from the same source with `/DEMAX_AGILITY` (this adds the `D3D12SDKVersion` = 620 and `D3D12SDKPath` = `.\D3D12\` exports), and copy `D3D12Core.dll` and `d3d12SDKLayers.dll` from the Agility SDK 1.620.2 `bin\x64` folder into a `D3D12\` folder next to it. `EMAX_AGILITY` is a build define of this repro only, not an emax runtime switch:

   ```
   cl /nologo /std:c++17 /EHsc /W4 /O2 /DEMAX_AGILITY /Fe:repro_agility.exe repro.cpp /link d3d12.lib dxgi.lib kernel32.lib
   ```

   Both exes print, after device creation, whether `D3D12Core.dll` is loaded and whether it comes from the exe's own `D3D12\` folder (yes/no; no path is printed).

2. Close other applications so system commit is quiet (see the note on measurement noise below), then take a baseline:

   ```
   repro.exe meter
   ```

3. Run the two controls, then the failing case, taking a separate `meter` reading after each. Use 256 MiB; do not run the failing case with a large size or in a loop, because the lost commit is only recovered by rebooting.

   ```
   repro.exe filemapping-only 256
   repro.exe meter
   repro.exe address-heap 256 warp
   repro.exe meter
   repro.exe filemapping-heap 256 warp
   repro.exe meter
   ```

   Usage is `repro.exe <mode> [size_mib=256] [adapter=warp|hw] [debug]`. The optional `debug` argument enables the D3D12 debug layer; `hw` selects the first non-software DXGI adapter.

4. Other ways to see the same thing, independent of the repro's own counters:
   - Task Manager > Performance > Memory > "Committed" (the first number of "used/limit"): it should stay about 256 MiB higher after `filemapping-heap` has exited, while the Processes tab shows no process holding the memory.
   - Resource Monitor > Memory tab: the commit summary should show the same increase with no owning process.
   - `repro.exe meter` reads the same system counters (CommitTotal and CommitLimit are what Task Manager shows as Committed).

5. To check persistence, take three `meter` readings 10 seconds apart, run `repro.exe filemapping-heap 256 warp` once (or `repro_agility.exe filemapping-heap 256 warp`), then take `meter` readings immediately and 1, 3 and 5 minutes after the run.

Note on measurement noise: on a normal desktop, other processes change system commit by tens to hundreds of MiB within seconds. For that reason the repro prints its own before/after readings inside one run (a few hundred milliseconds apart), and the separate `meter` readings should be taken with background applications closed and compared against several baseline readings.

## Expected vs actual

Expected: after the heap is released, the GPU work that could reference it has completed (fence round trip), and the mapped view and section handle are closed (and the process has exited), the system commit charge for the section is returned, exactly as it is for a plain `SEC_COMMIT` mapping and for the `OpenExistingHeapFromAddress` path.

Actual: with `OpenExistingHeapFromFileMapping`, the commit charge of the section (about 256 MiB in the 256 MiB repro) is never returned. It is still gone after the process exits and nothing owns it according to the repro's meter. Only a reboot frees it (established in the original application's measurements, below).

## Results

Two kinds of numbers are given below. "Repro" numbers come from the C++ repro in this report, on WARP, 256 MiB. "emax" numbers come from the Rust probe in the application where the problem was first found; they use the same API sequence and were taken with a separate meter process that reads commit-free bytes before and after.

### Repro (this report), WARP, 256 MiB, run once each, in this order

In-process readings (`free` bytes, printed by the repro itself around the call sequence):

| Run | free before | free after release | change | what it shows |
|---|---|---|---|---|
| (a) `filemapping-only 256` | 20,145,352,704 | 20,152,553,472 | +7,200,768 (+6.9 MiB) | commit fully returned |
| (b) `address-heap 256 warp` | 20,110,532,608 | 20,111,212,544 | +679,936 (+0.6 MiB) | commit fully returned |
| (c) `filemapping-heap 256 warp` | 19,704,143,872 | 19,435,446,272 | -268,697,600 (-256.25 MiB) | commit not returned |

Within run (c), after mapping the section and view the free commit was 19,434,287,104, which is 269,856,768 bytes (257.35 MiB) below the start. Opening the heap changed it by only +528,384 bytes (19,434,815,488). After the heap was released, the fence round trip finished, and the view was unmapped and the section handle closed, it was 19,435,446,272: essentially nothing came back. In run (a), the same section/view/unmap/close sequence returned all of it (19,878,522,880 while mapped, back to 20,152,553,472).

Separate `meter` process, before the first run and after each run (each `meter` is a new process started after the previous run had exited):

| Step | free (bytes) | change vs previous | change vs meter 0 |
|---|---|---|---|
| meter 0 (baseline) | 20,140,478,464 | | |
| after (a) | 20,159,016,960 | +18,538,496 | +18,538,496 |
| after (b) | 20,140,462,080 | -18,554,880 (17.7 MiB) | -16,384 |
| after (c) | 19,845,062,656 | -295,399,424 (281.7 MiB) | -295,415,808 (281.7 MiB) |

Both controls stay within about 18 MiB of baseline (background noise); the failing case is down 281.7 MiB after the process has exited. The roughly 25 MiB beyond the 256 MiB section in the separate-meter number is background activity (see the noise note above): further `meter` readings taken at about 5 second intervals afterwards, with no repro running, were 19,892,981,760, 19,855,286,272, 19,859,247,104 and 19,441,455,104, so the machine's background commit moves by hundreds of MiB on its own (the last reading is a further 418 MB lower for reasons unrelated to the repro). The in-process bracket above (256.25 MiB lost, controls within 7 MiB) is therefore the cleaner number for the size of the leak, and the separate-process readings show that it is still missing after the process has exited. That the loss lasts at least 5 minutes after exit is shown by the persistence runs in the next subsection; that it lasts until reboot rests on the emax measurements below (taken on a quieter system).

All HRESULTs in the repro were 0x00000000 (S_OK) for every D3D12/DXGI call in all three runs, and every Win32 call succeeded. The heap returned by `OpenExistingHeapFromFileMapping` reported SizeInBytes 268,435,456 and flags 0x421.

### Persistence and the Agility SDK runtime (repro, WARP, 256 MiB, `filemapping-heap`, one run per runtime)

These two runs were executed by the reporter manually from PowerShell, one after the other, each once, with `repro.exe meter` readings taken from a separate process. The machine was otherwise idle but its background commit still drifted, so each run has three baseline readings 10 seconds apart and the drift is reported next to the result. CommitLimit was 32,671,580,160 bytes throughout. "Free" is commit-free bytes; "loss" is the last pre-run baseline minus the reading (positive means commit is missing).

#### Run 1: OS built-in runtime

The repro reported `D3D12Core.dll: loaded, under exe D3D12\ subdir: no`, so the runtime in use was the OS one.

Baseline (free bytes): 19,090,206,720, then 19,185,971,200, then 19,208,826,880. Mean 19,161,668,266; spread 118,620,160 (113.1 MiB); slope +5.9 MB/s (free commit was rising by 118,620,160 bytes over the 20 seconds).

In-process readings printed by the repro: before 19,200,126,976; section and view mapped 18,930,720,768; heap open 18,929,778,688; after heap release, fence round trip, unmap and close 18,930,995,200. Net in-process loss 269,131,776 bytes (256.66 MiB); mapping the section took 269,406,208 bytes (256.92 MiB) and opening the heap changed free commit by only 942,080 bytes (0.9 MiB). Heap SizeInBytes 268,435,456, flags 0x421, all HRESULTs S_OK (every D3D12 and DXGI call, including OpenExistingHeapFromFileMapping, and every Win32 call succeeded).

Separate `meter` readings after the process exited:

| When | free (bytes) | loss vs last baseline (19,208,826,880) | loss vs in-process "before" (19,200,126,976) |
|---|---|---|---|
| +0 | 18,933,190,656 | 275,636,224 (262.86 MiB) | 266,936,320 (254.57 MiB) |
| +1 min | 18,958,778,368 | 250,048,512 (238.46 MiB) | 241,348,608 (230.17 MiB) |
| +3 min | 18,988,728,320 | 220,098,560 (209.90 MiB) | 211,398,656 (201.60 MiB) |
| +5 min | 18,971,049,984 | 237,776,896 (226.76 MiB) | 229,076,992 (218.46 MiB) |

#### Run 2: Agility SDK 1.620.2 runtime

The repro reported `D3D12Core.dll: loaded, under exe D3D12\ subdir: yes`, so the Agility 1.620.2 D3D12Core was the runtime in use.

Baseline (free bytes), taken after run 1 and its 5-minute sequence: 18,985,242,624, then 19,009,400,832, then 19,013,529,600. Mean 19,002,724,352; spread 28,286,976 (27.0 MiB); slope +1.4 MB/s.

In-process readings printed by the repro: before 19,023,925,248; mapped 18,754,363,392; heap open 18,753,941,504; after release 18,755,387,392. Net in-process loss 268,537,856 bytes (256.09 MiB); mapping the section took 269,561,856 bytes (257.07 MiB) and opening the heap changed free commit by only 421,888 bytes (0.4 MiB). Heap SizeInBytes 268,435,456, flags 0x421, all HRESULTs S_OK, the same as in run 1.

| When | free (bytes) | loss vs last baseline (19,013,529,600) | loss vs in-process "before" (19,023,925,248) |
|---|---|---|---|
| +0 | 18,758,184,960 | 255,344,640 (243.51 MiB) | 265,740,288 (253.42 MiB) |
| +1 min | 18,540,617,728 | 472,911,872 (451.00 MiB) | 483,307,520 (460.91 MiB) |
| +3 min | 18,753,310,720 | 260,218,880 (248.16 MiB) | 270,614,528 (258.07 MiB) |
| +5 min | 18,741,596,160 | 271,933,440 (259.33 MiB) | 282,329,088 (269.25 MiB) |

The +1 minute reading is a transient background spike unrelated to the repro: free commit dropped a further 217,567,232 bytes (207.5 MiB) and was back at the +0 level by +3 minutes.

#### What these two runs show

- Persistence: under both runtimes the loss stays about the size of the section (256 MiB) for at least 5 minutes after the process has exited. Run 1's readings range from 210 to 263 MiB, run 2's from 244 to 259 MiB (leaving out the +1 minute spike). The scatter is background noise on top of the leak: the baselines themselves span 113 MiB (run 1) and 27 MiB (run 2) in 20 seconds, and the baseline was drifting upwards in both runs, which can only hide a loss, not add one. No attempt is made to extrapolate the drift over minutes. The in-process bracket (256.66 and 256.09 MiB, taken within one second) is the least noisy size estimate.
- Run 1's loss did not recover before run 2: run 2's first baseline (18,985,242,624) is 223,584,256 bytes (213.2 MiB) below run 1's last pre-run baseline (19,208,826,880), and only 14,192,640 bytes (13.5 MiB) above run 1's +5 minute reading. Run 2's last baseline is 195,297,280 bytes (186.3 MiB) below run 1's. If run 1's commit had been given back after its 5-minute window, run 2's baseline would have been back near run 1's. (The gap is a little less than 256 MiB because of the same background drift.)
- Where the charge appears: it is taken at section creation (about 269 MB, 257 MiB, in both runs). `OpenExistingHeapFromFileMapping` itself changes free commit by under 1 MiB. After the heap is released, the fence round trip completes and the view is unmapped and the section handle closed, the charge is not returned, whereas the no-D3D12 control (`filemapping-only`) returns all of it in the same sequence. This is consistent with D3D12 (or the kernel graphics stack beneath it) holding a reference to the section object that is never released (a hypothesis; this report has no direct evidence of which component holds it).
- Agility SDK runtime: the Agility 1.620.2 runtime (confirmed loaded from the exe's `D3D12\` folder) leaks the same amount as the OS built-in runtime. Because the behaviour does not depend on which D3D12Core is used, the cause is probably below the D3D12 runtime, in the kernel graphics stack (dxgkrnl) or in how the section object is referenced when a heap is opened from it. This is a hypothesis, not a finding: it is not known which component keeps the reference.

### emax measurements (Rust probe, separate meter process, 256 MiB section, commit-free bytes lost per run)

| Run | bytes lost | MiB |
|---|---|---|
| default, run 1 | 283,983,872 | 270.8 |
| default, run 2 | 263,979,008 | 251.8 |
| default, run 3 | 263,282,688 | 251.1 |
| control (a): corrected release order (heap, then fence round trip, then unmap, then close) | 262,447,104 | 250.3 |
| control (b): debug layer off | 251,899,904 | 240.2 |
| control (c): no CPU view mapped, heap opened from the section handle alone | 277,303,296 | 264.5 |

Additional emax observations:
- Earlier attempts with sections of about 4 GiB exhausted a 31 GB commit limit twice and required a reboot each time.
- Same behaviour on WARP and on the AMD Radeon RX 6650 XT.
- The address-backed path (`VirtualAlloc` + `OpenExistingHeapFromAddress`, same harness, sizes up to 4,294,901,760 bytes) did not leak.

## Controls and what they rule out

| Control | Result | What it rules out |
|---|---|---|
| Plain `SEC_COMMIT` mapping, no D3D12 calls (`filemapping-only`) | Returns to baseline | The leak is not in `CreateFileMappingW` / `MapViewOfFile` / `UnmapViewOfFile` / `CloseHandle` or in the pagefile-backed section itself |
| Address-backed heap (`address-heap`, `VirtualAlloc` + `OpenExistingHeapFromAddress`) | Returns to baseline (repro: +0.6 MiB; emax: no loss up to 4,294,901,760 bytes) | Heap opening in general, the device, the queue/fence usage, and the harness |
| Debug layer | Leaks with it off (repro runs had it off; emax control (b) with it off lost 240.2 MiB). The emax default runs had it on and also leaked | The debug layer is not the cause. (The repro's `debug` argument was not exercised in the runs above.) |
| CPU view | emax control (c), no view mapped and heap opened from the section handle alone: 264.5 MiB lost. The repro, which does map a view, leaked as well | Whether a CPU view exists is irrelevant; none is needed for the leak |
| Release order | emax control (a), corrected order (heap, then fence round trip, then unmap, then close): 250.3 MiB lost. The repro uses this order | Releasing things in the wrong order is not the cause |
| Process exit | Commit still missing after the process has exited: repro separate `meter` readings up to 5 minutes later under both runtimes, and until reboot in the emax runs | It is not delayed per-process cleanup; it is a lasting leak of a kernel object (for example a section reference) |
| D3D12 runtime | OS built-in runtime and Agility SDK 1.620.2 (confirmed loaded from the exe's `D3D12\` folder) both lose about 256 MiB (256.66 and 256.09 MiB in-process) | Not specific to one D3D12Core build; probably below the D3D12 runtime (hypothesis) |
| GPU vendor | Reproduced on WARP (repro and emax) and on an AMD Radeon RX 6650 XT (emax) | Not a vendor driver problem; points at the D3D12 runtime or the shared path |
| GPU work on the heap | The repro creates no resources in the heap and executes no command lists on it; only a fence round trip on the queue. It still leaks | No placed resource or copy is needed |

Hypothesis, not verified: the commit is charged once, at `CreateFileMappingW` (about 269 MB for a 256 MiB section), and `OpenExistingHeapFromFileMapping` itself changes free commit by under 1 MiB. Unmapping the view and closing the section handle returns that charge for a plain section but not for one a D3D12 heap was opened on. So D3D12, or the kernel graphics stack (dxgkrnl) beneath it, appears to hold a reference to the section object that is never released. Because the OS runtime and the Agility 1.620.2 runtime behave the same, the reference is probably not taken or dropped in D3D12Core itself.

## Impact

Applications that stream data through file-mapping heaps leak commit charge on every open until the system runs out of commit. At that point processes fail to start or allocate with error 1455 (ERROR_COMMITMENT_LIMIT, HRESULT 0x800705AF), D3D12/DXGI object creation fails, and the machine needs a reboot. Because nothing owns the leaked charge, it cannot be recovered by closing applications or ending processes. In the original application, two experiments with sections of about 4 GiB exhausted a 31 GB commit limit and required reboots.

## Workaround

Use `VirtualAlloc` (MEM_RESERVE | MEM_COMMIT) memory with `ID3D12Device3::OpenExistingHeapFromAddress`. In the same test harness this path returned all commit, at sizes up to 4,294,901,760 bytes. It does not cover applications that must share a section with another process.

## Not yet tested

- Retail Windows builds; only the Insider/preview build 10.0.26300.9974 was used
- `SEC_RESERVE` sections
- File-backed (non-pagefile) mappings
- The standalone repro's `hw` option (the AMD hardware numbers come from the original application's probe, not from this repro)
- The standalone repro's `debug` option (the original application's probe covered the debug layer on and off)
- Persistence beyond 5 minutes in the standalone repro (the original application's runs showed it until reboot)
- Whether the leak scales exactly with size, and repeated opens in one process (only 256 MiB and one open per run were used, on purpose)

## Privacy note

Usernames, machine names, absolute user paths and email addresses were removed from all output, commands and source before writing this report. Commands use relative paths only; the repro source contains no paths or identifiers other than the adapter name it prints at run time; the repro prints only yes/no for whether D3D12Core.dll came from the `D3D12\` folder, never the path. The persistence and Agility runs were executed by the reporter manually from PowerShell, and only their numbers are reproduced here.

## Full source: repro.cpp

```cpp
// Repro: ID3D12Device3::OpenExistingHeapFromFileMapping leaks commit charge until reboot.
//
// Build (x64 Developer Command Prompt, MSVC, C++17):
//   cl /nologo /std:c++17 /EHsc /W4 /O2 repro.cpp /link d3d12.lib dxgi.lib kernel32.lib
//
// Agility SDK variant (put D3D12Core.dll and d3d12SDKLayers.dll from the Agility SDK
// bin\x64 folder into a D3D12\ folder next to the exe):
//   cl /nologo /std:c++17 /EHsc /W4 /O2 /DEMAX_AGILITY /Fe:repro_agility.exe repro.cpp /link d3d12.lib dxgi.lib kernel32.lib
//
// Usage:  repro.exe <mode> [size_mib=256] [adapter=warp|hw] [debug]
//   meter             print commit-free bytes, CommitTotal and CommitLimit (bytes), then exit
//   filemapping-only  pagefile SEC_COMMIT section + view, NO D3D12 calls (control)
//   address-heap      VirtualAlloc + OpenExistingHeapFromAddress (control)
//   filemapping-heap  SEC_COMMIT section + view + OpenExistingHeapFromFileMapping (the bug)
//
// WARNING: filemapping-heap is expected to lose about <size_mib> of commit until REBOOT.
// Use a small size (256) and run it once. Measure from a separate process with "meter"
// before and after (the loss is still visible after this process has exited).
#include <windows.h>
#include <psapi.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <wrl/client.h>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
using Microsoft::WRL::ComPtr;

#ifdef EMAX_AGILITY  // Agility SDK runtime: needs D3D12Core.dll in .\D3D12\ next to the exe
extern "C" { __declspec(dllexport) extern const UINT D3D12SDKVersion = 620; }
extern "C" { __declspec(dllexport) extern const char* D3D12SDKPath = ".\\D3D12\\"; }
#endif

// Prints whether D3D12Core.dll is loaded and whether it came from the exe's own D3D12\ subdir.
static void PrintCoreModule() {
    HMODULE core = GetModuleHandleW(L"D3D12Core.dll");
    if (!core) { std::printf("  D3D12Core.dll: not loaded (OS runtime)\n"); return; }
    wchar_t core_path[MAX_PATH], exe_path[MAX_PATH];
    GetModuleFileNameW(core, core_path, MAX_PATH);
    DWORD n = GetModuleFileNameW(nullptr, exe_path, MAX_PATH);
    while (n > 0 && exe_path[n - 1] != L'\\') --n;
    std::wstring prefix(exe_path, n);
    prefix += L"D3D12\\";
    bool local = _wcsnicmp(core_path, prefix.c_str(), prefix.size()) == 0;
    std::printf("  D3D12Core.dll: loaded, under exe D3D12\\ subdir: %s\n", local ? "yes" : "no");
}

static bool Ok(const char* what, HRESULT hr) {
    std::printf("  %-44s hr=0x%08lX %s\n", what, (unsigned long)hr, SUCCEEDED(hr) ? "ok" : "FAILED");
    return SUCCEEDED(hr);
}
static bool OkWin32(const char* what, BOOL ok) {
    DWORD e = ok ? 0 : GetLastError();
    std::printf("  %-44s %s (GetLastError=%lu)\n", what, ok ? "ok" : "FAILED", (unsigned long)e);
    return ok != FALSE;
}

struct Commit { unsigned long long avail, total, limit; };
static bool ReadCommit(Commit& c) {
    MEMORYSTATUSEX ms{}; ms.dwLength = sizeof(ms);
    PERFORMANCE_INFORMATION pi{}; pi.cb = sizeof(pi);
    if (!GlobalMemoryStatusEx(&ms) || !GetPerformanceInfo(&pi, sizeof(pi))) return false;
    c.avail = ms.ullAvailPageFile;  // commit limit minus commit total, in bytes
    c.total = (unsigned long long)pi.CommitTotal * pi.PageSize;
    c.limit = (unsigned long long)pi.CommitLimit * pi.PageSize;
    return true;
}
static void PrintCommit(const char* tag) {
    Commit c{};
    if (!ReadCommit(c)) { std::printf("commit[%s]: query failed\n", tag); return; }
    std::printf("commit[%s]: free=%llu CommitTotal=%llu CommitLimit=%llu (bytes)\n", tag, c.avail, c.total, c.limit);
}

static ComPtr<ID3D12Device3> MakeDevice(bool warp, bool debug) {
    if (debug) {
        ComPtr<ID3D12Debug> dbg;
        if (Ok("D3D12GetDebugInterface", D3D12GetDebugInterface(IID_PPV_ARGS(&dbg)))) dbg->EnableDebugLayer();
    }
    ComPtr<IDXGIFactory4> factory;
    if (!Ok("CreateDXGIFactory1", CreateDXGIFactory1(IID_PPV_ARGS(&factory)))) return nullptr;
    ComPtr<IDXGIAdapter> adapter;
    if (warp) {
        if (!Ok("IDXGIFactory4::EnumWarpAdapter", factory->EnumWarpAdapter(IID_PPV_ARGS(&adapter)))) return nullptr;
    } else {
        ComPtr<IDXGIAdapter1> a1;
        for (UINT i = 0; factory->EnumAdapters1(i, &a1) != DXGI_ERROR_NOT_FOUND; ++i) {
            DXGI_ADAPTER_DESC1 d{}; a1->GetDesc1(&d);
            if (!(d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE)) { adapter = a1; break; }
            a1.Reset();
        }
        if (!adapter) { std::printf("  no hardware adapter found\n"); return nullptr; }
    }
    DXGI_ADAPTER_DESC desc{}; adapter->GetDesc(&desc);
    std::printf("  adapter: %ls (vendor 0x%04X device 0x%04X)\n", desc.Description, desc.VendorId, desc.DeviceId);
    ComPtr<ID3D12Device> dev;
    if (!Ok("D3D12CreateDevice(12_0)", D3D12CreateDevice(adapter.Get(), D3D_FEATURE_LEVEL_12_0, IID_PPV_ARGS(&dev)))) return nullptr;
    ComPtr<ID3D12Device3> dev3;
    if (!Ok("QueryInterface(ID3D12Device3)", dev.As(&dev3))) return nullptr;
    PrintCoreModule();
    return dev3;
}

// Direct queue Signal + wait, so the GPU side has finished with everything before memory is freed.
static bool FenceRoundTrip(ID3D12Device* dev) {
    D3D12_COMMAND_QUEUE_DESC qd{}; qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ComPtr<ID3D12CommandQueue> q; ComPtr<ID3D12Fence> f;
    if (!Ok("CreateCommandQueue(DIRECT)", dev->CreateCommandQueue(&qd, IID_PPV_ARGS(&q)))) return false;
    if (!Ok("CreateFence", dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&f)))) return false;
    HANDLE ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    if (!OkWin32("CreateEventW", ev != nullptr)) return false;
    bool ok = Ok("Fence::SetEventOnCompletion", f->SetEventOnCompletion(1, ev)) &&
              Ok("Queue::Signal", q->Signal(f.Get(), 1));
    if (ok) {
        ok = WaitForSingleObject(ev, 10000) == WAIT_OBJECT_0;
        std::printf("  %-44s %s\n", "WaitForSingleObject(fence event)", ok ? "ok" : "TIMEOUT/FAILED");
    }
    CloseHandle(ev);
    return ok;
}

static int RunFileMapping(bool withHeap, SIZE_T bytes, bool warp, bool debug) {
    ComPtr<ID3D12Device3> dev;
    if (withHeap && !(dev = MakeDevice(warp, debug))) return 2;
    PrintCommit("before");
    HANDLE h = CreateFileMappingW(INVALID_HANDLE_VALUE, nullptr, PAGE_READWRITE | SEC_COMMIT,
                                  (DWORD)((unsigned long long)bytes >> 32), (DWORD)bytes, nullptr);
    if (!OkWin32("CreateFileMappingW(SEC_COMMIT)", h != nullptr)) return 3;
    void* view = MapViewOfFile(h, FILE_MAP_WRITE, 0, 0, 0);
    if (!OkWin32("MapViewOfFile", view != nullptr)) { CloseHandle(h); return 3; }
    std::memset(view, 0xA5, bytes);  // touch every page
    PrintCommit("section+view mapped");
    int rc = 0;
    if (withHeap) {
        ComPtr<ID3D12Heap> heap;
        if (Ok("OpenExistingHeapFromFileMapping", dev->OpenExistingHeapFromFileMapping(h, IID_PPV_ARGS(&heap)))) {
            PrintCommit("heap open");
            D3D12_HEAP_DESC hd = heap->GetDesc();
            std::printf("  heap size=%llu flags=0x%X\n", (unsigned long long)hd.SizeInBytes, (unsigned)hd.Flags);
            heap.Reset();  // release the heap first
            std::printf("  heap released\n");
            if (!FenceRoundTrip(dev.Get())) rc = 4;
        } else rc = 4;
    }
    OkWin32("UnmapViewOfFile", UnmapViewOfFile(view));
    OkWin32("CloseHandle(section)", CloseHandle(h));
    dev.Reset();
    PrintCommit("after release (in-process)");
    return rc;
}

static int RunAddressHeap(SIZE_T bytes, bool warp, bool debug) {
    ComPtr<ID3D12Device3> dev = MakeDevice(warp, debug);
    if (!dev) return 2;
    PrintCommit("before");
    void* mem = VirtualAlloc(nullptr, bytes, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    if (!OkWin32("VirtualAlloc(MEM_COMMIT)", mem != nullptr)) return 3;
    std::memset(mem, 0xA5, bytes);
    PrintCommit("memory committed");
    int rc = 0;
    ComPtr<ID3D12Heap> heap;
    if (Ok("OpenExistingHeapFromAddress", dev->OpenExistingHeapFromAddress(mem, IID_PPV_ARGS(&heap)))) {
        PrintCommit("heap open");
        heap.Reset();
        std::printf("  heap released\n");
        if (!FenceRoundTrip(dev.Get())) rc = 4;
    } else rc = 4;
    OkWin32("VirtualFree", VirtualFree(mem, 0, MEM_RELEASE));
    dev.Reset();
    PrintCommit("after release (in-process)");
    return rc;
}

int main(int argc, char** argv) {
    if (argc < 2) {
        std::printf("usage: repro.exe <meter|filemapping-only|address-heap|filemapping-heap> [size_mib=256] [warp|hw] [debug]\n");
        return 1;
    }
    std::string mode = argv[1];
    unsigned long long mib = 256; bool warp = true, debug = false;
    for (int i = 2; i < argc; ++i) {
        if (!std::strcmp(argv[i], "warp")) warp = true;
        else if (!std::strcmp(argv[i], "hw")) warp = false;
        else if (!std::strcmp(argv[i], "debug")) debug = true;
        else mib = std::strtoull(argv[i], nullptr, 10);
    }
    if (mode == "meter") {
        Commit c{};
        if (!ReadCommit(c)) return 1;
        std::printf("free=%llu CommitTotal=%llu CommitLimit=%llu (bytes)\n", c.avail, c.total, c.limit);
        return 0;
    }
    SIZE_T bytes = (SIZE_T)(mib << 20);
    std::printf("mode=%s size=%llu MiB (%llu bytes) adapter=%s debug=%d\n", mode.c_str(), mib,
                (unsigned long long)bytes, warp ? "warp" : "hw", (int)debug);
    if (mode == "filemapping-only") return RunFileMapping(false, bytes, warp, debug);
    if (mode == "filemapping-heap") return RunFileMapping(true, bytes, warp, debug);
    if (mode == "address-heap") return RunAddressHeap(bytes, warp, debug);
    std::printf("unknown mode\n");
    return 1;
}
```
