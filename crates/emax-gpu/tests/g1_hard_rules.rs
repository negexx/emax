//! Gate G6: in-place title memory is opened only by the window table, never tile-mapped, and
//! the shipping window policy keeps parts and section views off.

#![allow(clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("the source directory must be readable") {
        let path = entry.expect("a directory entry must be readable").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_forbidden_calls_outside_probe() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let probe = src.join("probe");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let scanned: Vec<PathBuf> = files
        .into_iter()
        .filter(|path| !path.starts_with(&probe))
        .collect();

    let window = src.join("memory").join("window.rs");
    assert!(
        scanned.iter().any(|path| path == &window),
        "the window module must be among the scanned files: {scanned:#?}"
    );

    for path in &scanned {
        let text = fs::read_to_string(path).expect("a source file must be readable as UTF-8");
        for forbidden in [
            "UpdateTileMappings",
            "CopyTileMappings",
            "OpenExistingHeapFromFileMapping",
        ] {
            assert!(
                !text.contains(forbidden),
                "{} contains {forbidden}",
                path.display()
            );
        }
    }

    let text = fs::read_to_string(&window).expect("the window module must be readable as UTF-8");
    let start = text
        .find("const SHIPPING")
        .expect("window.rs must declare SHIPPING");
    let declaration = &text[start..];
    let end = declaration
        .find("};")
        .expect("the SHIPPING declaration must end");
    let declaration = &declaration[..end];
    assert!(
        declaration.contains("parts: false"),
        "SHIPPING must keep parts off: {declaration}"
    );
    assert!(
        declaration.contains("section_views: false"),
        "SHIPPING must keep section views off: {declaration}"
    );
}
