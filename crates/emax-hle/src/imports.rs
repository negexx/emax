//! The A1 import rule table: `(dll, name-or-ordinal)` → how the loader resolves the import.
//!
//! One table searched linearly. The resolver's order of precedence (config alias → own HLE → pass-through → title's own
//! DLL → allowlisted system DLL → logging stub, from `.claude/rules/loader-hle.md`) is what [`RuleKind`] names; the
//! table has one row per `(dll, key)`, so no two rules can compete for the same import yet. The table fills only the
//! three kinds the test title needs (`Hle`, `SystemDll`, `Stub`); a missing row is [`None`], which the loader binds to
//! a trap, so an import never silently does nothing. A new title needs rows here, not code.
//!
//! The table is Rust data, so `emax-hle` never calls into `emax-loader`: the dependency runs loader → hle.

use crate::kernelx;

/// `E_NOTIMPL` (`winerror.h`): the function is not implemented.
pub const E_NOTIMPL: u64 = 0x8000_4001;
/// `E_FAIL` (`winerror.h`): a generic failure, used for a passthrough whose DLL or symbol is missing.
pub const E_FAIL: u64 = 0x8000_4005;

/// The function an import asks for: a name, or an ordinal on a DLL that exports by number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportKey<'a> {
    Name(&'a str),
    Ordinal(u16),
}

/// How one import is satisfied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// The address of an `extern "system"` function in this process (a forward in [`crate::kernelx`] for A1).
    Hle(*const ()),
    /// Load `dll` from System32 and take `symbol` from it, stubbing an unavailable export with `E_FAIL`.
    SystemDll {
        dll: &'static str,
        symbol: &'static str,
    },
    /// Load `dll` from System32 and take `symbol` from it, requiring the export: a missing DLL or symbol traps instead
    /// of installing the optional `E_FAIL` stub, because the caller's ABI cannot read that value as a failure (the
    /// startup runtime's functions return `void` or a pointer the caller would use).
    RequiredSystemDll {
        dll: &'static str,
        symbol: &'static str,
    },
    /// A logging stub that reports the call and returns `ret`.
    Stub { ret: u64 },
}

/// Which step of the resolver produced a rule, in the order `.claude/rules/loader-hle.md` defines. A1 fills only
/// `Hle`, `SystemDll` and `Stub`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleKind {
    Alias,
    Hle,
    PassThrough,
    TitleDll,
    SystemDll,
    Stub,
}

/// A resolved import: the rule and the step that produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleSource {
    pub kind: RuleKind,
    pub rule: Rule,
}

impl RuleSource {
    /// Derives the kind from the rule, so the two can never disagree while A1 has one rule shape per kind.
    fn of(rule: Rule) -> Self {
        let kind = match rule {
            Rule::Hle(_) => RuleKind::Hle,
            // A required passthrough is the same resolver step as an optional one: only what a missing export does
            // differs, which is the rule's business, not the kind's.
            Rule::SystemDll { .. } | Rule::RequiredSystemDll { .. } => RuleKind::SystemDll,
            Rule::Stub { .. } => RuleKind::Stub,
        };
        Self { kind, rule }
    }
}

/// Table rows pair a DLL name with the name or ordinal it answers to.
enum Key {
    Name(&'static str),
    Ordinal(u16),
}

struct ImportRule {
    /// A DLL name as the import table spells it, without the `.dll` suffix.
    dll: &'static str,
    key: Key,
    rule: Rule,
}

/// The table wrapped so it can be a `static`: a slice holding raw function pointers is not `Sync` on its own.
struct RuleTable(&'static [ImportRule]);

// SAFETY: every `Hle` rule holds the address of an `extern "system"` function in this process (a forward in
// `kernelx`). Code addresses are immutable for the process's lifetime, and nothing writes the rows after they are
// compiled, so concurrent reads of the table are sound.
unsafe impl Sync for RuleTable {}

static TABLE: RuleTable = RuleTable(&[
    // kernelx memory and threads. The three memory mutations are the only supported title mutation entry points: they
    // share one registry, and the table has no kernel32/kernelbase alias row, so a title import under those names
    // still takes the unknown-import trap instead of reaching a mutation that bypasses it.
    ImportRule {
        dll: "kernelx",
        key: Key::Name("VirtualAlloc"),
        rule: Rule::Hle(kernelx::VirtualAlloc as *const ()),
    },
    ImportRule {
        dll: "kernelx",
        key: Key::Name("VirtualFree"),
        rule: Rule::Hle(kernelx::VirtualFree as *const ()),
    },
    ImportRule {
        dll: "kernelx",
        key: Key::Name("VirtualProtect"),
        rule: Rule::Hle(kernelx::VirtualProtect as *const ()),
    },
    ImportRule {
        dll: "kernelx",
        key: Key::Name("CreateThread"),
        rule: Rule::Hle(kernelx::CreateThread as *const ()),
    },
    ImportRule {
        dll: "kernelx",
        key: Key::Name("WaitForSingleObject"),
        rule: Rule::Hle(kernelx::WaitForSingleObject as *const ()),
    },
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
    // The PC's own XAudio2.9, loaded from System32 by the loader.
    ImportRule {
        dll: "xaudio2_9",
        key: Key::Name("XAudio2Create"),
        rule: Rule::SystemDll {
            dll: "xaudio2_9.dll",
            symbol: "XAudio2Create",
        },
    },
    // XGameRuntime is a logging stub until A4 passes it through to Gaming Services.
    ImportRule {
        dll: "xgameruntime",
        key: Key::Name("XGameRuntimeInitialize"),
        rule: Rule::Stub { ret: E_NOTIMPL },
    },
    ImportRule {
        dll: "xgameruntime",
        key: Key::Name("XTaskQueueCreate"),
        rule: Rule::Stub { ret: E_NOTIMPL },
    },
    // The exact Series device-create entry: a counted diagnostic refusal that returns `E_NOTIMPL` without reading or
    // writing any title argument. Other DLL spellings, export spellings and ordinals keep the unknown-import trap.
    ImportRule {
        dll: "d3d12_xs",
        key: Key::Name("D3D12XboxCreateDevice"),
        rule: Rule::Stub { ret: E_NOTIMPL },
    },
    // Ordinals that mean nothing outside the test title's synthetic DLL.
    ImportRule {
        dll: "emax_synthetic_ordinals",
        key: Key::Ordinal(1),
        rule: Rule::Stub { ret: 0 },
    },
    ImportRule {
        dll: "emax_synthetic_ordinals",
        key: Key::Ordinal(7),
        rule: Rule::Stub { ret: 0 },
    },
    // Plain Win32 forwards appended after the boot rows above. They are generic HLE entries available to any title;
    // appending rather than folding them in keeps the table's original order and the deliberately missing synthetic
    // ordinals out of the boot block. The synthetic fixture is only their first caller.
    ImportRule {
        dll: "kernelx",
        key: Key::Name("GetCommandLineW"),
        rule: Rule::Hle(kernelx::GetCommandLineW as *const ()),
    },
    ImportRule {
        dll: "kernelx",
        key: Key::Name("GetCurrentDirectoryW"),
        rule: Rule::Hle(kernelx::GetCurrentDirectoryW as *const ()),
    },
    ImportRule {
        dll: "kernelx",
        key: Key::Name("Sleep"),
        rule: Rule::Hle(kernelx::Sleep as *const ()),
    },
    // The test title's synthetic delay-load DLL. It exists only in the generated image: the generator adds a delay
    // descriptor whose IAT slot this row answers, so a call through that slot is a bound stub, never a trap.
    ImportRule {
        dll: "emax_synthetic_delay",
        key: Key::Name("DelayProbe"),
        rule: Rule::Stub { ret: 0x7B },
    },
    // The MSVC startup runtime (`2026-12-02-phase1-boot-startup-imports-design.md`): `mainCRTStartup` →
    // `pre_c_initialization` → `_initterm_e`/`_initterm` passes through to the process's own UCRT. Every row is
    // required because these functions return `void` or a pointer the caller dereferences, so the optional `E_FAIL`
    // stub would read as success. Terminating paths, the shared environment and argv setup, and the rest of the CRT
    // stay out of the table (their tests are the negative controls).
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_initterm_e"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_initterm_e",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_initterm"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_initterm",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_get_narrow_winmain_command_line"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_get_narrow_winmain_command_line",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_get_wide_winmain_command_line"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_get_wide_winmain_command_line",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_errno"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_errno",
        },
    },
    // Counted stubs for host-shared startup state (`2026-12-02-phase1-boot-startup-imports-design.md`): the app type
    // would make shared-CRT reports modal, the two atexit registrations would enter the host's exit table (which
    // nothing runs while `exit`/`quick_exit` trap), a second thread-local callback registration calls `terminate`, and
    // the process exception filter stays host-owned. Each returns zero.
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_set_app_type"),
        rule: Rule::Stub { ret: 0 },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_crt_atexit"),
        rule: Rule::Stub { ret: 0 },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_crt_at_quick_exit"),
        rule: Rule::Stub { ret: 0 },
    },
    ImportRule {
        dll: "api-ms-win-crt-runtime-l1-1-0",
        key: Key::Name("_register_thread_local_exe_atexit_callback"),
        rule: Rule::Stub { ret: 0 },
    },
    ImportRule {
        dll: "api-ms-win-core-errorhandling-l1-1-0",
        key: Key::Name("SetUnhandledExceptionFilter"),
        rule: Rule::Stub { ret: 0 },
    },
    // CRT heap and startup state setters (`2026-12-02-phase1-boot-startup-imports-design.md`): the process heap lives
    // outside the title-memory registry by design, the host installs no new handler, and the stdio/locale rows only
    // validate or read startup state. Each export is required because its result is a pointer or status the caller
    // uses.
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("malloc"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "malloc",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("calloc"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "calloc",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("realloc"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "realloc",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("free"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "free",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("_aligned_malloc"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_aligned_malloc",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("_aligned_free"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_aligned_free",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("_callnewh"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_callnewh",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("_set_new_mode"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_set_new_mode",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-heap-l1-1-0",
        key: Key::Name("_query_new_mode"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_query_new_mode",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("_set_fmode"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_set_fmode",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-stdio-l1-1-0",
        key: Key::Name("__p__commode"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "__p__commode",
        },
    },
    ImportRule {
        dll: "api-ms-win-crt-locale-l1-1-0",
        key: Key::Name("_configthreadlocale"),
        rule: Rule::RequiredSystemDll {
            dll: "ucrtbase.dll",
            symbol: "_configthreadlocale",
        },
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
]);

/// Resolves an import: DLL names are compared case-insensitively and with or without the `.dll` suffix; names are
/// compared exactly, as the import table spells them. `None` means no row matched, and the loader binds a trap.
pub fn lookup(dll: &str, key: ImportKey<'_>) -> Option<RuleSource> {
    TABLE
        .0
        .iter()
        .find(|rule| dll_matches(rule.dll, dll) && key_matches(&rule.key, key))
        .map(|rule| RuleSource::of(rule.rule))
}

/// True when `queried` names `table`, ignoring ASCII case and a `.dll` suffix on either side.
fn dll_matches(table: &str, queried: &str) -> bool {
    strip_dll_suffix(table).eq_ignore_ascii_case(strip_dll_suffix(queried))
}

fn strip_dll_suffix(name: &str) -> &str {
    let keep = name.len().saturating_sub(".dll".len());
    match name.split_at_checked(keep) {
        Some((stem, tail)) if tail.eq_ignore_ascii_case(".dll") => stem,
        _ => name,
    }
}

fn key_matches(table: &Key, queried: ImportKey<'_>) -> bool {
    match (table, queried) {
        (Key::Name(table), ImportKey::Name(queried)) => *table == queried,
        (Key::Ordinal(table), ImportKey::Ordinal(queried)) => *table == queried,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_matches_dll_names_case_insensitively_with_or_without_suffix() {
        for (name, address) in [
            ("VirtualAlloc", kernelx::VirtualAlloc as *const ()),
            ("VirtualFree", kernelx::VirtualFree as *const ()),
            ("VirtualProtect", kernelx::VirtualProtect as *const ()),
            ("CreateThread", kernelx::CreateThread as *const ()),
            (
                "WaitForSingleObject",
                kernelx::WaitForSingleObject as *const (),
            ),
        ] {
            for dll in ["kernelx", "KERNELX", "kernelx.dll", "KernelX.DLL"] {
                let source = lookup(dll, ImportKey::Name(name))
                    .unwrap_or_else(|| panic!("{dll}!{name} is in the table"));
                assert_eq!(source.kind, RuleKind::Hle, "{dll}!{name}");
                assert_eq!(source.rule, Rule::Hle(address), "{dll}!{name}");
            }
        }
    }

    #[test]
    fn xgameruntime_calls_are_stubs_returning_e_notimpl() {
        assert_eq!(E_NOTIMPL, 0x8000_4001);
        for name in ["XGameRuntimeInitialize", "XTaskQueueCreate"] {
            let source =
                lookup("xgameruntime", ImportKey::Name(name)).expect("the import is in the table");
            assert_eq!(source.kind, RuleKind::Stub, "{name}");
            assert_eq!(source.rule, Rule::Stub { ret: E_NOTIMPL }, "{name}");
        }
    }

    #[test]
    fn synthetic_ordinals_are_stubs_returning_zero() {
        for ordinal in [1u16, 7] {
            let source = lookup("emax_synthetic_ordinals", ImportKey::Ordinal(ordinal))
                .expect("the ordinal is in the table");
            assert_eq!(source.kind, RuleKind::Stub, "#{ordinal}");
            assert_eq!(source.rule, Rule::Stub { ret: 0 }, "#{ordinal}");
        }
    }

    #[test]
    fn an_unknown_import_has_no_rule() {
        assert_eq!(lookup("kernelx", ImportKey::Name("ExitProcess")), None);
        // A known name under the wrong DLL, a known name at the ordinal DLL, and an unknown ordinal.
        assert_eq!(
            lookup("xgameruntime", ImportKey::Name("VirtualAlloc")),
            None
        );
        assert_eq!(
            lookup("emax_synthetic_ordinals", ImportKey::Name("VirtualAlloc")),
            None
        );
        // #2 and #3 are the test title's deliberate trap rows: the generator's fixture calls them and the loader must
        // report an unresolved import rather than silently binding something.
        for ordinal in [2u16, 3] {
            assert_eq!(
                lookup("emax_synthetic_ordinals", ImportKey::Ordinal(ordinal)),
                None,
                "#{ordinal}"
            );
        }
    }

    #[test]
    fn the_launcher_fixture_forwards_are_hle_and_the_delay_stub_is_a_stub() {
        for (name, address) in [
            ("GetCommandLineW", kernelx::GetCommandLineW as *const ()),
            (
                "GetCurrentDirectoryW",
                kernelx::GetCurrentDirectoryW as *const (),
            ),
            ("Sleep", kernelx::Sleep as *const ()),
        ] {
            let source =
                lookup("kernelx", ImportKey::Name(name)).expect("the forward is in the table");
            assert_eq!(source.kind, RuleKind::Hle, "{name}");
            assert_eq!(source.rule, Rule::Hle(address), "{name}");
        }
        let source = lookup("emax_synthetic_delay", ImportKey::Name("DelayProbe"))
            .expect("the delay import is in the table");
        assert_eq!(source.kind, RuleKind::Stub);
        assert_eq!(source.rule, Rule::Stub { ret: 0x7B });
    }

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
            let row = TABLE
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
            let row = TABLE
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

    /// The memory mutation entry points the invariant covers: the three the contract roster supports plus the
    /// Ex/mapping spellings a title could import instead, none of which may reach a System32 passthrough.
    const MEMORY_MUTATIONS: [&str; 10] = [
        "VirtualAlloc",
        "VirtualAllocEx",
        "VirtualFree",
        "VirtualFreeEx",
        "VirtualProtect",
        "VirtualProtectEx",
        "MapViewOfFile",
        "MapViewOfFileEx",
        "UnmapViewOfFile",
        "CreateFileMappingW",
    ];

    #[test]
    fn core_contract_no_system_dll_row_reaches_a_memory_mutation() {
        // Table-wide: under every contract in the table, no row naming a memory mutation may forward it through
        // either System32 passthrough variant. Only the kernelx forwards may answer these names.
        for row in TABLE.0 {
            let Key::Name(symbol) = &row.key else {
                continue;
            };
            if !MEMORY_MUTATIONS.contains(symbol) {
                continue;
            }
            assert!(
                !matches!(
                    row.rule,
                    Rule::SystemDll { .. } | Rule::RequiredSystemDll { .. }
                ),
                "{}!{symbol} must not pass a memory mutation through to System32: {:?}",
                row.dll,
                row.rule
            );
        }

        // Direct kernel32/kernelbase aliases stay outside the roster: no row, so the unknown-import trap.
        for dll in ["kernel32", "kernelbase"] {
            for symbol in MEMORY_MUTATIONS {
                assert_eq!(
                    lookup(dll, ImportKey::Name(symbol)),
                    None,
                    "{dll}!{symbol} must keep the unknown-import trap"
                );
            }
        }
        // The forwarders do not re-export VirtualAlloc under the other memory contracts.
        for dll in [
            "api-ms-win-core-memory-l1-1-1",
            "api-ms-win-core-memory-l1-1-2",
        ] {
            assert_eq!(
                lookup(dll, ImportKey::Name("VirtualAlloc")),
                None,
                "{dll}!VirtualAlloc must keep the unknown-import trap"
            );
        }
    }

    #[test]
    fn unlisted_startup_names_and_memory_mutations_have_no_rule() {
        for (dll, symbol) in [
            // Unlisted names under a contract that is otherwise in the table. The last-error pair is the only
            // errorhandling row the startup block binds; the exception, error-mode and thread-ending entry points keep
            // the trap.
            ("api-ms-win-core-processthreads-l1-1-0", "OpenThread"),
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
    fn graphics_probe_matches_only_the_series_named_entry() {
        for dll in ["D3D12_XS.DLL", "d3d12_xs"] {
            let source = lookup(dll, ImportKey::Name("D3D12XboxCreateDevice"))
                .unwrap_or_else(|| panic!("{dll}!D3D12XboxCreateDevice is in the table"));
            assert_eq!(source.kind, RuleKind::Stub, "{dll}");
            assert_eq!(source.rule, Rule::Stub { ret: E_NOTIMPL }, "{dll}");
        }
        for (dll, key) in [
            ("d3d12_x", ImportKey::Name("D3D12XboxCreateDevice")),
            ("d3d12", ImportKey::Name("D3D12XboxCreateDevice")),
            (
                "d3d12_xs.dll.extra",
                ImportKey::Name("D3D12XboxCreateDevice"),
            ),
            ("d3d12_xs", ImportKey::Name("D3D12CreateDevice")),
            ("d3d12_xs", ImportKey::Name("d3d12xboxcreatedevice")),
            ("d3d12_xs", ImportKey::Name("D3D12ConsCreateDevice")),
            (
                "d3d12_xs",
                ImportKey::Name("EmaxSyntheticUnknownGraphicsImport"),
            ),
            ("d3d12_xs", ImportKey::Ordinal(1)),
        ] {
            assert_eq!(lookup(dll, key), None, "{dll}!{key:?}");
        }
    }

    #[test]
    fn xaudio2_create_passes_through_to_the_system_dll() {
        let source = lookup("xaudio2_9.dll", ImportKey::Name("XAudio2Create"))
            .expect("the import is in the table");

        assert_eq!(source.kind, RuleKind::SystemDll);
        assert_eq!(
            source.rule,
            Rule::SystemDll {
                dll: "xaudio2_9.dll",
                symbol: "XAudio2Create",
            }
        );
    }

    /// The reviewed CRT startup roster: runtime, heap, stdio and locale contracts, exact symbols, and the same-named
    /// `ucrtbase.dll` export.
    const CRT_PASSTHROUGH: [(&str, &str); 17] = [
        ("api-ms-win-crt-runtime-l1-1-0", "_initterm_e"),
        ("api-ms-win-crt-runtime-l1-1-0", "_initterm"),
        (
            "api-ms-win-crt-runtime-l1-1-0",
            "_get_narrow_winmain_command_line",
        ),
        (
            "api-ms-win-crt-runtime-l1-1-0",
            "_get_wide_winmain_command_line",
        ),
        ("api-ms-win-crt-runtime-l1-1-0", "_errno"),
        // The process heap, outside the title-memory registry by design.
        ("api-ms-win-crt-heap-l1-1-0", "malloc"),
        ("api-ms-win-crt-heap-l1-1-0", "calloc"),
        ("api-ms-win-crt-heap-l1-1-0", "realloc"),
        ("api-ms-win-crt-heap-l1-1-0", "free"),
        ("api-ms-win-crt-heap-l1-1-0", "_aligned_malloc"),
        ("api-ms-win-crt-heap-l1-1-0", "_aligned_free"),
        // New-handler state; the host installs none.
        ("api-ms-win-crt-heap-l1-1-0", "_callnewh"),
        ("api-ms-win-crt-heap-l1-1-0", "_set_new_mode"),
        ("api-ms-win-crt-heap-l1-1-0", "_query_new_mode"),
        // The default file mode and commode state; neither opens a file.
        ("api-ms-win-crt-stdio-l1-1-0", "_set_fmode"),
        ("api-ms-win-crt-stdio-l1-1-0", "__p__commode"),
        // The calling thread's locale flag; startup queries it with 0.
        ("api-ms-win-crt-locale-l1-1-0", "_configthreadlocale"),
    ];

    /// The reviewed CRT startup stubs: registrations into host-shared startup state that must never reach the process's
    /// UCRT. Each returns zero.
    const CRT_STUBS: [(&str, &str); 4] = [
        ("api-ms-win-crt-runtime-l1-1-0", "_set_app_type"),
        ("api-ms-win-crt-runtime-l1-1-0", "_crt_atexit"),
        ("api-ms-win-crt-runtime-l1-1-0", "_crt_at_quick_exit"),
        (
            "api-ms-win-crt-runtime-l1-1-0",
            "_register_thread_local_exe_atexit_callback",
        ),
    ];

    #[test]
    fn crt_passthrough_rows_resolve_to_the_same_ucrtbase_export() {
        for (contract, symbol) in CRT_PASSTHROUGH {
            let expected = Rule::RequiredSystemDll {
                dll: "ucrtbase.dll",
                symbol,
            };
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
    fn crt_contract_rows_are_exactly_the_reviewed_roster() {
        // Every contract that carries a reviewed row, in the order the rows appear in `TABLE`.
        const CONTRACTS: [&str; 4] = [
            "api-ms-win-crt-runtime-l1-1-0",
            "api-ms-win-crt-heap-l1-1-0",
            "api-ms-win-crt-stdio-l1-1-0",
            "api-ms-win-crt-locale-l1-1-0",
        ];

        let mut expected: Vec<(&str, &str, RuleKind)> = Vec::new();
        for contract in CONTRACTS {
            for (row_contract, symbol) in CRT_PASSTHROUGH {
                if row_contract == contract {
                    expected.push((row_contract, symbol, RuleKind::SystemDll));
                }
            }
            for (row_contract, symbol) in CRT_STUBS {
                if row_contract == contract {
                    expected.push((row_contract, symbol, RuleKind::Stub));
                }
            }
        }

        let rows: Vec<(&str, &str, RuleKind)> = TABLE
            .0
            .iter()
            .filter_map(|row| match &row.key {
                Key::Name(symbol) if CONTRACTS.contains(&row.dll) => {
                    Some((row.dll, *symbol, RuleSource::of(row.rule).kind))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            rows, expected,
            "the CRT contracts hold exactly the reviewed startup rows, in order"
        );

        for (contract, symbol) in CRT_PASSTHROUGH {
            let row = TABLE
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{contract}!{symbol} has a row"));
            assert_eq!(
                row.rule,
                Rule::RequiredSystemDll {
                    dll: "ucrtbase.dll",
                    symbol,
                },
                "{contract}!{symbol} forwards to the same-named ucrtbase export"
            );
        }
        for (contract, symbol) in CRT_STUBS {
            let row = TABLE
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{contract}!{symbol} has a row"));
            assert_eq!(
                row.rule,
                Rule::Stub { ret: 0 },
                "{contract}!{symbol} is a counted stub returning zero"
            );
        }
    }

    #[test]
    fn crt_startup_registrations_are_counted_stubs_returning_zero() {
        const RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0";
        const ERRORHANDLING: &str = "api-ms-win-core-errorhandling-l1-1-0";

        for (contract, symbol) in [
            (RUNTIME, "_set_app_type"),
            (RUNTIME, "_crt_atexit"),
            (RUNTIME, "_crt_at_quick_exit"),
            (RUNTIME, "_register_thread_local_exe_atexit_callback"),
            (ERRORHANDLING, "SetUnhandledExceptionFilter"),
        ] {
            // The row must spell the contract exactly, without the `.dll` suffix, so a wildcard or alias cannot answer
            // a registration that would change the shared host state.
            let row = TABLE
                .0
                .iter()
                .find(|row| row.dll == contract && key_matches(&row.key, ImportKey::Name(symbol)))
                .unwrap_or_else(|| panic!("{contract}!{symbol} has a row"));
            assert_eq!(row.rule, Rule::Stub { ret: 0 }, "{contract}!{symbol}");

            for variant in [
                contract.to_owned(),
                format!("{contract}.dll"),
                contract.to_ascii_uppercase(),
                format!("{}.DLL", contract.to_ascii_uppercase()),
            ] {
                let source = lookup(&variant, ImportKey::Name(symbol))
                    .unwrap_or_else(|| panic!("{variant}!{symbol} resolves"));
                assert_eq!(source.kind, RuleKind::Stub, "{variant}!{symbol}");
                assert_eq!(source.rule, Rule::Stub { ret: 0 }, "{variant}!{symbol}");
            }
        }
    }

    #[test]
    fn crt_terminating_and_bypassing_functions_have_no_rule() {
        const RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0";
        for symbol in [
            // The process-ending paths: a trap already yields a terminal frame naming the import.
            "exit",
            "_exit",
            "_Exit",
            "quick_exit",
            "_cexit",
            "_c_exit",
            "abort",
            "terminate",
            "_seh_filter_exe",
            "_invalid_parameter_noinfo",
            "_invalid_parameter_noinfo_noreturn",
            "_set_abort_behavior",
            "signal",
            "raise",
            "system",
            "_wsystem",
            "_beginthread",
            "_beginthreadex",
            "_register_onexit_function",
            "_initialize_onexit_table",
            "_execute_onexit_table",
        ] {
            assert_eq!(
                lookup(RUNTIME, ImportKey::Name(symbol)),
                None,
                "{RUNTIME}!{symbol} must keep the unknown-import trap"
            );
        }
        for (contract, symbol) in [
            ("api-ms-win-crt-stdio-l1-1-0", "fopen"),
            ("api-ms-win-crt-stdio-l1-1-0", "_wfopen"),
            ("api-ms-win-crt-stdio-l1-1-0", "fwrite"),
            ("api-ms-win-crt-stdio-l1-1-0", "fclose"),
            ("api-ms-win-crt-stdio-l1-1-0", "__acrt_iob_func"),
            ("api-ms-win-crt-stdio-l1-1-0", "__stdio_common_vfprintf"),
            ("api-ms-win-crt-stdio-l1-1-0", "_wsopen_s"),
            ("api-ms-win-crt-stdio-l1-1-0", "_open"),
            ("api-ms-win-crt-stdio-l1-1-0", "_read"),
            ("api-ms-win-crt-filesystem-l1-1-0", "remove"),
            ("api-ms-win-crt-filesystem-l1-1-0", "_wremove"),
            ("api-ms-win-crt-filesystem-l1-1-0", "_wmkdir"),
            ("api-ms-win-crt-filesystem-l1-1-0", "_access"),
            ("api-ms-win-crt-filesystem-l1-1-0", "_wfindfirst64i32"),
            ("api-ms-win-crt-environment-l1-1-0", "getenv"),
            ("api-ms-win-crt-environment-l1-1-0", "_wgetenv"),
        ] {
            assert_eq!(
                lookup(contract, ImportKey::Name(symbol)),
                None,
                "{contract}!{symbol} must keep the unknown-import trap"
            );
        }
        for (dll, key) in [
            ("ucrtbase", ImportKey::Name("_initterm_e")),
            ("api-ms-win-crt-heap-l1-1-0", ImportKey::Name("_initterm_e")),
            (
                "api-ms-win-crt-runtime-l1-1-1",
                ImportKey::Name("_initterm_e"),
            ),
            (
                "api-ms-win-crt-runtime-l1-1-0",
                ImportKey::Name("_INITTERM_E"),
            ),
            ("api-ms-win-crt-runtime-l1-1-0", ImportKey::Ordinal(1)),
        ] {
            assert_eq!(lookup(dll, key), None, "{dll}!{key:?}");
        }
    }

    #[test]
    fn no_two_rows_share_a_dll_and_key_pair() {
        for (later_index, later) in TABLE.0.iter().enumerate() {
            for (earlier_index, earlier) in TABLE.0[..later_index].iter().enumerate() {
                let duplicate = dll_matches(earlier.dll, later.dll)
                    && key_matches(&earlier.key, as_import_key(&later.key));
                assert!(
                    !duplicate,
                    "TABLE rows {earlier_index} and {later_index} both answer `{}!{}`, so `lookup` can never return the later one",
                    strip_dll_suffix(later.dll),
                    key_text(&later.key),
                );
            }
        }
    }

    fn as_import_key(key: &Key) -> ImportKey<'_> {
        match key {
            Key::Name(name) => ImportKey::Name(name),
            Key::Ordinal(ordinal) => ImportKey::Ordinal(*ordinal),
        }
    }

    fn key_text(key: &Key) -> String {
        match key {
            Key::Name(name) => (*name).to_owned(),
            Key::Ordinal(ordinal) => format!("#{ordinal}"),
        }
    }
}
