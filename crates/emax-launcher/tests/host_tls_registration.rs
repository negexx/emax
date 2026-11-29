//! `emax-host` must register the loader's TLS callback in its own PE TLS directory: nothing else in the host calls
//! `forward_tls_callback`, so a build that drops the `.CRT$XLB` registration silently stops forwarding thread attach
//! and detach to the title.
//!
//! Whether Rust std contributes a `.CRT$XLB` entry of its own (the thread-local destructor guard) depends on the
//! toolchain: rustc 1.96 links one into every binary, rustc 1.100 links none. Where std does, "the image has some TLS
//! callback" stays true with the registration deleted (confirmed on 1.96 by deleting it: the directory still listed
//! std's). The host therefore exports `emax_host_tls_callback`, and this test requires that *that* address is in the
//! callback list *and* that the list holds every callback this toolchain's std contributes: an array that ended with
//! our own `None` would stop the list early and std's callback would never run. What std contributes is read from
//! `emax-launcher`, which the same toolchain links against the same std without any registration of ours, rather
//! than assumed.
#![allow(clippy::expect_used)]

use emax_pe::{DirectoryIndex, PeImage, Rva};

/// The host binary this package builds.
const HOST: &str = env!("CARGO_BIN_EXE_emax-host");
/// The launcher binary: same package, same toolchain and std, and no `.CRT$XLB` registration of its own, so its TLS
/// callbacks are exactly what std contributes.
const LAUNCHER: &str = env!("CARGO_BIN_EXE_emax-launcher");

/// `IMAGE_SCN_MEM_EXECUTE` (`winnt.h`).
const MEM_EXECUTE: u32 = 0x2000_0000;

#[test]
fn the_host_registers_a_tls_callback_in_executable_code() {
    let bytes = std::fs::read(HOST).expect("read the built host image");
    let pe = PeImage::parse(&bytes).expect("the host is a PE image");
    // A successful parse also proves the list is null-terminated inside its section: `emax-pe` returns `Truncated`
    // when no null entry follows before the section ends.
    let tls = pe
        .tls()
        .expect("the host's TLS directory parses")
        .expect("the host has a TLS directory");

    let callback_rva = export_rva(&pe, "emax_host_tls_callback");
    let base = pe.headers().preferred_base.get();
    let callback = base + u64::from(callback_rva);

    let std_callbacks = std_tls_callback_count();
    assert_eq!(
        tls.callbacks.len(),
        std_callbacks + 1,
        "the host's list must hold its own callback plus the {std_callbacks} std contributes with this toolchain; \
         a shorter list ends before std's, so std's thread-local destructor guard would never run: {:x?}",
        tls.callbacks
    );
    assert!(
        tls.callbacks.iter().any(|entry| entry.get() == callback),
        "the TLS directory does not call the host's registered callback: {:x?}",
        tls.callbacks
    );
    for &entry in &tls.callbacks {
        let rva = u32::try_from(entry.get() - base).expect("a callback at or above the image base");
        assert_executable(&pe, rva);
    }
}

/// How many TLS callbacks std contributes to a binary this toolchain links: the launcher's whole list, since the
/// launcher registers none of its own.
fn std_tls_callback_count() -> usize {
    let bytes = std::fs::read(LAUNCHER).expect("read the built launcher image");
    let pe = PeImage::parse(&bytes).expect("the launcher is a PE image");
    pe.tls()
        .expect("the launcher's TLS directory parses")
        .map_or(0, |tls| tls.callbacks.len())
}

/// The RVA of a named export, read from the export directory's name, ordinal and function tables.
///
/// `emax_pe::Exports` lists names without their addresses, and this test only needs the one.
fn export_rva(pe: &PeImage<'_>, want: &str) -> u32 {
    let directory = pe
        .data_directory(DirectoryIndex::Export)
        .expect("the host exports its TLS callback");
    let bytes = pe.bytes();
    let at = pe
        .rva_to_offset(directory.rva, 40)
        .expect("the export directory is file-backed");
    let function_count = u32_at(bytes, at + 20);
    let name_count = u32_at(bytes, at + 24);
    let functions_rva = u32_at(bytes, at + 28);
    let names_rva = u32_at(bytes, at + 32);
    let ordinals_rva = u32_at(bytes, at + 36);
    let names_at = pe
        .rva_to_offset(Rva(names_rva), name_count * 4)
        .expect("the export name table is file-backed");
    let ordinals_at = pe
        .rva_to_offset(Rva(ordinals_rva), name_count * 2)
        .expect("the export ordinal table is file-backed");

    for index in 0..name_count as usize {
        let name_rva = u32_at(bytes, names_at + 4 * index);
        let name_at = pe
            .rva_to_offset(Rva(name_rva), 1)
            .expect("an export name is file-backed");
        let name = &bytes[name_at..];
        let end = name
            .iter()
            .position(|&byte| byte == 0)
            .expect("an export name is NUL-terminated");
        if &name[..end] == want.as_bytes() {
            let ordinal = usize::from(u16_at(bytes, ordinals_at + 2 * index));
            assert!(
                u32::try_from(ordinal).expect("an ordinal fits a u32") < function_count,
                "{want}'s ordinal names no function"
            );
            let functions_at = pe
                .rva_to_offset(Rva(functions_rva), function_count * 4)
                .expect("the export function table is file-backed");
            return u32_at(bytes, functions_at + 4 * ordinal);
        }
    }
    panic!("the host does not export {want}");
}

/// Asserts the RVA lies inside a section the image marks executable.
fn assert_executable(pe: &PeImage<'_>, rva: u32) {
    let rva = u64::from(rva);
    let section = pe
        .sections()
        .iter()
        .find(|section| {
            let start = u64::from(section.virtual_address.0);
            let span = if section.virtual_size == 0 {
                u64::from(section.raw_size)
            } else {
                u64::from(section.virtual_size)
            };
            rva >= start && rva < start + span
        })
        .unwrap_or_else(|| panic!("RVA {rva:#x} is outside every section"));
    assert!(
        section.characteristics & MEM_EXECUTE != 0,
        "RVA {rva:#x} is in {} ({:#x}), not executable code",
        section.name,
        section.characteristics
    );
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("four bytes"))
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().expect("two bytes"))
}

/// The generated title's TLS directory: the loader calls the callbacks it names through the host's registered
/// forward, so a callback outside executable code is exactly the fault the corresponding run test would blame on
/// forwarding. `#[ignore]`d because `cargo xtask gen-test-title` must run first, and named with `test_title` so the
/// hosted selection picks it up.
#[test]
#[ignore = "needs cargo xtask gen-test-title"]
fn the_generated_test_title_has_a_callable_tls_callback() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-titles/basic/basic.exe");
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let pe = PeImage::parse(&bytes).expect("the generated title is a PE image");
    let tls = pe
        .tls()
        .expect("the title's TLS directory parses")
        .expect("the title has a TLS directory");

    assert_eq!(tls.template_raw_size, 16, "the title's template");
    assert_eq!(
        tls.zero_fill, 32,
        "the zero-filled tail the fixture checks after the template"
    );
    assert!(
        !tls.callbacks.is_empty(),
        "a thread-attach trap needs a callback the host's forward can call"
    );
    let base = pe.headers().preferred_base.get();
    for &callback in &tls.callbacks {
        let rva =
            u32::try_from(callback.get() - base).expect("a callback at or above the image base");
        assert_executable(&pe, rva);
    }
}
