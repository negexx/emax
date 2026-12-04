//! Rows for the console audio hardware DLLs — `acphal`, `xapu` and `chad` — the census family `console_audio`. Every
//! row binds to the silent-device HLE in `crate::audio`, so the title's audio bring-up never traps; `family_ownership`
//! in `mod.rs` checks that every row names one of the three DLLs and that `platform` no longer claims them.

use super::{ImportRule, Key, Rule, RuleTable};
use crate::audio::{acphal, chad, xapu};

pub(super) static ROWS: RuleTable = RuleTable(&[
    ImportRule {
        dll: "acphal",
        key: Key::Name("AcpHalAllocateShapeContexts"),
        rule: Rule::Hle(acphal::AcpHalAllocateShapeContexts as *const ()),
    },
    ImportRule {
        dll: "acphal",
        key: Key::Name("AcpHalCreate"),
        rule: Rule::Hle(acphal::AcpHalCreate as *const ()),
    },
    ImportRule {
        dll: "acphal",
        key: Key::Name("AcpHalReleaseShapeContexts"),
        rule: Rule::Hle(acphal::AcpHalReleaseShapeContexts as *const ()),
    },
    ImportRule {
        dll: "acphal",
        key: Key::Name("ApuAlloc"),
        rule: Rule::Hle(acphal::ApuAlloc as *const ()),
    },
    ImportRule {
        dll: "acphal",
        key: Key::Name("ApuCreateHeap"),
        rule: Rule::Hle(acphal::ApuCreateHeap as *const ()),
    },
    ImportRule {
        dll: "acphal",
        key: Key::Name("ApuFree"),
        rule: Rule::Hle(acphal::ApuFree as *const ()),
    },
    ImportRule {
        dll: "acphal",
        key: Key::Name("ApuIsVirtualAddressValid"),
        rule: Rule::Hle(acphal::ApuIsVirtualAddressValid as *const ()),
    },
    ImportRule {
        dll: "acphal",
        key: Key::Name("ApuMapApuAddress"),
        rule: Rule::Hle(acphal::ApuMapApuAddress as *const ()),
    },
    ImportRule {
        dll: "acphal",
        key: Key::Name("ApuMapVirtualAddress"),
        rule: Rule::Hle(acphal::ApuMapVirtualAddress as *const ()),
    },
    ImportRule {
        dll: "xapu",
        key: Key::Name("XApuConnect"),
        rule: Rule::Hle(xapu::XApuConnect as *const ()),
    },
    ImportRule {
        dll: "xapu",
        key: Key::Name("XApuDequeueResult"),
        rule: Rule::Hle(xapu::XApuDequeueResult as *const ()),
    },
    ImportRule {
        dll: "xapu",
        key: Key::Name("XApuDisconnect"),
        rule: Rule::Hle(xapu::XApuDisconnect as *const ()),
    },
    ImportRule {
        dll: "xapu",
        key: Key::Name("XApuEnqueueCommand"),
        rule: Rule::Hle(xapu::XApuEnqueueCommand as *const ()),
    },
    ImportRule {
        dll: "xapu",
        key: Key::Name("XApuGetResultCount"),
        rule: Rule::Hle(xapu::XApuGetResultCount as *const ()),
    },
    ImportRule {
        dll: "chad",
        key: Key::Name("XDspActivate"),
        rule: Rule::Hle(chad::XDspActivate as *const ()),
    },
    ImportRule {
        dll: "chad",
        key: Key::Name("XDspConnectWithMaximumStreamLimit"),
        rule: Rule::Hle(chad::XDspConnectWithMaximumStreamLimit as *const ()),
    },
    ImportRule {
        dll: "chad",
        key: Key::Name("XDspDeactivate"),
        rule: Rule::Hle(chad::XDspDeactivate as *const ()),
    },
    ImportRule {
        dll: "chad",
        key: Key::Name("XDspDisconnect"),
        rule: Rule::Hle(chad::XDspDisconnect as *const ()),
    },
    ImportRule {
        dll: "chad",
        key: Key::Name("XDspSubmitCommand"),
        rule: Rule::Hle(chad::XDspSubmitCommand as *const ()),
    },
]);

#[cfg(test)]
mod tests {
    use super::ROWS;
    use crate::audio::{acphal, chad, xapu};
    use crate::imports::{ImportKey, Rule, RuleKind, lookup};

    /// The 19 console audio imports the census found: the DLL stem the binder uses, the imported name and the HLE entry
    /// that answers it.
    const CONSOLE_AUDIO_IMPORTS: [(&str, &str, *const ()); 19] = [
        (
            "acphal",
            "AcpHalAllocateShapeContexts",
            acphal::AcpHalAllocateShapeContexts as *const (),
        ),
        ("acphal", "AcpHalCreate", acphal::AcpHalCreate as *const ()),
        (
            "acphal",
            "AcpHalReleaseShapeContexts",
            acphal::AcpHalReleaseShapeContexts as *const (),
        ),
        ("acphal", "ApuAlloc", acphal::ApuAlloc as *const ()),
        (
            "acphal",
            "ApuCreateHeap",
            acphal::ApuCreateHeap as *const (),
        ),
        ("acphal", "ApuFree", acphal::ApuFree as *const ()),
        (
            "acphal",
            "ApuIsVirtualAddressValid",
            acphal::ApuIsVirtualAddressValid as *const (),
        ),
        (
            "acphal",
            "ApuMapApuAddress",
            acphal::ApuMapApuAddress as *const (),
        ),
        (
            "acphal",
            "ApuMapVirtualAddress",
            acphal::ApuMapVirtualAddress as *const (),
        ),
        ("xapu", "XApuConnect", xapu::XApuConnect as *const ()),
        (
            "xapu",
            "XApuDequeueResult",
            xapu::XApuDequeueResult as *const (),
        ),
        ("xapu", "XApuDisconnect", xapu::XApuDisconnect as *const ()),
        (
            "xapu",
            "XApuEnqueueCommand",
            xapu::XApuEnqueueCommand as *const (),
        ),
        (
            "xapu",
            "XApuGetResultCount",
            xapu::XApuGetResultCount as *const (),
        ),
        ("chad", "XDspActivate", chad::XDspActivate as *const ()),
        (
            "chad",
            "XDspConnectWithMaximumStreamLimit",
            chad::XDspConnectWithMaximumStreamLimit as *const (),
        ),
        ("chad", "XDspDeactivate", chad::XDspDeactivate as *const ()),
        ("chad", "XDspDisconnect", chad::XDspDisconnect as *const ()),
        (
            "chad",
            "XDspSubmitCommand",
            chad::XDspSubmitCommand as *const (),
        ),
    ];

    #[test]
    fn console_audio_rows_are_hle() {
        assert_eq!(ROWS.0.len(), CONSOLE_AUDIO_IMPORTS.len(), "the roster");
        for (dll, name, address) in CONSOLE_AUDIO_IMPORTS {
            let source = lookup(dll, ImportKey::Name(name))
                .unwrap_or_else(|| panic!("{dll}!{name} must resolve"));
            assert_eq!(source.kind, RuleKind::Hle, "{dll}!{name}");
            assert_eq!(source.rule, Rule::Hle(address), "{dll}!{name}");
        }
    }

    #[test]
    fn console_audio_unlisted_still_trap() {
        for (dll, key) in [
            ("acphal", ImportKey::Name("ApuAllocEx")),
            ("acphal", ImportKey::Ordinal(1)),
            ("xapu", ImportKey::Name("VirtualAlloc")),
            ("chad", ImportKey::Name("XDspFoo")),
        ] {
            assert_eq!(
                lookup(dll, key),
                None,
                "{dll}!{key:?} must keep the unknown-import trap"
            );
        }
    }
}
