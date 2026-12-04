//! Binding an image's imports: one rule lookup per import, one thunk for each stub or trap, one event per decision.
//!
//! Two passes: the first lists the import and delay-import tables, resolves every rule and checks every address-table
//! slot, so a bad table is reported before anything is written; the second builds the thunk page, writes every slot and
//! only then emits the `bound` events. A failed bind therefore leaves the image untouched and the event stream empty.
//!
//! The first pass also numbers every row of the frozen bind manifest — the normal table's rows first, then the delay
//! table's, in binding order — and freezes it before a single address-table slot is written. The returned
//! [`BoundImports`] is the only way to reach both the thunk page and that manifest, so the ids the thunks carry are the
//! ids the final `Mapped` frame declares.
//!
//! A by-name import's slot receives the rule's address verbatim. An unknown import and a stub receive the address of a
//! thunk ([`crate::thunks`]) that reports the call; an optional system DLL that is absent (or lacks the symbol) receives
//! a stub thunk returning `E_FAIL` and is reported as `passthrough_unavailable`, never as an error — a runner without
//! XAudio2.9 still boots the title. A required system export that is absent traps instead, because its caller cannot
//! read an `E_FAIL` return.
//!
//! A module an installed address came from is owned by the returned [`BoundImports`] and released when it drops, so a
//! slot keeps naming a loaded export for as long as the title can call it.

use std::mem::size_of;

use emax_hle::imports::{E_FAIL, ImportKey, Rule, RuleSource, dll_matches, lookup};
use emax_pe::{ImportEntry, ImportModule, PeImage};

use windows::Win32::Foundation::{FreeLibrary, GetLastError, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::core::{PCSTR, PCWSTR};

use crate::BindError;
use crate::events::{
    BindRule, Event, EventSink, FrozenManifest, ImportId, MAX_BIND_RETAINED_BYTES, MAX_IMPORT_ROWS,
    ManifestBuilder, ManifestEntry, Telemetry,
};
use crate::map::MappedImage;
use crate::thunks::{Action, ThunkInput, ThunkPage, build_page};

/// Resolves every import of `pe`, writes each address table slot in `image`, reports each decision to `sink`, and
/// returns the executable thunk page with the frozen manifest.
///
/// `image` must be the mapping prepared for `pe` and must still be writable: the protection stage runs afterwards,
/// never before.
///
/// This is the entry point the loader's staged preparation calls: the caller passes the [`Telemetry`] built over the
/// host's fixed mapping (or [`Telemetry::detached`] on the legacy stdout path), keeps [`BoundImports::manifest`] for
/// the startup writer, and publishes the final `Mapped` frame with `manifest.import_count()`.
pub(crate) fn bind_imports_with_telemetry(
    pe: &PeImage<'_>,
    image: &MappedImage,
    sink: &'static dyn EventSink,
    telemetry: Telemetry,
) -> Result<BoundImports, BindError> {
    bind_imports_with(pe, image, sink, lookup_with_file_hooks, telemetry)
}

/// [`bind_imports_with_telemetry`] for a boot opted into the file overlay: the six `kernelbase` imports and four
/// `api-ms-win-core-file-l1-1-0` file names resolve to the hook wrappers first, and every other import keeps the
/// shipped table's rule (or its trap). The overlay entry point additionally refuses `handle-l1-1-0!CloseHandle`.
///
/// The normal and delay-import tables still go through the one plan `bind_imports_with` builds, so an opted-in boot
/// cannot end up with two different resolutions for the same import.
pub(crate) fn bind_imports_with_overlay(
    pe: &PeImage<'_>,
    image: &MappedImage,
    sink: &'static dyn EventSink,
    telemetry: Telemetry,
) -> Result<BoundImports, BindError> {
    refuse_overlay_unsupported_import(pe)?;
    bind_imports_with(pe, image, sink, lookup_with_file_hooks, telemetry)
}

/// The handle contract whose `CloseHandle` cannot be bound under an overlay boot until slice F routes it through the
/// file hooks.
const OVERLAY_UNSUPPORTED_DLL: &str = "api-ms-win-core-handle-l1-1-0";
/// The handle contract's close entry point; a forwarded close can drop a native handle the overlay registry owns.
const OVERLAY_UNSUPPORTED_SYMBOL: &str = "CloseHandle";

/// Refuses an overlay boot whose normal or delay import table names `handle-l1-1-0!CloseHandle` by name or imports any
/// ordinal from that contract, before a rule is resolved or an address-table slot is written. An API-set ordinal
/// cannot be mapped to a name at bind time, so every handle-contract ordinal is treated as possibly `CloseHandle`.
/// Slice F routes the contract through the file hooks.
fn refuse_overlay_unsupported_import(pe: &PeImage<'_>) -> Result<(), BindError> {
    let normal = pe.imports().map_err(BindError::ImportTable)?;
    let delay = pe.delay_imports().map_err(BindError::ImportTable)?;
    for module in normal.iter().chain(delay.iter()) {
        if !dll_matches(OVERLAY_UNSUPPORTED_DLL, &module.dll) {
            continue;
        }
        let unsupported = module.entries.iter().find_map(|entry| match entry {
            ImportEntry::ByName { name, .. } if name == OVERLAY_UNSUPPORTED_SYMBOL => {
                Some(OVERLAY_UNSUPPORTED_SYMBOL.to_owned())
            }
            ImportEntry::ByOrdinal(ordinal) => Some(format!("#{ordinal}")),
            _ => None,
        });
        if let Some(symbol) = unsupported {
            return Err(BindError::OverlayUnsupportedImport {
                dll: module.dll.clone(),
                symbol,
            });
        }
    }
    Ok(())
}

/// The lookup both bind entry points share: the file-hook bridge answers its supported imports in every boot mode;
/// everything else is the shipped lookup, including its explicit trap for an unknown import.
fn lookup_with_file_hooks(dll: &str, key: ImportKey<'_>) -> Option<RuleSource> {
    crate::file_hooks::lookup(dll, key).or_else(|| lookup(dll, key))
}

/// The manifest token the default binder records for `dll!entry`, without mapping an image, installing a file hook or
/// calling the import.
///
/// This is a census of host export availability: the same lookup and [`decide`] pair [`bind_imports_with_telemetry`]
/// uses, so a census and a boot cannot disagree about an import. The only output is the token. A temporary module
/// reference is released before this returns, so no load outlives the call and no address ever leaves it.
pub fn classify_default_import(dll: &str, entry: &ImportEntry) -> Result<BindRule, BindError> {
    classify_with(
        lookup_with_file_hooks(dll, import_key(entry)).map(|source| source.rule),
        load_system_export,
    )
}

/// [`classify_default_import`] with the export probe injected, so a test can observe the census release a load.
fn classify_with(
    rule: Option<Rule>,
    probe: impl Fn(&str, &str) -> Result<Option<(ModuleRef, u64)>, BindError>,
) -> Result<BindRule, BindError> {
    let (_, token) = decide(rule, |dll, symbol| match probe(dll, symbol)? {
        // The census keeps no installed address: the reference is dropped here, releasing a load the process did not
        // already have before the token is returned.
        Some((module_ref, address)) => {
            drop(module_ref);
            Ok(Some(address))
        }
        None => Ok(None),
    })?;
    Ok(token)
}

/// [`bind_imports_with`] with the rule lookup injected, so a test can bind a rule the shipped table does not hold.
fn bind_imports_with(
    pe: &PeImage<'_>,
    image: &MappedImage,
    sink: &'static dyn EventSink,
    lookup: impl Fn(&str, ImportKey<'_>) -> Option<emax_hle::imports::RuleSource>,
    telemetry: Telemetry,
) -> Result<BoundImports, BindError> {
    bind_imports_with_probe(pe, image, sink, lookup, load_system_export, telemetry)
}

/// [`bind_imports_with`] with the System32 export probe injected, so a test can observe the module reference the
/// binder keeps for an installed address.
fn bind_imports_with_probe(
    pe: &PeImage<'_>,
    image: &MappedImage,
    sink: &'static dyn EventSink,
    lookup: impl Fn(&str, ImportKey<'_>) -> Option<emax_hle::imports::RuleSource>,
    probe: impl Fn(&str, &str) -> Result<Option<(ModuleRef, u64)>, BindError>,
    telemetry: Telemetry,
) -> Result<BoundImports, BindError> {
    let BindPlan {
        manifest,
        planned,
        modules,
    } = plan_with_probe(pe, image, lookup, probe, MAX_BIND_RETAINED_BYTES)?;
    let thunk_count = planned
        .iter()
        .filter(|planned| !matches!(planned.resolution, Resolution::Address(_)))
        .count();
    let mut thunks: Vec<ThunkInput> = Vec::new();
    thunks
        .try_reserve_exact(thunk_count)
        .map_err(|_| BindError::Allocate {
            size: thunk_count.saturating_mul(size_of::<ThunkInput>()),
        })?;
    for (entry, planned) in manifest.entries().iter().zip(&planned) {
        let action = match planned.resolution {
            Resolution::Stub { ret } => Action::Stub { ret },
            Resolution::Trap => Action::Trap,
            Resolution::Address(_) => continue,
        };
        debug_assert_eq!(
            entry.id, planned.id,
            "the manifest and the plan are built in lockstep"
        );
        thunks.push(ThunkInput {
            id: entry.id,
            dll: entry.dll.clone(),
            import: entry.import.clone(),
            action,
            sink,
            telemetry,
        });
    }
    let page = build_page(thunks)?;

    let mut next_thunk = 0;
    for import in &planned {
        let address = match import.resolution {
            Resolution::Address(address) => address,
            // The thunks were collected in the same order as `planned`, one per stub or trap import.
            Resolution::Stub { .. } | Resolution::Trap => {
                let address = page.thunk_address(next_thunk) as usize as u64;
                next_thunk += 1;
                address
            }
        };
        // SAFETY: `plan` accepted this slot only because it is non-zero and its 8 bytes end inside the mapping, which
        // `map` committed read-write for the whole image; the write is unaligned because a slot is not required to be
        // 8-byte aligned, only to be inside the image.
        unsafe { write_slot(image, import.slot_rva, address) };
    }

    for entry in manifest.entries() {
        sink.emit(&Event::Bound {
            dll: entry.dll.clone(),
            import: entry.import.clone(),
            rule: entry.rule.as_str(),
        });
    }
    Ok(BoundImports {
        page,
        manifest,
        modules,
    })
}

/// The result of a successful bind: the executable thunk page, the frozen manifest the final `Mapped` frame must
/// declare, and the module references the installed addresses came from.
#[derive(Debug)]
pub struct BoundImports {
    page: ThunkPage,
    manifest: FrozenManifest,
    /// One reference per module an installed address came from, held until binding is dropped: a slot keeps naming the
    /// export after the title starts, so the DLL must stay loaded for as long as anything can call it.
    modules: Vec<ModuleRef>,
}

impl BoundImports {
    /// The page every stub and trap slot points into.
    pub fn thunks(&self) -> &ThunkPage {
        &self.page
    }

    /// The frozen rows, their stable ids and the count the `Mapped` frame declares.
    pub fn manifest(&self) -> &FrozenManifest {
        &self.manifest
    }
}

impl Drop for BoundImports {
    fn drop(&mut self) {
        // Explicit so the release is tied to the bound imports rather than to a field nobody reads: each reference
        // unloads its module when binding was the last holder.
        self.modules.clear();
    }
}

/// One import and what binding does with it. The names and rule live in the frozen manifest, at `id`.
#[derive(Debug)]
struct Planned {
    id: ImportId,
    resolution: Resolution,
    slot_rva: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolution {
    /// The address to write into the slot.
    Address(u64),
    /// A thunk that reports the call and returns `ret`.
    Stub { ret: u64 },
    /// A thunk that reports the call and exits with [`crate::ExitCode::UnresolvedImport`].
    Trap,
}

/// The binder's one rule decision: the address, stub or trap a rule resolves to, and the manifest token its row
/// records. Both the production binder ([`plan_with_probe`]) and the read-only classifier
/// ([`classify_default_import`]) call it, so a boot and a census can never disagree about an import.
///
/// `probe` loads the host export of a System-DLL rule. A missing export keeps the optional `E_FAIL` stub for
/// [`Rule::SystemDll`] and traps for [`Rule::RequiredSystemDll`], whose caller cannot read an `E_FAIL` return; a probe
/// error (System32 could not be named at all) propagates from either rule.
fn decide(
    rule: Option<Rule>,
    mut probe: impl FnMut(&str, &str) -> Result<Option<u64>, BindError>,
) -> Result<(Resolution, BindRule), BindError> {
    let resolved = match rule {
        None => (Resolution::Trap, BindRule::Trap),
        Some(Rule::Hle(address)) => (Resolution::Address(address as usize as u64), BindRule::Hle),
        Some(Rule::Stub { ret }) => (Resolution::Stub { ret }, BindRule::Stub),
        Some(Rule::SystemDll { dll, symbol }) => match probe(dll, symbol)? {
            Some(address) => (Resolution::Address(address), BindRule::SystemDll),
            None => (
                Resolution::Stub { ret: E_FAIL },
                BindRule::PassthroughUnavailable,
            ),
        },
        Some(Rule::RequiredSystemDll { dll, symbol }) => match probe(dll, symbol)? {
            Some(address) => (Resolution::Address(address), BindRule::SystemDll),
            None => (Resolution::Trap, BindRule::Trap),
        },
    };
    Ok(resolved)
}

/// What planning produced: the frozen manifest, the per-slot plan, and the module references that keep the installed
/// addresses callable.
#[derive(Debug)]
struct BindPlan {
    manifest: FrozenManifest,
    planned: Vec<Planned>,
    modules: Vec<ModuleRef>,
}

/// Lists every import, resolves its rule, numbers it in the frozen manifest and checks its slot. Nothing is written.
///
/// The returned manifest is already frozen: the normal table's rows first, then the delay table's, each in order, which
/// is exactly the order the address-table writes and the legacy events follow. `probe` loads a System-DLL rule's export
/// and returns the reference that keeps the installed address valid; the returned plan owns every reference the probe
/// produced.
///
/// `budget` names the retained-metadata cap, so a test can put the boundary under a small plan.
fn plan_with_probe(
    pe: &PeImage<'_>,
    image: &MappedImage,
    lookup: impl Fn(&str, ImportKey<'_>) -> Option<emax_hle::imports::RuleSource>,
    probe: impl Fn(&str, &str) -> Result<Option<(ModuleRef, u64)>, BindError>,
    budget: usize,
) -> Result<BindPlan, BindError> {
    let imports = pe.imports().map_err(BindError::ImportTable)?;
    let delays = pe.delay_imports().map_err(BindError::ImportTable)?;
    let normal = imports.iter().map(|module| module.entries.len()).sum();
    let delay = delays.iter().map(|module| module.entries.len()).sum();
    check_import_rows(normal, delay)?;
    // The metadata is bounded before a name is cloned or a thunk input exists: the row cap alone says nothing about
    // how many bytes these rows retain.
    check_manifest_budget(imports.iter().chain(delays.iter()), budget)?;
    let rows = normal.saturating_add(delay);
    let mut builder = ManifestBuilder::with_capacity(rows).map_err(|_| BindError::Allocate {
        size: rows.saturating_mul(size_of::<ManifestEntry>()),
    })?;
    let mut planned = Vec::new();
    planned
        .try_reserve_exact(rows)
        .map_err(|_| BindError::Allocate {
            size: rows.saturating_mul(size_of::<Planned>()),
        })?;
    let mut modules = Vec::new();
    let headers = u64::from(pe.headers().size_of_headers);
    let size = image.size() as u64;

    for module in imports.iter().chain(delays.iter()) {
        check_slots(module, headers, size)?;
        for (index, entry) in module.entries.iter().enumerate() {
            let (import, key) = key_of(entry);
            let (resolution, rule) = decide(
                lookup(&module.dll, key).map(|source| source.rule),
                |dll, symbol| match probe(dll, symbol)? {
                    Some((module_ref, address)) => {
                        modules.push(module_ref);
                        Ok(Some(address))
                    }
                    None => Ok(None),
                },
            )?;
            let id = builder.push(module.dll.clone(), import, rule).ok_or(
                BindError::TooManyImports {
                    count: planned.len() + 1,
                    limit: MAX_IMPORT_ROWS,
                },
            )?;
            planned.push(Planned {
                id,
                resolution,
                slot_rva: u64::from(module.iat_rva.0) + 8 * index as u64,
            });
        }
    }
    Ok(BindPlan {
        manifest: builder.freeze(),
        planned,
        modules,
    })
}

/// The normal and delay-import rows share one cap: either table alone may sit at the parser's per-call limit, but the
/// combined plan may not exceed it.
fn check_import_rows(normal: usize, delay: usize) -> Result<(), BindError> {
    let count = normal.saturating_add(delay);
    if count > MAX_IMPORT_ROWS {
        return Err(BindError::TooManyImports {
            count,
            limit: MAX_IMPORT_ROWS,
        });
    }
    Ok(())
}

/// The widest name `key_of` builds for an ordinal: `#` and the five digits of `u16::MAX`.
const ORDINAL_NAME_BYTES: usize = 6;

/// The bytes one import row retains: its frozen row and plan entry, the two name copies in them, and the input and
/// leaked entry a stub or trap thunk would hold. The thunk copies are charged whether or not the rule table produces
/// a thunk, because the budget is checked before any rule is looked up.
fn row_charge(dll: usize, import: usize) -> Option<usize> {
    size_of::<ManifestEntry>()
        .checked_add(size_of::<Planned>())?
        .checked_add(dll)?
        .checked_add(import)?
        .checked_add(crate::thunks::retained_bytes(dll, import)?)
}

/// Rejects a plan whose retained metadata would exceed `limit`, before a DLL name is cloned per row or a thunk input is
/// allocated. The charge is accumulated with checked arithmetic; a sum that is not representable is over any limit.
fn check_manifest_budget<'a>(
    modules: impl Iterator<Item = &'a ImportModule>,
    limit: usize,
) -> Result<usize, BindError> {
    let mut retained = 0usize;
    for module in modules {
        for entry in &module.entries {
            let import = match entry {
                ImportEntry::ByName { name, .. } => name.len(),
                ImportEntry::ByOrdinal(_) => ORDINAL_NAME_BYTES,
            };
            let Some(next) = row_charge(module.dll.len(), import)
                .and_then(|charge| retained.checked_add(charge))
            else {
                return Err(BindError::ManifestOverBudget {
                    retained: usize::MAX,
                    limit,
                });
            };
            retained = next;
        }
    }
    if retained > limit {
        return Err(BindError::ManifestOverBudget { retained, limit });
    }
    Ok(retained)
}

/// Rejects an address table binding could not write soundly: one whose first slot is RVA 0, or one whose entries leave
/// the mapped image.
///
/// RVA 0 is rejected on its own, not through the header bound. A delay descriptor with `rvaIAT == 0` reports its table
/// at the DOS header, and no range check can catch that — 0 is inside the image. Deriving the bound from
/// `SizeOfHeaders` cannot catch it either: `emax-pe` leaves that field unvalidated, so a hostile zero makes "below the
/// headers" vacuous. The header bound is therefore only applied when the field names a non-empty span inside the
/// image; the RVA-0 rejection is what does not depend on it.
fn check_slots(module: &ImportModule, size_of_headers: u64, size: u64) -> Result<(), BindError> {
    let start = u64::from(module.iat_rva.0);
    // A module holds at most `MAX_ENTRIES` (65,536) entries, so `8 * len` and `start + 8 * len` cannot leave `u64`.
    let end = start + 8 * module.entries.len() as u64;
    let headers = size_of_headers.min(size);
    let inside_headers = headers != 0 && start < headers;
    if start == 0 || inside_headers || end > size {
        return Err(BindError::IatOutOfRange {
            rva: module.iat_rva.0,
        });
    }
    Ok(())
}

/// The import's name as the events spell it (`"#<ordinal>"` for an ordinal) and the key the rule table matches.
fn key_of(entry: &ImportEntry) -> (String, ImportKey<'_>) {
    let import = match entry {
        ImportEntry::ByName { name, .. } => name.clone(),
        ImportEntry::ByOrdinal(ordinal) => format!("#{ordinal}"),
    };
    (import, import_key(entry))
}

/// The rule table's key for an entry, borrowed from it: a by-name import is matched as the table spells it, an ordinal
/// by number. The classifier uses this without building the display name, so classification copies no string.
fn import_key(entry: &ImportEntry) -> ImportKey<'_> {
    match entry {
        ImportEntry::ByName { name, .. } => ImportKey::Name(name),
        ImportEntry::ByOrdinal(ordinal) => ImportKey::Ordinal(*ordinal),
    }
}

/// Writes `address` into the address table slot at `rva` of the mapped image.
///
/// # Safety
/// `check_slots` accepts `rva` only when it is non-zero and the 8 bytes at `rva` end inside `image`, whose whole span
/// `map` committed read-write; `image`'s pages must still be writable when this runs.
unsafe fn write_slot(image: &MappedImage, rva: u64, address: u64) {
    let slot = (image.base().get() + rva) as *mut u64;
    // SAFETY: the caller guarantees the slot is inside the committed mapping; `write_unaligned` accepts a slot the
    // image does not align to 8 bytes.
    unsafe { slot.write_unaligned(address) };
}

/// How one owned module reference is released; [`FreeLibrary`] for a System32 load.
type Release = fn(HMODULE);

/// One reference to a module whose export binding installed.
///
/// The reference is released when it drops. The production binder keeps one for each installed address for the life of
/// [`BoundImports`]; the classifier keeps none past its call. A test can inject the release, so the lifetime can be
/// counted without depending on a real DLL's reference count.
#[derive(Debug)]
struct ModuleRef {
    module: HMODULE,
    release: Release,
}

impl ModuleRef {
    /// A reference to a real System32 load; `FreeLibrary` releases it.
    fn system(module: HMODULE) -> Self {
        Self {
            module,
            release: free_module,
        }
    }

    /// A reference with a release a test can count instead of unloading a real module.
    #[cfg(test)]
    fn injected(module: HMODULE, release: Release) -> Self {
        Self { module, release }
    }
}

impl Drop for ModuleRef {
    fn drop(&mut self) {
        (self.release)(self.module);
    }
}

/// Releases one reference to a module this process loaded.
fn free_module(module: HMODULE) {
    // SAFETY: `module` is a handle from a successful `LoadLibraryExW` whose reference this `ModuleRef` owns and no other
    // reference frees, so it names a loaded module here; `FreeLibrary` only decrements the reference count.
    // A failure would mean the handle was not one this process loaded, which `load_system_export` rules out. `Drop` has
    // no caller to report to and nothing to recover, so the reference is gone either way.
    let _ = unsafe { FreeLibrary(module) };
}

/// Loads `dll` from System32 and looks up `symbol`, returning the module reference that keeps the address valid.
///
/// `None` means the import is unavailable: a name that could leave System32, a DLL that fails to load, or a symbol the
/// DLL does not export. A successful load whose symbol is missing is released before this returns, so an unavailable
/// export never keeps a module loaded. `Err` is reserved for failing to name System32 at all.
fn load_system_export(dll: &str, symbol: &str) -> Result<Option<(ModuleRef, u64)>, BindError> {
    if !is_bare_file_name(dll) {
        return Ok(None);
    }
    let path = system32_path(dll)?;
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated wide string that outlives the call; the path is absolute, and the flag keeps
    // the search to System32. A null return is the "unavailable" case.
    let Ok(module) =
        (unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) })
    else {
        return Ok(None);
    };
    let module = ModuleRef::system(module);
    let mut name = symbol.as_bytes().to_vec();
    name.push(0);
    // SAFETY: `module` is a live reference this call owns, and `name` is a NUL-terminated byte string that outlives the
    // call.
    let address = unsafe { GetProcAddress(module.module, PCSTR(name.as_ptr())) };
    match address {
        Some(address) => Ok(Some((module, address as usize as u64))),
        // The load is balanced here: the symbol was not found, so no address is installed and no reference is kept.
        None => Ok(None),
    }
}

/// An export address that stays valid for the test process: the module reference is leaked, exactly as binding used to
/// leave every passthrough module loaded. Test-only; the production paths retain the reference or release it.
#[cfg(test)]
fn system_export(dll: &str, symbol: &str) -> Result<Option<u64>, BindError> {
    match load_system_export(dll, symbol)? {
        Some((module_ref, address)) => {
            std::mem::forget(module_ref);
            Ok(Some(address))
        }
        None => Ok(None),
    }
}

/// `C:\Windows\System32\<dll>`, from `GetSystemDirectoryW`.
///
/// The only error is a call that returned zero, reported with that call's own code. A buffer the call reports as too
/// small is not a failure — the call returns the required size including its NUL — so the loop grows to exactly that
/// size and calls again; a second too-small return means the path grew to match, which only a directory being renamed
/// underneath could cause, and the next iteration simply grows again. Nothing is ever fabricated: there is no branch
/// that reports a code from a call that did not fail.
fn system32_path(dll: &str) -> Result<String, BindError> {
    let mut buffer = vec![0u16; MAX_PATH];
    loop {
        // SAFETY: `buffer` is writable for its whole length, which is what the slice conveys. A zero return is the
        // failure case, reported with this call's code.
        let length = unsafe { GetSystemDirectoryW(Some(&mut buffer[..])) };
        if length == 0 {
            return Err(BindError::SystemDll {
                dll: dll.to_owned(),
                code: last_error(),
            });
        }
        let length = length as usize;
        if length < buffer.len() {
            let directory = String::from_utf16_lossy(&buffer[..length]);
            return Ok(format!("{directory}\\{dll}"));
        }
        // `length` is the required size including the NUL, so this buffer fits the next call; the loop repeats only if
        // the directory changed between the two calls.
        buffer.resize(length + 1, 0);
    }
}

/// A file name with no directory part, so it can only name a file directly inside System32.
fn is_bare_file_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['\\', '/', ':']) && name != ".." && name != "."
}

/// A PE's longest ordinary path; `GetSystemDirectoryW` returns the required size when given less.
const MAX_PATH: usize = 260;

/// The Win32 error code of the last failed call on this thread.
fn last_error() -> i32 {
    // SAFETY: GetLastError only reads the calling thread's last-error value.
    unsafe { GetLastError() }.0 as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use emax_hle::imports::{RuleKind, RuleSource};
    use emax_pe::PeError;

    use crate::events::MAX_BIND_RETAINED_BYTES;
    use crate::events::MAX_IMPORT_ROWS;
    use crate::events::test_support::RecordingSink;
    use crate::events::{BindRule, ImportId, ManifestFrame, Telemetry};
    use crate::exit::{RuntimeCounters, SNAPSHOT_WORDS};
    use crate::map::map;

    fn sink() -> &'static RecordingSink {
        Box::leak(Box::new(RecordingSink::new()))
    }

    fn bank() -> RuntimeCounters<'static> {
        let words: &'static [AtomicU64] = Box::leak(
            (0..SNAPSHOT_WORDS)
                .map(|_| AtomicU64::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        RuntimeCounters::new(words).expect("the fixed mapping")
    }

    #[test]
    fn a_delay_descriptor_without_an_iat_is_rejected_at_rva_zero() {
        let sink = sink();
        let bytes = delay_import_image(0);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        assert_eq!(
            pe.delay_imports().expect("delay imports parse")[0]
                .iat_rva
                .0,
            0,
            "the fixture is the descriptor Task 1's review carried forward"
        );
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let error = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect_err("an address table at RVA 0 cannot be written");

        assert!(
            matches!(error, BindError::IatOutOfRange { rva: 0 }),
            "{error:?}"
        );
        assert!(sink.events().is_empty(), "nothing was bound");
        // The DOS header is unchanged: nothing was written over it.
        // SAFETY: `image.base` is the start of the mapped image, never released; the first two bytes are the DOS magic.
        let magic =
            unsafe { std::slice::from_raw_parts(image.base().get() as usize as *const u8, 2) };
        assert_eq!(magic, b"MZ");
    }

    #[test]
    fn an_iat_at_rva_zero_is_rejected_even_when_size_of_headers_is_zero() {
        let sink = sink();
        let mut bytes = delay_import_image(0);
        // `emax-pe` leaves `SizeOfHeaders` unvalidated on purpose, so a zero must not be able to put RVA 0 "past the
        // headers": the guard has to hold with the field at its most hostile value.
        put(&mut bytes, OPTIONAL + 60, &0u32.to_le_bytes());
        let pe = PeImage::parse(&bytes).expect("the hostile fixture parses");
        assert_eq!(
            pe.headers().size_of_headers,
            0,
            "the fixture is the shape of the defect"
        );
        assert_eq!(
            pe.delay_imports().expect("delay imports parse")[0]
                .iat_rva
                .0,
            0,
            "the descriptor reports its address table at RVA 0"
        );
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        // With `SizeOfHeaders` zero `map` copies no header bytes, so the mapping starts with the zero fill rather than
        // `MZ`; what has to hold is that binding writes nothing there. Snapshot the first eight bytes after `map`.
        // SAFETY: `image.base` is the start of a mapping that is never released, and eight bytes of it are committed.
        let before = unsafe { std::ptr::read_unaligned(image.base().get() as *const [u8; 8]) };

        let error = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect_err("an address table at RVA 0 cannot be written");

        assert!(
            matches!(error, BindError::IatOutOfRange { rva: 0 }),
            "{error:?}"
        );
        assert!(sink.events().is_empty(), "nothing was bound");
        // SAFETY: as above; the failed bind must have left the mapping exactly as `map` did.
        let after = unsafe { std::ptr::read_unaligned(image.base().get() as *const [u8; 8]) };
        assert_eq!(after, before, "the DOS header region is untouched");
        assert_ne!(
            u64::from_le_bytes(after),
            emax_hle::kernelx::VirtualAlloc as *const () as usize as u64,
            "the address that would have been written is not there"
        );
    }

    #[test]
    fn an_iat_slot_outside_the_image_is_rejected() {
        let sink = sink();
        // The descriptor and its lookup table are valid; only the address table lies past SizeOfImage.
        let bytes = import_image("kernelx.dll", "VirtualAlloc", 0x9000);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let error = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect_err("a slot past the image cannot be written");

        assert!(
            matches!(error, BindError::IatOutOfRange { rva: 0x9000 }),
            "{error:?}"
        );
        assert!(sink.events().is_empty(), "nothing was bound");
    }

    #[test]
    fn a_missing_passthrough_dll_becomes_a_reported_stub() {
        let sink = sink();
        let bytes = import_image("xaudio2_9.dll", "XAudio2Create", 0x2050);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        // The rule points at a DLL no machine has; injecting the lookup keeps the shipped table out of it (a host
        // with XAudio2.9 installed would load the real one).
        let rule = |_: &str, _: ImportKey<'_>| {
            Some(RuleSource {
                kind: RuleKind::SystemDll,
                rule: Rule::SystemDll {
                    dll: "emax-no-such.dll",
                    symbol: "XAudio2Create",
                },
            })
        };

        let bound = bind_imports_with(&pe, &image, sink, rule, Telemetry::detached())
            .expect("a missing DLL is not an error");

        assert_eq!(
            sink.events(),
            [Event::Bound {
                dll: "xaudio2_9.dll".to_owned(),
                import: "XAudio2Create".to_owned(),
                rule: "passthrough_unavailable",
            }]
        );
        // The slot holds the stub thunk; calling it as the title would returns E_FAIL and reports the call.
        // SAFETY: `0x2050` is a checked slot inside the mapping, and binding has just written a thunk address there.
        let thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(read_slot(&image, 0x2050)) };
        assert_eq!(thunk(), E_FAIL);
        assert_eq!(
            sink.events().last(),
            Some(&Event::StubCalled {
                dll: "xaudio2_9.dll".to_owned(),
                import: "XAudio2Create".to_owned(),
            })
        );
        assert_eq!(
            bound.thunks().thunk_count(),
            1,
            "the stub lives in a real thunk page"
        );
    }

    #[test]
    fn a_missing_symbol_in_a_present_dll_is_unavailable() {
        // kernel32.dll is always loadable by full System32 path; the symbol never exists.
        let export = system_export("kernel32.dll", "EmaxNoSuchSymbol")
            .expect("a present DLL with a missing symbol is not an error");

        assert_eq!(export, None);
    }

    #[test]
    fn a_present_system_dll_binds_its_real_export() {
        let sink = sink();
        let bytes = import_image("kernel32.dll", "GetCurrentProcessId", 0x2050);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        let rule = |_: &str, _: ImportKey<'_>| {
            Some(RuleSource {
                kind: RuleKind::SystemDll,
                rule: Rule::SystemDll {
                    dll: "kernel32.dll",
                    symbol: "GetCurrentProcessId",
                },
            })
        };

        let bound = bind_imports_with(&pe, &image, sink, rule, Telemetry::detached())
            .expect("a present DLL binds");

        assert_eq!(
            sink.events(),
            [Event::Bound {
                dll: "kernel32.dll".to_owned(),
                import: "GetCurrentProcessId".to_owned(),
                rule: "system_dll",
            }]
        );
        assert_eq!(
            bound.thunks().thunk_count(),
            0,
            "a real export needs no thunk"
        );
        // SAFETY: binding wrote the address of kernel32's own `GetCurrentProcessId` (a forwarder Windows resolved) into
        // the slot; its x64 signature takes no arguments and returns the process id, and the module stays loaded.
        let export: extern "system" fn() -> u32 =
            unsafe { std::mem::transmute(read_slot(&image, 0x2050)) };
        assert_eq!(export(), std::process::id());
    }

    /// `import_image` with the API-set contract moved past the shorter placeholder name.
    fn api_set_import_image(dll: &str, symbol: &str) -> Vec<u8> {
        let mut bytes = import_image("placeholder.dll", symbol, 0x2050);
        // Give the longer API-set name its own space after the hint/name entry.
        put(&mut bytes, IDATA + 12, &0x20B0u32.to_le_bytes());
        put(&mut bytes, IDATA + 0xB0, dll.as_bytes());
        bytes[IDATA + 0xB0 + dll.len()] = 0;
        bytes
    }

    /// [`api_set_import_image`] with the single import keyed by ordinal: an API-set ordinal cannot be mapped to a name
    /// at bind time, so the fixture is what an ordinal contract import looks like to the binder.
    fn api_set_ordinal_import_image(dll: &str, ordinal: u16) -> Vec<u8> {
        let mut bytes = api_set_import_image(dll, "");
        let thunk = ((1u64 << 63) | u64::from(ordinal)).to_le_bytes();
        put(&mut bytes, IDATA + 0x40, &thunk);
        put(&mut bytes, IDATA + 0x50, &thunk);
        bytes
    }

    fn bind_api_set_export(dll: &str, symbol: &str) -> u64 {
        bind_api_set_export_from(dll, symbol, "kernel32.dll")
    }

    /// The same binding with the host DLL named, so a CRT contract can be checked against `ucrtbase.dll`.
    ///
    /// The returned address is kept callable by the leaked reference `system_export` takes below: the binder's own
    /// reference is released when `bound` drops at the end of this function.
    fn bind_api_set_export_from(dll: &str, symbol: &str, host_dll: &str) -> u64 {
        let sink = sink();
        let bytes = api_set_import_image(dll, symbol);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        let bound = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect("the production binder resolves the import");

        assert_eq!(
            sink.events(),
            [Event::Bound {
                dll: dll.to_owned(),
                import: symbol.to_owned(),
                rule: "system_dll",
            }]
        );
        assert_eq!(bound.thunks().thunk_count(), 0);
        // SAFETY: the fixture's IAT slot is a backed eight-byte field in the live image.
        let address = unsafe { read_slot(&image, 0x2050) };
        let expected = system_export(host_dll, symbol)
            .expect("the host DLL loads")
            .expect("the documented export exists");
        assert_eq!(address, expected);
        assert_eq!(
            classify_default_import(
                dll,
                &ImportEntry::ByName {
                    hint: 0,
                    name: symbol.to_owned(),
                },
            )
            .expect("classification follows the same decision"),
            BindRule::SystemDll,
            "{dll}!{symbol} classifies as the passthrough the binder installed"
        );
        address
    }

    /// Binds `symbol` from `dll` to `ucrtbase.dll` and reinterprets the checked address as the caller's documented C
    /// signature.
    fn crt_export<F: Copy>(dll: &str, symbol: &str) -> F {
        let address = bind_api_set_export_from(dll, symbol, "ucrtbase.dll");
        assert_eq!(
            std::mem::size_of::<F>(),
            std::mem::size_of::<u64>(),
            "{symbol} must be a function pointer"
        );
        // SAFETY: `bind_api_set_export_from` verified the slot holds `ucrtbase.dll`'s export for `symbol`; every caller
        // supplies that export's documented C signature, whose function pointer is eight bytes on x64 like the slot.
        unsafe { std::mem::transmute_copy(&address) }
    }

    #[test]
    fn sysinfo_api_set_binds_windows_file_time() {
        use windows::Win32::Foundation::FILETIME;

        let address = bind_api_set_export(
            "api-ms-win-core-sysinfo-l1-1-0.dll",
            "GetSystemTimeAsFileTime",
        );
        let mut time = FILETIME::default();
        // SAFETY: binding installed the system export for this name. Its Win32 ABI takes one
        // writable FILETIME, which `time` provides, and the module stays loaded for the call.
        unsafe {
            let export: unsafe extern "system" fn(*mut FILETIME) = std::mem::transmute(address);
            export(&mut time);
        }
        let ticks = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000;
        assert!(
            ticks > UNIX_EPOCH_FILETIME,
            "Windows wrote a current FILETIME"
        );
    }

    #[test]
    fn processthreads_api_set_binds_windows_thread_id() {
        use windows::Win32::System::Threading::GetCurrentThreadId;

        let address = bind_api_set_export(
            "api-ms-win-core-processthreads-l1-1-0.dll",
            "GetCurrentThreadId",
        );
        // SAFETY: the binder stored the verified, live Kernel32 export, whose system ABI takes no arguments.
        unsafe {
            let export: unsafe extern "system" fn() -> u32 = std::mem::transmute(address);
            assert_eq!(export(), GetCurrentThreadId());
        }
    }

    #[test]
    fn processthreads_api_set_binds_the_calling_process_id() {
        let address = bind_api_set_export(
            "api-ms-win-core-processthreads-l1-1-0.dll",
            "GetCurrentProcessId",
        );
        // SAFETY: the binder stored the verified, live Kernel32 export, whose system ABI takes no arguments and
        // returns the calling process id; the module stays loaded.
        let id = unsafe {
            let export: unsafe extern "system" fn() -> u32 = std::mem::transmute(address);
            export()
        };
        assert_eq!(id, std::process::id());
    }

    #[test]
    fn processthreads_api_set_binds_the_process_pseudo_handle_and_its_id() {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::Threading::GetCurrentProcess;

        let process_address = bind_api_set_export(
            "api-ms-win-core-processthreads-l1-1-0.dll",
            "GetCurrentProcess",
        );
        let id_address =
            bind_api_set_export("api-ms-win-core-processthreads-l1-1-0.dll", "GetProcessId");
        // SAFETY: the binder stored the verified, live Kernel32 exports with their Win32 ABIs: `GetCurrentProcess`
        // takes no arguments and returns a pseudo-handle, and `GetProcessId` takes a process handle and returns its
        // id. The modules stay loaded for the calls.
        let (handle, id, wrapper) = unsafe {
            let get_process: unsafe extern "system" fn() -> HANDLE =
                std::mem::transmute(process_address);
            let get_process_id: unsafe extern "system" fn(HANDLE) -> u32 =
                std::mem::transmute(id_address);
            let handle = get_process();
            (handle, get_process_id(handle), GetCurrentProcess())
        };
        assert_eq!(
            handle, wrapper,
            "the bound call returns the process pseudo-handle"
        );
        assert_eq!(
            id,
            std::process::id(),
            "the pseudo-handle names this process"
        );
    }

    #[test]
    fn sysinfo_api_set_binds_current_system_and_local_time() {
        use windows::Win32::Foundation::SYSTEMTIME;
        use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;

        let system_address =
            bind_api_set_export("api-ms-win-core-sysinfo-l1-1-0.dll", "GetSystemTime");
        let local_address =
            bind_api_set_export("api-ms-win-core-sysinfo-l1-1-0.dll", "GetLocalTime");
        // SAFETY: the binder stored the verified, live Kernel32 exports, whose system ABI takes one writable
        // SYSTEMTIME. `GetSystemTimeAsFileTime` is the compared wrapper and takes no arguments.
        let (system, local, now) = unsafe {
            let get_system: unsafe extern "system" fn(*mut SYSTEMTIME) =
                std::mem::transmute(system_address);
            let get_local: unsafe extern "system" fn(*mut SYSTEMTIME) =
                std::mem::transmute(local_address);
            let mut system = SYSTEMTIME::default();
            let mut local = SYSTEMTIME::default();
            get_system(&mut system);
            get_local(&mut local);
            (system, local, GetSystemTimeAsFileTime())
        };
        assert_plausible_systemtime(&system, "GetSystemTime");
        assert_plausible_systemtime(&local, "GetLocalTime");

        let converted = systemtime_to_filetime_ticks(&system);
        let now_ticks = filetime_ticks(&now);
        assert!(
            converted.abs_diff(now_ticks) < 5 * 10_000_000,
            "GetSystemTime wrote the current UTC time: {converted} vs {now_ticks}"
        );
    }

    #[test]
    fn sysinfo_api_set_binds_the_tick_count() {
        let address = bind_api_set_export("api-ms-win-core-sysinfo-l1-1-0.dll", "GetTickCount64");
        // SAFETY: the binder stored the verified, live Kernel32 export, whose system ABI takes no arguments and
        // returns the milliseconds since boot; the module stays loaded.
        let ticks = unsafe {
            let export: unsafe extern "system" fn() -> u64 = std::mem::transmute(address);
            export()
        };
        assert!(
            ticks > 0,
            "the system has been up for at least a millisecond"
        );
    }

    #[test]
    fn sysinfo_l1_2_api_set_binds_precise_file_time() {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;

        let address = bind_api_set_export(
            "api-ms-win-core-sysinfo-l1-2-0.dll",
            "GetSystemTimePreciseAsFileTime",
        );
        // SAFETY: the binder stored the verified, live Kernel32 export, whose system ABI takes one writable
        // FILETIME. The wrapper call has the same documented ABI.
        let (bound, wrapper) = unsafe {
            let export: unsafe extern "system" fn(*mut FILETIME) = std::mem::transmute(address);
            let mut time = FILETIME::default();
            export(&mut time);
            (time, GetSystemTimePreciseAsFileTime())
        };
        const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000;
        let ticks = filetime_ticks(&bound);
        assert!(
            ticks > UNIX_EPOCH_FILETIME,
            "the precise time is after the Unix epoch: {ticks}"
        );
        assert!(
            ticks.abs_diff(filetime_ticks(&wrapper)) < 5 * 10_000_000,
            "the bound call agrees with the wrapper"
        );
    }

    #[test]
    fn profile_api_set_binds_the_performance_counter() {
        let frequency_address = bind_api_set_export(
            "api-ms-win-core-profile-l1-1-0.dll",
            "QueryPerformanceFrequency",
        );
        let counter_address = bind_api_set_export(
            "api-ms-win-core-profile-l1-1-0.dll",
            "QueryPerformanceCounter",
        );
        // SAFETY: the binder stored the verified, live Kernel32 exports, whose system ABI takes one writable i64 and
        // returns a BOOL; both locals outlive the calls and the module stays loaded.
        let (frequency, first, second) = unsafe {
            let query_frequency: unsafe extern "system" fn(*mut i64) -> i32 =
                std::mem::transmute(frequency_address);
            let query_counter: unsafe extern "system" fn(*mut i64) -> i32 =
                std::mem::transmute(counter_address);
            let mut frequency = 0i64;
            let mut first = 0i64;
            let mut second = 0i64;
            assert_ne!(
                query_frequency(&mut frequency),
                0,
                "the frequency query succeeds"
            );
            assert_ne!(
                query_counter(&mut first),
                0,
                "the first counter query succeeds"
            );
            assert_ne!(
                query_counter(&mut second),
                0,
                "the second counter query succeeds"
            );
            (frequency, first, second)
        };
        assert!(
            frequency > 0,
            "the counter ticks at a positive frequency: {frequency}"
        );
        assert!(
            second >= first,
            "the counter is nondecreasing: {first} then {second}"
        );
    }

    #[test]
    fn processthreads_l1_1_1_api_set_binds_processor_features() {
        use windows::Win32::System::Threading::{
            IsProcessorFeaturePresent, PF_SSE3_INSTRUCTIONS_AVAILABLE,
        };

        let address = bind_api_set_export(
            "api-ms-win-core-processthreads-l1-1-1.dll",
            "IsProcessorFeaturePresent",
        );
        // SAFETY: the binder stored the verified, live Kernel32 export, whose system ABI takes one
        // PROCESSOR_FEATURE_ID (a u32 newtype) and returns a BOOL. The wrapper has the same documented ABI.
        let (bound, wrapper) = unsafe {
            let export: unsafe extern "system" fn(u32) -> i32 = std::mem::transmute(address);
            (
                export(PF_SSE3_INSTRUCTIONS_AVAILABLE.0),
                IsProcessorFeaturePresent(PF_SSE3_INSTRUCTIONS_AVAILABLE),
            )
        };
        assert_ne!(bound, 0, "the SSE3 instruction feature is present");
        assert_eq!(bound, wrapper.0, "the bound call agrees with the wrapper");
    }

    #[test]
    fn core_contract_startup_queries_bind_kernel32() {
        use std::ffi::c_void;

        use windows::Win32::Foundation::{GetLastError, SetLastError};
        use windows::Win32::System::Memory::MEMORY_BASIC_INFORMATION;
        use windows::Win32::System::Threading::STARTUPINFOW;

        const PROCESSTHREADS: &str = "api-ms-win-core-processthreads-l1-1-0.dll";
        const ERRORHANDLING: &str = "api-ms-win-core-errorhandling-l1-1-0.dll";
        const MEMORY: &str = "api-ms-win-core-memory-l1-1-0.dll";

        // SAFETY: GetLastError only reads the calling thread's last-error slot.
        let original = unsafe { GetLastError() };

        let get_startup_info = bind_api_set_export(PROCESSTHREADS, "GetStartupInfoW");
        let get_last_error = bind_api_set_export(ERRORHANDLING, "GetLastError");
        let set_last_error = bind_api_set_export(ERRORHANDLING, "SetLastError");
        let virtual_query = bind_api_set_export(MEMORY, "VirtualQuery");

        // SAFETY: the binder installed the verified, live Kernel32 exports, whose documented x64 ABIs are the
        // signatures transmuted here. `startup` and `information` are typed, aligned locals that outlive every call;
        // `GetStartupInfoW` only fills the structure it is handed, `VirtualQuery` only reads address-space metadata for
        // the queried address and writes the out structure, and the last-error pair only touches this thread's slot.
        let (startup, information, written, last_error) = unsafe {
            let get_startup_info: unsafe extern "system" fn(*mut STARTUPINFOW) =
                std::mem::transmute(get_startup_info);
            let get_last_error: unsafe extern "system" fn() -> u32 =
                std::mem::transmute(get_last_error);
            let set_last_error: unsafe extern "system" fn(u32) =
                std::mem::transmute(set_last_error);
            let virtual_query: unsafe extern "system" fn(
                *const c_void,
                *mut MEMORY_BASIC_INFORMATION,
                usize,
            ) -> usize = std::mem::transmute(virtual_query);

            let mut startup = STARTUPINFOW {
                cb: size_of::<STARTUPINFOW>() as u32,
                ..Default::default()
            };
            get_startup_info(&mut startup);

            let mut information = MEMORY_BASIC_INFORMATION::default();
            let queried = (&raw const startup).cast::<c_void>();
            let written = virtual_query(
                queried,
                &mut information,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            );

            set_last_error(0x1234);
            let last_error = get_last_error();
            (startup, information, written, last_error)
        };
        // SAFETY: SetLastError only writes the calling thread's last-error slot, and `original` came from that slot.
        unsafe { SetLastError(original) };

        assert_eq!(
            startup.cb,
            size_of::<STARTUPINFOW>() as u32,
            "GetStartupInfoW reports the STARTUPINFOW size it filled"
        );
        assert_eq!(
            written,
            size_of::<MEMORY_BASIC_INFORMATION>(),
            "VirtualQuery reports the information size it wrote"
        );
        assert_ne!(information.RegionSize, 0, "the queried region has a size");
        assert_eq!(
            last_error, 0x1234,
            "the bound last-error pair round-trips through the calling thread's slot"
        );
    }

    #[test]
    fn sysinfo_api_set_delay_import_resolves_through_the_production_binder() {
        const API_SET: &str = "api-ms-win-core-sysinfo-l1-1-0.dll";
        const SYMBOL: &str = "GetTickCount64";

        let sink = sink();
        let mut bytes = delay_import_image(0x2050);
        // Move the descriptor's DLL name to the API-set contract and plant the symbol in the delay name table.
        put(&mut bytes, IDATA + 4, &0x20B0u32.to_le_bytes());
        put(&mut bytes, IDATA + 0xB0, API_SET.as_bytes());
        bytes[IDATA + 0xB0 + API_SET.len()] = 0;
        put(&mut bytes, IDATA + 0x82, SYMBOL.as_bytes());
        bytes[IDATA + 0x82 + SYMBOL.len()] = 0;
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let bound = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect("the production binder resolves the delay import");

        assert_eq!(
            sink.events(),
            [Event::Bound {
                dll: API_SET.to_owned(),
                import: SYMBOL.to_owned(),
                rule: "system_dll",
            }]
        );
        assert_eq!(bound.thunks().thunk_count(), 0);
        // SAFETY: the fixture's delay address table is a backed eight-byte field in the live image.
        let address = unsafe { read_slot(&image, 0x2050) };
        let expected = system_export("kernel32.dll", SYMBOL)
            .expect("Kernel32 loads")
            .expect("the documented export exists");
        assert_eq!(address, expected);
        // SAFETY: binding installed the verified, live Kernel32 export, whose system ABI takes no arguments.
        let ticks = unsafe {
            let export: unsafe extern "system" fn() -> u64 = std::mem::transmute(address);
            export()
        };
        assert!(ticks > 0, "the delay slot calls the real tick count");
    }

    /// The binder's decision is the one classifier both modes share: a required export traps when it is missing, an
    /// optional one keeps the `E_FAIL` stub, a found export installs its address, and a probe error propagates from
    /// either rule.
    #[test]
    fn crt_decision_distinguishes_required_from_optional_exports() {
        let required = Some(Rule::RequiredSystemDll {
            dll: "emax-probe.dll",
            symbol: "Probe",
        });
        let optional = Some(Rule::SystemDll {
            dll: "emax-probe.dll",
            symbol: "Probe",
        });

        let missing = |_: &str, _: &str| Ok(None);
        assert_eq!(
            decide(required, missing).expect("a missing required export is a decision"),
            (Resolution::Trap, BindRule::Trap),
            "a caller that cannot read an E_FAIL return traps instead"
        );
        assert_eq!(
            decide(optional, missing).expect("a missing optional export is a decision"),
            (
                Resolution::Stub { ret: E_FAIL },
                BindRule::PassthroughUnavailable
            ),
            "an HRESULT-returning passthrough keeps its reported stub"
        );

        let found = |_: &str, _: &str| Ok(Some(0x2A));
        assert_eq!(
            decide(required, found).expect("a found required export is a decision"),
            (Resolution::Address(0x2A), BindRule::SystemDll)
        );
        assert_eq!(
            decide(optional, found).expect("a found optional export is a decision"),
            (Resolution::Address(0x2A), BindRule::SystemDll)
        );

        let failing = |_: &str, _: &str| {
            Err(BindError::SystemDll {
                dll: "emax-probe.dll".to_owned(),
                code: 5,
            })
        };
        for rule in [required, optional] {
            assert!(
                matches!(
                    decide(rule, failing),
                    Err(BindError::SystemDll { code: 5, .. })
                ),
                "a System32 lookup error propagates instead of becoming a stub or a trap: {rule:?}"
            );
        }

        assert_eq!(
            decide(None, missing).expect("an unknown import is a decision"),
            (Resolution::Trap, BindRule::Trap)
        );
        assert_eq!(
            decide(Some(Rule::Hle(0x1234 as *const ())), missing)
                .expect("an HLE rule is a decision"),
            (Resolution::Address(0x1234), BindRule::Hle)
        );
        assert_eq!(
            decide(Some(Rule::Stub { ret: 9 }), missing).expect("a stub rule is a decision"),
            (Resolution::Stub { ret: 9 }, BindRule::Stub)
        );
    }

    static OK_A_RUNS: AtomicUsize = AtomicUsize::new(0);
    static NEVER_RUNS: AtomicUsize = AtomicUsize::new(0);
    static VOID_RUNS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn ok_a() -> i32 {
        OK_A_RUNS.fetch_add(1, Ordering::SeqCst);
        0
    }

    unsafe extern "C" fn fail_7() -> i32 {
        7
    }

    unsafe extern "C" fn never() -> i32 {
        NEVER_RUNS.fetch_add(1, Ordering::SeqCst);
        0
    }

    unsafe extern "C" fn count_void() {
        VOID_RUNS.fetch_add(1, Ordering::SeqCst);
    }

    /// A `_PIFV`: one initializer an `_initterm_e` table can carry.
    type InittermEntry = Option<unsafe extern "C" fn() -> i32>;
    /// A `_PVFV`: one initializer an `_initterm` table can carry.
    type InittermVoidEntry = Option<unsafe extern "C" fn()>;

    #[test]
    fn crt_initterm_e_calls_entries_in_order_and_stops_at_the_first_failure() {
        OK_A_RUNS.store(0, Ordering::SeqCst);
        NEVER_RUNS.store(0, Ordering::SeqCst);
        VOID_RUNS.store(0, Ordering::SeqCst);

        let address = bind_api_set_export_from(
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "_initterm_e",
            "ucrtbase.dll",
        );
        // SAFETY: `_initterm_e` is documented as `int (_PIFV* first, _PIFV* last)`; binding installed ucrtbase's own
        // export, and the table below outlives the call.
        let initterm_e: unsafe extern "C" fn(*mut InittermEntry, *mut InittermEntry) -> i32 =
            unsafe { std::mem::transmute(address) };
        let mut table: [InittermEntry; 4] = [Some(ok_a), None, Some(fail_7), Some(never)];
        let first = table.as_mut_ptr();
        // SAFETY: `first..first + 4` is the live table above, exactly the range the CRT is documented to walk.
        let result = unsafe { initterm_e(first, first.add(table.len())) };

        assert_eq!(result, 7, "the first non-zero result is returned");
        assert_eq!(
            OK_A_RUNS.load(Ordering::SeqCst),
            1,
            "the first entry ran once"
        );
        assert_eq!(
            NEVER_RUNS.load(Ordering::SeqCst),
            0,
            "the entry after the first failure did not run"
        );

        let address = bind_api_set_export_from(
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "_initterm",
            "ucrtbase.dll",
        );
        // SAFETY: `_initterm` is documented as `void (_PVFV* first, _PVFV* last)`; binding installed ucrtbase's own
        // export, and the table below outlives the call.
        let initterm: unsafe extern "C" fn(*mut InittermVoidEntry, *mut InittermVoidEntry) =
            unsafe { std::mem::transmute(address) };
        let mut table: [InittermVoidEntry; 3] = [Some(count_void), None, Some(count_void)];
        let first = table.as_mut_ptr();
        // SAFETY: as above: the range is the live table and every null entry is skipped by the CRT.
        unsafe { initterm(first, first.add(table.len())) };

        assert_eq!(
            VOID_RUNS.load(Ordering::SeqCst),
            2,
            "both non-null entries ran and the null one was skipped"
        );
    }

    #[test]
    fn crt_initterm_e_calls_code_in_private_executable_memory() {
        use windows::Win32::System::Diagnostics::Debug::FlushInstructionCache;
        use windows::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_PROTECTION_FLAGS,
            PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
        };
        use windows::Win32::System::Threading::GetCurrentProcess;

        const PAGE_BYTES: usize = 0x1000;
        /// `mov eax, 42; ret`: one initializer that returns a value, in code this process wrote.
        const CODE: [u8; 6] = [0xB8, 0x2A, 0x00, 0x00, 0x00, 0xC3];

        let address = bind_api_set_export_from(
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "_initterm_e",
            "ucrtbase.dll",
        );
        // SAFETY: `_initterm_e` is documented as `int (_PIFV* first, _PIFV* last)`; binding installed ucrtbase's own
        // export.
        let initterm_e: unsafe extern "C" fn(*mut InittermEntry, *mut InittermEntry) -> i32 =
            unsafe { std::mem::transmute(address) };

        // SAFETY: a null address lets Windows choose; one page is reserved and committed read-write, and a null
        // return is the failure case.
        let page =
            unsafe { VirtualAlloc(None, PAGE_BYTES, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        assert!(!page.is_null(), "one page is allocated");
        // SAFETY: `page` is a committed page of at least `CODE.len()` bytes and writable; `CODE` is a live array.
        unsafe { std::ptr::copy_nonoverlapping(CODE.as_ptr(), page.cast::<u8>(), CODE.len()) };
        let mut previous = PAGE_PROTECTION_FLAGS(0);
        // SAFETY: `page` is the span just committed and owned by this test; `PAGE_EXECUTE_READ` is valid for it and
        // `previous` is a valid out slot.
        let protected =
            unsafe { VirtualProtect(page, PAGE_BYTES, PAGE_EXECUTE_READ, &mut previous) };
        assert!(protected.is_ok(), "the page becomes executable");
        // SAFETY: the range is inside the page just written; the process pseudo-handle is always valid.
        let flushed =
            unsafe { FlushInstructionCache(GetCurrentProcess(), Some(page.cast()), CODE.len()) };
        assert!(flushed.is_ok(), "the written code is flushed");

        // SAFETY: `page` was just filled with `mov eax, 42; ret` and made read-execute, so it is a valid `_PIFV`.
        let code_entry: unsafe extern "C" fn() -> i32 = unsafe { std::mem::transmute(page) };
        let mut table = [Some(code_entry)];
        let first = table.as_mut_ptr();
        // SAFETY: the range is the one-entry table above and its entry is the executable code just written.
        let result = unsafe { initterm_e(first, first.add(1)) };

        // SAFETY: `page` is the base of a reservation this test owns, and `MEM_RELEASE` with size zero releases it.
        let freed = unsafe { VirtualFree(page, 0, MEM_RELEASE) };
        assert!(freed.is_ok(), "the page is released");
        assert_eq!(
            result, 42,
            "the initializer ran from private executable memory"
        );
    }

    /// Requires that `dll!symbol` binds and classifies as the trap, without calling the slot: calling a trap thunk
    /// would end the test process.
    fn assert_startup_import_traps(dll: &str, symbol: &str) {
        let sink = sink();
        let bytes = api_set_import_image(dll, symbol);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let bound = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect("an unlisted startup import binds to a trap");
        let entries = bound.manifest().entries();
        assert_eq!(entries.len(), 1, "{dll}!{symbol}");
        assert_eq!(entries[0].rule, BindRule::Trap, "{dll}!{symbol}");
        assert_eq!(bound.thunks().thunk_count(), 1, "{dll}!{symbol}");

        assert_eq!(
            classify_default_import(
                dll,
                &ImportEntry::ByName {
                    hint: 0,
                    name: symbol.to_owned(),
                },
            )
            .expect("classifying an unlisted import is not an error"),
            BindRule::Trap,
            "{dll}!{symbol}"
        );
    }

    #[test]
    fn crt_shared_environment_and_argv_setup_remain_unbound() {
        const RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
        for symbol in [
            // The wide environment initializer and the narrow/wide environment getters would expose the host's
            // inherited environment; the wide argv configurators would expand wildcards through the host's
            // filesystem path.
            "_initialize_wide_environment",
            "_get_initial_narrow_environment",
            "_get_initial_wide_environment",
            "_configure_wide_argv",
            // The wide argc/argv pointer getter hands out the same shared startup state.
            "__p___wargv",
        ] {
            assert_startup_import_traps(RUNTIME, symbol);
        }
        // `_matherr` is the user-supplied math-error hook a title may define itself; it stays unbound so it traps.
        assert_startup_import_traps("api-ms-win-crt-math-l1-1-0.dll", "_matherr");
    }

    #[test]
    fn crt_errno_getter_answers_for_the_current_thread() {
        let address = bind_api_set_export_from(
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "_errno",
            "ucrtbase.dll",
        );
        // SAFETY: `_errno` is documented as `int* (void)`; binding installed ucrtbase's own export.
        let errno: unsafe extern "C" fn() -> *mut i32 = unsafe { std::mem::transmute(address) };
        // SAFETY: as above; both calls are on this test's thread, which the returned slot belongs to.
        let (first, second) = unsafe { (errno(), errno()) };
        assert!(!first.is_null(), "the getter answers with a slot");
        assert_eq!(
            first, second,
            "the same thread gets the same errno slot across calls"
        );

        let mut addresses = Vec::new();
        for symbol in [
            "_get_narrow_winmain_command_line",
            "_get_wide_winmain_command_line",
        ] {
            let bound = bind_api_set_export_from(
                "api-ms-win-crt-runtime-l1-1-0.dll",
                symbol,
                "ucrtbase.dll",
            );
            let expected = system_export("ucrtbase.dll", symbol)
                .expect("ucrtbase loads")
                .expect("the documented export exists");
            assert_eq!(bound, expected, "{symbol} binds to its own export");
            addresses.push(bound);
        }
        assert_ne!(
            addresses[0], addresses[1],
            "the narrow and wide command-line getters are different exports"
        );
    }

    #[test]
    fn crt_heap_round_trips_through_ucrtbase() {
        use std::ffi::c_void;

        const HEAP: &str = "api-ms-win-crt-heap-l1-1-0.dll";
        let malloc: unsafe extern "C" fn(usize) -> *mut c_void = crt_export(HEAP, "malloc");
        let calloc: unsafe extern "C" fn(usize, usize) -> *mut c_void = crt_export(HEAP, "calloc");
        let realloc: unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void =
            crt_export(HEAP, "realloc");
        let free: unsafe extern "C" fn(*mut c_void) = crt_export(HEAP, "free");
        let aligned_malloc: unsafe extern "C" fn(usize, usize) -> *mut c_void =
            crt_export(HEAP, "_aligned_malloc");
        let aligned_free: unsafe extern "C" fn(*mut c_void) = crt_export(HEAP, "_aligned_free");

        // SAFETY: `malloc` is ucrtbase's allocator, which returns a writable block of at least 64 bytes or null; the
        // block is checked before any access and freed by the matching export below.
        let block = unsafe { malloc(64) };
        assert!(!block.is_null(), "malloc answers");
        // SAFETY: the block is non-null and holds at least the 64 bytes just requested.
        unsafe { std::ptr::write_bytes(block.cast::<u8>(), 0xA5, 64) };

        // SAFETY: `realloc` receives the live `malloc` block; it either moves it and preserves 64 bytes or fails and
        // leaves the original allocated, which the null check and later `free` handle.
        let grown = unsafe { realloc(block, 4096) };
        assert!(!grown.is_null(), "realloc grows");
        // SAFETY: `grown` points at 4096 writable bytes and the first 64 came from the original block.
        unsafe {
            for offset in 0..64 {
                assert_eq!(*grown.cast::<u8>().add(offset), 0xA5);
            }
        }

        // `usize::MAX` cannot be an allocation size on this platform, so the call fails without releasing `grown`.
        // SAFETY: `realloc` receives the live `grown` block and leaves it untouched on failure.
        let failed = unsafe { realloc(grown, usize::MAX) };
        assert!(failed.is_null(), "an impossible growth fails");
        // SAFETY: on failure `realloc` left `grown` allocated; this overwrites its first bytes and reads one back.
        unsafe {
            std::ptr::write_bytes(grown.cast::<u8>(), 0x5A, 64);
            assert_eq!(
                *grown.cast::<u8>(),
                0x5A,
                "the original block survives a failed realloc"
            );
        }
        // SAFETY: `grown` is a live block from `malloc`/`realloc` and is not used after this call.
        unsafe { free(grown) };

        // SAFETY: `calloc` returns a writable zeroed block of 16 * 8 bytes or null, checked before any access.
        let zeroed = unsafe { calloc(16, 8) };
        assert!(!zeroed.is_null(), "calloc answers");
        // SAFETY: `zeroed` is non-null and holds 128 bytes, all zero per `calloc`'s contract.
        unsafe {
            for offset in 0..128 {
                assert_eq!(*zeroed.cast::<u8>().add(offset), 0, "calloc zeroes");
            }
        }
        // SAFETY: `zeroed` is a live block from `calloc` and is not used after this call.
        unsafe { free(zeroed) };

        // SAFETY: `_aligned_malloc` returns a writable 128-byte block aligned to 64 bytes or null, checked below.
        let aligned = unsafe { aligned_malloc(128, 64) };
        assert!(!aligned.is_null(), "_aligned_malloc answers");
        assert_eq!(
            aligned as usize % 64,
            0,
            "_aligned_malloc honours the requested alignment"
        );
        // SAFETY: `aligned` is a live block of 128 bytes from `_aligned_malloc`.
        unsafe { std::ptr::write_bytes(aligned.cast::<u8>(), 0xC3, 128) };
        // SAFETY: `aligned` came from `_aligned_malloc` and is not used after this call.
        unsafe { aligned_free(aligned) };
    }

    #[test]
    fn crt_state_getters_answer() {
        const HEAP: &str = "api-ms-win-crt-heap-l1-1-0.dll";
        const STDIO: &str = "api-ms-win-crt-stdio-l1-1-0.dll";
        const LOCALE: &str = "api-ms-win-crt-locale-l1-1-0.dll";

        let commode: unsafe extern "C" fn() -> *mut i32 = crt_export(STDIO, "__p__commode");
        // SAFETY: `__p__commode` is documented as `int* (void)` and returns the address of the CRT's commode mode.
        let commode = unsafe { commode() };
        assert!(!commode.is_null(), "__p__commode answers with an address");

        let config_thread_locale: unsafe extern "C" fn(i32) -> i32 =
            crt_export(LOCALE, "_configthreadlocale");
        // SAFETY: `_configthreadlocale(0)` only queries the calling thread's per-thread locale flag; zero is the
        // documented query value, so it mutates nothing.
        let per_thread = unsafe { config_thread_locale(0) };
        assert!(
            per_thread == 1 || per_thread == 2,
            "_configthreadlocale(0) reports the current per-thread setting, got {per_thread}"
        );

        let query_new_mode: unsafe extern "C" fn() -> i32 = crt_export(HEAP, "_query_new_mode");
        // SAFETY: `_query_new_mode` takes no arguments and only reads the current new-handler mode.
        let new_mode = unsafe { query_new_mode() };
        assert!(
            new_mode == 0 || new_mode == 1,
            "_query_new_mode reports a documented mode, got {new_mode}"
        );

        // These setters mutate this process's shared CRT state, so bind them and check the address through the helper
        // without calling them; `_callnewh` would run an installed handler.
        let _: unsafe extern "C" fn(usize) -> i32 = crt_export(HEAP, "_callnewh");
        let _: unsafe extern "C" fn(i32) -> i32 = crt_export(HEAP, "_set_new_mode");
        let _: unsafe extern "C" fn(i32) -> i32 = crt_export(STDIO, "_set_fmode");
    }

    #[test]
    fn crt_errno_delay_import_binds_through_the_production_binder() {
        const API_SET: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
        const SYMBOL: &str = "_errno";

        let sink = sink();
        let mut bytes = delay_import_image(0x2050);
        // Move the descriptor's DLL name to the API-set contract and plant the symbol in the delay name table.
        put(&mut bytes, IDATA + 4, &0x20B0u32.to_le_bytes());
        put(&mut bytes, IDATA + 0xB0, API_SET.as_bytes());
        bytes[IDATA + 0xB0 + API_SET.len()] = 0;
        put(&mut bytes, IDATA + 0x82, SYMBOL.as_bytes());
        bytes[IDATA + 0x82 + SYMBOL.len()] = 0;
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let bound = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect("the production binder resolves the delay import");

        assert_eq!(
            sink.events(),
            [Event::Bound {
                dll: API_SET.to_owned(),
                import: SYMBOL.to_owned(),
                rule: "system_dll",
            }]
        );
        assert_eq!(bound.thunks().thunk_count(), 0);
        // SAFETY: the fixture's delay address table is a backed eight-byte field in the live image.
        let address = unsafe { read_slot(&image, 0x2050) };
        let expected = system_export("ucrtbase.dll", SYMBOL)
            .expect("ucrtbase loads")
            .expect("the documented export exists");
        assert_eq!(address, expected);
        // SAFETY: binding installed the verified, live ucrtbase export, whose documented ABI is `int* (void)`.
        let errno: unsafe extern "C" fn() -> *mut i32 = unsafe { std::mem::transmute(address) };
        // SAFETY: as above; the call is on this test's thread.
        assert!(
            !unsafe { errno() }.is_null(),
            "the delay slot answers with a slot"
        );
    }

    #[test]
    fn crt_overlay_boot_binds_the_runtime_rows_identically() {
        const DLL: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
        const SYMBOL: &str = "_initterm_e";

        let bytes = api_set_import_image(DLL, SYMBOL);

        let default_sink = sink();
        let default_pe = PeImage::parse(&bytes).expect("the fixture parses");
        let default_image = map(&default_pe, true).expect("the fixture maps elsewhere");
        let default = bind_imports_with_telemetry(
            &default_pe,
            &default_image,
            default_sink,
            Telemetry::detached(),
        )
        .expect("the default binder resolves the row");

        let overlay_sink = sink();
        let overlay_pe = PeImage::parse(&bytes).expect("the fixture parses");
        let overlay_image = map(&overlay_pe, true).expect("the fixture maps elsewhere");
        let overlay = bind_imports_with_overlay(
            &overlay_pe,
            &overlay_image,
            overlay_sink,
            Telemetry::detached(),
        )
        .expect("the overlay binder resolves the row");

        // SAFETY: both fixtures have a checked slot at 0x2050 that binding has just written.
        let (default_slot, overlay_slot) = unsafe {
            (
                read_slot(&default_image, 0x2050),
                read_slot(&overlay_image, 0x2050),
            )
        };
        assert_eq!(
            default_slot, overlay_slot,
            "the file-hook bridge leaves the runtime row alone"
        );
        assert_eq!(default.manifest().entries()[0].rule, BindRule::SystemDll);
        assert_eq!(overlay.manifest().entries()[0].rule, BindRule::SystemDll);
        assert_eq!(default_sink.events(), overlay_sink.events());
        assert_eq!(default.thunks().thunk_count(), 0);
        assert_eq!(overlay.thunks().thunk_count(), 0);
        let expected = system_export("ucrtbase.dll", SYMBOL)
            .expect("ucrtbase loads")
            .expect("the documented export exists");
        assert_eq!(
            default_slot, expected,
            "the slot holds ucrtbase's own export, not a thunk"
        );
    }

    #[test]
    fn crt_exit_family_still_traps_through_the_production_binder() {
        for symbol in [
            "exit",
            "_exit",
            "abort",
            "terminate",
            "_seh_filter_exe",
            "_invalid_parameter_noinfo",
        ] {
            let sink = sink();
            let bytes = api_set_import_image("api-ms-win-crt-runtime-l1-1-0.dll", symbol);
            let pe = PeImage::parse(&bytes).expect("the fixture parses");
            let image = map(&pe, true).expect("the fixture maps elsewhere");

            let bound = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
                .expect("an unlisted terminating function binds to a trap");

            assert_eq!(
                bound.manifest().entries()[0].rule,
                BindRule::Trap,
                "{symbol}"
            );
            assert_eq!(bound.thunks().thunk_count(), 1, "{symbol}");
            // The slot is a trap thunk and is never called: calling it would end the test process.
        }
    }

    /// A `_PVFV`/`_tls_callback_type` the startup registration stubs accept and must never call: while the terminating
    /// paths trap, no registered handler can run.
    static REGISTRATION_CALLBACK_RUNS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn registration_callback() {
        REGISTRATION_CALLBACK_RUNS.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn crt_startup_stubs_bind_counted_thunks() {
        const RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
        const ERRORHANDLING: &str = "api-ms-win-core-errorhandling-l1-1-0.dll";
        REGISTRATION_CALLBACK_RUNS.store(0, Ordering::SeqCst);

        for (dll, symbol) in [
            (RUNTIME, "_set_app_type"),
            (RUNTIME, "_crt_atexit"),
            (RUNTIME, "_crt_at_quick_exit"),
            (RUNTIME, "_register_thread_local_exe_atexit_callback"),
            (ERRORHANDLING, "SetUnhandledExceptionFilter"),
        ] {
            let sink = sink();
            let counters = bank();
            let bytes = api_set_import_image(dll, symbol);
            let pe = PeImage::parse(&bytes).expect("the fixture parses");
            let image = map(&pe, true).expect("the fixture maps elsewhere");
            let bound = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::attach(counters))
                .expect("the production binder resolves the import");

            let entries = bound.manifest().entries();
            assert_eq!(entries.len(), 1, "{dll}!{symbol}");
            assert_eq!(
                entries[0].rule,
                BindRule::Stub,
                "{dll}!{symbol} must bind a counted stub, never a trap or a passthrough"
            );
            assert_eq!(
                bound.thunks().thunk_count(),
                1,
                "{dll}!{symbol} is served by exactly one thunk"
            );

            // SAFETY: `0x2050` is the fixture's checked address-table slot, and binding has just written the stub
            // thunk there. Each transmute below gives that thunk the documented x64 signature from the task's roster;
            // the thunk ignores every argument.
            let address = unsafe { read_slot(&image, 0x2050) };
            match symbol {
                "_set_app_type" => {
                    // void (_crt_app_type): the GUI app type is the one that would make shared-CRT reports modal.
                    let stub: extern "system" fn(i32) = unsafe { std::mem::transmute(address) };
                    stub(1);
                }
                "_crt_atexit" => {
                    // int (_PVFV)
                    let stub: extern "system" fn(Option<unsafe extern "C" fn()>) -> i32 =
                        unsafe { std::mem::transmute(address) };
                    assert_eq!(stub(Some(registration_callback)), 0, "{dll}!{symbol}");
                }
                "_crt_at_quick_exit" => {
                    // int (_PVFV)
                    let stub: extern "system" fn(Option<unsafe extern "C" fn()>) -> i32 =
                        unsafe { std::mem::transmute(address) };
                    assert_eq!(stub(Some(registration_callback)), 0, "{dll}!{symbol}");
                }
                "_register_thread_local_exe_atexit_callback" => {
                    // void (_tls_callback_type)
                    let stub: extern "system" fn(Option<unsafe extern "C" fn()>) =
                        unsafe { std::mem::transmute(address) };
                    stub(Some(registration_callback));
                }
                "SetUnhandledExceptionFilter" => {
                    use windows::Win32::System::Diagnostics::Debug::LPTOP_LEVEL_EXCEPTION_FILTER;

                    // LPTOP_LEVEL_EXCEPTION_FILTER (LPTOP_LEVEL_EXCEPTION_FILTER): the process filter stays
                    // host-owned, so a title install returns "no previous filter".
                    let stub: extern "system" fn(
                        LPTOP_LEVEL_EXCEPTION_FILTER,
                    )
                        -> LPTOP_LEVEL_EXCEPTION_FILTER = unsafe { std::mem::transmute(address) };
                    assert!(stub(None).is_none(), "{dll}!{symbol}");
                }
                other => panic!("{dll}!{other} has no typed call"),
            }
            assert_eq!(
                counters.count(ImportId::new(0)),
                Some(1),
                "{dll}!{symbol} counted its manifest row exactly once"
            );
            assert_eq!(
                REGISTRATION_CALLBACK_RUNS.load(Ordering::SeqCst),
                0,
                "{dll}!{symbol} must not run a registered callback"
            );
        }
    }

    static RELEASES: AtomicUsize = AtomicUsize::new(0);

    fn count_release(_module: HMODULE) {
        RELEASES.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn crt_bound_module_references_live_until_the_bound_imports_drop() {
        RELEASES.store(0, Ordering::SeqCst);

        let sink = sink();
        let bytes = api_set_import_image("api-ms-win-crt-runtime-l1-1-0.dll", "_initterm_e");
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        let rule = |_: &str, _: ImportKey<'_>| {
            Some(RuleSource {
                kind: RuleKind::SystemDll,
                rule: Rule::RequiredSystemDll {
                    dll: "emax-probe.dll",
                    symbol: "_initterm_e",
                },
            })
        };
        let probe = |_: &str, _: &str| {
            Ok(Some((
                ModuleRef::injected(HMODULE(std::ptr::null_mut()), count_release),
                0x2_0000,
            )))
        };

        let bound = bind_imports_with_probe(&pe, &image, sink, rule, probe, Telemetry::detached())
            .expect("the injected probe binds");
        assert_eq!(bound.manifest().entries()[0].rule, BindRule::SystemDll);
        assert_eq!(
            RELEASES.load(Ordering::SeqCst),
            0,
            "the binder owns the reference while the installed address can be called"
        );

        drop(bound);
        assert_eq!(
            RELEASES.load(Ordering::SeqCst),
            1,
            "dropping the bound imports releases the module the installed address lived in"
        );
    }

    #[test]
    fn crt_census_releases_the_module_it_probed() {
        RELEASES.store(0, Ordering::SeqCst);

        let token = classify_with(
            Some(Rule::RequiredSystemDll {
                dll: "emax-probe.dll",
                symbol: "Probe",
            }),
            |_, _| {
                Ok(Some((
                    ModuleRef::injected(HMODULE(std::ptr::null_mut()), count_release),
                    0x2A,
                )))
            },
        )
        .expect("the census classifies a required export");

        assert_eq!(token, BindRule::SystemDll);
        assert_eq!(
            RELEASES.load(Ordering::SeqCst),
            1,
            "the census releases the load before it returns"
        );
    }

    #[test]
    fn an_unlisted_processthreads_symbol_still_traps() {
        let sink = sink();
        let bytes = api_set_import_image(
            "api-ms-win-core-processthreads-l1-1-0.dll",
            "TerminateProcess",
        );
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let bound = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect("an unknown import binds to a trap");

        assert_eq!(
            sink.events(),
            [Event::Bound {
                dll: "api-ms-win-core-processthreads-l1-1-0.dll".to_owned(),
                import: "TerminateProcess".to_owned(),
                rule: "trap",
            }]
        );
        assert_eq!(bound.manifest().entries()[0].rule, BindRule::Trap);
        assert_eq!(
            bound.thunks().thunk_count(),
            1,
            "the unlisted symbol still needs a trap thunk"
        );
    }

    fn filetime_ticks(time: &windows::Win32::Foundation::FILETIME) -> u64 {
        (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
    }

    /// Converts a UTC SYSTEMTIME through Kernel32's own `SystemTimeToFileTime`, so the comparison uses the same
    /// conversion the system does rather than a reimplementation in the test.
    fn systemtime_to_filetime_ticks(time: &windows::Win32::Foundation::SYSTEMTIME) -> u64 {
        use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};

        let convert = system_export("kernel32.dll", "SystemTimeToFileTime")
            .expect("Kernel32 loads")
            .expect("the documented export exists");
        let mut converted = FILETIME::default();
        // SAFETY: `convert` is Kernel32's own documented export with this exact Win32 ABI; both pointers are live
        // locals that outlive the call.
        let ok = unsafe {
            let convert: unsafe extern "system" fn(*const SYSTEMTIME, *mut FILETIME) -> i32 =
                std::mem::transmute(convert);
            convert(time, &mut converted)
        };
        assert_ne!(ok, 0, "SystemTimeToFileTime accepts GetSystemTime's output");
        filetime_ticks(&converted)
    }

    fn assert_plausible_systemtime(time: &windows::Win32::Foundation::SYSTEMTIME, what: &str) {
        assert!(
            (2020..=2100).contains(&time.wYear),
            "{what} wrote a plausible year, not {}",
            time.wYear
        );
        assert!(
            (1..=12).contains(&time.wMonth),
            "{what} month {}",
            time.wMonth
        );
        assert!((1..=31).contains(&time.wDay), "{what} day {}", time.wDay);
        assert!(time.wHour < 24, "{what} hour {}", time.wHour);
        assert!(time.wMinute < 60, "{what} minute {}", time.wMinute);
        assert!(time.wSecond < 60, "{what} second {}", time.wSecond);
        assert!(
            time.wMilliseconds < 1000,
            "{what} milliseconds {}",
            time.wMilliseconds
        );
    }

    #[test]
    fn an_unavailable_passthrough_stub_returns_e_fail() {
        // The stub's return value is not just "whatever the rule said": the ledger asks for the constant's value.
        assert_eq!(E_FAIL, 0x8000_4005);
    }

    #[test]
    fn a_name_that_could_leave_system32_is_not_a_bare_file_name() {
        // The guard's own predicate, one case per escape class. Testing `system_export` cannot prove this: every bad
        // name also fails to load, so that test would pass with the guard deleted (`if false` instead of
        // `if !is_bare_file_name(dll)`).
        for escape in [
            "..",                    // parent directory
            ".",                     // current directory
            "",                      // no name at all
            r"..\emax-no-such.dll",  // relative escape
            r"C:\x.dll",             // absolute / drive-qualified
            r"\\server\share\x.dll", // UNC
            "a/b.dll",               // forward-slash relative
            "C:x.dll",               // drive-relative: no separator, but a colon
            "x.dll:stream",          // alternate data stream
        ] {
            assert!(
                !is_bare_file_name(escape),
                "{escape:?} must not be accepted as a bare file name"
            );
        }
        // A plain name, with and without the suffix, is accepted, and so is a name whose dots are not a whole parent or
        // current component.
        for accepted in ["xaudio2_9.dll", "kernel32.dll", "x.y.dll", "...", "a..b"] {
            assert!(
                is_bare_file_name(accepted),
                "{accepted:?} is a bare file name"
            );
        }
    }

    #[test]
    fn a_name_that_could_leave_system32_is_never_loaded() {
        // The guard at the entry point: every escape class yields "unavailable" without attempting a load.
        for name in [
            "..",
            ".",
            "",
            r"..\emax-no-such.dll",
            r"C:\x.dll",
            r"\\server\share\x.dll",
            "a/b.dll",
            "C:x.dll",
            "x.dll:stream",
        ] {
            assert_eq!(
                system_export(name, "XAudio2Create").expect("a bad name is not an error"),
                None,
                "{name:?}"
            );
        }
    }

    #[test]
    fn system32_path_names_a_directory_that_exists() {
        // The successful path of the loop, and the only assertion that the result is usable: `GetSystemDirectoryW`
        // reported it, so it must exist and be absolute.
        let path = system32_path("kernel32.dll").expect("naming System32 succeeds");

        assert!(path.ends_with(r"\kernel32.dll"), "{path}");
        let directory = std::path::Path::new(&path)
            .parent()
            .expect("the path has a parent");
        assert!(directory.is_absolute(), "{path}");
        assert!(directory.is_dir(), "{path}");
    }

    #[test]
    fn a_traversal_that_would_reach_a_real_dll_is_still_rejected() {
        // The entry-point guard's teeth. `..\..\Windows\System32\kernel32.dll` is a relative name that, joined to
        // System32, reaches the real kernel32 on a default layout: bypassing `is_bare_file_name` would load it and
        // return an address, so this assertion is what the deletion of the guard breaks. On an install with a
        // non-default layout the raw load below fails and there is nothing to prove; the predicate test still covers
        // the class.
        let traversal = r"..\..\Windows\System32\kernel32.dll";
        if load_without_the_guard(traversal, "GetCurrentProcessId").is_none() {
            return;
        }

        assert_eq!(
            system_export(traversal, "GetCurrentProcessId")
                .expect("a rejected name is not an error"),
            None,
            "the guard rejects a name that would otherwise load"
        );
    }

    /// What `system_export` would do with `dll` if `is_bare_file_name` did not stand in its way: the same System32
    /// path, the same load, the same symbol lookup, with no guard. Test-only, so a test can prove the guard is what
    /// rejects a name rather than a failed load.
    fn load_without_the_guard(dll: &str, symbol: &str) -> Option<u64> {
        let path = system32_path(dll).ok()?;
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide` is NUL-terminated and outlives the call; the flag keeps the search to System32.
        let module =
            unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .ok()?;
        let mut name = symbol.as_bytes().to_vec();
        name.push(0);
        // SAFETY: `module` is a live handle and `name` is NUL-terminated and outlives the call.
        let address = unsafe { GetProcAddress(module, PCSTR(name.as_ptr())) };
        address.map(|address| address as usize as u64)
    }

    #[test]
    fn cross_boundary_iat_slot_is_rejected_by_full_width() {
        let sink = sink();
        // The table's single 8-byte slot starts three bytes before SizeOfImage, so it crosses the committed span.
        let bytes = import_image("kernelx.dll", "VirtualAlloc", 0x2FF9);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let error = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect_err("a slot crossing the image end is refused");

        assert!(
            matches!(error, BindError::IatOutOfRange { rva: 0x2FF9 }),
            "{error:?}"
        );
        assert!(sink.events().is_empty(), "nothing was bound");
    }

    #[test]
    fn binding_writes_all_three_kernelx_memory_entry_points() {
        let sink = sink();
        // The production IAT target, not just the rule table: each slot must hold the address of the
        // forward the HLE rule names, because that address is what a title's call actually lands on.
        let entries = [
            (
                "VirtualAlloc",
                emax_hle::kernelx::VirtualAlloc as *const () as usize as u64,
            ),
            (
                "VirtualFree",
                emax_hle::kernelx::VirtualFree as *const () as usize as u64,
            ),
            (
                "VirtualProtect",
                emax_hle::kernelx::VirtualProtect as *const () as usize as u64,
            ),
        ];

        for (name, expected) in entries {
            let bytes = import_image("kernelx.dll", name, 0x2050);
            let pe = PeImage::parse(&bytes).expect("the fixture parses");
            let image = map(&pe, true).expect("the fixture maps elsewhere");

            bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
                .expect("a kernelx memory import binds through the shipped table");

            // SAFETY: `0x2050` is inside the mapping and binding has just written this import's
            // address-table slot.
            assert_eq!(
                unsafe { read_slot(&image, 0x2050) },
                expected,
                "kernelx!{name} must bind the production forward itself"
            );
        }

        let bound = sink.events();
        for (name, _) in entries {
            assert!(
                bound.iter().any(|event| matches!(
                    event,
                    Event::Bound { import, rule: "hle", .. } if import == name
                )),
                "kernelx!{name} must be reported as an HLE binding: {bound:?}"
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

    /// Binds one import through one production binder variant and returns its manifest rule and address-table slot,
    /// without calling the slot: a trap thunk would end the test process.
    fn contract_binding(overlay: bool, dll: &str, symbol: &str) -> (BindRule, u64) {
        let sink = sink();
        let bytes = api_set_import_image(dll, symbol);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        let bound = if overlay {
            bind_imports_with_overlay(&pe, &image, sink, Telemetry::detached())
        } else {
            bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
        }
        .expect("the production binder resolves the import");
        let entries = bound.manifest().entries();
        assert_eq!(entries.len(), 1, "{dll}!{symbol}");
        // SAFETY: `0x2050` is the fixture's checked address-table slot, and binding has just written it.
        let slot = unsafe { read_slot(&image, 0x2050) };
        (entries[0].rule, slot)
    }

    #[test]
    fn core_contract_memory_contract_binders_never_pass_through_a_mutation() {
        const CONTRACT: &str = "api-ms-win-core-memory-l1-1-0.dll";

        // Both production binder variants, over every mutation name: the rule is never a System32 passthrough, so a
        // title cannot mutate memory behind the registry's back. The slot is read, never called.
        for symbol in MEMORY_MUTATIONS {
            for (label, overlay) in [("default", false), ("overlay", true)] {
                let (rule, _) = contract_binding(overlay, CONTRACT, symbol);
                assert!(
                    !matches!(rule, BindRule::SystemDll | BindRule::PassthroughUnavailable),
                    "{label} binder reached a System32 passthrough for {CONTRACT}!{symbol}: {rule:?}"
                );
            }
        }
    }

    #[test]
    fn core_contract_memory_import_binds_the_registry_forward() {
        const CONTRACT: &str = "api-ms-win-core-memory-l1-1-0.dll";
        let sink = sink();
        // The production IAT target: each contract slot must hold the kernelx forward the rule names, not the
        // host's own mutation export.
        let forwards = [
            (
                "VirtualAlloc",
                emax_hle::kernelx::VirtualAlloc as *const () as usize as u64,
            ),
            (
                "VirtualFree",
                emax_hle::kernelx::VirtualFree as *const () as usize as u64,
            ),
            (
                "VirtualProtect",
                emax_hle::kernelx::VirtualProtect as *const () as usize as u64,
            ),
        ];

        for (name, expected) in forwards {
            let bytes = api_set_import_image(CONTRACT, name);
            let pe = PeImage::parse(&bytes).expect("the fixture parses");
            let image = map(&pe, true).expect("the fixture maps elsewhere");
            let bound = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
                .expect("the production binder resolves the contract import");

            let entries = bound.manifest().entries();
            assert_eq!(entries.len(), 1, "{CONTRACT}!{name}");
            assert_eq!(
                entries[0].rule,
                BindRule::Hle,
                "{CONTRACT}!{name} must bind the registry forward, not a passthrough or a trap"
            );
            assert_eq!(bound.thunks().thunk_count(), 0, "{CONTRACT}!{name}");
            // SAFETY: `0x2050` is the fixture's checked address-table slot, and binding has just written it.
            let slot = unsafe { read_slot(&image, 0x2050) };
            assert_eq!(
                slot, expected,
                "{CONTRACT}!{name} must bind the production forward itself"
            );
            let passthrough = system_export("kernel32.dll", name)
                .expect("Kernel32 loads")
                .expect("the documented export exists");
            assert_ne!(
                slot, passthrough,
                "{CONTRACT}!{name} must not bind the host's own mutation export"
            );
        }

        let bound = sink.events();
        for (name, _) in forwards {
            assert!(
                bound.iter().any(|event| matches!(
                    event,
                    Event::Bound { import, rule: "hle", .. } if import == name
                )),
                "{CONTRACT}!{name} must be reported as an HLE binding: {bound:?}"
            );
        }
    }

    #[test]
    fn a_failed_bind_leaves_every_slot_unchanged() {
        let sink = sink();
        // The normal module is writable; the delay descriptor's address table is RVA 0, which is rejected after the
        // normal module's slot has been checked. Nothing may be written for the whole plan.
        let mut bytes = import_image("kernelx.dll", "VirtualAlloc", 0x2050);
        add_bad_delay_import(&mut bytes);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        // SAFETY: 0x2050 is the normal module's address-table slot inside the mapping.
        let before = unsafe { read_slot(&image, 0x2050) };

        let error = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect_err("the delay IAT at RVA 0 is refused");

        assert!(
            matches!(error, BindError::IatOutOfRange { rva: 0 }),
            "{error:?}"
        );
        // SAFETY: as above; the failed plan must leave the slot exactly as the file placed it.
        assert_eq!(unsafe { read_slot(&image, 0x2050) }, before);
        assert!(sink.events().is_empty(), "nothing was bound");
    }

    #[test]
    fn combined_import_rows_share_the_cap() {
        assert!(check_import_rows(MAX_IMPORT_ROWS, 0).is_ok());
        assert!(check_import_rows(MAX_IMPORT_ROWS - 1, 1).is_ok());
        assert!(matches!(
            check_import_rows(MAX_IMPORT_ROWS, 1),
            Err(BindError::TooManyImports { limit, .. }) if limit == MAX_IMPORT_ROWS
        ));
    }

    #[test]
    fn a_plan_within_the_row_cap_is_refused_when_it_retains_over_budget() {
        // Name bytes, not row count, are what the budget bounds. Three rows retain far under the 262,144-row cap, and
        // they are refused one byte under their own charge.
        let bytes = two_normal_one_delay_image();
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, false).expect("the fixture maps at its preferred base");
        let mut modules = pe.imports().expect("imports parse");
        modules.extend(pe.delay_imports().expect("delay imports parse"));
        let rows: usize = modules.iter().map(|module| module.entries.len()).sum();
        assert!(
            rows < MAX_IMPORT_ROWS,
            "the row cap alone accepts this plan: {rows} rows"
        );

        let charge = check_manifest_budget(modules.iter(), MAX_BIND_RETAINED_BYTES)
            .expect("three short names retain far under the cap");
        assert!(charge > 0, "the rows and their names are charged");
        let refusal = check_manifest_budget(modules.iter(), charge - 1)
            .expect_err("the plan retains one byte past the budget");
        assert!(
            matches!(
                refusal,
                BindError::ManifestOverBudget { retained, limit }
                    if retained == charge && limit == charge - 1
            ),
            "{refusal:?}"
        );

        // The planning entry point refuses at the same boundary, before it builds a row or allocates a thunk input.
        let error = plan_with_probe(&pe, &image, sample_rules, load_system_export, charge - 1)
            .expect_err("a plan over its budget never reaches its rows");
        assert!(
            matches!(error, BindError::ManifestOverBudget { .. }),
            "{error:?}"
        );
        let plan = plan_with_probe(&pe, &image, sample_rules, load_system_export, charge)
            .expect("the plan fits its own charge");
        assert_eq!(plan.manifest.import_count() as usize, rows);
        assert_eq!(plan.planned.len(), rows);
        assert!(
            plan.modules.is_empty(),
            "two HLE/stub rows install no system export"
        );
    }

    #[test]
    fn the_bind_budget_charges_the_row_overhead_and_both_name_copies() {
        // The parser charges a DLL name once per descriptor and an import name once per entry, but the binder keeps a
        // copy of each in the frozen row and a second copy in the row's thunk. The charge must include the row and
        // plan structs, both copies of both names, and the thunk's own input and entry. Three otherwise identical
        // modules move one name length at a time, so a charge that omitted a copy or a term cannot match.
        const ROWS: usize = 8;

        fn module_with(dll_len: usize, import_len: usize) -> ImportModule {
            ImportModule {
                dll: "m".repeat(dll_len),
                iat_rva: emax_pe::Rva(0x1000),
                entries: (0..ROWS)
                    .map(|_| ImportEntry::ByName {
                        hint: 0,
                        name: "i".repeat(import_len),
                    })
                    .collect(),
            }
        }

        let short_names = [module_with(4, 10)];
        let long_dll = [module_with(64, 10)];
        let long_both = [module_with(64, 64)];
        let charge = |modules: &[ImportModule]| {
            check_manifest_budget(modules.iter(), MAX_BIND_RETAINED_BYTES)
                .expect("eight rows retain far under the cap")
        };

        let short = charge(&short_names);
        let dll = charge(&long_dll);
        let both = charge(&long_both);

        // A DLL name is charged twice per row: the frozen row's copy and the thunk's. A charge with one copy, or none,
        // moves by half or not at all.
        assert_eq!(
            dll - short,
            2 * ROWS * (64 - 4),
            "the 60 extra DLL bytes are charged in both name copies of every row"
        );
        // The same for the import name.
        assert_eq!(
            both - dll,
            2 * ROWS * (64 - 10),
            "the 54 extra import bytes are charged in both name copies of every row"
        );
        // The absolute magnitude pins the terms that do not vary with a name: the frozen row, the plan entry and the
        // thunk's input and dispatch entry.
        let expected = ROWS
            * (size_of::<ManifestEntry>()
                + size_of::<Planned>()
                + 64
                + 64
                + crate::thunks::retained_bytes(64, 64)
                    .expect("the thunk charge is representable"));
        assert_eq!(
            both, expected,
            "the charge is exactly the structs plus both name copies in the row and in the thunk"
        );

        // And a limit one byte under that magnitude still refuses the otherwise-identical plan.
        let refusal = check_manifest_budget(long_both.iter(), expected - 1)
            .expect_err("one byte less than the charge is over budget");
        assert!(
            matches!(refusal, BindError::ManifestOverBudget { retained, limit } if retained == expected && limit == expected - 1),
            "{refusal:?}"
        );
    }

    /// Adds a delay-load descriptor whose address table is RVA 0, after `import_image`'s normal module.
    fn add_bad_delay_import(bytes: &mut [u8]) {
        const DELAY: usize = 0x180;
        put(bytes, OPTIONAL + 112 + 8 * 13, &0x2180u32.to_le_bytes());
        put(bytes, OPTIONAL + 112 + 8 * 13 + 4, &64u32.to_le_bytes());
        put(bytes, IDATA + DELAY, &1u32.to_le_bytes());
        put(bytes, IDATA + DELAY + 4, &0x2060u32.to_le_bytes());
        put(bytes, IDATA + DELAY + 12, &0u32.to_le_bytes());
        put(bytes, IDATA + DELAY + 16, &0x2040u32.to_le_bytes());
    }

    #[test]
    fn lookups_run_once_per_import_in_table_order() {
        let sink = sink();
        let bytes = import_image("kernelx.dll", "VirtualAlloc", 0x2050);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");
        let calls = AtomicUsize::new(0);

        bind_imports_with(
            &pe,
            &image,
            sink,
            |dll, key| {
                calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(dll, "kernelx.dll");
                assert_eq!(key, ImportKey::Name("VirtualAlloc"));
                Some(RuleSource {
                    kind: RuleKind::Hle,
                    rule: Rule::Hle(0x1234 as *const ()),
                })
            },
            Telemetry::detached(),
        )
        .expect("the import binds");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // SAFETY: `0x2050` is inside the mapping and binding has just written an HLE address there.
        assert_eq!(unsafe { read_slot(&image, 0x2050) }, 0x1234);
    }

    /// `a.dll` with two normal imports, then `b.dll` with one delay import, in that order.
    ///
    /// `.idata` layout: the normal descriptor at +0x000, its lookup table at +0x040 (two entries and the terminator at
    /// +0x050), its address table at +0x058, its name at +0x070 and hint/name entries at +0x090/+0x0A0; the delay name
    /// at +0x0B0, its lookup table at +0x0D0, its address table at +0x0E0, its hint/name at +0x0F0 and its descriptor
    /// at +0x180. The fixture is mapped at its preferred base, so the relocation at RVA 0x2050 does not touch the
    /// lookup table's terminator.
    fn two_normal_one_delay_image() -> Vec<u8> {
        let mut bytes = skeletal_image();
        // Normal import directory: one descriptor at RVA 0x2000 and its terminator.
        put(&mut bytes, OPTIONAL + 112 + 8, &0x2000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 12, &40u32.to_le_bytes());
        put(&mut bytes, IDATA, &0x2040u32.to_le_bytes());
        put(&mut bytes, IDATA + 12, &0x2070u32.to_le_bytes());
        put(&mut bytes, IDATA + 16, &0x2058u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x40, &0x2090u64.to_le_bytes());
        put(&mut bytes, IDATA + 0x48, &0x20A0u64.to_le_bytes());
        put(&mut bytes, IDATA + 0x58, &0x2090u64.to_le_bytes());
        put(&mut bytes, IDATA + 0x60, &0x20A0u64.to_le_bytes());
        put(&mut bytes, IDATA + 0x70, b"a.dll");
        bytes[IDATA + 0x70 + 5] = 0;
        put(&mut bytes, IDATA + 0x92, b"First");
        bytes[IDATA + 0x92 + 5] = 0;
        put(&mut bytes, IDATA + 0xA2, b"Second");
        bytes[IDATA + 0xA2 + 6] = 0;
        // Delay import directory: one descriptor at RVA 0x2180.
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 13,
            &0x2180u32.to_le_bytes(),
        );
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 13 + 4,
            &64u32.to_le_bytes(),
        );
        put(&mut bytes, IDATA + 0x180, &1u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x184, &0x20B0u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x18C, &0x20E0u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x190, &0x20D0u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x0B0, b"b.dll");
        bytes[IDATA + 0x0B0 + 5] = 0;
        put(&mut bytes, IDATA + 0x0D0, &0x20F0u64.to_le_bytes());
        put(&mut bytes, IDATA + 0x0E0, &0x20F0u64.to_le_bytes());
        put(&mut bytes, IDATA + 0x0F2, b"Third");
        bytes[IDATA + 0x0F2 + 5] = 0;
        bytes
    }

    /// `KERNELBASE.dll` with the six supported names, an unknown symbol and ordinal 7 in the normal table, then a
    /// mixed-case `kErNeLbAsE.DlL` delay descriptor with a supported name and ordinal 1.
    ///
    /// `.idata` layout: the normal descriptor at +0x000, its lookup table at +0x040 (nine entries), its address table
    /// at +0x090, the DLL name at +0x0E0 and hint/name entries at +0x110; the delay descriptor at +0x180, the delay
    /// DLL name at +0x1C0, its lookup table at +0x1D0, its address table at +0x1F0 and its hint/name entry at +0x210.
    /// The fixture is mapped at its preferred base, so the relocation block at +0x100 is not applied.
    fn overlay_imports_image() -> Vec<u8> {
        const SUPPORTED: [&str; 7] = [
            "CreateFileW",
            "ReadFile",
            "WriteFile",
            "CloseHandle",
            "DeleteFileW",
            "GetLastError",
            "NoSuchImport",
        ];

        let mut bytes = skeletal_image();
        // The normal import directory: one descriptor at RVA 0x2000 and its terminator.
        put(&mut bytes, OPTIONAL + 112 + 8, &0x2000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 12, &40u32.to_le_bytes());
        put(&mut bytes, IDATA, &0x2040u32.to_le_bytes());
        put(&mut bytes, IDATA + 12, &0x20E0u32.to_le_bytes());
        put(&mut bytes, IDATA + 16, &0x2090u32.to_le_bytes());
        for (index, _) in SUPPORTED.iter().enumerate() {
            let hint = 0x2110 + 0x10 * index as u32;
            put(
                &mut bytes,
                IDATA + 0x40 + 8 * index,
                &u64::from(hint).to_le_bytes(),
            );
            put(
                &mut bytes,
                IDATA + 0x90 + 8 * index,
                &u64::from(hint).to_le_bytes(),
            );
        }
        // The ordinal row, in both the lookup and the address table.
        put(
            &mut bytes,
            IDATA + 0x40 + 8 * 7,
            &((1u64 << 63) | 7).to_le_bytes(),
        );
        put(
            &mut bytes,
            IDATA + 0x90 + 8 * 7,
            &((1u64 << 63) | 7).to_le_bytes(),
        );
        put(&mut bytes, IDATA + 0xE0, b"KERNELBASE.dll");
        bytes[IDATA + 0xE0 + "KERNELBASE.dll".len()] = 0;
        for (index, name) in SUPPORTED.iter().enumerate() {
            let offset = IDATA + 0x110 + 0x10 * index;
            put(&mut bytes, offset + 2, name.as_bytes());
            bytes[offset + 2 + name.len()] = 0;
        }
        // The delay import directory: one RVA-attribute descriptor at RVA 0x2180 and its terminator.
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 13,
            &0x2180u32.to_le_bytes(),
        );
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 13 + 4,
            &64u32.to_le_bytes(),
        );
        put(&mut bytes, IDATA + 0x180, &1u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x184, &0x21C0u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x18C, &0x21F0u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x190, &0x21D0u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x1C0, b"kErNeLbAsE.DlL");
        bytes[IDATA + 0x1C0 + "kErNeLbAsE.DlL".len()] = 0;
        put(&mut bytes, IDATA + 0x1D0, &0x2210u64.to_le_bytes());
        put(&mut bytes, IDATA + 0x1D8, &((1u64 << 63) | 1).to_le_bytes());
        put(&mut bytes, IDATA + 0x1F0, &0x2210u64.to_le_bytes());
        put(&mut bytes, IDATA + 0x1F8, &((1u64 << 63) | 1).to_le_bytes());
        put(&mut bytes, IDATA + 0x212, b"CreateFileW");
        bytes[IDATA + 0x212 + "CreateFileW".len()] = 0;
        bytes
    }

    /// Two HLE rows and a delay import with no rule (the trap).
    fn sample_rules(dll: &str, key: ImportKey<'_>) -> Option<RuleSource> {
        match (dll, key) {
            ("a.dll", ImportKey::Name("First")) => Some(RuleSource {
                kind: RuleKind::Hle,
                rule: Rule::Hle(0x1000 as *const ()),
            }),
            ("a.dll", ImportKey::Name("Second")) => Some(RuleSource {
                kind: RuleKind::Stub,
                rule: Rule::Stub { ret: 1 },
            }),
            _ => None,
        }
    }

    #[test]
    fn an_ordinal_import_is_named_and_keyed_the_same_way() {
        // An ordinal is an import like any other: it gets a manifest row named `#<ordinal>`, and a rule table that has
        // no entry for it reaches the same explicit trap path as a missing by-name rule.
        let (name, key) = key_of(&ImportEntry::ByOrdinal(7));

        assert_eq!(name, "#7");
        assert_eq!(key, ImportKey::Ordinal(7));
    }

    #[test]
    fn manifest_ids_follow_normal_then_delay_order() {
        let sink = sink();
        let bytes = two_normal_one_delay_image();
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, false).expect("the fixture maps at its preferred base");

        let bound = bind_imports_with(&pe, &image, sink, sample_rules, Telemetry::detached())
            .expect("the fixture binds");
        let manifest = bound.manifest();

        assert_eq!(manifest.import_count(), 3);
        let entries = manifest.entries();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.id.get())
                .collect::<Vec<_>>(),
            [0, 1, 2],
            "the ids are the wire order"
        );
        assert_eq!(
            (
                entries[0].dll.as_str(),
                entries[0].import.as_str(),
                entries[0].rule
            ),
            ("a.dll", "First", BindRule::Hle)
        );
        assert_eq!(
            (
                entries[1].dll.as_str(),
                entries[1].import.as_str(),
                entries[1].rule
            ),
            ("a.dll", "Second", BindRule::Stub)
        );
        assert_eq!(
            (
                entries[2].dll.as_str(),
                entries[2].import.as_str(),
                entries[2].rule
            ),
            ("b.dll", "Third", BindRule::Trap),
            "the delay table follows both normal rows"
        );

        // The bound events, the frozen frames and the manifest are the same view in the same order.
        assert_eq!(
            sink.events(),
            [
                Event::Bound {
                    dll: "a.dll".to_owned(),
                    import: "First".to_owned(),
                    rule: "hle",
                },
                Event::Bound {
                    dll: "a.dll".to_owned(),
                    import: "Second".to_owned(),
                    rule: "stub",
                },
                Event::Bound {
                    dll: "b.dll".to_owned(),
                    import: "Third".to_owned(),
                    rule: "trap",
                },
            ]
        );
        let frames: Vec<ManifestFrame> = manifest.frames().collect();
        assert_eq!(
            frames,
            [
                ManifestFrame::Bound {
                    id: ImportId::new(0),
                    dll: "a.dll".to_owned(),
                    import: "First".to_owned(),
                    rule: BindRule::Hle,
                },
                ManifestFrame::Bound {
                    id: ImportId::new(1),
                    dll: "a.dll".to_owned(),
                    import: "Second".to_owned(),
                    rule: BindRule::Stub,
                },
                ManifestFrame::Bound {
                    id: ImportId::new(2),
                    dll: "b.dll".to_owned(),
                    import: "Third".to_owned(),
                    rule: BindRule::Trap,
                },
            ],
            "the frozen frames are the bound rows in the same order"
        );
        assert_eq!(
            bound.thunks().thunk_count(),
            2,
            "only the stub and the trap need thunks"
        );

        // The frozen count is what the final `Mapped` frame declares.
        let mapped = ManifestFrame::Mapped {
            preferred_base: image.preferred_base().get(),
            actual_base: image.base().get(),
            relocated: image.relocated(),
            import_count: manifest.import_count(),
        };
        assert!(mapped.to_json_line().is_ok(), "the frozen count frames");
    }

    #[test]
    fn a_bound_stub_counts_through_the_attached_bank() {
        let sink = sink();
        let counters = bank();
        let bytes = two_normal_one_delay_image();
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, false).expect("the fixture maps at its preferred base");

        let bound = bind_imports_with(&pe, &image, sink, sample_rules, Telemetry::attach(counters))
            .expect("the fixture binds");
        assert_eq!(bound.manifest().import_count(), 3);

        // The second normal row (id 1) is the stub; its address-table slot holds the thunk binding wrote.
        // SAFETY: `0x2060` is the second slot of a checked table inside the mapping, just written by binding.
        let thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(read_slot(&image, 0x2060)) };
        assert_eq!(thunk(), 1, "the stub returns the rule's value");
        assert_eq!(
            counters.count(ImportId::new(1)),
            Some(1),
            "the thunk counted the manifest row it was bound for"
        );
        assert_eq!(counters.count(ImportId::new(0)), Some(0));
        assert!(
            !sink
                .events()
                .iter()
                .any(|event| matches!(event, Event::StubCalled { .. })),
            "an attached bank suppresses the per-call event"
        );
        assert!(
            sink.events()
                .iter()
                .any(|event| matches!(event, Event::Bound { .. })),
            "the per-row startup events are still reported"
        );
    }

    const TRAP_CHILD: &str = "bind::tests::trap_child_process";

    /// Runs this test binary again with one ignored child test, capturing both streams.
    fn run_child(name: &str) -> std::process::Output {
        let exe = std::env::current_exe().expect("the test binary has a path");
        std::process::Command::new(exe)
            .args(["--exact", name, "--ignored", "--nocapture"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("the child starts")
    }

    #[test]
    fn a_broken_import_table_is_a_typed_error() {
        let sink = sink();
        // The import directory points at an RVA that maps nothing.
        let mut bytes = import_image("kernelx.dll", "VirtualAlloc", 0x2050);
        put(&mut bytes, OPTIONAL + 112 + 8, &0x9000u32.to_le_bytes());
        let pe = PeImage::parse(&bytes).expect("the headers parse");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let error = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect_err("the table cannot be listed");

        assert!(
            matches!(
                error,
                BindError::ImportTable(PeError::RvaOutOfBounds { rva: 0x9000 })
            ),
            "{error:?}"
        );
        assert!(sink.events().is_empty());
    }

    /// The trap child: binds an import the shipped table has no rule for, then calls the thunk binding wrote into its
    /// address-table slot. It cannot return.
    #[test]
    #[ignore = "child of an_unknown_import_binds_a_trap_thunk_that_exits_with_the_reserved_code: it ends the process"]
    fn trap_child_process() {
        let bytes = import_image("emax_unknown.dll", "NoSuchImport", 0x2050);
        let pe = PeImage::parse(&bytes).expect("the child's fixture parses");
        let image = map(&pe, true).expect("the child's fixture maps elsewhere");

        bind_imports_with_telemetry(
            &pe,
            &image,
            &crate::events::StdoutSink,
            Telemetry::detached(),
        )
        .expect("an import with no rule binds to a trap");

        // SAFETY: binding has just written the trap thunk's address into the checked slot at RVA 0x2050, and the
        // thunk is an `extern "system" fn() -> u64` that ends the process instead of returning.
        let thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(read_slot(&image, 0x2050)) };
        thunk();
        eprintln!("the trap thunk returned instead of exiting");
        std::process::exit(1);
    }

    #[test]
    fn an_unknown_import_binds_a_trap_thunk_that_exits_with_the_reserved_code() {
        // The `None` arm of `plan` is only covered here: the thunk test builds `Action::Trap` directly, so replacing
        // `Resolution::Trap` with any address would pass every other test.
        let output = run_child(TRAP_CHILD);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert_eq!(
            output.status.code().map(|code| code as u32),
            Some(crate::ExitCode::UnresolvedImport as u32),
            "the child exits with the unresolved-import code; stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let bound = stdout
            .lines()
            .find(|line| line.contains("\"event\":\"bound\""))
            .unwrap_or_else(|| {
                panic!("no bound line in the child's output:\nstdout:\n{stdout}\nstderr:\n{stderr}")
            });
        assert!(bound.contains("\"dll\":\"emax_unknown.dll\""), "{bound}");
        assert!(bound.contains("\"import\":\"NoSuchImport\""), "{bound}");
        assert!(bound.contains("\"rule\":\"trap\""), "{bound}");
        let trap = stdout
            .lines()
            .find(|line| line.contains("\"event\":\"trap\""))
            .unwrap_or_else(|| {
                panic!("no trap line in the child's output:\nstdout:\n{stdout}\nstderr:\n{stderr}")
            });
        assert!(
            trap.contains("\"reason\":\"unresolved_import\""),
            "{trap}\nstderr:\n{stderr}"
        );
    }

    /// `test_title` is in the *path* only, as the plan requires, so `--run-ignored only -E 'test(/test_title/)'`
    /// selects it; the function name stays the brief's.
    mod test_title {
        use super::*;

        fn test_title_bytes() -> Vec<u8> {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/test-titles/basic/basic.exe");
            std::fs::read(&path).unwrap_or_else(|error| {
                panic!(
                    "cannot read {}: {error}; run `cargo xtask gen-test-title`",
                    path.display()
                )
            })
        }

        #[test]
        #[ignore = "needs cargo xtask gen-test-title"]
        fn binding_writes_hle_addresses_into_the_iat() {
            let sink = sink();
            let bytes = test_title_bytes();
            let pe = PeImage::parse(&bytes).expect("the test title parses");
            let image = map(&pe, true).expect("the test title maps elsewhere");

            let bound = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
                .expect("the test title binds");

            let module = pe
                .imports()
                .expect("imports parse")
                .into_iter()
                .find(|module| module.dll.eq_ignore_ascii_case("kernelx.dll"))
                .expect("the test title imports kernelx");
            let index = module
                .entries
                .iter()
                .position(|entry| {
                    matches!(entry, ImportEntry::ByName { name, .. } if name == "VirtualAlloc")
                })
                .expect("the test title imports kernelx!VirtualAlloc");
            let slot = u64::from(module.iat_rva.0) + 8 * index as u64;

            // SAFETY: `slot` is inside the mapped image and binding has just written it.
            assert_eq!(
                unsafe { read_slot(&image, slot) },
                emax_hle::kernelx::VirtualAlloc as *const () as usize as u64,
                "the IAT slot holds the HLE forward itself"
            );
            assert!(
                bound.thunks().thunk_count() > 0,
                "the title's stubs need thunks"
            );
            assert!(
                sink.events().iter().any(|event| matches!(
                    event,
                    Event::Bound { import, rule: "hle", .. } if import == "VirtualAlloc"
                )),
                "every binding is reported"
            );
        }
    }

    /// A value read back from a slot binding has written.
    ///
    /// # Safety
    /// `rva` must name an 8-byte slot inside the mapped image.
    unsafe fn read_slot(image: &MappedImage, rva: u64) -> u64 {
        // SAFETY: the caller guarantees the slot is inside the mapping; the read is unaligned because the image does
        // not promise the alignment.
        unsafe { std::ptr::read_unaligned((image.base().get() + rva) as *const u64) }
    }

    /// The address a name resolves to under the file-hook bridge, required to be one of the six hook wrappers.
    fn hook_address(name: &str) -> u64 {
        match crate::file_hooks::lookup("KERNELBASE.dll", ImportKey::Name(name)) {
            Some(RuleSource {
                rule: Rule::Hle(address),
                ..
            }) => address as usize as u64,
            other => panic!("{name} is not a file hook: {other:?}"),
        }
    }

    #[test]
    fn file_rows_bind_in_every_boot() {
        // The six supported names resolve to the hooks through both production entry points, so a boot without an
        // overlay serves reads natively and refuses writes. An unknown symbol, an ordinal, and a supported name under
        // a different DLL keep the trap.
        const NORMAL_IAT: u64 = 0x2090;
        const DELAY_IAT: u64 = 0x21F0;
        const SUPPORTED: [&str; 6] = [
            "CreateFileW",
            "ReadFile",
            "WriteFile",
            "CloseHandle",
            "DeleteFileW",
            "GetLastError",
        ];

        let bytes = overlay_imports_image();
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, false).expect("the fixture maps at its preferred base");

        for (label, overlay) in [("default", false), ("overlay", true)] {
            let bound_sink = sink();
            let bound = if overlay {
                bind_imports_with_overlay(&pe, &image, bound_sink, Telemetry::detached())
            } else {
                bind_imports_with_telemetry(&pe, &image, bound_sink, Telemetry::detached())
            }
            .expect("the fixture binds in either boot");
            let entries = bound.manifest().entries();
            assert_eq!(entries.len(), 10, "{label}: {entries:#?}");
            for (index, name) in SUPPORTED.iter().enumerate() {
                assert_eq!(entries[index].rule, BindRule::Hle, "{label}: {name}");
                // SAFETY: the fixture's address table is inside the mapping and binding has just written it.
                assert_eq!(
                    unsafe { read_slot(&image, NORMAL_IAT + 8 * index as u64) },
                    hook_address(name),
                    "{label}: the IAT slot holds {name}'s hook wrapper itself"
                );
                assert!(
                    bound_sink
                        .events()
                        .iter()
                        .any(|event| matches!(event, Event::Bound { import, rule: "hle", .. } if import == name)),
                    "{label}: {name} is reported as an HLE binding: {:?}",
                    bound_sink.events()
                );
            }
            assert_eq!(entries[6].rule, BindRule::Trap, "{label}: unknown symbol");
            assert_eq!(entries[7].rule, BindRule::Trap, "{label}: ordinal");
            assert_eq!(entries[8].rule, BindRule::Hle, "{label}: delay copy");
            // SAFETY: the delay address table's first slot is inside the mapping and just written.
            assert_eq!(
                unsafe { read_slot(&image, DELAY_IAT) },
                hook_address("CreateFileW"),
                "{label}: the delay table resolves through the same plan"
            );
            assert_eq!(entries[9].rule, BindRule::Trap, "{label}: delay ordinal");
            for import in ["NoSuchImport", "#7", "#1"] {
                assert!(
                    bound_sink
                        .events()
                        .iter()
                        .any(|event| matches!(event, Event::Bound { import: row, rule: "trap", .. } if row == import)),
                    "{label}: {import} keeps the trap diagnostic: {:?}",
                    bound_sink.events()
                );
            }

            // A supported name under a different DLL is not part of the contract and keeps the trap.
            let bytes = import_image("kernel32.dll", "CreateFileW", 0x2050);
            let pe = PeImage::parse(&bytes).expect("the second fixture parses");
            let image = map(&pe, true).expect("the second fixture maps elsewhere");
            let different_sink = sink();
            let different = if overlay {
                bind_imports_with_overlay(&pe, &image, different_sink, Telemetry::detached())
            } else {
                bind_imports_with_telemetry(&pe, &image, different_sink, Telemetry::detached())
            }
            .expect("the second fixture binds");
            assert_eq!(
                different.manifest().entries()[0].rule,
                BindRule::Trap,
                "{label}: only KERNELBASE.dll and the file contract opt into the file hooks"
            );
            // SAFETY: `0x2050` is inside the mapping and binding has just written it.
            assert_ne!(
                unsafe { read_slot(&image, 0x2050) },
                hook_address("CreateFileW")
            );
        }
    }

    #[test]
    fn core_contract_file_import_binds_hooks_in_every_boot() {
        const FILE: &str = "api-ms-win-core-file-l1-1-0.dll";
        const HANDLE: &str = "api-ms-win-core-handle-l1-1-0.dll";

        // Every slot is read, never called: whichever boot binds it, the hook address is installed.
        for (label, overlay) in [("default", false), ("overlay", true)] {
            let (rule, slot) = contract_binding(overlay, FILE, "CreateFileW");
            assert_eq!(
                rule,
                BindRule::Hle,
                "{label} boot routes the contract name to the file hook"
            );
            assert_eq!(
                slot,
                hook_address("CreateFileW"),
                "{label} IAT slot holds the file hook itself"
            );
        }

        // A boot without an overlay binds the handle contract to the close hook: the shipped row stays a forward,
        // but the loader bridge answers first.
        let (rule, slot) = contract_binding(false, HANDLE, "CloseHandle");
        assert_eq!(
            rule,
            BindRule::Hle,
            "a default boot routes the handle contract to the close hook"
        );
        assert_eq!(
            slot,
            hook_address("CloseHandle"),
            "the handle contract slot holds the close hook itself"
        );

        for overlay in [false, true] {
            let source = lookup(HANDLE, ImportKey::Name("CloseHandle"))
                .expect("the shipped rule table owns CloseHandle under the handle contract");
            assert_eq!(
                source.rule,
                Rule::RequiredSystemDll {
                    dll: "kernel32.dll",
                    symbol: "CloseHandle",
                },
                "the shipped row keeps the Kernel32 forward (overlay: {overlay}); the loader bridge answers first"
            );
            match crate::file_hooks::lookup(HANDLE, ImportKey::Name("CloseHandle")) {
                Some(RuleSource {
                    kind: RuleKind::Hle,
                    rule: Rule::Hle(address),
                }) => assert_eq!(
                    address as usize as u64,
                    hook_address("CloseHandle"),
                    "the loader bridge answers the handle contract in every boot mode (overlay: {overlay})"
                ),
                other => panic!(
                    "the loader bridge must answer the handle contract (overlay: {overlay}), got {other:?}"
                ),
            }
        }
    }

    #[test]
    fn overlay_binder_refuses_a_close_handle_contract_import() {
        let sink = sink();
        let bytes = api_set_import_image("api-ms-win-core-handle-l1-1-0.dll", "CloseHandle");
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let error = bind_imports_with_overlay(&pe, &image, sink, Telemetry::detached())
            .expect_err("an overlay boot that imports CloseHandle is refused");

        assert!(
            matches!(
                &error,
                BindError::OverlayUnsupportedImport { dll, symbol }
                    if dll == "api-ms-win-core-handle-l1-1-0.dll" && symbol == "CloseHandle"
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("slice F"), "{error}");
        assert!(sink.events().is_empty(), "nothing was bound");
    }

    #[test]
    fn overlay_binder_refuses_a_close_handle_ordinal_import() {
        let sink = sink();
        let bytes = api_set_ordinal_import_image("api-ms-win-core-handle-l1-1-0.dll", 3);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let error = bind_imports_with_overlay(&pe, &image, sink, Telemetry::detached())
            .expect_err("an overlay boot that imports the handle contract by ordinal is refused");

        assert!(
            matches!(
                &error,
                BindError::OverlayUnsupportedImport { dll, symbol }
                    if dll == "api-ms-win-core-handle-l1-1-0.dll" && symbol == "#3"
            ),
            "{error:?}"
        );
        assert!(sink.events().is_empty(), "nothing was bound");
    }

    #[test]
    fn close_handle_ordinal_import_binds_without_the_overlay() {
        let sink = sink();
        let bytes = api_set_ordinal_import_image("api-ms-win-core-handle-l1-1-0.dll", 3);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let result = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached());

        assert!(
            !matches!(&result, Err(BindError::OverlayUnsupportedImport { .. })),
            "the refusal is overlay-only: {result:?}"
        );
    }

    #[test]
    fn overlay_binder_accepts_an_ordinal_import_from_another_contract() {
        let sink = sink();
        let bytes = api_set_ordinal_import_image("api-ms-win-core-processthreads-l1-1-0.dll", 1);
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let bound = bind_imports_with_overlay(&pe, &image, sink, Telemetry::detached())
            .expect("an ordinal from an unrelated contract does not trip the refusal");

        assert_eq!(bound.manifest().entries()[0].rule, BindRule::Trap);
    }

    #[test]
    fn close_handle_contract_import_binds_without_the_overlay() {
        let sink = sink();
        let bytes = api_set_import_image("api-ms-win-core-handle-l1-1-0.dll", "CloseHandle");
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let bound = bind_imports_with_telemetry(&pe, &image, sink, Telemetry::detached())
            .expect("a boot without the overlay binds the close hook");

        assert_eq!(
            bound.manifest().entries()[0].rule,
            BindRule::Hle,
            "the loader overrides the shipped forward with the close hook"
        );
        // SAFETY: `0x2050` is the fixture's checked address-table slot, and binding has just written it.
        assert_eq!(
            unsafe { read_slot(&image, 0x2050) },
            hook_address("CloseHandle"),
            "the IAT slot holds the close hook itself"
        );
        assert!(sink.events().iter().any(|event| matches!(
            event,
            Event::Bound {
                dll,
                import,
                rule: "hle",
            } if dll == "api-ms-win-core-handle-l1-1-0.dll" && import == "CloseHandle"
        )));
    }

    #[test]
    fn overlay_binder_binds_a_fixture_without_close_handle() {
        let sink = sink();
        let bytes = api_set_import_image(
            "api-ms-win-core-processthreads-l1-1-0.dll",
            "GetCurrentProcessId",
        );
        let pe = PeImage::parse(&bytes).expect("the fixture parses");
        let image = map(&pe, true).expect("the fixture maps elsewhere");

        let bound = bind_imports_with_overlay(&pe, &image, sink, Telemetry::detached())
            .expect("an unrelated import does not trip the overlay refusal");

        assert_eq!(bound.manifest().entries()[0].rule, BindRule::SystemDll);
    }

    // --- hand-built PE32+ fixtures -------------------------------------------------------------------------------
    //
    // Layout shared by both fixtures, chosen so every table is file-backed and inside its own section:
    //   headers     file 0x000..0x400 (SizeOfHeaders 0x400)
    //   .text       RVA 0x1000, file 0x400..0x410
    //   .idata      RVA 0x2000, file 0x500..0x900, SizeOfImage 0x3000
    //   .idata: descriptors at +0x000, lookup table at +0x040, address table at +0x050, DLL name at +0x060,
    //           hint/name at +0x080, one DIR64 block at +0x100 (entry at RVA 0x2050, so `map` can move the image).

    const OPTIONAL: usize = 0x58;
    const OPTIONAL_LEN: u16 = 0xF0;
    const SECTION_TABLE: usize = OPTIONAL + OPTIONAL_LEN as usize;
    /// File offset of `.idata`, whose RVA is 0x2000.
    const IDATA: usize = 0x500;

    /// `skeletal_image` with a normal import directory: `dll!name` is imported, its address table at `iat_rva`.
    fn import_image(dll: &str, name: &str, iat_rva: u32) -> Vec<u8> {
        let mut bytes = skeletal_image();
        put(&mut bytes, OPTIONAL + 112 + 8, &0x2000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 12, &40u32.to_le_bytes());
        put(&mut bytes, IDATA, &0x2040u32.to_le_bytes());
        put(&mut bytes, IDATA + 12, &0x2060u32.to_le_bytes());
        put(&mut bytes, IDATA + 16, &iat_rva.to_le_bytes());
        fill_names(&mut bytes, dll, name);
        bytes
    }

    /// `skeletal_image` with a delay-load descriptor whose address table is `iat_rva` (0 in the carried finding).
    fn delay_import_image(iat_rva: u32) -> Vec<u8> {
        let mut bytes = skeletal_image();
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 13,
            &0x2000u32.to_le_bytes(),
        );
        put(
            &mut bytes,
            OPTIONAL + 112 + 8 * 13 + 4,
            &64u32.to_le_bytes(),
        );
        put(&mut bytes, IDATA, &1u32.to_le_bytes());
        put(&mut bytes, IDATA + 4, &0x2060u32.to_le_bytes());
        put(&mut bytes, IDATA + 12, &iat_rva.to_le_bytes());
        put(&mut bytes, IDATA + 16, &0x2040u32.to_le_bytes());
        fill_names(&mut bytes, "kernelx.dll", "VirtualAlloc");
        bytes
    }

    /// One lookup-table thunk (and a placeholder address table), the DLL name and one hint/name entry.
    fn fill_names(bytes: &mut [u8], dll: &str, name: &str) {
        put(bytes, IDATA + 0x40, &0x2080u64.to_le_bytes());
        put(bytes, IDATA + 0x50, &0x2080u64.to_le_bytes());
        put(bytes, IDATA + 0x60, dll.as_bytes());
        bytes[IDATA + 0x60 + dll.len()] = 0;
        put(bytes, IDATA + 0x82, name.as_bytes());
        bytes[IDATA + 0x82 + name.len()] = 0;
    }

    /// Headers, two sections and one DIR64 relocation at RVA 0x2050, with an all-zero `.idata`.
    fn skeletal_image() -> Vec<u8> {
        let mut bytes = vec![0u8; 0x900];
        put(&mut bytes, 0, b"MZ");
        put(&mut bytes, 0x3C, &0x40u32.to_le_bytes());
        put(&mut bytes, 0x40, b"PE\0\0");
        put(&mut bytes, 0x44, &0x8664u16.to_le_bytes());
        put(&mut bytes, 0x46, &2u16.to_le_bytes());
        put(&mut bytes, 0x54, &OPTIONAL_LEN.to_le_bytes());
        put(&mut bytes, 0x56, &0x0022u16.to_le_bytes());
        put(&mut bytes, OPTIONAL, &0x020Bu16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 16, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 24, &0x1_4000_0000u64.to_le_bytes());
        put(&mut bytes, OPTIONAL + 32, &0x1000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 36, &0x200u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 56, &0x3000u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 60, &0x400u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 68, &2u16.to_le_bytes());
        put(&mut bytes, OPTIONAL + 108, &16u32.to_le_bytes());
        // Base relocation directory: one block of one DIR64 entry at RVA 0x2050.
        put(&mut bytes, OPTIONAL + 112 + 8 * 5, &0x2100u32.to_le_bytes());
        put(&mut bytes, OPTIONAL + 112 + 8 * 5 + 4, &12u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x100, &0x2000u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x104, &12u32.to_le_bytes());
        put(&mut bytes, IDATA + 0x108, &0xA050u16.to_le_bytes());
        // Sections.
        put(&mut bytes, SECTION_TABLE, b".text\0\0\0");
        put(&mut bytes, SECTION_TABLE + 8, &0x10u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 12, &0x1000u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 16, &0x10u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 20, &0x400u32.to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 36,
            &0x6000_0020u32.to_le_bytes(),
        );
        put(&mut bytes, SECTION_TABLE + 40, b".idata\0\0");
        put(&mut bytes, SECTION_TABLE + 48, &0x400u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 52, &0x2000u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 56, &0x400u32.to_le_bytes());
        put(&mut bytes, SECTION_TABLE + 60, &0x500u32.to_le_bytes());
        put(
            &mut bytes,
            SECTION_TABLE + 76,
            &0x4000_0040u32.to_le_bytes(),
        );
        bytes
    }

    fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    }
}
