//! `emax-launcher census`: one root image's import table resolved through the shipped default rule table.
//!
//! The census is a read-only rehearsal of a default boot: [`census_image`] reads one image up to
//! [`emax_pe::MAX_IMAGE_BYTES`], lists its normal and delay-import tables, and asks
//! [`emax_loader::bind::classify_default_import`] for each row's rule. The rows keep the binder's order and ids, so a
//! census report can be compared with a run report row by row. The detail listing carries DLL and import strings and is
//! therefore a local file; the summary and [`Census::line`] carry only fixed labels and numbers.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::mem::size_of;
use std::path::Path;

use emax_loader::BindError;
use emax_loader::bind::classify_default_import;
use emax_loader::events::{BindRule, MAX_BIND_RETAINED_BYTES, MAX_IMPORT_ROWS};
use emax_pe::{ImportEntry, ImportModule, MAX_IMAGE_BYTES, PeImage};
use serde::Serialize;

use crate::summary::ModuleBucket;

/// The census report's own schema version.
pub const CENSUS_SCHEMA_VERSION: u32 = 1;

/// The exact name of the local detail listing, which is the only census output that carries DLL and import strings.
pub const CENSUS_DETAIL_FILE_NAME: &str = "census-detail.json";

/// One import row, in the binder's order: the normal table's rows first, then the delay table's, zero-based.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CensusRow {
    pub id: u32,
    pub dll: String,
    pub import: String,
    #[serde(serialize_with = "serialize_rule")]
    pub rule: BindRule,
    pub family: ModuleBucket,
    pub delay: bool,
}

/// The census's rows, ordered and numbered as a default boot would bind them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Census {
    rows: Vec<CensusRow>,
}

/// Import counts per fixed bind rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RuleTally {
    pub hle: u64,
    pub system_dll: u64,
    pub stub: u64,
    pub passthrough_unavailable: u64,
    pub trap: u64,
}

impl RuleTally {
    fn add(&mut self, rule: BindRule) -> Result<(), CensusError> {
        let count = match rule {
            BindRule::Hle => &mut self.hle,
            BindRule::SystemDll => &mut self.system_dll,
            BindRule::Stub => &mut self.stub,
            BindRule::PassthroughUnavailable => &mut self.passthrough_unavailable,
            BindRule::Trap => &mut self.trap,
        };
        *count = count.checked_add(1).ok_or(CensusError::Overflow)?;
        Ok(())
    }
}

/// Import counts for one fixed module bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct FamilyTally {
    pub imports: u64,
    #[serde(flatten)]
    pub rules: RuleTally,
}

/// Import counts per fixed module bucket, in [`ModuleBucket::ALL`] order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FamilyTallies([FamilyTally; ModuleBucket::ALL.len()]);

impl FamilyTallies {
    fn get_mut(&mut self, bucket: ModuleBucket) -> &mut FamilyTally {
        &mut self.0[bucket_index(bucket)]
    }

    #[cfg(test)]
    fn get(&self, bucket: ModuleBucket) -> &FamilyTally {
        &self.0[bucket_index(bucket)]
    }
}

impl Serialize for FamilyTallies {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(Some(ModuleBucket::ALL.len()))?;
        for (bucket, tally) in ModuleBucket::ALL.iter().zip(&self.0) {
            map.serialize_entry(bucket.as_str(), tally)?;
        }
        map.end()
    }
}

/// The bucket's index in [`ModuleBucket::ALL`].
const fn bucket_index(bucket: ModuleBucket) -> usize {
    match bucket {
        ModuleBucket::Kernel32 => 0,
        ModuleBucket::KernelBase => 1,
        ModuleBucket::KernelX => 2,
        ModuleBucket::XGameRuntime => 3,
        ModuleBucket::D3d12X => 4,
        ModuleBucket::D3d12Xs => 5,
        ModuleBucket::XAudio2_9 => 6,
        ModuleBucket::ApiSetCore => 7,
        ModuleBucket::ApiSetCrt => 8,
        ModuleBucket::ApiSetOther => 9,
        ModuleBucket::ExtMs => 10,
        ModuleBucket::D3d12Other => 11,
        ModuleBucket::MsvcRuntime => 12,
        ModuleBucket::Other => 13,
    }
}

/// The bounded, shareable census summary: fixed labels and numbers only, never a row's DLL or import name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CensusSummary {
    /// [`CENSUS_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The rule table the census used; always `"default"`.
    pub binding: &'static str,
    /// Normal and delay rows combined.
    pub import_count: u64,
    /// The delay-import subset of [`CensusSummary::import_count`].
    pub delay_import_count: u64,
    /// Import counts per fixed bind rule.
    pub rules: RuleTally,
    /// Import counts per fixed module bucket.
    pub families: FamilyTallies,
}

/// The local detail listing: the same rows, names included, for diagnosis on this machine only.
#[derive(Debug, Clone, Serialize)]
pub struct CensusDetail<'a> {
    /// [`CENSUS_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Always `true`: this listing carries row text and must not leave the machine.
    pub local_only: bool,
    pub rows: &'a [CensusRow],
}

/// Why a root image could not be censused. Every payload is a fixed token, a number or an OS error: row text is never
/// carried into a diagnostic, including through a classifier failure, whose source stays available for local
/// diagnosis.
#[derive(Debug)]
pub enum CensusError {
    /// Reading the root image failed.
    Read(io::Error),
    /// The root image crossed [`emax_pe::MAX_IMAGE_BYTES`].
    TooLarge { limit: u64 },
    /// The image or one of its import tables does not parse.
    Parse(emax_pe::PeError),
    /// The shipped rule table could not classify one import.
    Classify(BindError),
    /// The normal and delay rows together exceed [`MAX_IMPORT_ROWS`], as the binder's own check refuses them.
    TooManyImports { count: usize, limit: usize },
    /// The metadata the census would retain is over its byte cap. Nothing was cloned or classified.
    MetadataOverBudget { limit: usize },
    /// Aggregating a count left the `u64` range.
    Overflow,
}

impl fmt::Display for CensusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(source) => write!(f, "cannot read the root image: {source}"),
            Self::TooLarge { limit } => {
                write!(f, "the root image is over its {limit}-byte cap")
            }
            Self::Parse(error) => write!(f, "cannot parse the root image: {error}"),
            Self::Classify(_) => {
                f.write_str("cannot classify an import with the shipped rule table")
            }
            Self::TooManyImports { count, limit } => write!(
                f,
                "the image has {count} import rows, over the {limit} row cap"
            ),
            Self::MetadataOverBudget { limit } => {
                write!(f, "the census metadata is over its {limit}-byte cap")
            }
            Self::Overflow => f.write_str("a census count left the u64 range"),
        }
    }
}

impl std::error::Error for CensusError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(source) => Some(source),
            Self::Parse(source) => Some(source),
            Self::Classify(source) => Some(source),
            Self::TooLarge { .. }
            | Self::TooManyImports { .. }
            | Self::MetadataOverBudget { .. }
            | Self::Overflow => None,
        }
    }
}

impl Census {
    /// The rows in the binder's order, with its zero-based ids.
    pub fn rows(&self) -> &[CensusRow] {
        &self.rows
    }

    /// Folds the rows into the fixed, shareable summary.
    pub fn summary(&self) -> Result<CensusSummary, CensusError> {
        let mut rules = RuleTally::default();
        let mut families = FamilyTallies::default();
        let mut import_count = 0u64;
        let mut delay_import_count = 0u64;
        for row in &self.rows {
            import_count = import_count.checked_add(1).ok_or(CensusError::Overflow)?;
            if row.delay {
                delay_import_count = delay_import_count
                    .checked_add(1)
                    .ok_or(CensusError::Overflow)?;
            }
            rules.add(row.rule)?;
            let family = families.get_mut(row.family);
            family.imports = family.imports.checked_add(1).ok_or(CensusError::Overflow)?;
            family.rules.add(row.rule)?;
        }
        Ok(CensusSummary {
            schema_version: CENSUS_SCHEMA_VERSION,
            binding: "default",
            import_count,
            delay_import_count,
            rules,
            families,
        })
    }

    /// One short line built only from fixed labels and numbers, for the launcher's stdout.
    pub fn line(&self) -> String {
        // The row cap bounds every tally, so aggregation cannot fail after construction; the fallback keeps this
        // method infallible without ever printing a row's text.
        let Ok(summary) = self.summary() else {
            return String::from("census: unavailable");
        };
        format!(
            "census: {} imports ({} delay): hle {}, system_dll {}, stub {}, passthrough_unavailable {}, trap {}",
            summary.import_count,
            summary.delay_import_count,
            summary.rules.hle,
            summary.rules.system_dll,
            summary.rules.stub,
            summary.rules.passthrough_unavailable,
            summary.rules.trap,
        )
    }
}

/// Reads one root image and censuses its normal and delay-import tables through the shipped default rule table.
pub fn census_image(path: &Path) -> Result<Census, CensusError> {
    let file = File::open(path).map_err(CensusError::Read)?;
    let mut bytes = Vec::new();
    file.take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(CensusError::Read)?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(CensusError::TooLarge {
            limit: MAX_IMAGE_BYTES,
        });
    }
    let image = PeImage::parse(&bytes).map_err(CensusError::Parse)?;
    let normal = image.imports().map_err(CensusError::Parse)?;
    let delay = image.delay_imports().map_err(CensusError::Parse)?;
    census_modules(&normal, &delay, classify_default_import)
}

/// Censuses parsed import tables at the binder's own retained-metadata cap.
fn census_modules(
    normal: &[ImportModule],
    delay: &[ImportModule],
    classify: impl Fn(&str, &ImportEntry) -> Result<BindRule, BindError>,
) -> Result<Census, CensusError> {
    census_modules_with_budget(normal, delay, classify, MAX_BIND_RETAINED_BYTES)
}

/// Censuses parsed import tables at `budget` retained bytes, so a test can put the boundary under a small plan.
fn census_modules_with_budget(
    normal: &[ImportModule],
    delay: &[ImportModule],
    classify: impl Fn(&str, &ImportEntry) -> Result<BindRule, BindError>,
    budget: usize,
) -> Result<Census, CensusError> {
    let normal_rows: usize = normal.iter().map(|module| module.entries.len()).sum();
    let delay_rows: usize = delay.iter().map(|module| module.entries.len()).sum();
    let count = normal_rows.saturating_add(delay_rows);
    if count > MAX_IMPORT_ROWS {
        return Err(CensusError::TooManyImports {
            count,
            limit: MAX_IMPORT_ROWS,
        });
    }
    // The metadata is bounded before a name is cloned or the rule table is asked: the row cap alone says nothing about
    // how many bytes these rows retain.
    check_metadata_budget(normal.iter().chain(delay), budget)?;

    let mut rows = Vec::new();
    for (delay, modules) in [(false, normal), (true, delay)] {
        for module in modules {
            for entry in &module.entries {
                let import = match entry {
                    ImportEntry::ByName { name, .. } => name.clone(),
                    ImportEntry::ByOrdinal(ordinal) => format!("#{ordinal}"),
                };
                let rule = classify(&module.dll, entry).map_err(CensusError::Classify)?;
                let id = u32::try_from(rows.len()).map_err(|_| CensusError::Overflow)?;
                rows.push(CensusRow {
                    id,
                    dll: module.dll.clone(),
                    import,
                    rule,
                    family: ModuleBucket::classify(&module.dll),
                    delay,
                });
            }
        }
    }
    Ok(Census { rows })
}

/// The widest ordinal spelling the binder uses: `#` and the five digits of `u16::MAX`.
fn ordinal_name_len(ordinal: u16) -> usize {
    let digits = match ordinal {
        0..=9 => 1,
        10..=99 => 2,
        100..=999 => 3,
        1_000..=9_999 => 4,
        _ => 5,
    };
    1 + digits
}

/// Rejects a census whose retained rows and names would exceed `limit`, before a DLL name is cloned per row or the
/// rule table is asked. The charge is accumulated with checked arithmetic; a sum that is not representable is over
/// any limit.
fn check_metadata_budget<'a>(
    modules: impl Iterator<Item = &'a ImportModule>,
    limit: usize,
) -> Result<usize, CensusError> {
    let mut retained = 0usize;
    for module in modules {
        for entry in &module.entries {
            let import = match entry {
                ImportEntry::ByName { name, .. } => name.len(),
                ImportEntry::ByOrdinal(ordinal) => ordinal_name_len(*ordinal),
            };
            let charge = size_of::<CensusRow>()
                .checked_add(module.dll.len())
                .and_then(|charge| charge.checked_add(import));
            let Some(next) = charge.and_then(|charge| retained.checked_add(charge)) else {
                return Err(CensusError::MetadataOverBudget { limit });
            };
            retained = next;
        }
    }
    if retained > limit {
        return Err(CensusError::MetadataOverBudget { limit });
    }
    Ok(retained)
}

/// Writes a rule as its fixed manifest token.
fn serialize_rule<S: serde::Serializer>(rule: &BindRule, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(rule.as_str())
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::mem::size_of;

    use emax_loader::events::{BindRule, MAX_IMPORT_ROWS};
    use emax_pe::{ImportEntry, ImportModule, Rva};
    use serde_json::Value;

    use super::*;

    const SECRET_MODULE: &str = "zzsecret-module-4f1a.dll";
    const SECRET_API_SET: &str = "api-ms-win-core-zzsecret-4f1a.dll";
    const SECRET_IMPORT: &str = "ZzSecretImport4f1a";
    const SECRET_DIR: &str = "zzsecret-root-4f1a";
    const FORBIDDEN: [&str; 3] = [SECRET_MODULE, SECRET_API_SET, SECRET_IMPORT];

    /// Walks `error`'s `Display`, its `Debug` and every `source()` node's `Display` and `Debug`, asserting that none of
    /// `markers` appears in any of them.
    #[track_caller]
    fn assert_chain_hides(error: &(dyn std::error::Error + 'static), markers: &[&str]) {
        let mut node = Some(error);
        while let Some(current) = node {
            let displayed = current.to_string();
            let debugged = format!("{current:?}");
            for marker in markers {
                assert!(
                    !displayed.contains(marker),
                    "Display leaked {marker}: {displayed}"
                );
                assert!(
                    !debugged.contains(marker),
                    "Debug leaked {marker}: {debugged}"
                );
            }
            node = current.source();
        }
    }

    fn module(dll: &str, entries: Vec<ImportEntry>) -> ImportModule {
        ImportModule {
            dll: dll.to_string(),
            iat_rva: Rva(0x2000),
            entries,
        }
    }

    fn by_name(name: &str) -> ImportEntry {
        ImportEntry::ByName {
            hint: 0,
            name: name.to_string(),
        }
    }

    /// Walks a decoded JSON value and asserts that no object key or string value carries a forbidden marker, as
    /// `tests/summary.rs::assert_no_forbidden` does.
    fn assert_no_forbidden(value: &Value, where_: &str) {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    for secret in FORBIDDEN {
                        assert!(
                            !key.contains(secret),
                            "{secret} leaked as an object key in {where_}"
                        );
                    }
                    assert_no_forbidden(value, where_);
                }
            }
            Value::Array(items) => {
                for item in items {
                    assert_no_forbidden(item, where_);
                }
            }
            Value::String(text) => {
                for secret in FORBIDDEN {
                    assert!(
                        !text.contains(secret),
                        "{secret} leaked as a string value in {where_}"
                    );
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    fn family(summary: &CensusSummary, bucket: ModuleBucket) -> &FamilyTally {
        summary.families.get(bucket)
    }

    #[test]
    fn census_maps_every_rule_in_binder_order() {
        let normal = vec![module(
            "kernelx.dll",
            vec![
                by_name("XMemAlloc"),
                by_name("XGetTickCount"),
                ImportEntry::ByOrdinal(7),
            ],
        )];
        let delay = vec![module(
            "xaudio2_9.dll",
            vec![by_name("XAudio2Create"), by_name("XAudio2Destroy")],
        )];
        let census = census_modules(&normal, &delay, |_, entry| {
            Ok(match entry {
                ImportEntry::ByName { name, .. } if name == "XMemAlloc" => BindRule::Hle,
                ImportEntry::ByName { name, .. } if name == "XGetTickCount" => BindRule::SystemDll,
                ImportEntry::ByOrdinal(_) => BindRule::Stub,
                ImportEntry::ByName { name, .. } if name == "XAudio2Create" => {
                    BindRule::PassthroughUnavailable
                }
                _ => BindRule::Trap,
            })
        })
        .expect("the census maps every rule");

        let expected = [
            (
                0u32,
                "kernelx.dll",
                "XMemAlloc",
                BindRule::Hle,
                ModuleBucket::KernelX,
                false,
            ),
            (
                1,
                "kernelx.dll",
                "XGetTickCount",
                BindRule::SystemDll,
                ModuleBucket::KernelX,
                false,
            ),
            (
                2,
                "kernelx.dll",
                "#7",
                BindRule::Stub,
                ModuleBucket::KernelX,
                false,
            ),
            (
                3,
                "xaudio2_9.dll",
                "XAudio2Create",
                BindRule::PassthroughUnavailable,
                ModuleBucket::XAudio2_9,
                true,
            ),
            (
                4,
                "xaudio2_9.dll",
                "XAudio2Destroy",
                BindRule::Trap,
                ModuleBucket::XAudio2_9,
                true,
            ),
        ];
        let rows = census.rows();
        assert_eq!(rows.len(), expected.len());
        for (row, (id, dll, import, rule, family, delay)) in rows.iter().zip(expected) {
            assert_eq!(row.id, id);
            assert_eq!(row.dll, dll);
            assert_eq!(row.import, import);
            assert_eq!(row.rule, rule);
            assert_eq!(row.family, family);
            assert_eq!(row.delay, delay);
        }

        let summary = census.summary().expect("the summary aggregates");
        assert_eq!(summary.schema_version, CENSUS_SCHEMA_VERSION);
        assert_eq!(summary.binding, "default");
        assert_eq!(summary.import_count, 5);
        assert_eq!(summary.delay_import_count, 2);
        assert_eq!(
            summary.rules,
            RuleTally {
                hle: 1,
                system_dll: 1,
                stub: 1,
                passthrough_unavailable: 1,
                trap: 1,
            }
        );
        assert_eq!(family(&summary, ModuleBucket::KernelX).imports, 3);
        assert_eq!(
            family(&summary, ModuleBucket::KernelX).rules,
            RuleTally {
                hle: 1,
                system_dll: 1,
                stub: 1,
                ..RuleTally::default()
            }
        );
        assert_eq!(family(&summary, ModuleBucket::XAudio2_9).imports, 2);
        assert_eq!(
            family(&summary, ModuleBucket::XAudio2_9).rules,
            RuleTally {
                passthrough_unavailable: 1,
                trap: 1,
                ..RuleTally::default()
            }
        );
    }

    #[test]
    fn census_summary_never_copies_names() {
        let normal = vec![
            module(SECRET_MODULE, vec![by_name(SECRET_IMPORT)]),
            module(SECRET_API_SET, vec![by_name(SECRET_IMPORT)]),
        ];
        let census = census_modules(&normal, &[], |_, _| Ok(BindRule::Hle))
            .expect("the census accepts the marker rows");
        let summary = census.summary().expect("the summary aggregates");

        let json = serde_json::to_value(&summary).expect("the summary serialises");
        assert_no_forbidden(&json, "summary");
        let line = census.line();
        for secret in FORBIDDEN {
            assert!(!line.contains(secret), "{secret} leaked into the line");
        }

        let families = json
            .get("families")
            .and_then(Value::as_object)
            .expect("families is a map");
        assert_eq!(families.len(), ModuleBucket::ALL.len());
        for bucket in ModuleBucket::ALL {
            assert!(
                families.contains_key(bucket.as_str()),
                "missing family {}",
                bucket.as_str()
            );
        }

        let detail = CensusDetail {
            schema_version: CENSUS_SCHEMA_VERSION,
            local_only: true,
            rows: census.rows(),
        };
        let encoded = serde_json::to_string(&detail).expect("the detail serialises");
        for secret in FORBIDDEN {
            assert!(encoded.contains(secret), "the detail lost {secret}");
        }
        let decoded: Value = serde_json::from_str(&encoded).expect("the detail is valid JSON");
        assert_eq!(decoded.get("local_only"), Some(&Value::Bool(true)));
    }

    #[test]
    fn census_refuses_more_rows_than_the_binder() {
        let normal = vec![module(
            "kernel32.dll",
            vec![ImportEntry::ByOrdinal(1); MAX_IMPORT_ROWS + 1],
        )];
        let error = census_modules(&normal, &[], |_, _| {
            panic!("classification must not run past the row cap")
        })
        .expect_err("the row cap rejects the module");
        assert!(matches!(
            error,
            CensusError::TooManyImports { count, limit }
                if count == MAX_IMPORT_ROWS + 1 && limit == MAX_IMPORT_ROWS
        ));
    }

    #[test]
    fn every_bucket_resolves_to_its_own_family_slot() {
        assert!(
            ModuleBucket::ALL
                .iter()
                .enumerate()
                .all(|(index, bucket)| bucket_index(*bucket) == index),
            "every bucket must resolve to the family slot at its own index in ModuleBucket::ALL"
        );
    }

    #[test]
    fn census_rejects_metadata_over_budget() {
        let dll = format!("{}.dll", "z".repeat(120));
        let import = SECRET_IMPORT;
        let normal = vec![
            module(&dll, vec![by_name(import)]),
            module(&dll, vec![by_name(import)]),
        ];
        let per_row = size_of::<CensusRow>() + dll.len() + import.len();
        let budget = per_row * 2 - 1;
        let error = census_modules_with_budget(
            &normal,
            &[],
            |_, _| panic!("classification must not run over the byte budget"),
            budget,
        )
        .expect_err("two rows over the small budget");
        assert!(matches!(
            error,
            CensusError::MetadataOverBudget { limit } if limit == budget
        ));

        let census =
            census_modules_with_budget(&normal, &[], |_, _| Ok(BindRule::Hle), per_row * 2)
                .expect("the rows fit their exact charge");
        assert_eq!(census.rows().len(), 2);
    }

    #[test]
    fn census_error_chain_hides_the_import_names() {
        let error = CensusError::Classify(BindError::SystemDll {
            dll: SECRET_MODULE.to_owned(),
            code: 5,
        });
        assert_chain_hides(&error, &FORBIDDEN);
        assert!(
            error.source().is_some(),
            "the classifier failure stays the source for local diagnosis"
        );

        for error in [
            CensusError::Read(io::Error::other("access denied")),
            CensusError::TooLarge { limit: 1 },
            CensusError::Parse(emax_pe::PeError::Truncated {
                what: "headers",
                offset: 0,
            }),
            CensusError::TooManyImports { count: 1, limit: 0 },
            CensusError::MetadataOverBudget { limit: 0 },
            CensusError::Overflow,
        ] {
            assert_chain_hides(&error, &FORBIDDEN);
        }
    }

    #[test]
    fn summary_error_chain_hides_the_import_names() {
        use crate::summary::{ParseFault, ParseKind, SchemaFault, SummaryError};

        for error in [
            SummaryError::Read(io::Error::other("access denied")),
            SummaryError::Parse(ParseFault {
                kind: ParseKind::Syntax,
                line: 1,
                column: 1,
            }),
            SummaryError::Schema(SchemaFault::MissingVersion),
            SummaryError::Oversize { limit: 1 },
            SummaryError::Overflow,
        ] {
            assert_chain_hides(&error, &FORBIDDEN);
        }

        let output = SummaryError::Output {
            path: format!(r"C:\{SECRET_DIR}\summary.json").into(),
            source: io::Error::other("access denied"),
        };
        assert_chain_hides(&output, &FORBIDDEN);
        assert_chain_hides(&output, &[SECRET_DIR]);
        assert!(
            output.to_string().contains("summary.json"),
            "the output's file name stays in the message: {output}"
        );
        assert!(
            format!("{output:?}").contains("summary.json"),
            "the output's file name stays in the debug: {output:?}"
        );
        assert!(
            matches!(&output, SummaryError::Output { path, .. }
                if path.to_string_lossy().contains(SECRET_DIR)),
            "the value keeps the full path for callers"
        );
    }
}
