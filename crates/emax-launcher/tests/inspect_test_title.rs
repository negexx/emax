use std::fs;
use std::path::Path;

use emax_launcher::inspect::inspect_dir;
use emax_pe::{ImportEntry, ImportModule, PeImage};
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
        for key in ["entry_rva", "characteristics", "dll_characteristics"] {
            replace(image, key);
        }
        if let Some(layout) = object(image, "layout") {
            for key in [
                "image_size",
                "headers_size",
                "stack_reserve",
                "stack_commit",
                "heap_reserve",
                "heap_commit",
            ] {
                replace(layout, key);
            }
        }
        for list in ["imports", "delay_imports"] {
            for module in image
                .get_mut(list)
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                replace(module, "iat_rva");
            }
        }
        if let Some(tls) = object(image, "tls") {
            for key in ["template", "index", "callbacks"] {
                replace(tls, key);
            }
        }
        if let Some(table) = object(image, "exception_table") {
            for key in ["rva", "functions"] {
                replace(table, key);
            }
        }
        // Every pointer in a load config is chosen by the linker; a parse error stays visible.
        if image
            .get("load_config")
            .is_some_and(|config| config.is_object() && config.get("error").is_none())
        {
            image["load_config"] = json!("[redacted]");
        }
        if let Some(relocations) = object(image, "relocations") {
            for key in ["blocks", "entries", "dir64"] {
                replace(relocations, key);
            }
        }
        for section in image
            .get_mut("sections")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            replace(section, "virtual_size");
            replace(section, "raw_size");
        }
    }

    insta::assert_json_snapshot!(value);
}

/// `image`'s `key` as an object, unless the key is absent, null or an accessor error.
fn object<'a>(value: &'a mut Value, key: &str) -> Option<&'a mut Value> {
    value
        .get_mut(key)
        .filter(|child| child.is_object() && child.get("error").is_none())
}

fn replace(value: &mut Value, key: &str) {
    if let Some(slot) = value.get_mut(key) {
        *slot = json!("[redacted]");
    }
}

/// The two import tables of one generated artifact.
struct ImportTables {
    normal: Vec<ImportModule>,
    delay: Vec<ImportModule>,
}

#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn graphics_imports_are_isolated_to_the_graphics_test_title() {
    let titles = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-titles");
    let baseline = import_tables(&titles.join("basic").join("basic.exe"));
    let overlay = import_tables(&titles.join("overlay").join("basic.exe"));
    let graphics = import_tables(&titles.join("graphics").join("basic.exe"));

    for (name, image) in [("baseline", &baseline), ("overlay", &overlay)] {
        assert!(
            !image.normal.iter().any(is_graphics_module),
            "the {name} artifact gained a d3d12_xs import"
        );
    }

    let graphics_modules: Vec<&ImportModule> = graphics
        .normal
        .iter()
        .filter(|module| is_graphics_module(module))
        .collect();
    let [module] = graphics_modules.as_slice() else {
        panic!(
            "the graphics artifact needs exactly one d3d12_xs module; found {}",
            graphics_modules.len()
        );
    };
    let mut names = Vec::new();
    for entry in &module.entries {
        match entry {
            ImportEntry::ByName { name, .. } => names.push(name.as_str()),
            ImportEntry::ByOrdinal(ordinal) => {
                panic!("the graphics artifact imports d3d12_xs ordinal {ordinal}")
            }
        }
    }
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "D3D12XboxCreateDevice",
            "EmaxSyntheticUnknownGraphicsImport"
        ],
        "the d3d12_xs module carries exactly the two graphics probes"
    );

    for (name, image) in [
        ("baseline", &baseline),
        ("overlay", &overlay),
        ("graphics", &graphics),
    ] {
        assert!(
            !image.delay.iter().any(is_graphics_module),
            "the {name} artifact's delay table names d3d12_xs"
        );
    }
}

fn import_tables(path: &Path) -> ImportTables {
    let bytes = fs::read(path).unwrap_or_else(|error| {
        panic!(
            "cannot read {}: {error}; run `cargo xtask gen-test-title`",
            path.display()
        )
    });
    let image = PeImage::parse(&bytes)
        .unwrap_or_else(|error| panic!("{} is not a PE image: {error}", path.display()));
    let normal = image
        .imports()
        .unwrap_or_else(|error| panic!("{} import table: {error}", path.display()));
    let delay = image
        .delay_imports()
        .unwrap_or_else(|error| panic!("{} delay import table: {error}", path.display()));
    ImportTables { normal, delay }
}

fn is_graphics_module(module: &ImportModule) -> bool {
    module.dll.eq_ignore_ascii_case("d3d12_xs.dll")
}
