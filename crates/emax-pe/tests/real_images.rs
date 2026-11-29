//! Parses real PE files from disk. Neither file is committed: the test title is built by `cargo xtask gen-test-title`
//! and kernel32 is read from the running system.

use std::path::{Path, PathBuf};

use emax_pe::{ImportEntry, PeImage};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn parses_generated_test_title() {
    let path = repo_root().join("target/test-titles/basic/basic.exe");
    let bytes = std::fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}; run `cargo xtask gen-test-title`",
            path.display()
        )
    });
    let image = PeImage::parse(&bytes).expect("test title parses");

    let imports = image.imports().expect("imports parse");
    let dlls: Vec<&str> = imports.iter().map(|module| module.dll.as_str()).collect();
    assert!(dlls.contains(&"kernelx.dll"), "imports: {dlls:?}");

    let synthetic = imports
        .iter()
        .find(|module| module.dll == "emax_synthetic_ordinals.dll")
        .expect("synthetic ordinal DLL is imported");
    assert!(synthetic.entries.contains(&ImportEntry::ByOrdinal(1)));
    assert!(synthetic.entries.contains(&ImportEntry::ByOrdinal(7)));

    let tls = image
        .tls()
        .expect("TLS parses")
        .expect("test title has TLS");
    assert!(!tls.callbacks.is_empty());
    assert_eq!(tls.template_raw_size, 16);
    assert_eq!(
        tls.zero_fill, 32,
        "the fixture's checked zero-filled tail after the template"
    );
    assert_eq!(
        tls.total_size(),
        Some(48),
        "the per-thread block the carrier carries"
    );
    assert_ne!(tls.index_va.get(), 0);
    assert!(
        tls.total_size()
            .is_some_and(|size| size <= emax_pe::MAX_TLS_BLOCK_BYTES),
        "the block stays inside the loader's 1 MiB cap"
    );

    assert!(image.relocations().expect("relocations parse").dir64 > 0);
    image.delay_imports().expect("delay imports parse");
    image.exports().expect("exports parse");
    image.exception_summary().expect("exceptions parse");
}

#[test]
fn parses_system_kernel32() {
    let system_root = std::env::var_os("SystemRoot")
        .expect("SystemRoot is not set; this test reads kernel32.dll from the Windows directory");
    let path = Path::new(&system_root).join("System32/kernel32.dll");
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let image = PeImage::parse(&bytes).expect("kernel32 parses");

    let exports = image
        .exports()
        .expect("exports parse")
        .expect("kernel32 exports functions");
    assert!(!exports.names.is_empty());
    assert!(exports.names.iter().any(|name| name == "CreateFileW"));

    let imports = image.imports().expect("imports parse");
    assert!(!imports.is_empty());
    image.delay_imports().expect("delay imports parse");
    image.tls().expect("TLS parses");
    assert!(image.relocations().expect("relocations parse").dir64 > 0);
    assert!(
        image
            .exception_summary()
            .expect("exceptions parse")
            .functions
            > 0
    );
}
