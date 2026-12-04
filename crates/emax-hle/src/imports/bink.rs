//! Rows for the Bink video middleware DLL `bink2scarlett`, the census family `bink`. Every row binds to the no-video
//! HLE in `crate::bink`, so the title's video bring-up never traps: its opens answer null, the path both of its open
//! sites already handle, and the remaining entry points are inert. `family_ownership` in `mod.rs` checks that every row
//! names that one DLL and that `platform` no longer claims it.

use super::{ImportRule, Key, Rule, RuleTable};
use crate::bink;

pub(super) static ROWS: RuleTable = RuleTable(&[
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkClose"),
        rule: Rule::Hle(bink::BinkClose as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkDoFrame"),
        rule: Rule::Hle(bink::BinkDoFrame as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkDoFrameAsyncMulti"),
        rule: Rule::Hle(bink::BinkDoFrameAsyncMulti as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkDoFrameAsyncWait"),
        rule: Rule::Hle(bink::BinkDoFrameAsyncWait as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkFreeGlobals"),
        rule: Rule::Hle(bink::BinkFreeGlobals as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkGetFrameBuffersInfo"),
        rule: Rule::Hle(bink::BinkGetFrameBuffersInfo as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkGetKeyFrame"),
        rule: Rule::Hle(bink::BinkGetKeyFrame as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkGetPlatformInfo"),
        rule: Rule::Hle(bink::BinkGetPlatformInfo as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkGoto"),
        rule: Rule::Hle(bink::BinkGoto as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkNextFrame"),
        rule: Rule::Hle(bink::BinkNextFrame as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkOpenWithOptions"),
        rule: Rule::Hle(bink::BinkOpenWithOptions as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkPause"),
        rule: Rule::Hle(bink::BinkPause as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkRegisterFrameBuffers"),
        rule: Rule::Hle(bink::BinkRegisterFrameBuffers as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkRequestStopAsyncThreadsMulti"),
        rule: Rule::Hle(bink::BinkRequestStopAsyncThreadsMulti as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkSetMemory"),
        rule: Rule::Hle(bink::BinkSetMemory as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkSetOSFileCallbacks"),
        rule: Rule::Hle(bink::BinkSetOSFileCallbacks as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkSetSoundSystem"),
        rule: Rule::Hle(bink::BinkSetSoundSystem as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkSetVolume"),
        rule: Rule::Hle(bink::BinkSetVolume as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkSetWillLoop"),
        rule: Rule::Hle(bink::BinkSetWillLoop as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkShouldSkip"),
        rule: Rule::Hle(bink::BinkShouldSkip as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkStartAsyncThread"),
        rule: Rule::Hle(bink::BinkStartAsyncThread as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkWait"),
        rule: Rule::Hle(bink::BinkWait as *const ()),
    },
    ImportRule {
        dll: "bink2scarlett",
        key: Key::Name("BinkWaitStopAsyncThreadsMulti"),
        rule: Rule::Hle(bink::BinkWaitStopAsyncThreadsMulti as *const ()),
    },
]);

#[cfg(test)]
mod tests {
    use super::ROWS;
    use crate::imports::{ImportKey, Rule, RuleKind, lookup};

    /// The 23 Bink imports the census found: the imported name and the HLE entry that answers it.
    const BINK_IMPORTS: [(&str, *const ()); 23] = [
        ("BinkClose", crate::bink::BinkClose as *const ()),
        ("BinkDoFrame", crate::bink::BinkDoFrame as *const ()),
        (
            "BinkDoFrameAsyncMulti",
            crate::bink::BinkDoFrameAsyncMulti as *const (),
        ),
        (
            "BinkDoFrameAsyncWait",
            crate::bink::BinkDoFrameAsyncWait as *const (),
        ),
        ("BinkFreeGlobals", crate::bink::BinkFreeGlobals as *const ()),
        (
            "BinkGetFrameBuffersInfo",
            crate::bink::BinkGetFrameBuffersInfo as *const (),
        ),
        ("BinkGetKeyFrame", crate::bink::BinkGetKeyFrame as *const ()),
        (
            "BinkGetPlatformInfo",
            crate::bink::BinkGetPlatformInfo as *const (),
        ),
        ("BinkGoto", crate::bink::BinkGoto as *const ()),
        ("BinkNextFrame", crate::bink::BinkNextFrame as *const ()),
        (
            "BinkOpenWithOptions",
            crate::bink::BinkOpenWithOptions as *const (),
        ),
        ("BinkPause", crate::bink::BinkPause as *const ()),
        (
            "BinkRegisterFrameBuffers",
            crate::bink::BinkRegisterFrameBuffers as *const (),
        ),
        (
            "BinkRequestStopAsyncThreadsMulti",
            crate::bink::BinkRequestStopAsyncThreadsMulti as *const (),
        ),
        ("BinkSetMemory", crate::bink::BinkSetMemory as *const ()),
        (
            "BinkSetOSFileCallbacks",
            crate::bink::BinkSetOSFileCallbacks as *const (),
        ),
        (
            "BinkSetSoundSystem",
            crate::bink::BinkSetSoundSystem as *const (),
        ),
        ("BinkSetVolume", crate::bink::BinkSetVolume as *const ()),
        ("BinkSetWillLoop", crate::bink::BinkSetWillLoop as *const ()),
        ("BinkShouldSkip", crate::bink::BinkShouldSkip as *const ()),
        (
            "BinkStartAsyncThread",
            crate::bink::BinkStartAsyncThread as *const (),
        ),
        ("BinkWait", crate::bink::BinkWait as *const ()),
        (
            "BinkWaitStopAsyncThreadsMulti",
            crate::bink::BinkWaitStopAsyncThreadsMulti as *const (),
        ),
    ];

    #[test]
    fn bink_rows_are_hle() {
        assert_eq!(ROWS.0.len(), BINK_IMPORTS.len(), "the roster");
        for (name, address) in BINK_IMPORTS {
            for dll in ["bink2scarlett", "Bink2Scarlett.dll", "BINK2SCARLETT.DLL"] {
                let source = lookup(dll, ImportKey::Name(name))
                    .unwrap_or_else(|| panic!("{dll}!{name} must resolve"));
                assert_eq!(source.kind, RuleKind::Hle, "{dll}!{name}");
                assert_eq!(source.rule, Rule::Hle(address), "{dll}!{name}");
            }
        }
    }

    #[test]
    fn bink_unlisted_still_trap() {
        for (dll, key) in [
            ("bink2scarlett", ImportKey::Name("BinkOpen")),
            ("bink2scarlett", ImportKey::Ordinal(1)),
            ("bink2", ImportKey::Name("BinkOpenWithOptions")),
            ("kernelx", ImportKey::Name("BinkClose")),
        ] {
            assert_eq!(
                lookup(dll, key),
                None,
                "{dll}!{key:?} must keep the unknown-import trap"
            );
        }
    }
}
