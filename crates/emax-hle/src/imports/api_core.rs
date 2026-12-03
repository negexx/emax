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
]);

#[cfg(test)]
mod tests {
    use super::ROWS;
    use crate::imports::{ImportKey, Rule, RuleKind, key_matches, lookup};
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
}
