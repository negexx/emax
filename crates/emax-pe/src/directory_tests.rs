//! Tests that span every directory parser: absent directories and hostile bytes.

use crate::test_builder::{
    PeBuilder, directory_field_spans, full_directory_fixture, header_field_spans, patch,
};
use crate::{PeImage, RelocSummary};

/// Boundary values written over each field: zero, one, the signed and unsigned 32-bit edges, and the 64-bit edges.
const HOSTILE_VALUES: [u64; 7] = [
    0,
    1,
    i32::MAX as u64,
    1 << 31,
    u32::MAX as u64,
    1 << 63,
    u64::MAX,
];

/// Calls every directory accessor. Errors are fine; a panic fails the calling test.
fn exercise_directories(image: &PeImage<'_>) {
    let _ = image.imports();
    let _ = image.delay_imports();
    let _ = image.exports();
    let _ = image.tls();
    let _ = image.relocations();
    let _ = image.relocation_entries();
    let _ = image.exception_summary();
}

#[test]
fn no_directories_means_empty_results() {
    let bytes = PeBuilder::new()
        .section(".text", 0x1000, &[0xC3; 0x30], 0x40)
        .build();
    let image = PeImage::parse(&bytes).expect("minimal image parses");

    assert_eq!(image.imports(), Ok(Vec::new()));
    assert_eq!(image.delay_imports(), Ok(Vec::new()));
    assert_eq!(image.exports(), Ok(None));
    assert_eq!(image.tls(), Ok(None));
    assert_eq!(image.relocations(), Ok(RelocSummary::default()));
    assert_eq!(image.relocation_entries(), Ok(Vec::new()));
    assert_eq!(
        image.exception_summary(),
        Ok(crate::ExceptionSummary::default())
    );
}

#[test]
fn full_fixture_parses_every_directory() {
    let bytes = full_directory_fixture();
    let image = PeImage::parse(&bytes).expect("fixture parses");

    assert_eq!(image.imports().expect("imports").len(), 2);
    assert_eq!(image.delay_imports().expect("delay imports").len(), 1);
    assert!(image.exports().expect("exports").is_some());
    assert!(image.tls().expect("tls").is_some());
    assert_eq!(image.relocations().expect("relocations").blocks, 2);
    assert_eq!(image.exception_summary().expect("exceptions").functions, 2);
}

#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn every_directory_parser_survives_bitflips() {
    let bytes = full_directory_fixture();
    for at in 0..bytes.len() {
        for mask in [0xFFu8, 0x01, 0x80] {
            let mut mutated = bytes.clone();
            mutated[at] ^= mask;
            if let Ok(image) = PeImage::parse(&mutated) {
                exercise_directories(&image);
            }
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "over 100 s under Miri: exhaustive or large-input loop")]
fn hostile_directory_fields_never_panic() {
    let bytes = full_directory_fixture();
    let data_raw =
        PeImage::parse(&bytes).expect("fixture parses").sections()[1].raw_offset as usize;
    let mut spans = header_field_spans(2);
    spans.extend(directory_field_spans().into_iter().map(|mut span| {
        span.at += data_raw;
        span
    }));
    for span in spans {
        for value in HOSTILE_VALUES {
            let mut mutated = bytes.clone();
            patch(&mut mutated, span.at, &value.to_le_bytes()[..span.len]);
            if let Ok(image) = PeImage::parse(&mutated) {
                exercise_directories(&image);
            }
        }
    }
}
