//! Rows for the plain Windows DLLs the title imports directly — `ws2_32`, `winhttp`, `bcrypt`, `advapi32`, `mfplat` and
//! `mfreadwrite` — the census family `system`. This slice binds the title's forwards; the offline slice appends the
//! refusing HLE rows. `family_ownership` in `mod.rs` checks that every row names one of the six DLLs.

use super::{ImportRule, Key, Rule, RuleTable};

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
]);

#[cfg(test)]
mod tests {
    use super::ROWS;
    use crate::imports::{
        ImportKey, Key, Rule, RuleKind, lookup,
        test_support::{system_export, system_export_by_ordinal},
    };

    /// The reviewed WS2_32 ordinal roster: the 20 forwards this slice binds. Ordinals 23 `socket`, 52
    /// `gethostbyname` and 57 `gethostname` are the offline HLE rows.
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
            let Rule::RequiredSystemDll { dll, symbol } = row.rule else {
                continue;
            };
            assert_eq!(dll, "ws2_32.dll", "ws2_32!#{ordinal}");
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
            WS2_32_ORDINALS.len(),
            "every ordinal row this slice binds is checked against the local DLL"
        );
    }

    #[test]
    fn kept_and_unlisted_still_trap() {
        for (dll, key) in [
            ("ws2_32", ImportKey::Ordinal(5)),
            ("ws2_32", ImportKey::Name("WSACleanup")),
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
