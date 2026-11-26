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
