//! Rows for the Universal C runtime API-set contracts (`api-ms-win-crt-*`), the census family `api_set_crt`. Every
//! row's DLL starts with `api-ms-win-crt-`; `family_ownership` in `mod.rs` checks it.

use super::{ImportRule, Key, Rule, RuleTable};

pub(super) static ROWS: RuleTable = RuleTable(&[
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
    // nothing runs while `exit`/`quick_exit` trap), a second thread-local callback registration calls `terminate`.
    // Each returns zero. The process exception filter row lives in `api_core.rs`.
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
]);

#[cfg(test)]
mod tests {
    use super::ROWS;
    use crate::imports::{ImportKey, Rule, RuleKind, key_matches, lookup};
    use crate::imports::{Key, RuleSource};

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
        // Every contract that carries a reviewed row, in the order the rows appear in `ROWS`.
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

        let rows: Vec<(&str, &str, RuleKind)> = ROWS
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
            let row = ROWS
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
            let row = ROWS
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

        // The process exception filter stub is the same kind of registration; its row and test live in `api_core.rs`.
        for (contract, symbol) in [
            (RUNTIME, "_set_app_type"),
            (RUNTIME, "_crt_atexit"),
            (RUNTIME, "_crt_at_quick_exit"),
            (RUNTIME, "_register_thread_local_exe_atexit_callback"),
        ] {
            // The row must spell the contract exactly, without the `.dll` suffix, so a wildcard or alias cannot answer
            // a registration that would change the shared host state.
            let row = ROWS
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
}
