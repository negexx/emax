//! Rows for the extension API-set contracts (`ext-ms-*`), the census family `ext_ms`. Every reviewed row forwards a
//! window or message entry point to its same-named `user32.dll` export; `family_ownership` in `mod.rs` checks that
//! every row here names an `ext-ms-` contract.

use super::{ImportRule, Key, Rule, RuleTable};

pub(super) static ROWS: RuleTable = RuleTable(&[
    // The ANSI window procedures the title imports forward to their same-named User32 exports.
    ImportRule {
        dll: "ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0",
        key: Key::Name("CreateWindowExA"),
        rule: Rule::RequiredSystemDll {
            dll: "user32.dll",
            symbol: "CreateWindowExA",
        },
    },
    ImportRule {
        dll: "ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0",
        key: Key::Name("DefWindowProcA"),
        rule: Rule::RequiredSystemDll {
            dll: "user32.dll",
            symbol: "DefWindowProcA",
        },
    },
    ImportRule {
        dll: "ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0",
        key: Key::Name("RegisterClassExA"),
        rule: Rule::RequiredSystemDll {
            dll: "user32.dll",
            symbol: "RegisterClassExA",
        },
    },
    // Window visibility forwards unchanged.
    ImportRule {
        dll: "ext-ms-win-rtcore-ntuser-window-l1-1-0",
        key: Key::Name("ShowWindow"),
        rule: Rule::RequiredSystemDll {
            dll: "user32.dll",
            symbol: "ShowWindow",
        },
    },
    // The ANSI message-pump calls forward to their same-named User32 exports.
    ImportRule {
        dll: "ext-ms-win-rtcore-ntuser-message-ansi-l1-1-0",
        key: Key::Name("DispatchMessageA"),
        rule: Rule::RequiredSystemDll {
            dll: "user32.dll",
            symbol: "DispatchMessageA",
        },
    },
    ImportRule {
        dll: "ext-ms-win-rtcore-ntuser-message-ansi-l1-1-0",
        key: Key::Name("PeekMessageA"),
        rule: Rule::RequiredSystemDll {
            dll: "user32.dll",
            symbol: "PeekMessageA",
        },
    },
    // Message translation forwards unchanged.
    ImportRule {
        dll: "ext-ms-win-rtcore-ntuser-message-l1-1-0",
        key: Key::Name("TranslateMessage"),
        rule: Rule::RequiredSystemDll {
            dll: "user32.dll",
            symbol: "TranslateMessage",
        },
    },
]);

#[cfg(test)]
mod tests {
    use super::ROWS;
    use crate::imports::{
        ImportKey, Rule, RuleKind, key_matches, lookup, test_support::system_export,
    };

    /// The reviewed `ext-ms-win-rtcore-ntuser-*` roster: contract and exact symbol; every target is `user32.dll`.
    const EXT_FORWARDS: [(&str, &str); 7] = [
        (
            "ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0",
            "CreateWindowExA",
        ),
        (
            "ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0",
            "DefWindowProcA",
        ),
        (
            "ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0",
            "RegisterClassExA",
        ),
        ("ext-ms-win-rtcore-ntuser-window-l1-1-0", "ShowWindow"),
        (
            "ext-ms-win-rtcore-ntuser-message-ansi-l1-1-0",
            "DispatchMessageA",
        ),
        (
            "ext-ms-win-rtcore-ntuser-message-ansi-l1-1-0",
            "PeekMessageA",
        ),
        (
            "ext-ms-win-rtcore-ntuser-message-l1-1-0",
            "TranslateMessage",
        ),
    ];

    #[test]
    fn ext_forwards_are_required_user32_rows_that_exist() {
        for (contract, symbol) in EXT_FORWARDS {
            let expected = Rule::RequiredSystemDll {
                dll: "user32.dll",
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
                system_export("user32.dll", symbol).is_some(),
                "user32.dll!{symbol} is a documented export"
            );
        }
    }

    #[test]
    fn ext_rows_are_exactly_the_reviewed_roster() {
        assert_eq!(
            ROWS.0.len(),
            EXT_FORWARDS.len(),
            "the roster lists every row and no more"
        );
        for (index, (row, (contract, symbol))) in ROWS.0.iter().zip(EXT_FORWARDS).enumerate() {
            assert_eq!(row.dll, contract, "row {index} keeps its contract");
            assert!(
                key_matches(&row.key, ImportKey::Name(symbol)),
                "row {index} under {contract} answers a different import"
            );
            assert_eq!(
                row.rule,
                Rule::RequiredSystemDll {
                    dll: "user32.dll",
                    symbol,
                },
                "row {index} under {contract} keeps its rule"
            );
        }
    }
}
