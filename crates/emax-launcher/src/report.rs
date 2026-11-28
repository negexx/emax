//! The `report.json` schema, `schema_version` 1.
//!
//! Field order is part of the schema. Addresses, RVAs, `machine`, `subsystem`
//! and section `characteristics` are hex strings. `relocations.entries` counts
//! real base-relocation entries; type-0 (`IMAGE_REL_BASED_ABSOLUTE`) padding
//! entries are excluded. An accessor that fails serialises as `{"error": "..."}`
//! in its own field, and the image's other fields are still reported. Only a
//! failure to parse the headers makes the whole image `"result": "error"`.
//!
//! Only image-named links (`.exe`/`.dll`) are listed; other links are skipped
//! silently, and no link is ever followed.

use emax_pe::{
    Exports, ImportEntry, ImportModule, PeError, PeImage, RelocSummary, Rva, Section, TlsInfo,
};
use serde::Serialize;

pub const SCHEMA_VERSION: u32 = 1;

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
    pub image_base: String,
    pub entry_rva: String,
    pub subsystem: String,
    pub sections: Vec<SectionReport>,
    pub imports: Outcome<Vec<ModuleReport>>,
    pub delay_imports: Outcome<Vec<ModuleReport>>,
    pub exports: Outcome<Option<ExportsReport>>,
    pub tls: Outcome<Option<TlsReport>>,
    pub relocations: Outcome<RelocationsReport>,
    pub exception_functions: Outcome<u32>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Outcome<T> {
    Value(T),
    Error { error: String },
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
    pub callbacks: usize,
    pub template_size: u32,
    pub zero_fill: u32,
    pub alignment: u32,
}

#[derive(Debug, Serialize)]
pub struct RelocationsReport {
    pub blocks: u32,
    pub entries: u32,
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
            ("imports", self.imports.value().is_none()),
            ("delay_imports", self.delay_imports.value().is_none()),
            ("exports", self.exports.value().is_none()),
            ("tls", self.tls.value().is_none()),
            ("relocations", self.relocations.value().is_none()),
            (
                "exception_functions",
                self.exception_functions.value().is_none(),
            ),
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

pub fn describe(path: String, image: &PeImage<'_>) -> ImageOk {
    let headers = image.headers();
    ImageOk {
        path,
        machine: format!("{:#06x}", headers.machine),
        image_base: format!("{:#018x}", headers.preferred_base.get()),
        entry_rva: hex_rva(headers.entry_rva),
        subsystem: format!("{:#06x}", headers.subsystem),
        sections: image.sections().iter().map(section_report).collect(),
        imports: outcome(image.imports(), module_reports),
        delay_imports: outcome(image.delay_imports(), module_reports),
        exports: outcome(image.exports(), |exports| exports.map(exports_report)),
        tls: outcome(image.tls(), |tls| tls.map(tls_report)),
        relocations: outcome(image.relocations(), relocations_report),
        exception_functions: outcome(image.exception_summary(), |summary| summary.functions),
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

fn tls_report(tls: TlsInfo) -> TlsReport {
    TlsReport {
        callbacks: tls.callbacks.len(),
        template_size: tls.template_raw_size,
        zero_fill: tls.zero_fill,
        alignment: tls.alignment,
    }
}

fn relocations_report(relocations: RelocSummary) -> RelocationsReport {
    RelocationsReport {
        blocks: relocations.blocks,
        entries: relocations.entries,
    }
}
