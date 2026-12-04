//! Arbitrary bytes through every emax-pe entry point: no panic, and every mapped range stays in the file.
#![no_main]

use emax_pe::{DirectoryIndex, PeImage, PePrefix, Rva};
use libfuzzer_sys::fuzz_target;

const DIRECTORIES: [DirectoryIndex; 11] = [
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

fuzz_target!(|data: &[u8]| {
    if let Ok(prefix) = PePrefix::parse(data) {
        let _ = prefix.layout();
        for index in DIRECTORIES {
            let _ = prefix.data_directory(index);
        }
    }

    let Ok(image) = PeImage::parse(data) else {
        return;
    };
    let _ = image.layout();
    for index in DIRECTORIES {
        let _ = image.data_directory(index);
    }
    let _ = image.imports();
    let _ = image.delay_imports();
    let _ = image.exports();
    let _ = image.relocations();
    let _ = image.relocation_entries();
    let _ = image.tls();
    if let Ok(Some(load_config)) = image.load_config() {
        let _ = load_config.boot_support(&image);
    }
    let _ = image.exception_summary();
    if let Ok(Some(table)) = image.exception_table() {
        let _ = table.metadata_spans();
    }

    let mut rvas = vec![0, u32::MAX, image.headers().size_of_headers];
    for section in image.sections() {
        let start = section.virtual_address.0;
        rvas.extend([
            start,
            start.saturating_sub(1),
            start.saturating_add(section.raw_size),
            start.saturating_add(section.virtual_size),
        ]);
    }
    for rva in rvas {
        for len in [0u32, 1, 8, 0x1000, u32::MAX] {
            if let Some(offset) = image.rva_to_offset(Rva(rva), len) {
                let end = offset as u64 + u64::from(len);
                assert!(
                    end <= data.len() as u64,
                    "rva {rva:#x} len {len:#x} maps to {offset:#x}, past the {}-byte file",
                    data.len()
                );
            }
        }
    }
});
