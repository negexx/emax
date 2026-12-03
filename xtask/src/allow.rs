//! Reviewed exceptions to the policy, read from `xtask/policy-allow.txt`.

use std::cell::Cell;
use std::fs;
use std::io;
use std::path::Path;

use crate::policy::{Finding, FindingKind, display_path};

const ALLOWLIST: &str = "xtask/policy-allow.txt";
// `symlink` is deliberately absent: a link into the tree is never reviewed away.
// `a5-artifact` is absent too: a local report never belongs in the repository.
// `user-path` is absent as well: a real account name is scrubbed, never allowlisted.
const RULES: &[&str] = &[
    "binary",
    "extension",
    "bcpack",
    "hex-run",
    "hex-bytes",
    "base64-run",
    "large-file",
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Allowlist {
    entries: Vec<Entry>,
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    path: String,
    rule: &'static str,
    used: Cell<bool>,
}

impl Allowlist {
    pub fn load(root: &Path) -> io::Result<Self> {
        match fs::read_to_string(root.join(ALLOWLIST)) {
            Ok(text) => Self::parse(text.trim_start_matches('\u{feff}')).map_err(|reason| {
                io::Error::new(io::ErrorKind::InvalidData, format!("{ALLOWLIST}: {reason}"))
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!("{ALLOWLIST}: {error}"),
            )),
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let mut entries = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let number = index + 1;
            let fields: Vec<&str> = line.splitn(3, '\t').collect();
            let (path, rule, reason) = match fields.as_slice() {
                [path, rule, reason] => (path.trim(), rule.trim(), reason.trim()),
                _ => {
                    return Err(format!(
                        "line {number}: expected <path>\\t<rule>\\t<reason>"
                    ));
                }
            };
            let Some(rule) = RULES.iter().copied().find(|known| *known == rule) else {
                return Err(format!("line {number}: unknown rule `{rule}`"));
            };
            if path.is_empty() {
                return Err(format!("line {number}: empty path"));
            }
            if reason.is_empty() {
                return Err(format!("line {number}: empty reason for `{path}`"));
            }
            entries.push(Entry {
                path: path.to_owned(),
                rule,
                used: Cell::new(false),
            });
        }
        Ok(Self { entries })
    }

    /// Entries that matched no finding in this run, as `<path> <rule>`.
    pub fn unused(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|entry| !entry.used.get())
            .map(|entry| format!("{} {}", entry.path, entry.rule))
            .collect()
    }

    pub fn allows(&self, finding: &Finding) -> bool {
        let path = display_path(&finding.path);
        let rule = rule_name(&finding.kind);
        match self
            .entries
            .iter()
            .find(|entry| entry.path == path && entry.rule == rule)
        {
            Some(entry) => {
                entry.used.set(true);
                true
            }
            None => false,
        }
    }
}

fn rule_name(kind: &FindingKind) -> &'static str {
    match kind {
        FindingKind::Binary => "binary",
        FindingKind::ForbiddenExtension(_) => "extension",
        FindingKind::BcpackTable => "bcpack",
        FindingKind::HexRun { .. } => "hex-run",
        FindingKind::HexBytes { .. } | FindingKind::HexTable { .. } => "hex-bytes",
        FindingKind::Base64Run { .. } => "base64-run",
        FindingKind::LargeFile { .. } => "large-file",
        FindingKind::Symlink => "symlink",
        FindingKind::ProbeShadersEnabled => "probe-shaders",
        FindingKind::ShaderOracleOutsideItsCrate | FindingKind::ShaderOracleInDefaultFeatures => {
            "shader-oracle"
        }
        FindingKind::DependsOnShaderTests => "shader-tests-dependency",
        FindingKind::ShaderTestsPublishEnabled => "shader-tests-publish",
        FindingKind::UnfilteredRunIgnored => "run-ignored",
        FindingKind::LocalA5Artifact(_) => "a5-artifact",
        FindingKind::PrivateSchemaKey(_) => "private-schema",
        FindingKind::TitleSnapshotDll => "title-snapshot",
        FindingKind::UserPath => "user-path",
        FindingKind::SelfHostedGuardrail(_) => "self-hosted",
        FindingKind::GameDataTestNamed => "game-data-name",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::FindingKind;
    use std::fs;
    use std::path::PathBuf;

    fn finding(path: &str, kind: FindingKind) -> Finding {
        Finding {
            path: PathBuf::from(path),
            line: Some(1),
            kind,
        }
    }

    #[test]
    fn header_only_allowlist_is_empty() {
        assert_eq!(
            Allowlist::parse("# reviewed exceptions\n"),
            Ok(Allowlist::default())
        );
    }

    #[test]
    fn rejects_empty_reason() {
        assert!(Allowlist::parse("src/keys.rs\thex-run\t\n").is_err());
    }

    #[test]
    fn rejects_unknown_rule() {
        assert!(Allowlist::parse("src/keys.rs\tnope\tfixture\n").is_err());
    }

    #[test]
    fn rejects_missing_field() {
        assert!(Allowlist::parse("src/keys.rs\thex-run\n").is_err());
    }

    #[test]
    fn symlink_cannot_be_allowlisted() {
        assert!(Allowlist::parse("link.txt\tsymlink\tfixture\n").is_err());
    }

    #[test]
    fn user_path_cannot_be_allowlisted() {
        assert!(Allowlist::parse("notes/setup.md\tuser-path\tfixture\n").is_err());
    }

    #[test]
    fn allows_only_the_named_path_and_rule() {
        let list =
            Allowlist::parse("src/keys.rs\thex-run\treviewed fixture\n").expect("valid entry");
        assert!(list.allows(&finding("src/keys.rs", FindingKind::HexRun { len: 32 })));
        assert!(!list.allows(&finding("src/keys.rs", FindingKind::HexBytes { count: 16 })));
        assert!(!list.allows(&finding("src/other.rs", FindingKind::HexRun { len: 32 })));
    }

    #[test]
    fn load_strips_leading_bom() {
        let dir = crate::testdir::TempDir::new("allow-bom");
        fs::create_dir_all(dir.join("xtask")).expect("create xtask");
        fs::write(
            dir.join("xtask").join("policy-allow.txt"),
            "\u{feff}# reviewed exceptions\na.rs\thex-run\tfixture\n",
        )
        .expect("write allowlist");
        let list = Allowlist::load(&dir).expect("load allowlist with BOM");
        assert!(list.allows(&finding("a.rs", FindingKind::HexRun { len: 32 })));
    }

    #[test]
    fn unused_entries_are_reported() {
        let list = Allowlist::parse("a.rs\thex-run\tfixture\nb.rs\tbinary\tfixture\n")
            .expect("valid entries");
        assert!(list.allows(&finding("a.rs", FindingKind::HexRun { len: 32 })));
        assert_eq!(list.unused(), vec!["b.rs binary".to_owned()]);
    }

    #[test]
    fn hex_table_is_allowed_by_the_hex_bytes_rule() {
        let list = Allowlist::parse("a.rs\thex-bytes\tfixture\n").expect("valid entry");
        assert!(list.allows(&finding("a.rs", FindingKind::HexTable { digits: 64 })));
    }

    #[test]
    fn paths_match_exactly_without_globs() {
        let list = Allowlist::parse("*.rs\thex-run\treviewed fixture\n").expect("valid entry");
        assert!(!list.allows(&finding("src/keys.rs", FindingKind::HexRun { len: 32 })));
    }
}
