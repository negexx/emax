//! The A1 import rule table: `(dll, name-or-ordinal)` → how the loader resolves the import.
//!
//! One table searched linearly, kept as one file per census family (`platform`, `system`, `api_core`, `api_crt`,
//! `msvc_runtime`, `ext_ms`, `console_audio`, `bink`, `http_client`) so work on different families never edits the same
//! file. The resolver's order of precedence (config alias → own HLE → pass-through → title's own DLL → allowlisted
//! system DLL → logging stub, from `.claude/rules/loader-hle.md`) is what [`RuleKind`] names; the table has one row per
//! `(dll, key)` across all families, so no two rules can compete for the same import yet and the order the families are
//! searched in does not matter. The table fills only the three kinds the test title needs (`Hle`, `SystemDll`, `Stub`);
//! a missing row is [`None`], which the loader binds to a trap, so an import never silently does nothing. A new title
//! needs rows here, not code.
//!
//! The table is Rust data, so `emax-hle` never calls into `emax-loader`: the dependency runs loader → hle.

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
    /// The address of an `extern "system"` or `extern "C"` function in this process, or the `-unwind` form of either;
    /// all share the Windows x64 calling convention (a forward in [`crate::kernelx`] for A1).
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

// SAFETY: every `Hle` rule holds the address of an `extern "system"` or `extern "C"` function in this process, or the
// `-unwind` form of either; all share the Windows x64 calling convention. Code addresses are immutable for the
// process's lifetime, and nothing writes the rows after they are compiled, so concurrent reads of the table are sound.
unsafe impl Sync for RuleTable {}

mod api_core;
mod api_crt;
mod bink;
mod console_audio;
mod ext_ms;
mod http_client;
mod msvc_runtime;
mod platform;
mod system;

/// Every family's rows. One file per census family, so slices that grow different families never edit the same
/// file; `lookup` searches them all, and `no_two_rows_share_a_dll_and_key_pair` keeps that search order-free. The
/// census bucket `api_set_other` (an `api-ms-*` contract that is neither core nor crt) has no file yet: the first
/// slice that binds one adds it here, because no existing family's ownership rule accepts it.
static FAMILIES: [&RuleTable; 9] = [
    &platform::ROWS,
    &system::ROWS,
    &api_core::ROWS,
    &api_crt::ROWS,
    &msvc_runtime::ROWS,
    &ext_ms::ROWS,
    &console_audio::ROWS,
    &bink::ROWS,
    &http_client::ROWS,
];

/// Every row of every family.
fn rows() -> impl Iterator<Item = &'static ImportRule> {
    FAMILIES.iter().flat_map(|family| family.0.iter())
}

/// Resolves an import: DLL names are compared case-insensitively and with or without the `.dll` suffix; names are
/// compared exactly, as the import table spells them. `None` means no row matched, and the loader binds a trap.
pub fn lookup(dll: &str, key: ImportKey<'_>) -> Option<RuleSource> {
    rows()
        .find(|rule| dll_matches(rule.dll, dll) && key_matches(&rule.key, key))
        .map(|rule| RuleSource::of(rule.rule))
}

/// The HLE address that answers `name` under any row, so a module query can hand out the HLE entry instead of the raw
/// Win32 export. `None` means no row binds the name to HLE.
pub(crate) fn hle_owner(name: &str) -> Option<*const ()> {
    rows().find_map(|rule| match (&rule.key, rule.rule) {
        (Key::Name(symbol), Rule::Hle(address)) if *symbol == name => Some(address),
        _ => None,
    })
}

/// Every name any row binds to HLE, for checks that must resolve each owned export on a module handle.
pub(crate) fn hle_names() -> impl Iterator<Item = &'static str> {
    rows().filter_map(|rule| match (&rule.key, rule.rule) {
        (Key::Name(name), Rule::Hle(_)) => Some(*name),
        _ => None,
    })
}

/// True when `queried` names `table`, ignoring ASCII case and a `.dll` suffix on either side. The binder uses the
/// same matcher for its overlay contract checks, so a rule lookup and those checks cannot disagree about a DLL name.
pub fn dll_matches(table: &str, queried: &str) -> bool {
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

/// Test support shared by the family files: whether a System32 DLL exports a name or ordinal, so a forwarding row can
/// be checked against the machine the tests run on without depending on `emax-loader`.
#[cfg(test)]
pub(crate) mod test_support {
    use std::ffi::{CString, c_void};

    mod kernel32 {
        use std::ffi::c_void;

        windows::core::link!("kernel32.dll" "system" fn LoadLibraryExW(
            lplibfilename: windows::core::PCWSTR,
            hfile: *mut c_void,
            dwflags: u32,
        ) -> *mut c_void);
        windows::core::link!("kernel32.dll" "system" fn GetProcAddress(
            hmodule: *mut c_void,
            lpprocname: windows::core::PCSTR,
        ) -> *mut c_void);
    }

    /// `LOAD_LIBRARY_SEARCH_SYSTEM32` (`libloaderapi.h`): resolve the name only in System32, as the binder does.
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

    /// The module handle `LoadLibraryExW` returns for `dll` with the System32-only search, or `None` when the DLL is
    /// absent. The module stays loaded for the rest of the test process.
    fn system32_module(dll: &str) -> Option<*mut c_void> {
        let wide: Vec<u16> = dll.encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call; a null file handle and the
        // System32-only flag are a documented combination.
        let module = unsafe {
            kernel32::LoadLibraryExW(
                windows::core::PCWSTR(wide.as_ptr()),
                std::ptr::null_mut::<c_void>(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        (!module.is_null()).then_some(module)
    }

    /// The address `dll` (a System32 file name such as `ucrtbase.dll`) exports under `symbol`, or `None` when the DLL is
    /// absent or lacks the export.
    pub(crate) fn system_export(dll: &str, symbol: &str) -> Option<usize> {
        let module = system32_module(dll)?;
        let name = CString::new(symbol).ok()?;
        // SAFETY: `module` is the live handle returned above (never freed), and `name` is a NUL-terminated ANSI string
        // that outlives the call.
        let address =
            unsafe { kernel32::GetProcAddress(module, windows::core::PCSTR(name.as_ptr().cast())) };
        (!address.is_null()).then_some(address as usize)
    }

    /// The address `dll` exports under `ordinal`, or `None` when the DLL is absent or has no export there.
    pub(crate) fn system_export_by_ordinal(dll: &str, ordinal: u16) -> Option<usize> {
        let module = system32_module(dll)?;
        // SAFETY: `GetProcAddress` reads its procedure argument as `MAKEINTRESOURCEA(ordinal)` when the pointer's high
        // bits are zero; `ordinal` is below `0x1_0000`, so the cast builds exactly that pointer, and the module handle
        // is live.
        let address = unsafe {
            kernel32::GetProcAddress(module, windows::core::PCSTR(ordinal as usize as *const u8))
        };
        (!address.is_null()).then_some(address as usize)
    }

    #[test]
    fn system_export_finds_a_known_export_and_rejects_a_missing_one() {
        assert!(system_export("kernel32.dll", "GetCurrentProcessId").is_some());
        assert!(system_export("ucrtbase.dll", "malloc").is_some());
        assert_eq!(system_export("kernel32.dll", "EmaxNoSuchExport"), None);
        assert_eq!(system_export("emax-no-such-module.dll", "malloc"), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernelx;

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
        for row in rows() {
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
    fn no_two_rows_share_a_dll_and_key_pair() {
        // Across every family: a duplicate in two family files would make the answer depend on `FAMILIES` order.
        let all: Vec<&ImportRule> = rows().collect();
        for (later_index, later) in all.iter().enumerate() {
            for (earlier_index, earlier) in all[..later_index].iter().enumerate() {
                let duplicate = dll_matches(earlier.dll, later.dll)
                    && key_matches(&earlier.key, as_import_key(&later.key));
                assert!(
                    !duplicate,
                    "rows {earlier_index} and {later_index} both answer `{}!{}`, so `lookup` can never return the later one",
                    strip_dll_suffix(later.dll),
                    key_text(&later.key),
                );
            }
        }
    }

    #[test]
    fn no_name_maps_to_two_different_hle_addresses() {
        // A name owned by HLE must answer with one address wherever it appears, or `hle_owner` would make
        // `GetProcAddress` depend on row order.
        let mut seen: Vec<(&str, *const ())> = Vec::new();
        for row in rows() {
            let Key::Name(name) = &row.key else {
                continue;
            };
            let Rule::Hle(address) = row.rule else {
                continue;
            };
            let name = *name;
            match seen.iter().find(|(known, _)| *known == name) {
                Some((_, known)) => assert_eq!(*known, address, "`{name}` has two HLE addresses"),
                None => seen.push((name, address)),
            }
        }
        for (name, address) in seen {
            assert_eq!(hle_owner(name), Some(address), "{name}");
        }
    }

    /// The census bucket prefixes (`emax-launcher` summary/census) of the C and C++ runtime family.
    const MSVC_RUNTIME_PREFIXES: [&str; 4] = ["vcruntime", "msvcp", "ucrtbase", "concrt"];

    /// A family file's name, its rows, and the predicate naming the DLLs it owns.
    type Family = (&'static str, &'static RuleTable, fn(&str) -> bool);

    /// The plain Windows DLLs the `system` family owns, as the import table spells their stems.
    const SYSTEM_DLLS: [&str; 6] = [
        "ws2_32",
        "winhttp",
        "bcrypt",
        "advapi32",
        "mfplat",
        "mfreadwrite",
    ];

    /// True when `dll` names one of the plain Windows DLLs the `system` family owns, ignoring ASCII case and an optional
    /// `.dll` suffix.
    fn is_system_dll(dll: &str) -> bool {
        SYSTEM_DLLS.iter().any(|stem| dll_matches(stem, dll))
    }

    /// The console audio hardware DLLs the `console_audio` family owns, as the import table spells their stems.
    const CONSOLE_AUDIO_DLLS: [&str; 3] = ["acphal", "xapu", "chad"];

    /// True when `dll` names one of the console audio hardware DLLs the `console_audio` family owns, ignoring ASCII case
    /// and an optional `.dll` suffix.
    fn is_console_audio_dll(dll: &str) -> bool {
        CONSOLE_AUDIO_DLLS.iter().any(|stem| dll_matches(stem, dll))
    }

    /// The Bink video middleware DLLs the `bink` family owns, as the import table spells their stems.
    const BINK_DLLS: [&str; 1] = ["bink2scarlett"];

    /// True when `dll` names a Bink DLL the `bink` family owns, ignoring ASCII case and an optional `.dll` suffix.
    fn is_bink_dll(dll: &str) -> bool {
        BINK_DLLS.iter().any(|stem| dll_matches(stem, dll))
    }

    /// The libHttpClient DLL the `http_client` family owns, as the import table spells its stem. `dll_matches` strips
    /// only a `.dll` suffix, so `.gdk` stays part of the stem.
    const HTTP_CLIENT_DLLS: [&str; 1] = ["libhttpclient.gdk"];

    /// True when `dll` names the libHttpClient DLL the `http_client` family owns, ignoring ASCII case and an optional
    /// `.dll` suffix.
    fn is_http_client_dll(dll: &str) -> bool {
        HTTP_CLIENT_DLLS.iter().any(|stem| dll_matches(stem, dll))
    }

    fn is_api_set(dll: &str) -> bool {
        let dll = dll.to_ascii_lowercase();
        dll.starts_with("api-ms-") || dll.starts_with("ext-ms-")
    }

    fn is_msvc_runtime(dll: &str) -> bool {
        let dll = dll.to_ascii_lowercase();
        MSVC_RUNTIME_PREFIXES
            .iter()
            .any(|prefix| dll.starts_with(prefix))
    }

    /// Each family file with the DLLs it owns: exactly the DLLs of its census bucket.
    fn families() -> [Family; 9] {
        [
            ("platform", &platform::ROWS, |dll| {
                !is_api_set(dll)
                    && !is_msvc_runtime(dll)
                    && !is_system_dll(dll)
                    && !is_console_audio_dll(dll)
                    && !is_bink_dll(dll)
                    && !is_http_client_dll(dll)
            }),
            ("system", &system::ROWS, is_system_dll),
            ("api_core", &api_core::ROWS, |dll| {
                dll.to_ascii_lowercase().starts_with("api-ms-win-core-")
            }),
            ("api_crt", &api_crt::ROWS, |dll| {
                dll.to_ascii_lowercase().starts_with("api-ms-win-crt-")
            }),
            ("msvc_runtime", &msvc_runtime::ROWS, is_msvc_runtime),
            ("ext_ms", &ext_ms::ROWS, |dll| {
                dll.to_ascii_lowercase().starts_with("ext-ms-")
            }),
            ("console_audio", &console_audio::ROWS, is_console_audio_dll),
            ("bink", &bink::ROWS, is_bink_dll),
            ("http_client", &http_client::ROWS, is_http_client_dll),
        ]
    }

    #[test]
    fn family_ownership_every_row_sits_in_its_census_family_file() {
        // A row cannot be added to another slice's file.
        let families = families();
        for (name, table, owns) in families {
            for row in table.0 {
                assert!(
                    owns(row.dll),
                    "`{}!{}` does not belong in the `{name}` family file",
                    row.dll,
                    key_text(&row.key),
                );
            }
        }
        // Every family the lookup searches is checked above.
        assert_eq!(FAMILIES.len(), families.len());
        // Each entry of `families()` must pair the same `ROWS` static that `FAMILIES` lists at that index. Every
        // `ROWS` is a static, so its address is unique and the pointer comparison is sound.
        for (index, (listed, (name, rows, _))) in FAMILIES.iter().zip(&families).enumerate() {
            assert!(
                std::ptr::eq(*listed, *rows),
                "families() entry {index} (`{name}`) pairs a table that FAMILIES does not list at that index",
            );
        }
    }

    #[test]
    fn family_ownership_gives_each_dll_exactly_one_family() {
        // The ownership rules themselves: each sample DLL is owned by exactly the family named next to it, and an
        // `api-ms-*` contract outside core and crt (the census's `api_set_other`) has no family file yet.
        for (dll, owner) in [
            ("kernelx", Some("platform")),
            ("xgameruntime", Some("platform")),
            ("d3d12_xs.dll", Some("platform")),
            ("api-ms-win-core-synch-l1-1-0", Some("api_core")),
            ("API-MS-WIN-CORE-SYNCH-L1-1-0.DLL", Some("api_core")),
            ("api-ms-win-crt-heap-l1-1-0", Some("api_crt")),
            ("VCRUNTIME140", Some("msvc_runtime")),
            ("msvcp140_atomic_wait", Some("msvc_runtime")),
            ("ucrtbase", Some("msvc_runtime")),
            ("concrt140", Some("msvc_runtime")),
            ("EXT-MS-win-foo-l1-1-0", Some("ext_ms")),
            ("api-ms-win-eventing-provider-l1-1-0", None),
            ("ws2_32", Some("system")),
            ("advapi32", Some("system")),
            ("mfreadwrite.dll", Some("system")),
            ("acphal", Some("console_audio")),
            ("AcpHal.dll", Some("console_audio")),
            ("xapu", Some("console_audio")),
            ("CHAD.DLL", Some("console_audio")),
            ("bink2scarlett", Some("bink")),
            ("Bink2Scarlett.dll", Some("bink")),
            ("libhttpclient.gdk", Some("http_client")),
            ("libHttpClient.GDK.dll", Some("http_client")),
            ("LIBHTTPCLIENT.GDK.DLL", Some("http_client")),
        ] {
            let owners: Vec<&str> = families()
                .into_iter()
                .filter(|(_, _, owns)| owns(dll))
                .map(|(name, _, _)| name)
                .collect();
            assert_eq!(owners, owner.into_iter().collect::<Vec<_>>(), "{dll}");
        }
    }

    #[test]
    fn system_family_owns_its_dlls() {
        // Each of the six plain Windows DLLs, under the spellings the import table and the tests use, belongs to the
        // `system` family alone: `platform` must no longer claim it.
        for dll in [
            "ws2_32",
            "WS2_32.dll",
            "winhttp",
            "bcrypt",
            "ADVAPI32.dll",
            "mfplat",
            "MFReadWrite.dll",
        ] {
            assert!(is_system_dll(dll), "{dll} belongs to the system family");
            let owners: Vec<&str> = families()
                .into_iter()
                .filter(|(_, _, owns)| owns(dll))
                .map(|(name, _, _)| name)
                .collect();
            assert_eq!(owners, ["system"], "{dll}");
        }
    }

    #[test]
    fn console_audio_family_owns_its_dlls() {
        // Each of the three console audio DLLs, under the spellings the import table and the tests use, belongs to the
        // `console_audio` family alone: `platform` must no longer claim it.
        for dll in ["acphal", "AcpHal.dll", "xapu", "CHAD.DLL"] {
            assert!(
                is_console_audio_dll(dll),
                "{dll} belongs to the console_audio family"
            );
            let owners: Vec<&str> = families()
                .into_iter()
                .filter(|(_, _, owns)| owns(dll))
                .map(|(name, _, _)| name)
                .collect();
            assert_eq!(owners, ["console_audio"], "{dll}");
            assert!(
                !families()
                    .into_iter()
                    .any(|(name, _, owns)| name == "platform" && owns(dll)),
                "{dll} must no longer belong to platform"
            );
        }
    }

    #[test]
    fn bink_family_owns_its_dlls() {
        // The Bink middleware DLL, under the spellings the import table and the tests use, belongs to the `bink` family
        // alone: `platform` must no longer claim it.
        for dll in ["bink2scarlett", "Bink2Scarlett.dll", "BINK2SCARLETT.DLL"] {
            assert!(is_bink_dll(dll), "{dll} belongs to the bink family");
            let owners: Vec<&str> = families()
                .into_iter()
                .filter(|(_, _, owns)| owns(dll))
                .map(|(name, _, _)| name)
                .collect();
            assert_eq!(owners, ["bink"], "{dll}");
            assert!(
                !families()
                    .into_iter()
                    .any(|(name, _, owns)| name == "platform" && owns(dll)),
                "{dll} must no longer belong to platform"
            );
        }
    }

    #[test]
    fn http_client_family_owns_its_dlls() {
        // The one libHttpClient DLL, under the spellings the import table and the tests use, belongs to the
        // `http_client` family alone: `platform` must no longer claim it.
        for dll in [
            "libhttpclient.gdk",
            "libHttpClient.GDK.dll",
            "LIBHTTPCLIENT.GDK.DLL",
        ] {
            assert!(
                is_http_client_dll(dll),
                "{dll} belongs to the http_client family"
            );
            let owners: Vec<&str> = families()
                .into_iter()
                .filter(|(_, _, owns)| owns(dll))
                .map(|(name, _, _)| name)
                .collect();
            assert_eq!(owners, ["http_client"], "{dll}");
            assert!(
                !families()
                    .into_iter()
                    .any(|(name, _, owns)| name == "platform" && owns(dll)),
                "{dll} must no longer belong to platform"
            );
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
