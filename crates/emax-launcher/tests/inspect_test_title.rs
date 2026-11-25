use std::path::Path;

use emax_launcher::inspect::inspect_dir;
use serde_json::{Value, json};

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn inspect_test_title_matches_snapshot() {
    let title_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles/basic");
    let report = inspect_dir(&title_dir).expect("inspect the generated test title");

    // Only toolchain-dependent leaves are redacted. An accessor that regresses to
    // `{"error": ...}` is left as is, so the snapshot changes.
    let mut value = serde_json::to_value(&report).expect("report serialises");
    let images = value
        .get_mut("images")
        .and_then(Value::as_array_mut)
        .expect("images is an array");
    for image in images.iter_mut().filter(|image| image["result"] == "ok") {
        *image.get_mut("entry_rva").expect("image has entry_rva") = json!("[redacted]");
        if let Some(relocations) = image
            .get_mut("relocations")
            .filter(|value| value.is_object())
        {
            for key in ["blocks", "entries"] {
                if let Some(count) = relocations.get_mut(key) {
                    *count = json!("[redacted]");
                }
            }
        }
        if let Some(functions) = image
            .get_mut("exception_functions")
            .filter(|value| value.is_number())
        {
            *functions = json!("[redacted]");
        }
        for section in image
            .get_mut("sections")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            *section
                .get_mut("virtual_size")
                .expect("section has virtual_size") = json!("[redacted]");
            *section.get_mut("raw_size").expect("section has raw_size") = json!("[redacted]");
        }
    }

    insta::assert_json_snapshot!(value);
}
