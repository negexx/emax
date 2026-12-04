//! Rows for the plain Windows DLLs the title imports directly — `ws2_32`, `winhttp`, `bcrypt`, `advapi32`, `mfplat` and
//! `mfreadwrite` — the census family `system`. This slice binds the title's forwards; the offline slice appends the
//! refusing HLE rows. `family_ownership` in `mod.rs` checks that every row names one of the six DLLs.

use super::{ImportRule, Key, Rule, RuleTable};
use crate::offline;

pub(super) static ROWS: RuleTable = RuleTable(&[
    // WS2_32 imports by ordinal. Every call that takes a socket forwards natively and, because `socket` is an offline
    // HLE row in the offline slice, only ever sees an invalid socket. Ordinals 23 `socket`, 52 `gethostbyname` and 57
    // `gethostname` are the offline HLE rows; an unlisted ordinal such as 5 keeps the unknown-import trap.
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(1),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "accept",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(2),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "bind",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(3),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "closesocket",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(4),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "connect",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(6),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "getsockname",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(7),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "getsockopt",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(9),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "htons",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(10),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "ioctlsocket",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(11),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "inet_addr",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(13),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "listen",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(16),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "recv",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(17),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "recvfrom",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(18),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "select",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(19),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "send",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(20),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "sendto",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(21),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "setsockopt",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(22),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "shutdown",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(111),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "WSAGetLastError",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(115),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "WSAStartup",
        },
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(151),
        rule: Rule::RequiredSystemDll {
            dll: "ws2_32.dll",
            symbol: "__WSAFDIsSet",
        },
    },
    // WinHTTP forwards. Opening, connecting, options, timeouts, headers and callbacks touch no network;
    // `WinHttpSendRequest` is the offline HLE row, and receive/query/read/write on an unsent request fail natively with
    // `ERROR_WINHTTP_INCORRECT_HANDLE_STATE`.
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpAddRequestHeaders"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpAddRequestHeaders",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpCloseHandle"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpCloseHandle",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpConnect"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpConnect",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpCrackUrl"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpCrackUrl",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpOpen"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpOpen",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpOpenRequest"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpOpenRequest",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpQueryDataAvailable"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpQueryDataAvailable",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpQueryHeaders"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpQueryHeaders",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpReadData"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpReadData",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpReceiveResponse"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpReceiveResponse",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpSetOption"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpSetOption",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpSetStatusCallback"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpSetStatusCallback",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpSetTimeouts"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpSetTimeouts",
        },
    },
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpWriteData"),
        rule: Rule::RequiredSystemDll {
            dll: "winhttp.dll",
            symbol: "WinHttpWriteData",
        },
    },
    // bcrypt: the algorithm provider and random generation forward unchanged.
    ImportRule {
        dll: "bcrypt",
        key: Key::Name("BCryptOpenAlgorithmProvider"),
        rule: Rule::RequiredSystemDll {
            dll: "bcrypt.dll",
            symbol: "BCryptOpenAlgorithmProvider",
        },
    },
    ImportRule {
        dll: "bcrypt",
        key: Key::Name("BCryptGenRandom"),
        rule: Rule::RequiredSystemDll {
            dll: "bcrypt.dll",
            symbol: "BCryptGenRandom",
        },
    },
    ImportRule {
        dll: "bcrypt",
        key: Key::Name("BCryptCloseAlgorithmProvider"),
        rule: Rule::RequiredSystemDll {
            dll: "bcrypt.dll",
            symbol: "BCryptCloseAlgorithmProvider",
        },
    },
    // Media Foundation startup, attributes, media types and the clock forward. `MFCreateSourceResolver` and
    // `MFCreateSourceReaderFromMediaSource` keep the unknown-import trap: a resolver can open URLs and host paths,
    // bypassing the offline rule and the file overlay, so they move to the media slice.
    ImportRule {
        dll: "mfplat",
        key: Key::Name("MFStartup"),
        rule: Rule::RequiredSystemDll {
            dll: "mfplat.dll",
            symbol: "MFStartup",
        },
    },
    ImportRule {
        dll: "mfplat",
        key: Key::Name("MFShutdown"),
        rule: Rule::RequiredSystemDll {
            dll: "mfplat.dll",
            symbol: "MFShutdown",
        },
    },
    ImportRule {
        dll: "mfplat",
        key: Key::Name("MFCreateAttributes"),
        rule: Rule::RequiredSystemDll {
            dll: "mfplat.dll",
            symbol: "MFCreateAttributes",
        },
    },
    ImportRule {
        dll: "mfplat",
        key: Key::Name("MFCreateMediaType"),
        rule: Rule::RequiredSystemDll {
            dll: "mfplat.dll",
            symbol: "MFCreateMediaType",
        },
    },
    ImportRule {
        dll: "mfplat",
        key: Key::Name("MFGetSystemTime"),
        rule: Rule::RequiredSystemDll {
            dll: "mfplat.dll",
            symbol: "MFGetSystemTime",
        },
    },
    // Offline HLE: the first network-touching call fails as on a console with no connection, and the registry is always
    // empty. Each WS2_32 name row repeats its ordinal row's address, so an import spelled either way (Review Focus 1)
    // reaches the refusal instead of `ws2_32.dll`'s real export.
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(23),
        rule: Rule::Hle(offline::socket as *const ()),
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Name("socket"),
        rule: Rule::Hle(offline::socket as *const ()),
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(52),
        rule: Rule::Hle(offline::gethostbyname as *const ()),
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Name("gethostbyname"),
        rule: Rule::Hle(offline::gethostbyname as *const ()),
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Ordinal(57),
        rule: Rule::Hle(offline::gethostname as *const ()),
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Name("gethostname"),
        rule: Rule::Hle(offline::gethostname as *const ()),
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Name("getaddrinfo"),
        rule: Rule::Hle(offline::getaddrinfo as *const ()),
    },
    ImportRule {
        dll: "ws2_32",
        key: Key::Name("freeaddrinfo"),
        rule: Rule::Hle(offline::freeaddrinfo as *const ()),
    },
    // WinHTTP's send is the only imported call that would leave the machine; `WinHttpQueryOption` stays unlisted.
    ImportRule {
        dll: "winhttp",
        key: Key::Name("WinHttpSendRequest"),
        rule: Rule::Hle(offline::WinHttpSendRequest as *const ()),
    },
    // The registry answers as an empty machine's does, never the PC's.
    ImportRule {
        dll: "advapi32",
        key: Key::Name("RegOpenKeyW"),
        rule: Rule::Hle(offline::RegOpenKeyW as *const ()),
    },
    ImportRule {
        dll: "advapi32",
        key: Key::Name("RegQueryValueExW"),
        rule: Rule::Hle(offline::RegQueryValueExW as *const ()),
    },
    ImportRule {
        dll: "advapi32",
        key: Key::Name("RegCloseKey"),
        rule: Rule::Hle(offline::RegCloseKey as *const ()),
    },
]);

#[cfg(test)]
mod tests {
    use super::ROWS;
    use crate::imports::{
        ImportKey, Key, Rule, RuleKind, lookup,
        test_support::{system_export, system_export_by_ordinal},
    };

    /// The reviewed WS2_32 ordinal roster: the 20 forwards this slice binds. Ordinals 23 `socket`, 52
    /// `gethostbyname` and 57 `gethostname` are the offline HLE rows in [`WS2_32_OFFLINE_HLE`].
    const WS2_32_ORDINALS: [(u16, &str); 20] = [
        (1, "accept"),
        (2, "bind"),
        (3, "closesocket"),
        (4, "connect"),
        (6, "getsockname"),
        (7, "getsockopt"),
        (9, "htons"),
        (10, "ioctlsocket"),
        (11, "inet_addr"),
        (13, "listen"),
        (16, "recv"),
        (17, "recvfrom"),
        (18, "select"),
        (19, "send"),
        (20, "sendto"),
        (21, "setsockopt"),
        (22, "shutdown"),
        (111, "WSAGetLastError"),
        (115, "WSAStartup"),
        (151, "__WSAFDIsSet"),
    ];

    /// The ordinal rows the offline slice binds to HLE, with the published export name each ordinal answers.
    const WS2_32_OFFLINE_HLE: [(u16, &str); 3] =
        [(23, "socket"), (52, "gethostbyname"), (57, "gethostname")];

    /// The reviewed WinHTTP forwards: every imported name except `WinHttpSendRequest`, which the offline slice answers
    /// with HLE.
    const WINHTTP_FORWARDS: [&str; 14] = [
        "WinHttpAddRequestHeaders",
        "WinHttpCloseHandle",
        "WinHttpConnect",
        "WinHttpCrackUrl",
        "WinHttpOpen",
        "WinHttpOpenRequest",
        "WinHttpQueryDataAvailable",
        "WinHttpQueryHeaders",
        "WinHttpReadData",
        "WinHttpReceiveResponse",
        "WinHttpSetOption",
        "WinHttpSetStatusCallback",
        "WinHttpSetTimeouts",
        "WinHttpWriteData",
    ];

    const BCRYPT_FORWARDS: [&str; 3] = [
        "BCryptOpenAlgorithmProvider",
        "BCryptGenRandom",
        "BCryptCloseAlgorithmProvider",
    ];

    const MF_FORWARDS: [&str; 5] = [
        "MFStartup",
        "MFShutdown",
        "MFCreateAttributes",
        "MFCreateMediaType",
        "MFGetSystemTime",
    ];

    #[test]
    fn system_forward_rows() {
        let forwards = ROWS
            .0
            .iter()
            .filter(|row| matches!(row.rule, Rule::RequiredSystemDll { .. }))
            .count();
        assert_eq!(forwards, 42, "the roster lists every forward and no more");

        for (ordinal, symbol) in WS2_32_ORDINALS {
            let expected = Rule::RequiredSystemDll {
                dll: "ws2_32.dll",
                symbol,
            };
            for variant in ["ws2_32", "WS2_32.dll"] {
                let source = lookup(variant, ImportKey::Ordinal(ordinal))
                    .unwrap_or_else(|| panic!("{variant}!#{ordinal} resolves"));
                assert_eq!(source.kind, RuleKind::SystemDll, "{variant}!#{ordinal}");
                assert_eq!(source.rule, expected, "{variant}!#{ordinal}");
            }
            assert!(
                system_export("ws2_32.dll", symbol).is_some(),
                "ws2_32.dll!{symbol} is a documented export"
            );
        }

        for (dll, target, symbols) in [
            ("winhttp", "winhttp.dll", &WINHTTP_FORWARDS[..]),
            ("bcrypt", "bcrypt.dll", &BCRYPT_FORWARDS[..]),
            ("mfplat", "mfplat.dll", &MF_FORWARDS[..]),
        ] {
            for &symbol in symbols {
                let expected = Rule::RequiredSystemDll {
                    dll: target,
                    symbol,
                };
                for variant in [
                    dll.to_owned(),
                    format!("{dll}.dll"),
                    dll.to_ascii_uppercase(),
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
        }
    }

    #[test]
    fn ws2_32_ordinals_match_local_exports() {
        let mut checked = 0;
        for row in ROWS.0 {
            if !crate::imports::dll_matches(row.dll, "ws2_32") {
                continue;
            }
            let Key::Ordinal(ordinal) = &row.key else {
                continue;
            };
            let symbol = match row.rule {
                Rule::RequiredSystemDll { dll, symbol } => {
                    assert_eq!(dll, "ws2_32.dll", "ws2_32!#{ordinal}");
                    symbol
                }
                // The offline HLE ordinals answer the same published export names as the forwards, so the local export
                // table still proves the ordinal-to-name mapping.
                Rule::Hle(_) => *WS2_32_OFFLINE_HLE
                    .iter()
                    .find_map(|(hle_ordinal, symbol)| (hle_ordinal == ordinal).then_some(symbol))
                    .unwrap_or_else(|| {
                        panic!("ws2_32!#{ordinal} is an HLE row with a published export name")
                    }),
                _ => continue,
            };
            let by_ordinal = system_export_by_ordinal("ws2_32.dll", *ordinal)
                .unwrap_or_else(|| panic!("ws2_32.dll exports ordinal {ordinal}"));
            let by_name = system_export("ws2_32.dll", symbol)
                .unwrap_or_else(|| panic!("ws2_32.dll exports {symbol}"));
            assert_eq!(
                by_ordinal, by_name,
                "ws2_32!#{ordinal} must resolve the local `{symbol}` export"
            );
            checked += 1;
        }
        assert_eq!(
            checked,
            WS2_32_ORDINALS.len() + WS2_32_OFFLINE_HLE.len(),
            "every ordinal row this slice binds is checked against the local DLL"
        );
    }

    #[test]
    fn hle_rows_by_ordinal_and_name() {
        for (ordinal, name, address) in [
            (23u16, "socket", crate::offline::socket as *const ()),
            (
                52,
                "gethostbyname",
                crate::offline::gethostbyname as *const (),
            ),
            (57, "gethostname", crate::offline::gethostname as *const ()),
        ] {
            for dll in ["ws2_32", "WS2_32.dll"] {
                let by_ordinal = lookup(dll, ImportKey::Ordinal(ordinal))
                    .unwrap_or_else(|| panic!("{dll}!#{ordinal} resolves"));
                assert_eq!(by_ordinal.kind, RuleKind::Hle, "{dll}!#{ordinal}");
                assert_eq!(by_ordinal.rule, Rule::Hle(address), "{dll}!#{ordinal}");
                let by_name = lookup(dll, ImportKey::Name(name))
                    .unwrap_or_else(|| panic!("{dll}!{name} resolves"));
                assert_eq!(by_name.kind, RuleKind::Hle, "{dll}!{name}");
                assert_eq!(
                    by_name.rule,
                    Rule::Hle(address),
                    "{dll}!{name} must reach the same HLE as its ordinal row"
                );
            }
        }

        for (dll, name, address) in [
            (
                "ws2_32",
                "getaddrinfo",
                crate::offline::getaddrinfo as *const (),
            ),
            (
                "ws2_32",
                "freeaddrinfo",
                crate::offline::freeaddrinfo as *const (),
            ),
            (
                "winhttp",
                "WinHttpSendRequest",
                crate::offline::WinHttpSendRequest as *const (),
            ),
            (
                "advapi32",
                "RegOpenKeyW",
                crate::offline::RegOpenKeyW as *const (),
            ),
            (
                "advapi32",
                "RegQueryValueExW",
                crate::offline::RegQueryValueExW as *const (),
            ),
            (
                "advapi32",
                "RegCloseKey",
                crate::offline::RegCloseKey as *const (),
            ),
        ] {
            let source = lookup(dll, ImportKey::Name(name))
                .unwrap_or_else(|| panic!("{dll}!{name} resolves"));
            assert_eq!(source.kind, RuleKind::Hle, "{dll}!{name}");
            assert_eq!(source.rule, Rule::Hle(address), "{dll}!{name}");
        }
    }

    #[test]
    fn kept_and_unlisted_still_trap() {
        for (dll, key) in [
            ("ws2_32", ImportKey::Ordinal(5)),
            ("ws2_32", ImportKey::Name("WSACleanup")),
            ("ws2_32", ImportKey::Name("WSASetLastError")),
            ("winhttp", ImportKey::Name("WinHttpQueryOption")),
            ("mfplat", ImportKey::Name("MFCreateSourceResolver")),
            (
                "mfreadwrite",
                ImportKey::Name("MFCreateSourceReaderFromMediaSource"),
            ),
            ("winhttp", ImportKey::Name("WinHttpFoo")),
        ] {
            assert_eq!(
                lookup(dll, key),
                None,
                "{dll}!{key:?} must keep the unknown-import trap"
            );
        }
    }
}
