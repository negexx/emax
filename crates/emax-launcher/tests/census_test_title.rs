//! Checks the census against the binder's own manifest on the generated test title.
//!
//! The census is a read-only rehearsal of a default boot, so its rows must agree with what an actual boot binds: the
//! same ids, DLL and import strings, and rules, in the same order. This test needs `cargo xtask gen-test-title` first,
//! so it is `#[ignore]`d and its name carries `test_title` for the hosted CI selection.
#![allow(clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use emax_launcher::census::{RuleTally, census_image};
use emax_launcher::run::{RunOptions, run_title};
use emax_loader::BasePolicy;

/// The host binary this package builds for the tests.
const HOST: &str = env!("CARGO_BIN_EXE_emax-host");

/// The generated title's folder.
fn title_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles/basic")
}

/// A scratch directory under the system temp folder, removed when dropped. Never shared: a run writes a fixed carrier
/// file name into the scratch directory, so two runs must not use one.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("emax-census-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create the scratch directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn census_test_title_agrees_with_the_binder() {
    let title = title_dir();
    let census =
        census_image(&title.join("basic.exe")).expect("the census reads the generated title");
    let scratch = Scratch::new("test-title");
    let report = run_title(
        &title,
        None,
        Path::new(HOST),
        scratch.path(),
        RunOptions {
            base_policy: BasePolicy::AllowRelocate,
            timeout: Duration::from_secs(30),
            title_args: &[],
        },
    )
    .expect("the generated title runs");

    assert!(report.protocol_complete, "{report:#?}");

    assert!(
        !census.rows().is_empty(),
        "the census must find import rows in the generated title"
    );
    assert!(
        census.rows().iter().any(|row| !row.delay),
        "the generated title must carry at least one normal import row for the parity check"
    );
    assert!(
        census.rows().iter().any(|row| row.delay),
        "the generated title must carry at least one delay import row for the parity check"
    );

    let census_rows: Vec<(u32, &str, &str, &str)> = census
        .rows()
        .iter()
        .map(|row| {
            (
                row.id,
                row.dll.as_str(),
                row.import.as_str(),
                row.rule.as_str(),
            )
        })
        .collect();
    let binder_rows: Vec<(u32, &str, &str, &str)> = report
        .imports
        .iter()
        .map(|row| {
            (
                row.id,
                row.dll.as_str(),
                row.import.as_str(),
                row.rule.as_str(),
            )
        })
        .collect();
    assert_eq!(
        census_rows, binder_rows,
        "the census rows must match the binder's manifest row for row"
    );

    let mut binder_rules = RuleTally::default();
    for row in &report.imports {
        match row.rule.as_str() {
            "hle" => binder_rules.hle += 1,
            "system_dll" => binder_rules.system_dll += 1,
            "stub" => binder_rules.stub += 1,
            "passthrough_unavailable" => binder_rules.passthrough_unavailable += 1,
            "trap" => binder_rules.trap += 1,
            other => panic!("the manifest carries an unknown rule `{other}`"),
        }
    }
    let summary = census.summary().expect("the census summary aggregates");
    assert_eq!(
        summary.rules, binder_rules,
        "the census summary counts the rules the binder applied"
    );
}
