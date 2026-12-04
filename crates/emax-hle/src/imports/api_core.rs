//! Rows for the core Windows API-set contracts (`api-ms-win-core-*`), the census family `api_set_core`. Every row's
//! DLL starts with `api-ms-win-core-`; `family_ownership` in `mod.rs` checks it.

use super::{ImportRule, Key, Rule, RuleTable};
use crate::kernelx;

pub(super) static ROWS: RuleTable = RuleTable(&[
    // Bind these API-set imports to their documented Windows exports through the System32 allowlist.
    ImportRule {
        dll: "api-ms-win-core-sysinfo-l1-1-0",
        key: Key::Name("GetSystemTimeAsFileTime"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "GetSystemTimeAsFileTime",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-0",
        key: Key::Name("GetCurrentThreadId"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "GetCurrentThreadId",
        },
    },
    // Identity, time and capability queries from the selected title's startup imports. Each row keeps the exact
    // API-set contract the selected title imports — api-ms-win-core-processthreads-l1-1-0 and -l1-1-1,
    // api-ms-win-core-sysinfo-l1-1-0 and -l1-2-0, and api-ms-win-core-profile-l1-1-0. The contracts were confirmed
    // against the local Windows downlevel API-set stubs, and each target is the same-symbol Kernel32.dll export.
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-0",
        key: Key::Name("GetCurrentProcessId"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "GetCurrentProcessId",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-0",
        key: Key::Name("GetCurrentProcess"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "GetCurrentProcess",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-0",
        key: Key::Name("GetProcessId"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "GetProcessId",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-sysinfo-l1-1-0",
        key: Key::Name("GetSystemTime"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "GetSystemTime",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-sysinfo-l1-1-0",
        key: Key::Name("GetLocalTime"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "GetLocalTime",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-sysinfo-l1-1-0",
        key: Key::Name("GetTickCount64"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "GetTickCount64",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-sysinfo-l1-2-0",
        key: Key::Name("GetSystemTimePreciseAsFileTime"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "GetSystemTimePreciseAsFileTime",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-profile-l1-1-0",
        key: Key::Name("QueryPerformanceCounter"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "QueryPerformanceCounter",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-profile-l1-1-0",
        key: Key::Name("QueryPerformanceFrequency"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "QueryPerformanceFrequency",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-1",
        key: Key::Name("IsProcessorFeaturePresent"),
        rule: Rule::SystemDll {
            dll: "kernel32.dll",
            symbol: "IsProcessorFeaturePresent",
        },
    },
    // The process exception filter stays host-owned (`2026-12-02-phase1-boot-startup-imports-design.md`): a counted
    // stub returning zero.
    ImportRule {
        dll: "api-ms-win-core-errorhandling-l1-1-0",
        key: Key::Name("SetUnhandledExceptionFilter"),
        rule: Rule::Stub { ret: 0 },
    },
    // Core startup queries (`2026-12-02-phase1-boot-startup-imports-design.md`): the process startup record, the calling
    // thread's error slot (which the file hooks set through the same pair), and the memory query an allocator uses to
    // describe a block. Each is required because the caller reads the structure or value it produces, so an absent
    // export traps instead of installing the `E_FAIL` stub, and each target is the same-named Kernel32.dll export.
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-0",
        key: Key::Name("GetStartupInfoW"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetStartupInfoW",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-errorhandling-l1-1-0",
        key: Key::Name("GetLastError"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetLastError",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-errorhandling-l1-1-0",
        key: Key::Name("SetLastError"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "SetLastError",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-memory-l1-1-0",
        key: Key::Name("VirtualQuery"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "VirtualQuery",
        },
    },
    // Core memory and thread contracts (`2026-12-02-phase1-boot-startup-imports-design.md`): the three memory
    // mutations, thread creation and the wait bind the same kernelx forwards as their kernelx imports, so no title
    // mutation or thread bypasses the title-memory registry or the loader's thread accounting. The contracts are
    // exact: direct kernel32/kernelbase spellings and the memory-l1-1-1/-l1-1-2 variants keep the unknown-import
    // trap.
    ImportRule {
        dll: "api-ms-win-core-memory-l1-1-0",
        key: Key::Name("VirtualAlloc"),
        rule: Rule::Hle(kernelx::VirtualAlloc as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-memory-l1-1-0",
        key: Key::Name("VirtualFree"),
        rule: Rule::Hle(kernelx::VirtualFree as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-memory-l1-1-0",
        key: Key::Name("VirtualProtect"),
        rule: Rule::Hle(kernelx::VirtualProtect as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-0",
        key: Key::Name("CreateThread"),
        rule: Rule::Hle(kernelx::CreateThread as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("WaitForSingleObject"),
        rule: Rule::Hle(kernelx::WaitForSingleObject as *const ()),
    },
    // Thread priority, suspension and stack queries from `2026-12-03-phase1-core-imports-design.md`: each forwards to
    // its same-named Kernel32 export, while `TerminateProcess` below keeps the deliberate trap.
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-2",
        key: Key::Name("SetProcessPriorityBoost"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "SetProcessPriorityBoost",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-0",
        key: Key::Name("GetThreadPriority"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetThreadPriority",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-0",
        key: Key::Name("OpenThread"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "OpenThread",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-0",
        key: Key::Name("ResumeThread"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "ResumeThread",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-0",
        key: Key::Name("SetThreadPriority"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "SetThreadPriority",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-0",
        key: Key::Name("SuspendThread"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "SuspendThread",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-processthreads-l1-1-1",
        key: Key::Name("GetCurrentThreadStackLimits"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetCurrentThreadStackLimits",
        },
    },
    // Synchronisation primitives, lock ownership and event calls forward unchanged; `WaitForSingleObject` above is the
    // only synch entry point the kernelx HLE answers.
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("AcquireSRWLockExclusive"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "AcquireSRWLockExclusive",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("CreateEventA"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "CreateEventA",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("CreateEventW"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "CreateEventW",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("CreateMutexA"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "CreateMutexA",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("CreateSemaphoreExW"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "CreateSemaphoreExW",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("DeleteCriticalSection"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "DeleteCriticalSection",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("EnterCriticalSection"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "EnterCriticalSection",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("InitializeCriticalSection"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "InitializeCriticalSection",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("InitializeCriticalSectionAndSpinCount"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "InitializeCriticalSectionAndSpinCount",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("LeaveCriticalSection"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "LeaveCriticalSection",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("ReleaseMutex"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "ReleaseMutex",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("ReleaseSRWLockExclusive"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "ReleaseSRWLockExclusive",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("ReleaseSemaphore"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "ReleaseSemaphore",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("ResetEvent"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "ResetEvent",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("SetEvent"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "SetEvent",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-1-0",
        key: Key::Name("WaitForSingleObjectEx"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "WaitForSingleObjectEx",
        },
    },
    // `Sleep` reuses the kernelx forward, the same address as the kernelx import.
    ImportRule {
        dll: "api-ms-win-core-synch-l1-2-0",
        key: Key::Name("Sleep"),
        rule: Rule::Hle(kernelx::Sleep as *const ()),
    },
    // The newer synchronisation contract's semaphore and multi-wait calls forward unchanged.
    ImportRule {
        dll: "api-ms-win-core-synch-l1-2-1",
        key: Key::Name("CreateSemaphoreW"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "CreateSemaphoreW",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-synch-l1-2-1",
        key: Key::Name("WaitForMultipleObjects"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "WaitForMultipleObjects",
        },
    },
    // The singly-linked-list primitive forwards to its same-named Kernel32 export.
    ImportRule {
        dll: "api-ms-win-core-interlocked-l1-1-0",
        key: Key::Name("InitializeSListHead"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "InitializeSListHead",
        },
    },
    // Encoding conversions forward to their same-named Kernel32 exports.
    ImportRule {
        dll: "api-ms-win-core-string-l1-1-0",
        key: Key::Name("MultiByteToWideChar"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "MultiByteToWideChar",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-string-l1-1-0",
        key: Key::Name("WideCharToMultiByte"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "WideCharToMultiByte",
        },
    },
    // The legacy string comparison forwards unchanged.
    ImportRule {
        dll: "api-ms-win-core-string-obsolete-l1-1-0",
        key: Key::Name("lstrcmpW"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "lstrcmpW",
        },
    },
    // The two SYSTEMTIME conversions forward to their same-named Kernel32 exports.
    ImportRule {
        dll: "api-ms-win-core-timezone-l1-1-0",
        key: Key::Name("FileTimeToSystemTime"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "FileTimeToSystemTime",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-timezone-l1-1-0",
        key: Key::Name("SystemTimeToFileTime"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "SystemTimeToFileTime",
        },
    },
    // Date and time formatting queries forward unchanged.
    ImportRule {
        dll: "api-ms-win-core-datetime-l1-1-1",
        key: Key::Name("GetDateFormatEx"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetDateFormatEx",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-datetime-l1-1-1",
        key: Key::Name("GetTimeFormatEx"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetTimeFormatEx",
        },
    },
    // Locale lookup and message formatting forward unchanged.
    ImportRule {
        dll: "api-ms-win-core-localization-l1-2-0",
        key: Key::Name("FormatMessageA"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "FormatMessageA",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-localization-l1-2-0",
        key: Key::Name("GetUserDefaultLocaleName"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetUserDefaultLocaleName",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-localization-l1-2-0",
        key: Key::Name("LocaleNameToLCID"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "LocaleNameToLCID",
        },
    },
    // The geography query forwards unchanged.
    ImportRule {
        dll: "api-ms-win-core-localization-l1-2-3",
        key: Key::Name("GetUserDefaultGeoName"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetUserDefaultGeoName",
        },
    },
    // `LocalFree` forwards; allocation stays with the title's own heap.
    ImportRule {
        dll: "api-ms-win-core-heap-l2-1-0",
        key: Key::Name("LocalFree"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "LocalFree",
        },
    },
    // Debugger presence and debug output forward unchanged.
    ImportRule {
        dll: "api-ms-win-core-debug-l1-1-0",
        key: Key::Name("IsDebuggerPresent"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "IsDebuggerPresent",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-debug-l1-1-0",
        key: Key::Name("OutputDebugStringA"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "OutputDebugStringA",
        },
    },
    // The unwind metadata queries forward to their same-named Kernel32 exports.
    ImportRule {
        dll: "api-ms-win-core-rtlsupport-l1-1-0",
        key: Key::Name("RtlCaptureContext"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "RtlCaptureContext",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-rtlsupport-l1-1-0",
        key: Key::Name("RtlLookupFunctionEntry"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "RtlLookupFunctionEntry",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-rtlsupport-l1-1-0",
        key: Key::Name("RtlVirtualUnwind"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "RtlVirtualUnwind",
        },
    },
    // Processor and memory topology queries forward unchanged.
    ImportRule {
        dll: "api-ms-win-core-sysinfo-l1-1-0",
        key: Key::Name("GetLogicalProcessorInformation"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetLogicalProcessorInformation",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-sysinfo-l1-1-0",
        key: Key::Name("GlobalMemoryStatusEx"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GlobalMemoryStatusEx",
        },
    },
    // Thread-group affinity queries and updates forward unchanged.
    ImportRule {
        dll: "api-ms-win-core-processtopology-l1-1-0",
        key: Key::Name("GetThreadGroupAffinity"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetThreadGroupAffinity",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-processtopology-l1-1-0",
        key: Key::Name("SetThreadGroupAffinity"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "SetThreadGroupAffinity",
        },
    },
    // These two pure time conversions under the file contract forward unchanged.
    ImportRule {
        dll: "api-ms-win-core-file-l1-1-0",
        key: Key::Name("FileTimeToLocalFileTime"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "FileTimeToLocalFileTime",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-file-l1-1-0",
        key: Key::Name("LocalFileTimeToFileTime"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "LocalFileTimeToFileTime",
        },
    },
    // The handle-class file calls forward to Kernel32: the file hooks issue real native handles, so the native calls
    // work on them (`2026-12-04-phase1-file-io-design.md`, goal 3).
    ImportRule {
        dll: "api-ms-win-core-file-l1-1-0",
        key: Key::Name("FlushFileBuffers"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "FlushFileBuffers",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-file-l1-1-0",
        key: Key::Name("GetFileSizeEx"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetFileSizeEx",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-file-l1-1-0",
        key: Key::Name("GetFileTime"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetFileTime",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-file-l1-1-0",
        key: Key::Name("SetEndOfFile"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "SetEndOfFile",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-file-l1-1-0",
        key: Key::Name("SetFilePointerEx"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "SetFilePointerEx",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-file-l1-1-0",
        key: Key::Name("SetFileTime"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "SetFileTime",
        },
    },
    // `VirtualQueryEx` is a query, not a mutation, so it forwards; the memory mutations stay kernelx HLE rows above or
    // keep the unknown-import trap.
    ImportRule {
        dll: "api-ms-win-core-memory-l1-1-0",
        key: Key::Name("VirtualQueryEx"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "VirtualQueryEx",
        },
    },
    // Named-pipe state and wait forward unchanged.
    ImportRule {
        dll: "api-ms-win-core-namedpipe-l1-1-0",
        key: Key::Name("SetNamedPipeHandleState"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "SetNamedPipeHandleState",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-namedpipe-l1-1-0",
        key: Key::Name("WaitNamedPipeW"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "WaitNamedPipeW",
        },
    },
    // The ANSI command line forwards the host's own command line, `<host> -- <args>`, the same string the
    // `GetCommandLineW` HLE returns, so the two forms agree. `argv[0]` is the host rather than the title path
    // `GetModuleFileName` reports, and `argv[1]` is the literal `--`; a title-shaped command line for both forms is a
    // recorded follow-up in the spec.
    ImportRule {
        dll: "api-ms-win-core-processenvironment-l1-1-0",
        key: Key::Name("GetCommandLineA"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "GetCommandLineA",
        },
    },
    // A fallback the loader overrides: under either boot mode the loader's file-hook bridge answers the contract name
    // with the close hook before this table is consulted, and the close hook closes a handle the registry does not own
    // natively. The row stays a required forward so a process without hooks still answers like Win32.
    ImportRule {
        dll: "api-ms-win-core-handle-l1-1-0",
        key: Key::Name("CloseHandle"),
        rule: Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "CloseHandle",
        },
    },
    // A child host must not attach title-chosen files to a Windows Error Reporting report, so registration is a
    // counted stub returning zero.
    ImportRule {
        dll: "api-ms-win-core-windowserrorreporting-l1-1-0",
        key: Key::Name("WerRegisterFile"),
        rule: Rule::Stub { ret: 0 },
    },
    // The COM lifetime, memory and GUID calls forward to `combase.dll`.
    ImportRule {
        dll: "api-ms-win-core-com-l1-1-0",
        key: Key::Name("CoCreateGuid"),
        rule: Rule::RequiredSystemDll {
            dll: "combase.dll",
            symbol: "CoCreateGuid",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-com-l1-1-0",
        key: Key::Name("CoCreateInstance"),
        rule: Rule::RequiredSystemDll {
            dll: "combase.dll",
            symbol: "CoCreateInstance",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-com-l1-1-0",
        key: Key::Name("CoInitializeEx"),
        rule: Rule::RequiredSystemDll {
            dll: "combase.dll",
            symbol: "CoInitializeEx",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-com-l1-1-0",
        key: Key::Name("CoTaskMemFree"),
        rule: Rule::RequiredSystemDll {
            dll: "combase.dll",
            symbol: "CoTaskMemFree",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-com-l1-1-0",
        key: Key::Name("CoUninitialize"),
        rule: Rule::RequiredSystemDll {
            dll: "combase.dll",
            symbol: "CoUninitialize",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-com-l1-1-0",
        key: Key::Name("PropVariantClear"),
        rule: Rule::RequiredSystemDll {
            dll: "combase.dll",
            symbol: "PropVariantClear",
        },
    },
    ImportRule {
        dll: "api-ms-win-core-com-l1-1-0",
        key: Key::Name("StringFromGUID2"),
        rule: Rule::RequiredSystemDll {
            dll: "combase.dll",
            symbol: "StringFromGUID2",
        },
    },
    // Module identity and loading (`2026-12-03-phase1-core-imports-design.md`): GetModuleHandle and GetModuleFileName
    // answer for the title's published identity, GetProcAddress refuses the title's base, and LoadLibrary* resolves
    // only in System32. `LoadLibraryW` sits under the newer contract the title imports.
    ImportRule {
        dll: "api-ms-win-core-libraryloader-l1-2-0",
        key: Key::Name("GetModuleHandleA"),
        rule: Rule::Hle(kernelx::module::GetModuleHandleA as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-libraryloader-l1-2-0",
        key: Key::Name("GetModuleHandleW"),
        rule: Rule::Hle(kernelx::module::GetModuleHandleW as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-libraryloader-l1-2-0",
        key: Key::Name("GetModuleFileNameA"),
        rule: Rule::Hle(kernelx::module::GetModuleFileNameA as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-libraryloader-l1-2-0",
        key: Key::Name("GetModuleFileNameW"),
        rule: Rule::Hle(kernelx::module::GetModuleFileNameW as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-libraryloader-l1-2-0",
        key: Key::Name("LoadLibraryExA"),
        rule: Rule::Hle(kernelx::module::LoadLibraryExA as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-libraryloader-l1-2-0",
        key: Key::Name("LoadLibraryExW"),
        rule: Rule::Hle(kernelx::module::LoadLibraryExW as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-libraryloader-l1-2-0",
        key: Key::Name("GetProcAddress"),
        rule: Rule::Hle(kernelx::module::GetProcAddress as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-libraryloader-l1-2-0",
        key: Key::Name("FreeLibrary"),
        rule: Rule::Hle(kernelx::module::FreeLibrary as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-libraryloader-l1-2-1",
        key: Key::Name("LoadLibraryW"),
        rule: Rule::Hle(kernelx::module::LoadLibraryW as *const ()),
    },
    // App-state notifications (`2026-12-03-phase1-core-imports-design.md`): the desktop host is never suspended or
    // constrained, so each register call hands back a token without ever signalling the routine, and each unregister
    // call accepts any token.
    ImportRule {
        dll: "api-ms-win-core-psm-appnotify-l1-1-0",
        key: Key::Name("RegisterAppStateChangeNotification"),
        rule: Rule::Hle(kernelx::RegisterAppStateChangeNotification as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-psm-appnotify-l1-1-0",
        key: Key::Name("UnregisterAppStateChangeNotification"),
        rule: Rule::Hle(kernelx::UnregisterAppStateChangeNotification as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-psm-appnotify-l1-1-1",
        key: Key::Name("RegisterAppConstrainedChangeNotification"),
        rule: Rule::Hle(kernelx::RegisterAppConstrainedChangeNotification as *const ()),
    },
    ImportRule {
        dll: "api-ms-win-core-psm-appnotify-l1-1-1",
        key: Key::Name("UnregisterAppConstrainedChangeNotification"),
        rule: Rule::Hle(kernelx::UnregisterAppConstrainedChangeNotification as *const ()),
    },
]);

#[cfg(test)]
mod tests {
    use super::ROWS;
    use crate::imports::{
        ImportKey, Rule, RuleKind, key_matches, lookup, test_support::system_export,
    };
    use crate::kernelx;

    /// The reviewed first-boot roster: API-set contract, exact symbol, and the Kernel32 export it resolves to.
    const STARTUP_ROSTER: [(&str, &str); 12] = [
        ("api-ms-win-core-sysinfo-l1-1-0", "GetSystemTimeAsFileTime"),
        (
            "api-ms-win-core-processthreads-l1-1-0",
            "GetCurrentThreadId",
        ),
        (
            "api-ms-win-core-processthreads-l1-1-0",
            "GetCurrentProcessId",
        ),
        ("api-ms-win-core-processthreads-l1-1-0", "GetCurrentProcess"),
        ("api-ms-win-core-processthreads-l1-1-0", "GetProcessId"),
        ("api-ms-win-core-sysinfo-l1-1-0", "GetSystemTime"),
        ("api-ms-win-core-sysinfo-l1-1-0", "GetLocalTime"),
        ("api-ms-win-core-sysinfo-l1-1-0", "GetTickCount64"),
        (
            "api-ms-win-core-sysinfo-l1-2-0",
            "GetSystemTimePreciseAsFileTime",
        ),
        ("api-ms-win-core-profile-l1-1-0", "QueryPerformanceCounter"),
        (
            "api-ms-win-core-profile-l1-1-0",
            "QueryPerformanceFrequency",
        ),
        (
            "api-ms-win-core-processthreads-l1-1-1",
            "IsProcessorFeaturePresent",
        ),
    ];

    #[test]
    fn the_startup_roster_is_an_exact_api_set_contract_to_kernel32_export_table() {
        for (contract, symbol) in STARTUP_ROSTER {
            // The row must spell the contract exactly, without the `.dll` suffix, so the table reads as the API-set
            // contract the title imports rather than a wildcard or alias.
            let row = ROWS
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| {
                    panic!("{contract}!{symbol} has a row with the exact contract spelling")
                });
            let expected = Rule::SystemDll {
                dll: "kernel32.dll",
                symbol,
            };
            assert_eq!(row.rule, expected, "{contract}!{symbol}");

            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::SystemDll, "{variant}!{symbol}");
                assert_eq!(source.rule, expected, "{variant}!{symbol}");
            }
        }
    }

    #[test]
    fn startup_roster_symbols_match_exactly() {
        for (contract, symbol) in STARTUP_ROSTER {
            for wrong in [symbol.to_ascii_lowercase(), format!("{symbol}X")] {
                assert_eq!(
                    lookup(contract, ImportKey::Name(&wrong)),
                    None,
                    "{contract}!{wrong} is not a roster row"
                );
            }
        }
    }

    /// The reviewed core startup query roster (`2026-12-02-phase1-boot-startup-imports-design.md`): API-set contract,
    /// exact symbol, and the same-named `kernel32.dll` export the caller requires.
    const CORE_STARTUP_QUERIES: [(&str, &str); 4] = [
        ("api-ms-win-core-processthreads-l1-1-0", "GetStartupInfoW"),
        ("api-ms-win-core-errorhandling-l1-1-0", "GetLastError"),
        ("api-ms-win-core-errorhandling-l1-1-0", "SetLastError"),
        ("api-ms-win-core-memory-l1-1-0", "VirtualQuery"),
    ];

    #[test]
    fn core_contract_startup_queries_are_exact_required_kernel32_rows() {
        for (contract, symbol) in CORE_STARTUP_QUERIES {
            // The row must spell the contract exactly, without the `.dll` suffix, so the table reads as the API-set
            // contract the title imports rather than a wildcard or alias.
            let row = ROWS
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| {
                    panic!("{contract}!{symbol} has a row with the exact contract spelling")
                });
            let expected = Rule::RequiredSystemDll {
                dll: "kernel32.dll",
                symbol,
            };
            assert_eq!(row.rule, expected, "{contract}!{symbol}");

            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::SystemDll, "{variant}!{symbol}");
                assert_eq!(source.rule, expected, "{variant}!{symbol}");
            }
        }
    }

    /// The reviewed core memory and thread contracts (`2026-12-02-phase1-boot-startup-imports-design.md`): API-set
    /// contract, exact symbol, and the same-named `kernelx` forward it must bind.
    const CORE_MEMORY_AND_THREAD: [(&str, &str); 5] = [
        ("api-ms-win-core-memory-l1-1-0", "VirtualAlloc"),
        ("api-ms-win-core-memory-l1-1-0", "VirtualFree"),
        ("api-ms-win-core-memory-l1-1-0", "VirtualProtect"),
        ("api-ms-win-core-processthreads-l1-1-0", "CreateThread"),
        ("api-ms-win-core-synch-l1-1-0", "WaitForSingleObject"),
    ];

    #[test]
    fn core_contract_memory_and_thread_imports_bind_the_kernelx_forwards() {
        for (contract, symbol) in CORE_MEMORY_AND_THREAD {
            let expected = match symbol {
                "VirtualAlloc" => kernelx::VirtualAlloc as *const (),
                "VirtualFree" => kernelx::VirtualFree as *const (),
                "VirtualProtect" => kernelx::VirtualProtect as *const (),
                "CreateThread" => kernelx::CreateThread as *const (),
                "WaitForSingleObject" => kernelx::WaitForSingleObject as *const (),
                other => panic!("{other} has no kernelx forward"),
            };
            // The row must answer the exact contract spelling, and the suffix/case variants the loader accepts for
            // every row, so the title's import table spelling cannot select a different rule.
            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::Hle, "{variant}!{symbol}");
                assert_eq!(source.rule, Rule::Hle(expected), "{variant}!{symbol}");
            }
        }
    }

    #[test]
    fn unlisted_startup_names_and_memory_mutations_have_no_rule() {
        for (dll, symbol) in [
            // Unlisted names under a contract that is otherwise in the table. The last-error pair is the only
            // errorhandling row the startup block binds; the exception, error-mode and thread-ending entry points keep
            // the trap.
            ("api-ms-win-core-processthreads-l1-1-0", "ExitProcess"),
            ("api-ms-win-core-processthreads-l1-1-0", "TerminateProcess"),
            ("api-ms-win-core-errorhandling-l1-1-0", "RaiseException"),
            ("api-ms-win-core-errorhandling-l1-1-0", "SetErrorMode"),
            // The l1-1-1 contract exports this thread mutation, but no startup row binds it, so the new boundary
            // keeps its unknown-import trap.
            ("api-ms-win-core-processthreads-l1-1-1", "SetThreadContext"),
            // The memory mutations exist only through the kernelx forwards, never as system-DLL aliases.
            ("kernel32", "VirtualAlloc"),
            ("kernelbase", "VirtualFree"),
        ] {
            assert_eq!(
                lookup(dll, ImportKey::Name(symbol)),
                None,
                "{dll}!{symbol} must keep the unknown-import trap"
            );
        }
    }

    #[test]
    fn the_process_exception_filter_registration_is_a_counted_stub_returning_zero() {
        const ERRORHANDLING: &str = "api-ms-win-core-errorhandling-l1-1-0";
        const SYMBOL: &str = "SetUnhandledExceptionFilter";

        // The row must spell the contract exactly, without the `.dll` suffix, so a wildcard or alias cannot answer a
        // registration that would change the shared host state.
        let row = ROWS
            .0
            .iter()
            .find(|row| row.dll == ERRORHANDLING && key_matches(&row.key, ImportKey::Name(SYMBOL)))
            .unwrap_or_else(|| panic!("{ERRORHANDLING}!{SYMBOL} has a row"));
        assert_eq!(row.rule, Rule::Stub { ret: 0 }, "{ERRORHANDLING}!{SYMBOL}");

        for variant in [
            ERRORHANDLING.to_owned(),
            format!("{ERRORHANDLING}.dll"),
            ERRORHANDLING.to_ascii_uppercase(),
            format!("{}.DLL", ERRORHANDLING.to_ascii_uppercase()),
        ] {
            let source = lookup(&variant, ImportKey::Name(SYMBOL))
                .unwrap_or_else(|| panic!("{variant}!{SYMBOL} resolves"));
            assert_eq!(source.kind, RuleKind::Stub, "{variant}!{SYMBOL}");
            assert_eq!(source.rule, Rule::Stub { ret: 0 }, "{variant}!{SYMBOL}");
        }
    }

    /// The reviewed core forward roster: API-set contract, exact symbol, and the System32 DLL export the row names, in
    /// table order with the HLE and stub rows omitted. 60 rows target `kernel32.dll`; 7 target `combase.dll`.
    const CORE_FORWARDS: [(&str, &str, &str); 67] = [
        (
            "api-ms-win-core-processthreads-l1-1-2",
            "SetProcessPriorityBoost",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-processthreads-l1-1-0",
            "GetThreadPriority",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-processthreads-l1-1-0",
            "OpenThread",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-processthreads-l1-1-0",
            "ResumeThread",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-processthreads-l1-1-0",
            "SetThreadPriority",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-processthreads-l1-1-0",
            "SuspendThread",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-processthreads-l1-1-1",
            "GetCurrentThreadStackLimits",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "AcquireSRWLockExclusive",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "CreateEventA",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "CreateEventW",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "CreateMutexA",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "CreateSemaphoreExW",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "DeleteCriticalSection",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "EnterCriticalSection",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "InitializeCriticalSection",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "InitializeCriticalSectionAndSpinCount",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "LeaveCriticalSection",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "ReleaseMutex",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "ReleaseSRWLockExclusive",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-1-0",
            "ReleaseSemaphore",
            "kernel32.dll",
        ),
        ("api-ms-win-core-synch-l1-1-0", "ResetEvent", "kernel32.dll"),
        ("api-ms-win-core-synch-l1-1-0", "SetEvent", "kernel32.dll"),
        (
            "api-ms-win-core-synch-l1-1-0",
            "WaitForSingleObjectEx",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-2-1",
            "CreateSemaphoreW",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-synch-l1-2-1",
            "WaitForMultipleObjects",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-interlocked-l1-1-0",
            "InitializeSListHead",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-string-l1-1-0",
            "MultiByteToWideChar",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-string-l1-1-0",
            "WideCharToMultiByte",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-string-obsolete-l1-1-0",
            "lstrcmpW",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-timezone-l1-1-0",
            "FileTimeToSystemTime",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-timezone-l1-1-0",
            "SystemTimeToFileTime",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-datetime-l1-1-1",
            "GetDateFormatEx",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-datetime-l1-1-1",
            "GetTimeFormatEx",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-localization-l1-2-0",
            "FormatMessageA",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-localization-l1-2-0",
            "GetUserDefaultLocaleName",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-localization-l1-2-0",
            "LocaleNameToLCID",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-localization-l1-2-3",
            "GetUserDefaultGeoName",
            "kernel32.dll",
        ),
        ("api-ms-win-core-heap-l2-1-0", "LocalFree", "kernel32.dll"),
        (
            "api-ms-win-core-debug-l1-1-0",
            "IsDebuggerPresent",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-debug-l1-1-0",
            "OutputDebugStringA",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-rtlsupport-l1-1-0",
            "RtlCaptureContext",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-rtlsupport-l1-1-0",
            "RtlLookupFunctionEntry",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-rtlsupport-l1-1-0",
            "RtlVirtualUnwind",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-sysinfo-l1-1-0",
            "GetLogicalProcessorInformation",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-sysinfo-l1-1-0",
            "GlobalMemoryStatusEx",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-processtopology-l1-1-0",
            "GetThreadGroupAffinity",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-processtopology-l1-1-0",
            "SetThreadGroupAffinity",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-file-l1-1-0",
            "FileTimeToLocalFileTime",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-file-l1-1-0",
            "LocalFileTimeToFileTime",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-file-l1-1-0",
            "FlushFileBuffers",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-file-l1-1-0",
            "GetFileSizeEx",
            "kernel32.dll",
        ),
        ("api-ms-win-core-file-l1-1-0", "GetFileTime", "kernel32.dll"),
        (
            "api-ms-win-core-file-l1-1-0",
            "SetEndOfFile",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-file-l1-1-0",
            "SetFilePointerEx",
            "kernel32.dll",
        ),
        ("api-ms-win-core-file-l1-1-0", "SetFileTime", "kernel32.dll"),
        (
            "api-ms-win-core-memory-l1-1-0",
            "VirtualQueryEx",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-namedpipe-l1-1-0",
            "SetNamedPipeHandleState",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-namedpipe-l1-1-0",
            "WaitNamedPipeW",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-processenvironment-l1-1-0",
            "GetCommandLineA",
            "kernel32.dll",
        ),
        (
            "api-ms-win-core-handle-l1-1-0",
            "CloseHandle",
            "kernel32.dll",
        ),
        ("api-ms-win-core-com-l1-1-0", "CoCreateGuid", "combase.dll"),
        (
            "api-ms-win-core-com-l1-1-0",
            "CoCreateInstance",
            "combase.dll",
        ),
        (
            "api-ms-win-core-com-l1-1-0",
            "CoInitializeEx",
            "combase.dll",
        ),
        ("api-ms-win-core-com-l1-1-0", "CoTaskMemFree", "combase.dll"),
        (
            "api-ms-win-core-com-l1-1-0",
            "CoUninitialize",
            "combase.dll",
        ),
        (
            "api-ms-win-core-com-l1-1-0",
            "PropVariantClear",
            "combase.dll",
        ),
        (
            "api-ms-win-core-com-l1-1-0",
            "StringFromGUID2",
            "combase.dll",
        ),
    ];

    /// Names with no `api_core` rule row; the loader's file hooks bind most of them before this table is
    /// consulted. The two console stop calls stay traps.
    const KEPT_AND_FILE_TRAPS: [(&str, &str); 18] = [
        ("api-ms-win-core-processthreads-l1-1-0", "TerminateProcess"),
        (
            "api-ms-win-core-errorhandling-l1-1-0",
            "UnhandledExceptionFilter",
        ),
        ("api-ms-win-core-file-l1-1-0", "CreateDirectoryW"),
        ("api-ms-win-core-file-l1-1-0", "CreateFileW"),
        ("api-ms-win-core-file-l1-1-0", "DeleteFileW"),
        ("api-ms-win-core-file-l1-1-0", "FindClose"),
        ("api-ms-win-core-file-l1-1-0", "FindFirstFileW"),
        ("api-ms-win-core-file-l1-1-0", "FindNextFileW"),
        ("api-ms-win-core-file-l1-1-0", "GetDiskFreeSpaceExW"),
        ("api-ms-win-core-file-l1-1-0", "GetFileAttributesA"),
        ("api-ms-win-core-file-l1-1-0", "GetFileAttributesExW"),
        ("api-ms-win-core-file-l1-1-0", "GetFileAttributesW"),
        ("api-ms-win-core-file-l1-1-0", "GetFileType"),
        ("api-ms-win-core-file-l1-1-0", "ReadFile"),
        ("api-ms-win-core-file-l1-1-0", "RemoveDirectoryW"),
        ("api-ms-win-core-file-l1-1-0", "SetFileAttributesW"),
        ("api-ms-win-core-file-l1-1-0", "WriteFile"),
        ("api-ms-win-core-file-l2-1-0", "MoveFileExW"),
    ];

    #[test]
    fn core_forwards_are_required_rows_that_exist() {
        let mut kernel32 = 0;
        let mut combase = 0;
        for (contract, symbol, target) in CORE_FORWARDS {
            match target {
                "kernel32.dll" => kernel32 += 1,
                "combase.dll" => combase += 1,
                other => panic!("{contract}!{symbol} names an unreviewed target {other}"),
            }
            let expected = Rule::RequiredSystemDll {
                dll: target,
                symbol,
            };
            // The row must answer the exact contract spelling plus the suffix and case variants the loader accepts,
            // so the title's import-table spelling cannot select a different rule.
            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::SystemDll, "{variant}!{symbol}");
                assert_eq!(source.rule, expected, "{variant}!{symbol}");
            }
            assert!(
                system_export(target, symbol).is_some(),
                "{target}!{symbol} is a documented export"
            );
        }
        assert_eq!((kernel32, combase), (60, 7));
    }

    #[test]
    fn core_module_rows_bind_the_title_aware_entry_points() {
        const CORE_MODULE: [(&str, &str); 9] = [
            ("api-ms-win-core-libraryloader-l1-2-0", "GetModuleHandleA"),
            ("api-ms-win-core-libraryloader-l1-2-0", "GetModuleHandleW"),
            ("api-ms-win-core-libraryloader-l1-2-0", "GetModuleFileNameA"),
            ("api-ms-win-core-libraryloader-l1-2-0", "GetModuleFileNameW"),
            ("api-ms-win-core-libraryloader-l1-2-0", "LoadLibraryExA"),
            ("api-ms-win-core-libraryloader-l1-2-0", "LoadLibraryExW"),
            ("api-ms-win-core-libraryloader-l1-2-0", "GetProcAddress"),
            ("api-ms-win-core-libraryloader-l1-2-0", "FreeLibrary"),
            ("api-ms-win-core-libraryloader-l1-2-1", "LoadLibraryW"),
        ];

        for (contract, symbol) in CORE_MODULE {
            let expected = match symbol {
                "GetModuleHandleA" => kernelx::module::GetModuleHandleA as *const (),
                "GetModuleHandleW" => kernelx::module::GetModuleHandleW as *const (),
                "GetModuleFileNameA" => kernelx::module::GetModuleFileNameA as *const (),
                "GetModuleFileNameW" => kernelx::module::GetModuleFileNameW as *const (),
                "LoadLibraryExA" => kernelx::module::LoadLibraryExA as *const (),
                "LoadLibraryExW" => kernelx::module::LoadLibraryExW as *const (),
                "GetProcAddress" => kernelx::module::GetProcAddress as *const (),
                "FreeLibrary" => kernelx::module::FreeLibrary as *const (),
                "LoadLibraryW" => kernelx::module::LoadLibraryW as *const (),
                other => panic!("{other} has no module entry point"),
            };
            // The row must answer the exact contract spelling, and the suffix/case variants the loader accepts for
            // every row, so the title's import table spelling cannot select a different rule.
            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::Hle, "{variant}!{symbol}");
                assert_eq!(source.rule, Rule::Hle(expected), "{variant}!{symbol}");
            }
        }
    }

    #[test]
    fn core_appnotify_rows_bind_the_no_op_entry_points() {
        const CORE_APPNOTIFY: [(&str, &str); 4] = [
            (
                "api-ms-win-core-psm-appnotify-l1-1-0",
                "RegisterAppStateChangeNotification",
            ),
            (
                "api-ms-win-core-psm-appnotify-l1-1-0",
                "UnregisterAppStateChangeNotification",
            ),
            (
                "api-ms-win-core-psm-appnotify-l1-1-1",
                "RegisterAppConstrainedChangeNotification",
            ),
            (
                "api-ms-win-core-psm-appnotify-l1-1-1",
                "UnregisterAppConstrainedChangeNotification",
            ),
        ];

        for (contract, symbol) in CORE_APPNOTIFY {
            let expected = match symbol {
                "RegisterAppStateChangeNotification" => {
                    kernelx::RegisterAppStateChangeNotification as *const ()
                }
                "UnregisterAppStateChangeNotification" => {
                    kernelx::UnregisterAppStateChangeNotification as *const ()
                }
                "RegisterAppConstrainedChangeNotification" => {
                    kernelx::RegisterAppConstrainedChangeNotification as *const ()
                }
                "UnregisterAppConstrainedChangeNotification" => {
                    kernelx::UnregisterAppConstrainedChangeNotification as *const ()
                }
                other => panic!("{other} has no appnotify entry point"),
            };
            // The row must answer the exact contract spelling, and the suffix/case variants the loader accepts for
            // every row, so the title's import table spelling cannot select a different rule.
            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::Hle, "{variant}!{symbol}");
                assert_eq!(source.rule, Rule::Hle(expected), "{variant}!{symbol}");
            }
        }
    }

    #[test]
    fn core_sleep_contract_binds_the_kernelx_forward() {
        let source = lookup("api-ms-win-core-synch-l1-2-0", ImportKey::Name("Sleep"))
            .expect("the synch-l1-2-0 Sleep row resolves");
        assert_eq!(source.kind, RuleKind::Hle, "Sleep binds an HLE rule");
        assert_eq!(source.rule, Rule::Hle(kernelx::Sleep as *const ()));
    }

    #[test]
    fn core_wer_registration_is_a_counted_stub() {
        const WER: &str = "api-ms-win-core-windowserrorreporting-l1-1-0";
        const SYMBOL: &str = "WerRegisterFile";

        let row = ROWS
            .0
            .iter()
            .find(|row| row.dll == WER && key_matches(&row.key, ImportKey::Name(SYMBOL)))
            .unwrap_or_else(|| panic!("{WER}!{SYMBOL} has a row"));
        assert_eq!(row.rule, Rule::Stub { ret: 0 }, "{WER}!{SYMBOL}");

        for variant in [
            WER.to_owned(),
            format!("{WER}.dll"),
            WER.to_ascii_uppercase(),
            format!("{}.DLL", WER.to_ascii_uppercase()),
        ] {
            let source = lookup(&variant, ImportKey::Name(SYMBOL))
                .unwrap_or_else(|| panic!("{variant}!{SYMBOL} resolves"));
            assert_eq!(source.kind, RuleKind::Stub, "{variant}!{SYMBOL}");
            assert_eq!(source.rule, Rule::Stub { ret: 0 }, "{variant}!{SYMBOL}");
        }
    }

    #[test]
    fn core_kept_and_file_traps_have_no_rule() {
        for (contract, symbol) in KEPT_AND_FILE_TRAPS {
            assert_eq!(
                lookup(contract, ImportKey::Name(symbol)),
                None,
                "{contract}!{symbol} must keep the unknown-import trap"
            );
        }
        assert_eq!(
            lookup("api-ms-win-core-file-l1-1-0", ImportKey::Ordinal(1)),
            None,
            "an ordinal from the file contract stays unbound"
        );
    }

    #[test]
    fn handle_contract_close_is_a_kernel32_fallback_the_loader_overrides() {
        const HANDLE: &str = "api-ms-win-core-handle-l1-1-0";
        // The shipped row stays a required Kernel32 forward: it is the answer for a process that installed no file
        // hooks. Under either boot mode the loader's bridge answers the contract name first with its close hook, so
        // this row never drops an overlay-registry handle.
        let expected = Rule::RequiredSystemDll {
            dll: "kernel32.dll",
            symbol: "CloseHandle",
        };
        for variant in [
            HANDLE.to_owned(),
            format!("{HANDLE}.dll"),
            HANDLE.to_ascii_uppercase(),
            format!("{}.DLL", HANDLE.to_ascii_uppercase()),
        ] {
            let source = lookup(&variant, ImportKey::Name("CloseHandle"))
                .unwrap_or_else(|| panic!("{variant}!CloseHandle resolves"));
            assert_eq!(source.kind, RuleKind::SystemDll, "{variant}");
            assert_eq!(source.rule, expected, "{variant}");
        }
        assert!(
            system_export("kernel32.dll", "CloseHandle").is_some(),
            "kernel32.dll!CloseHandle is a documented export"
        );
        assert_eq!(
            lookup(HANDLE, ImportKey::Ordinal(1)),
            None,
            "an ordinal from the handle contract has no row and keeps the trap"
        );
    }

    #[test]
    fn handle_forwards_are_required_kernel32() {
        const HANDLE_FORWARDS: [&str; 6] = [
            "FlushFileBuffers",
            "GetFileSizeEx",
            "GetFileTime",
            "SetEndOfFile",
            "SetFilePointerEx",
            "SetFileTime",
        ];

        for symbol in HANDLE_FORWARDS {
            let expected = Rule::RequiredSystemDll {
                dll: "kernel32.dll",
                symbol,
            };
            let source = lookup("api-ms-win-core-file-l1-1-0", ImportKey::Name(symbol))
                .unwrap_or_else(|| panic!("api-ms-win-core-file-l1-1-0!{symbol} resolves"));
            assert_eq!(source.kind, RuleKind::SystemDll, "{symbol}");
            assert_eq!(source.rule, expected, "{symbol}");
        }
    }

    #[test]
    fn core_rows_are_exactly_the_reviewed_roster() {
        type ExpectedRow = (&'static str, ImportKey<'static>, Rule);

        fn row(contract: &'static str, symbol: &'static str, rule: Rule) -> ExpectedRow {
            (contract, ImportKey::Name(symbol), rule)
        }
        fn sys(contract: &'static str, symbol: &'static str) -> ExpectedRow {
            row(
                contract,
                symbol,
                Rule::SystemDll {
                    dll: "kernel32.dll",
                    symbol,
                },
            )
        }
        fn k32(contract: &'static str, symbol: &'static str) -> ExpectedRow {
            row(
                contract,
                symbol,
                Rule::RequiredSystemDll {
                    dll: "kernel32.dll",
                    symbol,
                },
            )
        }
        fn combase(contract: &'static str, symbol: &'static str) -> ExpectedRow {
            row(
                contract,
                symbol,
                Rule::RequiredSystemDll {
                    dll: "combase.dll",
                    symbol,
                },
            )
        }

        let expected = vec![
            // The startup rows that predate this slice, in table order.
            sys("api-ms-win-core-sysinfo-l1-1-0", "GetSystemTimeAsFileTime"),
            sys(
                "api-ms-win-core-processthreads-l1-1-0",
                "GetCurrentThreadId",
            ),
            sys(
                "api-ms-win-core-processthreads-l1-1-0",
                "GetCurrentProcessId",
            ),
            sys("api-ms-win-core-processthreads-l1-1-0", "GetCurrentProcess"),
            sys("api-ms-win-core-processthreads-l1-1-0", "GetProcessId"),
            sys("api-ms-win-core-sysinfo-l1-1-0", "GetSystemTime"),
            sys("api-ms-win-core-sysinfo-l1-1-0", "GetLocalTime"),
            sys("api-ms-win-core-sysinfo-l1-1-0", "GetTickCount64"),
            sys(
                "api-ms-win-core-sysinfo-l1-2-0",
                "GetSystemTimePreciseAsFileTime",
            ),
            sys("api-ms-win-core-profile-l1-1-0", "QueryPerformanceCounter"),
            sys(
                "api-ms-win-core-profile-l1-1-0",
                "QueryPerformanceFrequency",
            ),
            sys(
                "api-ms-win-core-processthreads-l1-1-1",
                "IsProcessorFeaturePresent",
            ),
            row(
                "api-ms-win-core-errorhandling-l1-1-0",
                "SetUnhandledExceptionFilter",
                Rule::Stub { ret: 0 },
            ),
            k32("api-ms-win-core-processthreads-l1-1-0", "GetStartupInfoW"),
            k32("api-ms-win-core-errorhandling-l1-1-0", "GetLastError"),
            k32("api-ms-win-core-errorhandling-l1-1-0", "SetLastError"),
            k32("api-ms-win-core-memory-l1-1-0", "VirtualQuery"),
            row(
                "api-ms-win-core-memory-l1-1-0",
                "VirtualAlloc",
                Rule::Hle(kernelx::VirtualAlloc as *const ()),
            ),
            row(
                "api-ms-win-core-memory-l1-1-0",
                "VirtualFree",
                Rule::Hle(kernelx::VirtualFree as *const ()),
            ),
            row(
                "api-ms-win-core-memory-l1-1-0",
                "VirtualProtect",
                Rule::Hle(kernelx::VirtualProtect as *const ()),
            ),
            row(
                "api-ms-win-core-processthreads-l1-1-0",
                "CreateThread",
                Rule::Hle(kernelx::CreateThread as *const ()),
            ),
            row(
                "api-ms-win-core-synch-l1-1-0",
                "WaitForSingleObject",
                Rule::Hle(kernelx::WaitForSingleObject as *const ()),
            ),
            // This slice's rows, in table order.
            k32(
                "api-ms-win-core-processthreads-l1-1-2",
                "SetProcessPriorityBoost",
            ),
            k32("api-ms-win-core-processthreads-l1-1-0", "GetThreadPriority"),
            k32("api-ms-win-core-processthreads-l1-1-0", "OpenThread"),
            k32("api-ms-win-core-processthreads-l1-1-0", "ResumeThread"),
            k32("api-ms-win-core-processthreads-l1-1-0", "SetThreadPriority"),
            k32("api-ms-win-core-processthreads-l1-1-0", "SuspendThread"),
            k32(
                "api-ms-win-core-processthreads-l1-1-1",
                "GetCurrentThreadStackLimits",
            ),
            k32("api-ms-win-core-synch-l1-1-0", "AcquireSRWLockExclusive"),
            k32("api-ms-win-core-synch-l1-1-0", "CreateEventA"),
            k32("api-ms-win-core-synch-l1-1-0", "CreateEventW"),
            k32("api-ms-win-core-synch-l1-1-0", "CreateMutexA"),
            k32("api-ms-win-core-synch-l1-1-0", "CreateSemaphoreExW"),
            k32("api-ms-win-core-synch-l1-1-0", "DeleteCriticalSection"),
            k32("api-ms-win-core-synch-l1-1-0", "EnterCriticalSection"),
            k32("api-ms-win-core-synch-l1-1-0", "InitializeCriticalSection"),
            k32(
                "api-ms-win-core-synch-l1-1-0",
                "InitializeCriticalSectionAndSpinCount",
            ),
            k32("api-ms-win-core-synch-l1-1-0", "LeaveCriticalSection"),
            k32("api-ms-win-core-synch-l1-1-0", "ReleaseMutex"),
            k32("api-ms-win-core-synch-l1-1-0", "ReleaseSRWLockExclusive"),
            k32("api-ms-win-core-synch-l1-1-0", "ReleaseSemaphore"),
            k32("api-ms-win-core-synch-l1-1-0", "ResetEvent"),
            k32("api-ms-win-core-synch-l1-1-0", "SetEvent"),
            k32("api-ms-win-core-synch-l1-1-0", "WaitForSingleObjectEx"),
            row(
                "api-ms-win-core-synch-l1-2-0",
                "Sleep",
                Rule::Hle(kernelx::Sleep as *const ()),
            ),
            k32("api-ms-win-core-synch-l1-2-1", "CreateSemaphoreW"),
            k32("api-ms-win-core-synch-l1-2-1", "WaitForMultipleObjects"),
            k32("api-ms-win-core-interlocked-l1-1-0", "InitializeSListHead"),
            k32("api-ms-win-core-string-l1-1-0", "MultiByteToWideChar"),
            k32("api-ms-win-core-string-l1-1-0", "WideCharToMultiByte"),
            k32("api-ms-win-core-string-obsolete-l1-1-0", "lstrcmpW"),
            k32("api-ms-win-core-timezone-l1-1-0", "FileTimeToSystemTime"),
            k32("api-ms-win-core-timezone-l1-1-0", "SystemTimeToFileTime"),
            k32("api-ms-win-core-datetime-l1-1-1", "GetDateFormatEx"),
            k32("api-ms-win-core-datetime-l1-1-1", "GetTimeFormatEx"),
            k32("api-ms-win-core-localization-l1-2-0", "FormatMessageA"),
            k32(
                "api-ms-win-core-localization-l1-2-0",
                "GetUserDefaultLocaleName",
            ),
            k32("api-ms-win-core-localization-l1-2-0", "LocaleNameToLCID"),
            k32(
                "api-ms-win-core-localization-l1-2-3",
                "GetUserDefaultGeoName",
            ),
            k32("api-ms-win-core-heap-l2-1-0", "LocalFree"),
            k32("api-ms-win-core-debug-l1-1-0", "IsDebuggerPresent"),
            k32("api-ms-win-core-debug-l1-1-0", "OutputDebugStringA"),
            k32("api-ms-win-core-rtlsupport-l1-1-0", "RtlCaptureContext"),
            k32(
                "api-ms-win-core-rtlsupport-l1-1-0",
                "RtlLookupFunctionEntry",
            ),
            k32("api-ms-win-core-rtlsupport-l1-1-0", "RtlVirtualUnwind"),
            k32(
                "api-ms-win-core-sysinfo-l1-1-0",
                "GetLogicalProcessorInformation",
            ),
            k32("api-ms-win-core-sysinfo-l1-1-0", "GlobalMemoryStatusEx"),
            k32(
                "api-ms-win-core-processtopology-l1-1-0",
                "GetThreadGroupAffinity",
            ),
            k32(
                "api-ms-win-core-processtopology-l1-1-0",
                "SetThreadGroupAffinity",
            ),
            k32("api-ms-win-core-file-l1-1-0", "FileTimeToLocalFileTime"),
            k32("api-ms-win-core-file-l1-1-0", "LocalFileTimeToFileTime"),
            k32("api-ms-win-core-file-l1-1-0", "FlushFileBuffers"),
            k32("api-ms-win-core-file-l1-1-0", "GetFileSizeEx"),
            k32("api-ms-win-core-file-l1-1-0", "GetFileTime"),
            k32("api-ms-win-core-file-l1-1-0", "SetEndOfFile"),
            k32("api-ms-win-core-file-l1-1-0", "SetFilePointerEx"),
            k32("api-ms-win-core-file-l1-1-0", "SetFileTime"),
            k32("api-ms-win-core-memory-l1-1-0", "VirtualQueryEx"),
            k32(
                "api-ms-win-core-namedpipe-l1-1-0",
                "SetNamedPipeHandleState",
            ),
            k32("api-ms-win-core-namedpipe-l1-1-0", "WaitNamedPipeW"),
            k32(
                "api-ms-win-core-processenvironment-l1-1-0",
                "GetCommandLineA",
            ),
            k32("api-ms-win-core-handle-l1-1-0", "CloseHandle"),
            row(
                "api-ms-win-core-windowserrorreporting-l1-1-0",
                "WerRegisterFile",
                Rule::Stub { ret: 0 },
            ),
            combase("api-ms-win-core-com-l1-1-0", "CoCreateGuid"),
            combase("api-ms-win-core-com-l1-1-0", "CoCreateInstance"),
            combase("api-ms-win-core-com-l1-1-0", "CoInitializeEx"),
            combase("api-ms-win-core-com-l1-1-0", "CoTaskMemFree"),
            combase("api-ms-win-core-com-l1-1-0", "CoUninitialize"),
            combase("api-ms-win-core-com-l1-1-0", "PropVariantClear"),
            combase("api-ms-win-core-com-l1-1-0", "StringFromGUID2"),
            // The module identity and loading rows, in table order.
            row(
                "api-ms-win-core-libraryloader-l1-2-0",
                "GetModuleHandleA",
                Rule::Hle(kernelx::module::GetModuleHandleA as *const ()),
            ),
            row(
                "api-ms-win-core-libraryloader-l1-2-0",
                "GetModuleHandleW",
                Rule::Hle(kernelx::module::GetModuleHandleW as *const ()),
            ),
            row(
                "api-ms-win-core-libraryloader-l1-2-0",
                "GetModuleFileNameA",
                Rule::Hle(kernelx::module::GetModuleFileNameA as *const ()),
            ),
            row(
                "api-ms-win-core-libraryloader-l1-2-0",
                "GetModuleFileNameW",
                Rule::Hle(kernelx::module::GetModuleFileNameW as *const ()),
            ),
            row(
                "api-ms-win-core-libraryloader-l1-2-0",
                "LoadLibraryExA",
                Rule::Hle(kernelx::module::LoadLibraryExA as *const ()),
            ),
            row(
                "api-ms-win-core-libraryloader-l1-2-0",
                "LoadLibraryExW",
                Rule::Hle(kernelx::module::LoadLibraryExW as *const ()),
            ),
            row(
                "api-ms-win-core-libraryloader-l1-2-0",
                "GetProcAddress",
                Rule::Hle(kernelx::module::GetProcAddress as *const ()),
            ),
            row(
                "api-ms-win-core-libraryloader-l1-2-0",
                "FreeLibrary",
                Rule::Hle(kernelx::module::FreeLibrary as *const ()),
            ),
            row(
                "api-ms-win-core-libraryloader-l1-2-1",
                "LoadLibraryW",
                Rule::Hle(kernelx::module::LoadLibraryW as *const ()),
            ),
            // The app-state notification rows, in table order.
            row(
                "api-ms-win-core-psm-appnotify-l1-1-0",
                "RegisterAppStateChangeNotification",
                Rule::Hle(kernelx::RegisterAppStateChangeNotification as *const ()),
            ),
            row(
                "api-ms-win-core-psm-appnotify-l1-1-0",
                "UnregisterAppStateChangeNotification",
                Rule::Hle(kernelx::UnregisterAppStateChangeNotification as *const ()),
            ),
            row(
                "api-ms-win-core-psm-appnotify-l1-1-1",
                "RegisterAppConstrainedChangeNotification",
                Rule::Hle(kernelx::RegisterAppConstrainedChangeNotification as *const ()),
            ),
            row(
                "api-ms-win-core-psm-appnotify-l1-1-1",
                "UnregisterAppConstrainedChangeNotification",
                Rule::Hle(kernelx::UnregisterAppConstrainedChangeNotification as *const ()),
            ),
        ];

        assert_eq!(
            ROWS.0.len(),
            expected.len(),
            "the roster lists every row and no more"
        );
        for (index, (row, (contract, key, rule))) in ROWS.0.iter().zip(expected).enumerate() {
            assert_eq!(row.dll, contract, "row {index} keeps its contract");
            assert!(
                key_matches(&row.key, key),
                "row {index} under {contract} answers a different import"
            );
            assert_eq!(
                row.rule, rule,
                "row {index} under {contract} keeps its rule"
            );
        }
    }
}
