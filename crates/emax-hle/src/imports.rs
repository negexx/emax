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
    /// Load `dll` from System32 and take `symbol` from it.
    SystemDll {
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
            Rule::SystemDll { .. } => RuleKind::SystemDll,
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
