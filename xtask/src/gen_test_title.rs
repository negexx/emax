//! Builds the synthetic test title under `test-titles/` three times: the baseline image to
//! `target/test-titles/basic/basic.exe`, the `overlay-fixture` variant to
//! `target/test-titles/overlay/basic.exe`, and the `graphics-fixture` variant to
//! `target/test-titles/graphics/basic.exe`, each from its own build directory. The builds are
//! distinct so the baseline artifact never carries a variant's imports.
//!
//! The copied image is not the linker's output verbatim: [`patch_delay_import`] appends one read-write section
//! carrying a delay-load import descriptor and patches the RVA the fixture's own delay-IAT call uses. That is how
//! the generator proves the loader's delay-table binding without an SDK header, `.lib` file or delay-load helper.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const MANIFEST: &str = "test-titles/basic/Cargo.toml";
/// The baseline artifact's build directory.
const BUILD_DIR: &str = "target/test-titles-build";
/// The overlay variant's own build directory: a distinct tree, so a feature change can never leak the six
/// `KERNELBASE` imports into the baseline image.
const OVERLAY_BUILD_DIR: &str = "target/test-titles-build-overlay";
/// The feature that adds the two overlay modes and the six real `KERNELBASE` imports.
const OVERLAY_FEATURE: &str = "overlay-fixture";
/// The graphics variant's own build directory: a distinct tree, so its feature's two `d3d12_xs` imports never leak
/// into the baseline or overlay images.
const GRAPHICS_BUILD_DIR: &str = "target/test-titles-build-graphics";
/// The feature that adds the two graphics modes and the two `d3d12_xs` imports.
const GRAPHICS_FEATURE: &str = "graphics-fixture";

/// The 8-byte marker the fixture's `DELAY_IAT_RVA` static holds until this generator replaces it. The two constants
/// are the same number on purpose: the fixture cannot share a constant with this crate, and a mismatch fails loudly
/// rather than silently addressing an arbitrary image offset.
const DELAY_IAT_SENTINEL: u64 = 0xE3A5_11C7_9D2F_468B;
/// The appended section's name, NUL-padded to the eight bytes a section header holds.
const DELAY_SECTION_NAME: &[u8; 8] = b".emaxdl\0";
/// Initialised data, readable and writable: the loader writes the bound address table slot before protections are
/// applied, and the fixture only reads it afterwards.
const DELAY_SECTION_CHARACTERISTICS: u32 = 0xC000_0040;
/// The delay IAT slot's offset inside the appended section.
const DELAY_IAT_OFFSET: u32 = 0x80;
/// The appended section's file and virtual span. One file-alignment unit holds every table and the slot.
const DELAY_SECTION_LEN: u32 = 0x200;
/// The delay descriptor's directory size: one descriptor and its all-zero terminator.
const DELAY_DIRECTORY_LEN: u32 = 64;

/// The three artifacts one generator run produces.
pub struct Artifacts {
    /// `target/test-titles/basic/basic.exe`: the baseline title, with its current build options and import table.
    pub baseline: PathBuf,
    /// `target/test-titles/overlay/basic.exe`: the same title built with [`OVERLAY_FEATURE`].
    pub overlay: PathBuf,
    /// `target/test-titles/graphics/basic.exe`: the same title built with [`GRAPHICS_FEATURE`].
    pub graphics: PathBuf,
}

pub fn run(root: &Path) -> Result<Artifacts, Box<dyn Error>> {
    let root = without_parent_components(root);
    let baseline = build(&root, None, BUILD_DIR, "basic")?;
    let overlay = build(&root, Some(OVERLAY_FEATURE), OVERLAY_BUILD_DIR, "overlay")?;
    let graphics = build(
        &root,
        Some(GRAPHICS_FEATURE),
        GRAPHICS_BUILD_DIR,
        "graphics",
    )?;
    Ok(Artifacts {
        baseline,
        overlay,
        graphics,
    })
}

/// Builds one variant, patches the delay section into it and installs it under `target/test-titles/<name>/`.
fn build(
    root: &Path,
    feature: Option<&str>,
    build_dir: &str,
    name: &str,
) -> Result<PathBuf, Box<dyn Error>> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .current_dir(root)
        .args(["build", "--release", "--manifest-path", MANIFEST])
        .args(["--target-dir", build_dir]);
    if let Some(feature) = feature {
        command.args(["--features", feature]);
    }
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!(
            "cargo build of the {name} test title failed ({}):\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let built = root.join(build_dir).join("release").join("basic.exe");
    let out_dir = root.join("target").join("test-titles").join(name);
    let mut bytes =
        fs::read(&built).map_err(|error| format!("cannot read {}: {error}", built.display()))?;
    patch_delay_import(&mut bytes)?;
    install_bytes(&bytes, &built, &out_dir)
}

/// Copies `built` to a staging name and renames it over `basic.exe`, so a reader
/// never sees a partly written file. A stale staging file from an earlier run is
/// removed first.
#[cfg(test)]
fn install_exe(built: &Path, out_dir: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let bytes = fs::read(built).map_err(|error| {
        format!(
            "cannot copy {} to {}: {error}",
            built.display(),
            staging_path(out_dir).display()
        )
    })?;
    install_bytes(&bytes, built, out_dir)
}

/// [`install_exe`]'s staging and rename for bytes the caller already holds (the built image with its patched
/// delay section). `source` only names the file in error messages.
fn install_bytes(bytes: &[u8], source: &Path, out_dir: &Path) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(out_dir)
        .map_err(|error| format!("cannot create {}: {error}", out_dir.display()))?;
    let staging = staging_path(out_dir);
    let destination = out_dir.join("basic.exe");
    match fs::remove_file(&staging) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot remove stale {}: {error}", staging.display()).into());
        }
    }
    fs::write(&staging, bytes).map_err(|error| {
        format!(
            "cannot copy {} to {}: {error}",
            source.display(),
            staging.display()
        )
    })?;
    fs::rename(&staging, &destination).map_err(|error| {
        format!(
            "cannot move {} to {}: {error}",
            staging.display(),
            destination.display()
        )
    })?;
    Ok(destination)
}

fn staging_path(out_dir: &Path) -> PathBuf {
    out_dir.join("basic.exe.tmp")
}

/// Appends the generated title's delay-load import as a new section, points the delay data directory at it, and
/// patches the fixture's `DELAY_IAT_RVA` marker with the slot's RVA. Returns the IAT slot's RVA.
///
/// The descriptor imports `emax_synthetic_delay.dll!DelayProbe`, a synthetic DLL that exists only in this table:
/// `emax-hle` answers it with a stub returning `0x7B`, so the fixture's call through the slot proves the loader
/// bound a delay-import address table, not just the normal one.
fn patch_delay_import(bytes: &mut Vec<u8>) -> Result<u32, Box<dyn Error>> {
    let nt = read_u32(bytes, 0x3c)? as usize;
    if bytes.get(nt..nt + 4) != Some(b"PE\0\0") {
        return Err("the generated image has no PE signature".into());
    }
    let coff = nt + 4;
    let optional = coff + 20;
    if read_u16(bytes, coff)? != 0x8664 {
        return Err("the generated image is not an AMD64 image".into());
    }
    if read_u16(bytes, optional)? != 0x20b {
        return Err("the generated image is not PE32+".into());
    }
    let optional_len = usize::from(read_u16(bytes, coff + 16)?);
    let directory = |index: usize| optional + 112 + 8 * index;
    if directory(13) + 8 > optional + optional_len {
        return Err("the generated image's optional header has no delay data directory".into());
    }
    if read_u32(bytes, directory(13))? != 0 || read_u32(bytes, directory(13) + 4)? != 0 {
        return Err("the generated image already carries a delay import directory".into());
    }
    let section_alignment = read_u32(bytes, optional + 32)?;
    let file_alignment = read_u32(bytes, optional + 36)?;
    if !section_alignment.is_power_of_two()
        || section_alignment < 0x1000
        || !file_alignment.is_power_of_two()
        || file_alignment == 0
    {
        return Err("the generated image's alignments are not usable".into());
    }
    let size_of_headers = read_u32(bytes, optional + 60)?;
    let sections = usize::from(read_u16(bytes, coff + 2)?);
    let section_table = optional + optional_len;
    let new_table_end = section_table
        .checked_add(40 * (sections + 1))
        .ok_or("the section table does not fit the image")?;
    if new_table_end > size_of_headers as usize || new_table_end > bytes.len() {
        return Err("the generated image's headers have no room for another section".into());
    }

    let new_rva = align_up(read_u32(bytes, optional + 56)?, section_alignment)?;
    let iat_rva = new_rva
        .checked_add(DELAY_IAT_OFFSET)
        .ok_or("the delay IAT RVA does not fit a u32")?;
    let section = delay_section(new_rva);
    let new_raw = align_up(
        u32::try_from(bytes.len()).map_err(|_| "the generated image is larger than 4 GiB")?,
        file_alignment,
    )?;
    let new_image_len = new_rva
        .checked_add(align_up(DELAY_SECTION_LEN, section_alignment)?)
        .ok_or("the patched image length does not fit a u32")?;

    let sentinel = find_sentinel(bytes)?;
    let new_count = u16::try_from(sections + 1)
        .map_err(|_| "the generated image has more sections than a PE header can number")?;

    write_u16(bytes, coff + 2, new_count)?;
    let header = section_table + 40 * sections;
    bytes[header..header + 40].fill(0);
    bytes[header..header + 8].copy_from_slice(DELAY_SECTION_NAME);
    write_u32(bytes, header + 8, DELAY_SECTION_LEN)?;
    write_u32(bytes, header + 12, new_rva)?;
    write_u32(bytes, header + 16, DELAY_SECTION_LEN)?;
    write_u32(bytes, header + 20, new_raw)?;
    write_u32(bytes, header + 36, DELAY_SECTION_CHARACTERISTICS)?;
    write_u32(bytes, optional + 56, new_image_len)?;
    write_u32(bytes, directory(13), new_rva)?;
    write_u32(bytes, directory(13) + 4, DELAY_DIRECTORY_LEN)?;
    bytes[sentinel..sentinel + 8].copy_from_slice(&u64::from(iat_rva).to_le_bytes());

    // The raw span is appended zero-padded to the file alignment, so every original raw range keeps its bytes and
    // the new section's raw data starts exactly where the previous file ended (rounded up).
    bytes.resize(new_raw as usize, 0);
    bytes.extend_from_slice(&section);
    Ok(iat_rva)
}

/// The one occurrence of the fixture's unpatched marker. Zero or several occurrences mean the generator cannot know
/// which static it must patch, so it refuses instead of guessing.
fn find_sentinel(bytes: &[u8]) -> Result<usize, Box<dyn Error>> {
    let marker = DELAY_IAT_SENTINEL.to_le_bytes();
    let positions: Vec<usize> = bytes
        .windows(marker.len())
        .enumerate()
        .filter_map(|(at, window)| (window == marker).then_some(at))
        .collect();
    match positions.as_slice() {
        [at] => Ok(*at),
        [] => Err("the fixture's delay IAT marker is missing from the generated image".into()),
        _ => Err(format!(
            "the fixture's delay IAT marker occurs {} times, so the generator cannot name the static",
            positions.len()
        )
        .into()),
    }
}

/// The appended section's bytes: one RVA-based delay descriptor, its terminator, the DLL name, the address table,
/// the name table and one hint/name entry.
fn delay_section(base_rva: u32) -> Vec<u8> {
    const DLL_NAME_OFFSET: u32 = 0x40;
    const NAME_TABLE_OFFSET: u32 = 0xA0;
    const HINT_NAME_OFFSET: u32 = 0xC0;
    const DLL_NAME: &[u8] = b"emax_synthetic_delay.dll\0";
    const PROBE_NAME: &[u8] = b"DelayProbe\0";

    let mut section = vec![0u8; DELAY_SECTION_LEN as usize];
    let at = |offset: u32| offset as usize;
    let hint_name_rva = base_rva + HINT_NAME_OFFSET;
    // `IMAGE_DELAYLOAD_DESCRIPTOR`: dlattrRva, the DLL name, the IAT, the name table, then the bound, unload and
    // timestamp fields as zero.
    section[at(0)..at(4)].copy_from_slice(&1u32.to_le_bytes());
    section[at(4)..at(8)].copy_from_slice(&(base_rva + DLL_NAME_OFFSET).to_le_bytes());
    section[at(12)..at(16)].copy_from_slice(&(base_rva + DELAY_IAT_OFFSET).to_le_bytes());
    section[at(16)..at(20)].copy_from_slice(&(base_rva + NAME_TABLE_OFFSET).to_le_bytes());
    section[at(DLL_NAME_OFFSET)..at(DLL_NAME_OFFSET) + DLL_NAME.len()].copy_from_slice(DLL_NAME);
    // The file's address-table slot starts as its name-table entry, like an ordinary import before binding; the
    // loader overwrites it with the stub thunk's address.
    section[at(DELAY_IAT_OFFSET)..at(DELAY_IAT_OFFSET) + 8]
        .copy_from_slice(&u64::from(hint_name_rva).to_le_bytes());
    section[at(NAME_TABLE_OFFSET)..at(NAME_TABLE_OFFSET) + 8]
        .copy_from_slice(&u64::from(hint_name_rva).to_le_bytes());
    // A zero hint followed by the imported name.
    section[at(HINT_NAME_OFFSET + 2)..at(HINT_NAME_OFFSET + 2) + PROBE_NAME.len()]
        .copy_from_slice(PROBE_NAME);
    section
}

/// `value` rounded up to `alignment`, which is a power of two.
fn align_up(value: u32, alignment: u32) -> Result<u32, Box<dyn Error>> {
    value
        .checked_add(alignment - 1)
        .map(|rounded| rounded & !(alignment - 1))
        .ok_or_else(|| "the generated image length overflows while rounding".into())
}

fn read_u16(bytes: &[u8], at: usize) -> Result<u16, Box<dyn Error>> {
    let raw = bytes
        .get(at..at + 2)
        .ok_or_else(|| format!("the generated image is truncated at {at:#x}"))?;
    Ok(u16::from_le_bytes(raw.try_into().map_err(|_| "two bytes")?))
}

fn read_u32(bytes: &[u8], at: usize) -> Result<u32, Box<dyn Error>> {
    let raw = bytes
        .get(at..at + 4)
        .ok_or_else(|| format!("the generated image is truncated at {at:#x}"))?;
    Ok(u32::from_le_bytes(
        raw.try_into().map_err(|_| "four bytes")?,
    ))
}

fn write_u16(bytes: &mut [u8], at: usize, value: u16) -> Result<(), Box<dyn Error>> {
    let raw = bytes
        .get_mut(at..at + 2)
        .ok_or_else(|| format!("the generated image is truncated at {at:#x}"))?;
    raw.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn write_u32(bytes: &mut [u8], at: usize, value: u32) -> Result<(), Box<dyn Error>> {
    let raw = bytes
        .get_mut(at..at + 4)
        .ok_or_else(|| format!("the generated image is truncated at {at:#x}"))?;
    raw.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Resolves `..` lexically, so the printed path stays readable without touching the
/// file system the way `canonicalize` would.
fn without_parent_components(path: &Path) -> PathBuf {
    let mut cleaned = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir if cleaned.file_name().is_some() => {
                cleaned.pop();
            }
            other => cleaned.push(other),
        }
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    /// True when `haystack` holds `needle` under ASCII case. The linker writes a `raw-dylib` DLL name in its own case,
    /// so a name check may not depend on the spelling the fixture source used.
    fn contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
    }

    fn u16_at(bytes: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes(bytes[offset..offset + 2].try_into().expect("2 bytes"))
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("4 bytes"))
    }

    fn u64_at(bytes: &[u8], offset: usize) -> u64 {
        u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("8 bytes"))
    }

    /// The section headers of a PE32+ image: (name, virtual address, virtual size, raw offset, raw size,
    /// characteristics) in table order.
    fn sections(bytes: &[u8]) -> Vec<(String, u32, u32, u32, u32, u32)> {
        let nt = u32_at(bytes, 0x3c) as usize;
        let coff = nt + 4;
        let optional = coff + 20;
        let count = usize::from(u16_at(bytes, coff + 2));
        let optional_len = usize::from(u16_at(bytes, coff + 16));
        let table = optional + optional_len;
        (0..count)
            .map(|index| {
                let at = table + 40 * index;
                let name = String::from_utf8_lossy(&bytes[at..at + 8])
                    .trim_end_matches('\0')
                    .to_owned();
                (
                    name,
                    u32_at(bytes, at + 12),
                    u32_at(bytes, at + 8),
                    u32_at(bytes, at + 20),
                    u32_at(bytes, at + 16),
                    u32_at(bytes, at + 36),
                )
            })
            .collect()
    }

    fn directory(bytes: &[u8], index: usize) -> (u32, u32) {
        let nt = u32_at(bytes, 0x3c) as usize;
        let optional = nt + 4 + 20;
        (
            u32_at(bytes, optional + 112 + 8 * index),
            u32_at(bytes, optional + 112 + 8 * index + 4),
        )
    }

    /// Maps an RVA to a file offset through the section table, like the loader's parser.
    fn rva_to_offset(bytes: &[u8], rva: u32, len: u32) -> Option<usize> {
        for (_, virtual_address, virtual_size, raw_offset, raw_size, _) in sections(bytes) {
            let span = raw_size.min(virtual_size);
            if rva >= virtual_address && rva + len <= virtual_address + span {
                return Some((raw_offset + (rva - virtual_address)) as usize);
            }
        }
        None
    }

    #[test]
    fn parent_components_are_resolved_lexically() {
        let cleaned =
            without_parent_components(Path::new("repo").join("xtask").join("..").as_path());
        assert_eq!(cleaned, Path::new("repo"));
    }

    #[test]
    fn install_replaces_a_stale_staging_file_and_leaves_no_tmp() {
        let dir = TempDir::new("install-stale");
        let built = dir.join("built.exe");
        fs::write(&built, b"fresh").expect("write built exe");
        let out_dir = dir.join("out");
        fs::create_dir_all(&out_dir).expect("create out dir");
        fs::write(out_dir.join("basic.exe"), b"old").expect("write old exe");
        fs::write(out_dir.join("basic.exe.tmp"), b"stale partial").expect("write stale tmp");

        let destination = install_exe(&built, &out_dir).expect("install succeeds");

        assert_eq!(
            fs::read(&destination).expect("read installed exe"),
            b"fresh"
        );
        assert!(!out_dir.join("basic.exe.tmp").exists());
    }

    #[test]
    fn install_errors_name_both_paths() {
        let dir = TempDir::new("install-missing");
        let built = dir.join("missing.exe");
        let out_dir = dir.join("out");
        let staging = out_dir.join("basic.exe.tmp");

        let message = install_exe(&built, &out_dir)
            .expect_err("a missing source must fail")
            .to_string();

        assert!(message.contains(&built.display().to_string()), "{message}");
        assert!(
            message.contains(&staging.display().to_string()),
            "{message}"
        );
    }

    #[test]
    fn the_delay_section_describes_the_synthetic_delay_import() {
        let section = delay_section(0x8000);
        let rva = |offset: usize| u32_at(&section, offset);

        assert_eq!(rva(0), 1, "dlattrRva");
        assert_eq!(rva(4), 0x8040, "the DLL name");
        assert_eq!(rva(12), 0x8080, "the address table");
        assert_eq!(rva(16), 0x80A0, "the name table");
        assert_eq!(
            &section[0x20..0x40],
            [0u8; 32],
            "the descriptor list is terminated"
        );
        assert_eq!(
            &section[0x40..0x40 + b"emax_synthetic_delay.dll\0".len()],
            b"emax_synthetic_delay.dll\0"
        );
        assert_eq!(u64_at(&section, 0xA0), 0x80C0, "the name table's entry");
        assert_eq!(u64_at(&section, 0xA8), 0, "the name table is terminated");
        assert_eq!(section[0xC2], b'D');
        assert_eq!(&section[0xC2..0xC2 + 11], b"DelayProbe\0");
    }

    #[test]
    fn patch_appends_one_section_and_points_the_delay_directory_at_it() {
        let mut bytes = minimal_image();
        let nt = u32_at(&bytes, 0x3c) as usize;
        let coff = nt + 4;
        let optional = coff + 20;
        let before_image_len = u32_at(&bytes, optional + 56);
        let before_sections = u16_at(&bytes, coff + 2);
        let sentinel_at = bytes
            .windows(8)
            .position(|window| window == DELAY_IAT_SENTINEL.to_le_bytes())
            .expect("the fixture carries the marker");

        let iat_rva = patch_delay_import(&mut bytes).expect("the image patches");

        let table = sections(&bytes);
        assert_eq!(
            u16_at(&bytes, coff + 2),
            before_sections + 1,
            "one section is added"
        );
        let (name, virtual_address, virtual_size, raw_offset, raw_size, characteristics) =
            table.last().expect("the new section is last").clone();
        assert_eq!(name, ".emaxdl");
        assert_eq!(
            virtual_address, before_image_len,
            "appended after the image"
        );
        assert_eq!(virtual_size, DELAY_SECTION_LEN);
        assert_eq!(raw_size, DELAY_SECTION_LEN);
        assert!(
            raw_offset as usize >= sentinel_at + 8,
            "the raw data is appended, never overlapping the fixture's bytes"
        );
        assert_eq!(characteristics, DELAY_SECTION_CHARACTERISTICS);
        assert_eq!(
            u32_at(&bytes, optional + 56),
            virtual_address + 0x1000,
            "the image grows by one section alignment"
        );
        assert_eq!(
            directory(&bytes, 13),
            (virtual_address, DELAY_DIRECTORY_LEN),
            "the delay directory names the new section"
        );

        let descriptor =
            rva_to_offset(&bytes, virtual_address, 32).expect("the descriptor is backed");
        assert_eq!(u32_at(&bytes, descriptor), 1, "dlattrRva");
        assert_eq!(
            u32_at(&bytes, descriptor + 12),
            iat_rva,
            "the descriptor's address table is the slot the marker names"
        );
        assert_eq!(
            iat_rva,
            virtual_address + DELAY_IAT_OFFSET,
            "the returned RVA is the slot's"
        );
        assert_eq!(
            u64_at(&bytes, sentinel_at),
            u64::from(iat_rva),
            "the fixture's marker now holds the slot's RVA"
        );
        let name_offset = rva_to_offset(&bytes, u32_at(&bytes, descriptor + 4), 1)
            .expect("the DLL name is backed");
        assert!(
            bytes[name_offset..].starts_with(b"emax_synthetic_delay.dll\0"),
            "the descriptor names the synthetic delay DLL"
        );
        assert!(
            !contains(&bytes, &DELAY_IAT_SENTINEL.to_le_bytes()),
            "the unpatched marker does not survive"
        );
    }

    #[test]
    fn patch_refuses_an_image_without_the_marker() {
        let mut bytes = minimal_image();
        let marker = DELAY_IAT_SENTINEL.to_le_bytes();
        let at = bytes
            .windows(8)
            .position(|window| window == marker)
            .expect("the fixture carries the marker");
        bytes[at] ^= 0xFF;

        let message = patch_delay_import(&mut bytes)
            .expect_err("an image the fixture cannot be found in is refused")
            .to_string();

        assert!(message.contains("marker"), "{message}");
    }

    #[test]
    fn patch_refuses_a_duplicate_marker() {
        let mut bytes = minimal_image();
        bytes[0x300..0x308].copy_from_slice(&DELAY_IAT_SENTINEL.to_le_bytes());

        let message = patch_delay_import(&mut bytes)
            .expect_err("two markers name no single static")
            .to_string();

        assert!(message.contains("occurs 2 times"), "{message}");
    }

    #[test]
    fn patch_refuses_an_image_without_header_room() {
        let mut bytes = minimal_image();
        let nt = u32_at(&bytes, 0x3c) as usize;
        let optional = nt + 24;
        // The two-section fixture's third header would end at 0x1C0; one byte less is not enough.
        bytes[optional + 60..optional + 64].copy_from_slice(&0x1BFu32.to_le_bytes());

        let message = patch_delay_import(&mut bytes)
            .expect_err("a header table with no room is refused")
            .to_string();

        assert!(message.contains("room"), "{message}");
    }

    #[test]
    fn patch_refuses_an_image_that_already_has_a_delay_directory() {
        let mut bytes = minimal_image();
        let nt = u32_at(&bytes, 0x3c) as usize;
        let directory = nt + 24 + 112 + 8 * 13;
        bytes[directory..directory + 4].copy_from_slice(&0x2000u32.to_le_bytes());
        bytes[directory + 4..directory + 8].copy_from_slice(&64u32.to_le_bytes());

        let message = patch_delay_import(&mut bytes)
            .expect_err("a second delay directory is refused")
            .to_string();

        assert!(message.contains("already carries"), "{message}");
    }

    #[test]
    fn patch_refuses_unusable_alignments() {
        let mut bytes = minimal_image();
        let nt = u32_at(&bytes, 0x3c) as usize;
        let optional = nt + 24;
        // FileAlignment must be a power of two; three is not.
        bytes[optional + 36..optional + 40].copy_from_slice(&3u32.to_le_bytes());

        let message = patch_delay_import(&mut bytes)
            .expect_err("a non-power-of-two file alignment is refused")
            .to_string();

        assert!(message.contains("alignments"), "{message}");
    }

    /// A PE32+ image with two sections and the sentinel in its second raw span: just enough of the headers
    /// `patch_delay_import` reads, with file room for one more section header.
    fn minimal_image() -> Vec<u8> {
        let mut bytes = vec![0u8; 0x600];
        bytes[0..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
        let coff = 0x44;
        bytes[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes());
        bytes[coff + 2..coff + 4].copy_from_slice(&2u16.to_le_bytes());
        bytes[coff + 16..coff + 18].copy_from_slice(&0xF0u16.to_le_bytes());
        let optional = coff + 20;
        bytes[optional..optional + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        bytes[optional + 32..optional + 36].copy_from_slice(&0x1000u32.to_le_bytes());
        bytes[optional + 36..optional + 40].copy_from_slice(&0x200u32.to_le_bytes());
        bytes[optional + 56..optional + 60].copy_from_slice(&0x3000u32.to_le_bytes());
        bytes[optional + 60..optional + 64].copy_from_slice(&0x400u32.to_le_bytes());
        let table = optional + 0xF0;
        // `.text` at RVA 0x1000, raw 0x400..0x600, and `.data` at RVA 0x2000, raw 0x200..0x400.
        for (index, (name, rva, raw, span)) in [
            (b".text\0\0\0", 0x1000u32, 0x400u32, 0x200u32),
            (b".data\0\0\0", 0x2000, 0x200, 0x200),
        ]
        .into_iter()
        .enumerate()
        {
            let at = table + 40 * index;
            bytes[at..at + 8].copy_from_slice(name);
            bytes[at + 8..at + 12].copy_from_slice(&span.to_le_bytes());
            bytes[at + 12..at + 16].copy_from_slice(&rva.to_le_bytes());
            bytes[at + 16..at + 20].copy_from_slice(&span.to_le_bytes());
            bytes[at + 20..at + 24].copy_from_slice(&raw.to_le_bytes());
        }
        // The fixture's marker, in `.data`'s raw span.
        bytes[0x240..0x248].copy_from_slice(&DELAY_IAT_SENTINEL.to_le_bytes());
        bytes
    }

    #[test]
    #[ignore = "builds the test title; run with --run-ignored"]
    fn generated_test_title_is_a_pe32plus_exe_with_console_imports() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let artifacts = run(&root).expect("gen-test-title succeeds");
        let exe = &artifacts.baseline;
        assert!(
            !exe.components().any(|part| part == Component::ParentDir),
            "returned path has no `..`: {}",
            exe.display()
        );
        let bytes = fs::read(exe).expect("read generated exe");

        assert_eq!(&bytes[..2], b"MZ");
        let e_lfanew = u32_at(&bytes, 0x3c) as usize;
        assert_eq!(&bytes[e_lfanew..e_lfanew + 4], b"PE\0\0");
        let optional = e_lfanew + 24;
        assert_eq!(u16_at(&bytes, optional), 0x20b, "PE32+ optional header");

        assert!(contains(&bytes, b"kernelx.dll"));
        assert!(contains(&bytes, b"xgameruntime.dll"));
        assert!(contains(&bytes, b"emax_synthetic_ordinals.dll"));

        // The delay-load import the fixture calls through is real in the generated image, not just in the rule table.
        let (delay_rva, delay_size) = directory(&bytes, 13);
        assert_ne!(delay_rva, 0, "delay import directory present");
        assert_eq!(delay_size, DELAY_DIRECTORY_LEN);
        let descriptor =
            rva_to_offset(&bytes, delay_rva, 32).expect("the delay descriptor is file-backed");
        assert_eq!(u32_at(&bytes, descriptor), 1, "dlattrRva");
        let name_at = rva_to_offset(
            &bytes,
            u32_at(&bytes, descriptor + 4),
            b"emax_synthetic_delay.dll\0".len() as u32,
        )
        .expect("the delay DLL name is file-backed");
        assert_eq!(
            &bytes[name_at..name_at + b"emax_synthetic_delay.dll\0".len()],
            b"emax_synthetic_delay.dll\0"
        );
        let table_at = rva_to_offset(&bytes, u32_at(&bytes, descriptor + 16), 16)
            .expect("the delay name table is file-backed");
        let hint_name_rva = u32_at(&bytes, table_at);
        let hint_name =
            rva_to_offset(&bytes, hint_name_rva, 13).expect("the hint/name entry is file-backed");
        assert_eq!(&bytes[hint_name + 2..hint_name + 13], b"DelayProbe\0");
        let iat_at =
            rva_to_offset(&bytes, u32_at(&bytes, descriptor + 12), 8).expect("the IAT is backed");
        assert_eq!(
            u64_at(&bytes, iat_at),
            u64::from(hint_name_rva),
            "the file's slot still names its thunk, ready for binding"
        );
        assert!(
            !contains(&bytes, &DELAY_IAT_SENTINEL.to_le_bytes()),
            "the fixture's delay IAT marker was patched with the slot's RVA"
        );
        let new_section = sections(&bytes)
            .into_iter()
            .find(|(name, ..)| name == ".emaxdl")
            .expect("the patched section is present");
        assert_eq!(new_section.1, delay_rva, "the directory names the section");

        // The generated title's unwind coverage: the exception directory lists at least one function whose unwind
        // record is a version-1 x64 record, which is what Windows' dispatcher accepts from `RtlAddFunctionTable`.
        let (exception_rva, exception_size) = directory(&bytes, 3);
        assert_ne!(exception_rva, 0, "exception directory present");
        assert!(exception_size >= 12, "at least one RUNTIME_FUNCTION");
        let functions = rva_to_offset(&bytes, exception_rva, exception_size)
            .expect("the exception table is file-backed");
        let executable_sections: Vec<(u32, u32)> = sections(&bytes)
            .into_iter()
            .filter(|(_, _, _, _, _, characteristics)| characteristics & 0x2000_0000 != 0)
            .map(|(_, virtual_address, virtual_size, _, raw_size, _)| {
                (virtual_address, virtual_size.max(raw_size))
            })
            .collect();
        let mut covered = 0usize;
        for index in 0..(exception_size / 12) as usize {
            let function = functions + 12 * index;
            let begin = u32_at(&bytes, function);
            let end = u32_at(&bytes, function + 4);
            let unwind_rva = u32_at(&bytes, function + 8);
            assert!(begin < end, "entry {index} has a forward range");
            assert!(
                executable_sections
                    .iter()
                    .any(|(start, span)| begin >= *start && end <= start + span),
                "entry {index} covers executable section bytes"
            );
            let unwind = rva_to_offset(&bytes, unwind_rva, 4)
                .unwrap_or_else(|| panic!("entry {index}'s unwind record is file-backed"));
            assert_eq!(
                bytes[unwind] & 0x7,
                1,
                "entry {index}'s unwind record is version 1"
            );
            covered += 1;
        }
        assert!(covered > 0, "the title has callable unwind coverage");

        // The overlay variant is a separate build, and the baseline image must not have gained its imports: the six
        // KERNELBASE names and their DLL belong to `overlay-fixture` only.
        assert!(
            !contains_ignore_ascii_case(&bytes, b"kernelbase.dll"),
            "the baseline artifact never imports from KERNELBASE"
        );
        assert!(
            !artifacts
                .overlay
                .components()
                .any(|part| part == Component::ParentDir),
            "the overlay path has no `..`: {}",
            artifacts.overlay.display()
        );
        let overlay = fs::read(&artifacts.overlay).expect("read the overlay artifact");
        assert!(
            contains_ignore_ascii_case(&overlay, b"kernelbase.dll"),
            "the overlay artifact imports from KERNELBASE"
        );
        for name in [
            "CreateFileW",
            "ReadFile",
            "WriteFile",
            "CloseHandle",
            "DeleteFileW",
            "GetLastError",
        ] {
            assert!(
                contains_ignore_ascii_case(&overlay, name.as_bytes()),
                "the overlay artifact imports {name}"
            );
        }
    }
}
