//! Rows for console platform DLLs and the test title's synthetic DLLs: `kernelx`, `xaudio2_9`, `xgameruntime`,
//! `d3d12_xs` and the `emax_synthetic_*` fixtures. Every DLL here is named directly, never through an API-set
//! contract (`api-ms-*`/`ext-ms-*`), and none is a C or C++ runtime DLL; `family_ownership` in `mod.rs` checks it.

use super::{E_NOTIMPL, ImportRule, Key, Rule, RuleTable};
use crate::kernelx;

pub(super) static ROWS: RuleTable = RuleTable(&[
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

#[cfg(test)]
mod tests {
    use crate::imports::{E_NOTIMPL, ImportKey, Rule, RuleKind, lookup};
    use crate::kernelx;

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
}
