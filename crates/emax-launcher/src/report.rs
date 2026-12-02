//! The `report.json` schema, `schema_version` 2.
//!
//! Field order is part of the schema. Addresses, RVAs, `machine`, `subsystem`, PE and DLL characteristics, section
//! `characteristics`, guard flags and TLS characteristics are hex strings; sizes and counts are numbers.
//! `relocations.entries` counts real base-relocation entries; type-0 (`IMAGE_REL_BASED_ABSOLUTE`) padding entries are
//! excluded. An accessor that fails serialises as `{"error": "..."}` in its own field, and the image's other fields are
//! still reported. Only a failure to parse the headers makes the whole image `"result": "error"`.
//!
//! A VA the image's own headers name (TLS template, index and callbacks; load-config pointers) is reported as an RVA
//! when the validated layout places it inside the image, and as `{"va": "..."}` when it lies outside it.
//!
//! `loader_readiness` is static eligibility only. It replays the checks `emax-loader`'s boot makes from the image bytes,
//! in the same order, before it needs the address space: the fixed 64 KiB prefix's parse and its agreement with the
//! complete file, the shared layout, the load config's supported baseline, the relocation walk, the IAT and combined
//! import-row checks, the TLS block cap and index/callback placement, the unwind metadata and the entry point.
//! Reserving and committing the range, resolving system exports, protecting sections, registering the unwind table and
//! loading the TLS carrier remain for the boot itself. A directory error is an error on its own field; when the loader
//! consumes that directory, the same failure is also a typed readiness blocker whose category never depends on the
//! parse text.
//!
//! Only image-named links (`.exe`/`.dll`) are listed; other links are skipped silently, and no link is ever followed.

use emax_loader::events::MAX_IMPORT_ROWS;
use emax_pe::{
    DirectoryIndex, Exports, Headers, ImageLayout, ImportEntry, ImportModule, LoadConfig,
    MAX_PREFIX_BYTES, MAX_TLS_BLOCK_BYTES, PeError, PeImage, PePrefix, RelocSummary, Relocation,
    RuntimeFunctionTable, Rva, Section, TitleVa, TlsInfo, UnsupportedLoadConfig,
};
use serde::Serialize;

pub const SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub images: Vec<ImageReport>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "result", rename_all = "lowercase")]
pub enum ImageReport {
    Ok(Box<ImageOk>),
    Error(ImageError),
}

#[derive(Debug, Serialize)]
pub struct ImageError {
    pub path: String,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct ImageOk {
    pub path: String,
    pub machine: String,
    pub characteristics: String,
    pub dll_characteristics: String,
    pub image_base: String,
    pub entry_rva: String,
    pub subsystem: String,
    pub layout: Outcome<LayoutReport>,
    pub sections: Vec<SectionReport>,
    pub imports: Outcome<Vec<ModuleReport>>,
    pub delay_imports: Outcome<Vec<ModuleReport>>,
    pub exports: Outcome<Option<ExportsReport>>,
    pub tls: Outcome<Option<TlsReport>>,
    pub relocations: Outcome<RelocationsReport>,
    pub exception_table: Outcome<Option<ExceptionTableReport>>,
    pub load_config: Outcome<Option<LoadConfigReport>>,
    pub loader_readiness: ReadinessReport,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Outcome<T> {
    Value(T),
    Error { error: String },
}

/// The validated image extent and the optional header's sizing: the values `boot` reserves and `CreateProcess` would
/// otherwise decide.
#[derive(Debug, Serialize)]
pub struct LayoutReport {
    pub preferred_base: String,
    pub image_size: u32,
    pub headers_size: u32,
    pub section_alignment: u32,
    pub file_alignment: u32,
    pub stack_reserve: u64,
    pub stack_commit: u64,
    pub heap_reserve: u64,
    pub heap_commit: u64,
}

#[derive(Debug, Serialize)]
pub struct SectionReport {
    pub name: String,
    pub rva: String,
    pub virtual_size: u32,
    pub raw_size: u32,
    pub characteristics: String,
}

#[derive(Debug, Serialize)]
pub struct ModuleReport {
    pub dll: String,
    /// The module's import address table: entry `i` of `entries` is the eight-byte slot at `iat_rva + 8 * i`.
    pub iat_rva: String,
    pub entries: Vec<EntryReport>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum EntryReport {
    ByName { name: String, hint: u16 },
    ByOrdinal { ordinal: u16 },
}

#[derive(Debug, Serialize)]
pub struct ExportsReport {
    pub count: u32,
    pub names: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct TlsReport {
    pub template: String,
    pub template_size: u32,
    pub zero_fill: u32,
    pub alignment: u32,
    /// `IMAGE_TLS_DIRECTORY64::Characteristics`, the raw dword the alignment is decoded from.
    pub characteristics: Option<String>,
    pub index: VaReport,
    pub callbacks: Vec<VaReport>,
}

#[derive(Debug, Serialize)]
pub struct RelocationsReport {
    pub blocks: u32,
    pub entries: u32,
    pub dir64: u32,
}

/// The validated x64 unwind table, summarised: its RVA, its runtime-function count and whether the image's entry point
/// lies inside one of the functions' ranges.
#[derive(Debug, Serialize)]
pub struct ExceptionTableReport {
    pub rva: String,
    pub functions: u32,
    pub entry_covered: bool,
}

/// The load config's fields that the declared size includes; a field the table does not reach is `null`, never a guess.
#[derive(Debug, Serialize)]
pub struct LoadConfigReport {
    pub rva: String,
    pub size: u32,
    pub security_cookie: Option<VaReport>,
    pub security_cookie_backed: bool,
    pub se_handler_table: Option<VaReport>,
    pub se_handler_count: Option<u64>,
    pub guard_flags: Option<String>,
    pub guard_cf_check_function_pointer: Option<VaReport>,
    pub guard_cf_dispatch_function_pointer: Option<VaReport>,
    pub guard_cf_function_table: Option<VaReport>,
    pub guard_cf_function_count: Option<u64>,
    pub guard_address_taken_iat_entry_table: Option<VaReport>,
    pub guard_address_taken_iat_entry_count: Option<u64>,
    pub guard_long_jump_target_table: Option<VaReport>,
    pub guard_long_jump_target_count: Option<u64>,
    pub dynamic_value_reloc_table: Option<VaReport>,
    pub dynamic_value_reloc_table_offset: Option<u32>,
    pub dynamic_value_reloc_table_section: Option<u16>,
    pub chpe_metadata_pointer: Option<VaReport>,
    pub guard_rf_failure_routine: Option<VaReport>,
    pub guard_rf_failure_routine_function_pointer: Option<VaReport>,
    pub guard_rf_verify_stack_pointer_function_pointer: Option<VaReport>,
    pub guard_eh_continuation_table: Option<VaReport>,
    pub guard_eh_continuation_count: Option<u64>,
    pub guard_xfg_check_function_pointer: Option<VaReport>,
    pub guard_xfg_dispatch_function_pointer: Option<VaReport>,
    pub guard_xfg_table_dispatch_function_pointer: Option<VaReport>,
    pub cast_guard_os_determined_failure_mode: Option<VaReport>,
    pub guard_memcpy_function_pointer: Option<VaReport>,
}

/// A VA from the image's own headers: relative to the preferred base when the validated layout places it inside the
/// image, otherwise the raw address the header names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum VaReport {
    Rva(String),
    Outside { va: String },
}

/// What `boot` would decide from the image bytes alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReadinessReport {
    /// Every static check passed. The address-space steps (reservation, commit, binding to real exports, protection,
    /// unwind registration, the TLS carrier) stay unverified until a boot attempts them.
    StaticEligible,
    /// At least one static check failed, so a boot would refuse the image before any title code ran.
    Blocked { blockers: Vec<ReadinessBlocker> },
}

/// Which prerequisite a static check failed on. The tokens are stable; the raw parse text stays on the directory's own
/// field, never in the category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "category", rename_all = "snake_case")]
pub enum ReadinessBlocker {
    /// The fixed 64 KiB prefix a boot reads before it reserves anything does not hold the headers and section table, or
    /// disagrees with the complete file this report describes.
    Prefix,
    /// The shared layout (image extent, headers and page-rounded section spans) is invalid.
    Layout,
    /// The load config does not parse, or asks for a feature the loader does not support.
    LoadConfig {
        #[serde(skip_serializing_if = "Option::is_none")]
        feature: Option<LoadConfigFeature>,
    },
    /// The relocation directory, an entry's kind, or a `DIR64` slot's span is unusable.
    Relocations,
    /// An import table does not parse, an address table leaves the image, or the combined rows exceed the binder's cap.
    Imports,
    /// The TLS directory does not parse.
    Tls,
    /// The TLS template plus zero fill is not representable or exceeds the per-thread block cap.
    TlsBlock,
    /// The TLS index slot is absent or outside the image.
    TlsIndex,
    /// A TLS callback is outside the image or not executable.
    TlsCallback,
    /// The exception directory's runtime-function or unwind metadata is unusable.
    Unwind,
    /// The entry point is not inside an executable section.
    EntryPoint,
}

/// The typed reason a structurally valid load config is unsupported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "feature", rename_all = "snake_case")]
pub enum LoadConfigFeature {
    /// `GuardFlags` is non-zero: CFG, RF, XFG, retpoline, cast guard or a related guarded feature.
    GuardFlags { flags: u32 },
    /// A guard table, handler pointer or handler count is named.
    GuardTable { field: &'static str },
    /// The image uses dynamic value relocations.
    DynamicRelocations,
    /// The image requires hybrid-machine (CHPE) loader metadata.
    HybridMachine,
    /// The security cookie VA is not backed by eight bytes of a mapped section.
    SecurityCookieUnbacked { va: String },
}

impl ImageReport {
    pub fn path(&self) -> &str {
        match self {
            Self::Ok(image) => &image.path,
            Self::Error(error) => &error.path,
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::Ok(image) => image.summary(),
            Self::Error(error) => format!("{}: error: {}", error.path, error.message),
        }
    }
}

impl<T> Outcome<T> {
    fn value(&self) -> Option<&T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Error { .. } => None,
        }
    }
}

impl ImageOk {
    fn summary(&self) -> String {
        let imports = self
            .imports
            .value()
            .map_or_else(|| "?".to_string(), |modules| modules.len().to_string());
        let mut line = format!(
            "{}: ok, {} sections, {} import modules",
            self.path,
            self.sections.len(),
            imports
        );
        let failed: Vec<&str> = [
            ("layout", self.layout.value().is_none()),
            ("imports", self.imports.value().is_none()),
            ("delay_imports", self.delay_imports.value().is_none()),
            ("exports", self.exports.value().is_none()),
            ("tls", self.tls.value().is_none()),
            ("relocations", self.relocations.value().is_none()),
            ("exception_table", self.exception_table.value().is_none()),
            ("load_config", self.load_config.value().is_none()),
        ]
        .into_iter()
        .filter_map(|(name, failed)| failed.then_some(name))
        .collect();
        if !failed.is_empty() {
            line.push_str(&format!(", failed: {}", failed.join(", ")));
        }
        line
    }
}

/// The directory parsers' results, run once so the report's fields and the readiness verdict cannot disagree.
struct Parsed {
    layout: Result<ImageLayout, PeError>,
    load_config: Result<Option<LoadConfig>, PeError>,
    imports: Result<Vec<ImportModule>, PeError>,
    delay_imports: Result<Vec<ImportModule>, PeError>,
    tls: Result<Option<TlsInfo>, PeError>,
    relocations: Result<RelocSummary, PeError>,
    relocation_entries: Result<Vec<Relocation>, PeError>,
    exception_table: Result<Option<RuntimeFunctionTable>, PeError>,
}

impl Parsed {
    fn of(image: &PeImage<'_>) -> Self {
        Self {
            layout: image.layout(),
            load_config: image.load_config(),
            imports: image.imports(),
            delay_imports: image.delay_imports(),
            tls: image.tls(),
            relocations: image.relocations(),
            relocation_entries: image.relocation_entries(),
            exception_table: image.exception_table(),
        }
    }
}

pub fn describe(path: String, image: &PeImage<'_>) -> ImageOk {
    let headers = image.headers();
    let parsed = Parsed::of(image);
    let layout = parsed.layout.as_ref().ok().cloned();
    let readiness = readiness(&parsed, layout.as_ref(), image);
    ImageOk {
        path,
        machine: format!("{:#06x}", headers.machine),
        characteristics: format!("{:#06x}", headers.characteristics),
        dll_characteristics: format!("{:#06x}", headers.dll_characteristics),
        image_base: format!("{:#018x}", headers.preferred_base.get()),
        entry_rva: hex_rva(headers.entry_rva),
        subsystem: format!("{:#06x}", headers.subsystem),
        layout: outcome(parsed.layout, |layout| layout_report(&layout, headers)),
        sections: image.sections().iter().map(section_report).collect(),
        imports: outcome(parsed.imports, module_reports),
        delay_imports: outcome(parsed.delay_imports, module_reports),
        exports: outcome(image.exports(), |exports| exports.map(exports_report)),
        tls: outcome(parsed.tls, |tls| {
            tls.map(|tls| tls_report(image, tls, layout.as_ref()))
        }),
        relocations: outcome(parsed.relocations, relocations_report),
        exception_table: outcome(parsed.exception_table, |table| {
            table.map(|table| exception_table_report(&table, headers.entry_rva))
        }),
        load_config: outcome(parsed.load_config, |config| {
            config.map(|config| load_config_report(&config, layout.as_ref()))
        }),
        loader_readiness: readiness,
    }
}

fn outcome<T, U>(result: Result<T, PeError>, map: impl FnOnce(T) -> U) -> Outcome<U> {
    match result {
        Ok(value) => Outcome::Value(map(value)),
        Err(err) => Outcome::Error {
            error: err.to_string(),
        },
    }
}

fn hex_rva(rva: Rva) -> String {
    format!("{:#010x}", rva.0)
}

fn va_report(va: TitleVa, layout: Option<&ImageLayout>) -> VaReport {
    let inside = layout.and_then(|layout| {
        let offset = va.get().checked_sub(layout.preferred_base.get())?;
        let rva = u32::try_from(offset).ok()?;
        (rva < layout.image_len).then_some(Rva(rva))
    });
    match inside {
        Some(rva) => VaReport::Rva(hex_rva(rva)),
        None => VaReport::Outside {
            va: format!("{:#018x}", va.get()),
        },
    }
}

fn layout_report(layout: &ImageLayout, headers: &Headers) -> LayoutReport {
    LayoutReport {
        preferred_base: format!("{:#018x}", layout.preferred_base.get()),
        image_size: layout.image_len,
        headers_size: layout.headers_len,
        section_alignment: headers.section_alignment,
        file_alignment: headers.file_alignment,
        stack_reserve: layout.stack_reserve,
        stack_commit: layout.stack_commit,
        heap_reserve: layout.heap_reserve,
        heap_commit: layout.heap_commit,
    }
}

fn section_report(section: &Section) -> SectionReport {
    SectionReport {
        name: section.name.clone(),
        rva: hex_rva(section.virtual_address),
        virtual_size: section.virtual_size,
        raw_size: section.raw_size,
        characteristics: format!("{:#010x}", section.characteristics),
    }
}

fn module_reports(modules: Vec<ImportModule>) -> Vec<ModuleReport> {
    modules
        .into_iter()
        .map(|module| ModuleReport {
            dll: module.dll,
            iat_rva: hex_rva(module.iat_rva),
            entries: module.entries.into_iter().map(entry_report).collect(),
        })
        .collect()
}

fn entry_report(entry: ImportEntry) -> EntryReport {
    match entry {
        ImportEntry::ByName { hint, name } => EntryReport::ByName { name, hint },
        ImportEntry::ByOrdinal(ordinal) => EntryReport::ByOrdinal { ordinal },
    }
}

fn exports_report(exports: Exports) -> ExportsReport {
    ExportsReport {
        count: exports.functions,
        names: exports.names,
    }
}

fn tls_report(image: &PeImage<'_>, tls: TlsInfo, layout: Option<&ImageLayout>) -> TlsReport {
    TlsReport {
        template: hex_rva(tls.template_rva),
        template_size: tls.template_raw_size,
        zero_fill: tls.zero_fill,
        alignment: tls.alignment,
        characteristics: tls_characteristics(image),
        index: va_report(tls.index_va, layout),
        callbacks: tls
            .callbacks
            .iter()
            .map(|&callback| va_report(callback, layout))
            .collect(),
    }
}

/// `IMAGE_TLS_DIRECTORY64::Characteristics`, the raw dword `emax-pe` decodes the alignment from.
fn tls_characteristics(image: &PeImage<'_>) -> Option<String> {
    const TLS_DIRECTORY_LEN: u32 = 40;
    const CHARACTERISTICS_AT: usize = 36;
    let directory = image.data_directory(DirectoryIndex::Tls)?;
    let offset = image.rva_to_offset(directory.rva, TLS_DIRECTORY_LEN)?;
    let bytes = image
        .bytes()
        .get(offset + CHARACTERISTICS_AT..offset + CHARACTERISTICS_AT + 4)?;
    let raw: [u8; 4] = bytes.try_into().ok()?;
    Some(format!("{:#010x}", u32::from_le_bytes(raw)))
}

fn relocations_report(relocations: RelocSummary) -> RelocationsReport {
    RelocationsReport {
        blocks: relocations.blocks,
        entries: relocations.entries,
        dir64: relocations.dir64,
    }
}

fn exception_table_report(table: &RuntimeFunctionTable, entry: Rva) -> ExceptionTableReport {
    ExceptionTableReport {
        rva: hex_rva(table.rva),
        functions: table.entries.len() as u32,
        entry_covered: table
            .entries
            .iter()
            .any(|function| function.begin <= entry && entry < function.end),
    }
}

fn load_config_report(config: &LoadConfig, layout: Option<&ImageLayout>) -> LoadConfigReport {
    let va = |value: Option<TitleVa>| value.map(|va| va_report(va, layout));
    LoadConfigReport {
        rva: hex_rva(config.rva),
        size: config.size,
        security_cookie: va(config.security_cookie),
        security_cookie_backed: config.security_cookie_backed,
        se_handler_table: va(config.se_handler_table),
        se_handler_count: config.se_handler_count,
        guard_flags: config.guard_flags.map(|flags| format!("{flags:#010x}")),
        guard_cf_check_function_pointer: va(config.guard_cf_check_function_pointer),
        guard_cf_dispatch_function_pointer: va(config.guard_cf_dispatch_function_pointer),
        guard_cf_function_table: va(config.guard_cf_function_table),
        guard_cf_function_count: config.guard_cf_function_count,
        guard_address_taken_iat_entry_table: va(config.guard_address_taken_iat_entry_table),
        guard_address_taken_iat_entry_count: config.guard_address_taken_iat_entry_count,
        guard_long_jump_target_table: va(config.guard_long_jump_target_table),
        guard_long_jump_target_count: config.guard_long_jump_target_count,
        dynamic_value_reloc_table: va(config.dynamic_value_reloc_table),
        dynamic_value_reloc_table_offset: config.dynamic_value_reloc_table_offset,
        dynamic_value_reloc_table_section: config.dynamic_value_reloc_table_section,
        chpe_metadata_pointer: va(config.chpe_metadata_pointer),
        guard_rf_failure_routine: va(config.guard_rf_failure_routine),
        guard_rf_failure_routine_function_pointer: va(
            config.guard_rf_failure_routine_function_pointer
        ),
        guard_rf_verify_stack_pointer_function_pointer: va(
            config.guard_rf_verify_stack_pointer_function_pointer
        ),
        guard_eh_continuation_table: va(config.guard_eh_continuation_table),
        guard_eh_continuation_count: config.guard_eh_continuation_count,
        guard_xfg_check_function_pointer: va(config.guard_xfg_check_function_pointer),
        guard_xfg_dispatch_function_pointer: va(config.guard_xfg_dispatch_function_pointer),
        guard_xfg_table_dispatch_function_pointer: va(
            config.guard_xfg_table_dispatch_function_pointer
        ),
        cast_guard_os_determined_failure_mode: va(config.cast_guard_os_determined_failure_mode),
        guard_memcpy_function_pointer: va(config.guard_memcpy_function_pointer),
    }
}

fn readiness(
    parsed: &Parsed,
    layout: Option<&ImageLayout>,
    image: &PeImage<'_>,
) -> ReadinessReport {
    let mut blockers = Vec::new();
    check_prefix(image, layout, &mut blockers);

    // Without a validated extent no later check has bounds; a boot stops at the prefix layout too.
    let Some(layout) = layout else {
        if !blockers.contains(&ReadinessBlocker::Layout) {
            blockers.push(ReadinessBlocker::Layout);
        }
        return ReadinessReport::Blocked { blockers };
    };
    let image_size = u64::from(layout.image_len);

    match &parsed.load_config {
        Ok(Some(config)) => {
            if let Err(feature) = config.boot_support(image) {
                blockers.push(ReadinessBlocker::LoadConfig {
                    feature: Some(load_config_feature(feature)),
                });
            }
        }
        Ok(None) => {}
        Err(_) => blockers.push(ReadinessBlocker::LoadConfig { feature: None }),
    }

    // The loader walks every relocation before it commits anything, and refuses a kind it cannot apply.
    let relocations_unusable = match &parsed.relocation_entries {
        Err(_) => true,
        Ok(entries) => entries.iter().any(|entry| match entry.kind {
            0 => false,
            10 => u64::from(entry.rva.0) + 8 > image_size,
            _ => true,
        }),
    };
    if relocations_unusable {
        blockers.push(ReadinessBlocker::Relocations);
    }

    // The binder lists both tables, caps their combined rows and checks every address-table span before writing one.
    match (&parsed.imports, &parsed.delay_imports) {
        (Ok(imports), Ok(delays)) => {
            let rows: usize = imports
                .iter()
                .chain(delays)
                .map(|module| module.entries.len())
                .sum();
            let headers_len =
                u64::from(image.headers().size_of_headers).min(u64::from(layout.image_len));
            let slots_usable = imports.iter().chain(delays).all(|module| {
                let start = u64::from(module.iat_rva.0);
                let end = start + 8 * module.entries.len() as u64;
                start != 0 && end <= image_size && (headers_len == 0 || start >= headers_len)
            });
            if rows > MAX_IMPORT_ROWS || !slots_usable {
                blockers.push(ReadinessBlocker::Imports);
            }
        }
        _ => blockers.push(ReadinessBlocker::Imports),
    }

    match &parsed.tls {
        Ok(Some(tls)) => {
            match tls.total_size() {
                Some(total) if total <= MAX_TLS_BLOCK_BYTES => {}
                // The cap and an unrepresentable sum are different refusals, but both are the block's size.
                Some(_) | None => blockers.push(ReadinessBlocker::TlsBlock),
            }
            let index_usable = tls.index_va.get() != 0
                && tls
                    .index_va
                    .get()
                    .checked_sub(layout.preferred_base.get())
                    .and_then(|offset| offset.checked_add(4))
                    .is_some_and(|end| end <= image_size);
            if !index_usable {
                blockers.push(ReadinessBlocker::TlsIndex);
            }
            if !tls
                .callbacks
                .iter()
                .all(|&callback| executable(image, callback, layout))
            {
                blockers.push(ReadinessBlocker::TlsCallback);
            }
        }
        Ok(None) => {}
        Err(_) => blockers.push(ReadinessBlocker::Tls),
    }

    if parsed.exception_table.is_err() {
        blockers.push(ReadinessBlocker::Unwind);
    }

    if !executable_at(image, image.headers().entry_rva.0) {
        blockers.push(ReadinessBlocker::EntryPoint);
    }

    if blockers.is_empty() {
        ReadinessReport::StaticEligible
    } else {
        ReadinessReport::Blocked { blockers }
    }
}

/// The directory entries a boot compares between its fixed prefix and the complete parse, in the same order.
const DIRECTORY_INDICES: [DirectoryIndex; 11] = [
    DirectoryIndex::Export,
    DirectoryIndex::Import,
    DirectoryIndex::Resource,
    DirectoryIndex::Exception,
    DirectoryIndex::Security,
    DirectoryIndex::BaseReloc,
    DirectoryIndex::Debug,
    DirectoryIndex::Tls,
    DirectoryIndex::LoadConfig,
    DirectoryIndex::Iat,
    DirectoryIndex::DelayImport,
];

/// Replays the two-phase boot's prefix checks: the fixed 64 KiB prefix parses and lays out on its own, and it agrees
/// with the complete file this report describes. A prefix that cannot hold the headers is
/// [`ReadinessBlocker::Prefix`]; a prefix layout failure is the same [`ReadinessBlocker::Layout`] the complete parse
/// reports.
fn check_prefix(
    image: &PeImage<'_>,
    layout: Option<&ImageLayout>,
    blockers: &mut Vec<ReadinessBlocker>,
) {
    let bytes = image.bytes();
    let prefix = match PePrefix::parse(&bytes[..bytes.len().min(MAX_PREFIX_BYTES)]) {
        Ok(prefix) => prefix,
        Err(_) => {
            blockers.push(ReadinessBlocker::Prefix);
            return;
        }
    };
    let prefix_layout = match prefix.layout() {
        Ok(prefix_layout) => prefix_layout,
        Err(_) => {
            blockers.push(ReadinessBlocker::Layout);
            return;
        }
    };
    // The prefix is the complete file's own first bytes, so this can only differ when the file changes between a boot's
    // two reads; a report made from one read still mirrors the comparison a boot refuses on.
    let agrees = prefix.headers() == image.headers()
        && prefix.sections() == image.sections()
        && DIRECTORY_INDICES
            .iter()
            .all(|&index| prefix.data_directory(index) == image.data_directory(index))
        && layout.is_none_or(|layout| *layout == prefix_layout);
    if !agrees {
        blockers.push(ReadinessBlocker::Prefix);
    }
}

/// True when `va` rebased by the layout names an executable section of the image.
fn executable(image: &PeImage<'_>, va: TitleVa, layout: &ImageLayout) -> bool {
    let Some(rva) = va.get().checked_sub(layout.preferred_base.get()) else {
        return false;
    };
    let Ok(rva) = u32::try_from(rva) else {
        return false;
    };
    rva < layout.image_len && executable_at(image, rva)
}

fn executable_at(image: &PeImage<'_>, rva: u32) -> bool {
    const MEM_EXECUTE: u32 = 0x2000_0000;
    let value = u64::from(rva);
    image.sections().iter().any(|section| {
        let start = u64::from(section.virtual_address.0);
        section.characteristics & MEM_EXECUTE != 0
            && value >= start
            && value < start + u64::from(section.virtual_span())
    })
}

fn load_config_feature(feature: UnsupportedLoadConfig) -> LoadConfigFeature {
    match feature {
        UnsupportedLoadConfig::GuardFlags { flags } => LoadConfigFeature::GuardFlags { flags },
        UnsupportedLoadConfig::GuardTable { what } => LoadConfigFeature::GuardTable { field: what },
        UnsupportedLoadConfig::DynamicRelocations => LoadConfigFeature::DynamicRelocations,
        UnsupportedLoadConfig::HybridMachine => LoadConfigFeature::HybridMachine,
        UnsupportedLoadConfig::SecurityCookieUnbacked { va } => {
            LoadConfigFeature::SecurityCookieUnbacked {
                va: format!("{va:#018x}"),
            }
        }
    }
}
