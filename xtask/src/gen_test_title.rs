//! Builds the synthetic test title under `test-titles/` five times: the baseline image to
//! `target/test-titles/basic/basic.exe`, the `overlay-fixture` variant to
//! `target/test-titles/overlay/basic.exe`, the `graphics-fixture` variant to
//! `target/test-titles/graphics/basic.exe`, the `startup-fixture` variant to
//! `target/test-titles/startup/basic.exe`, and the `runtime-fixture` variant to
//! `target/test-titles/runtime/basic.exe`, each from its own build directory. The builds are
//! distinct so the baseline artifact never carries a variant's imports.
//!
//! The copied image is not the linker's output verbatim: [`patch_delay_import`] appends one read-write section
//! carrying a delay-load import descriptor and patches the RVA the fixture's own delay-IAT call uses. That is how
//! the generator proves the loader's delay-table binding without an SDK header, `.lib` file or delay-load helper.
//!
//! Two further artifacts derive from the baseline bytes: [`patch_guard_metadata`] appends a read-only section holding
//! the accepted `GuardFlags == 0` load config, its slots and one opaque CF-table entry, with `DIR64` relocations for
//! every VA field and nonzero slot content. `target/test-titles/guarded/basic.exe` is the accepted table profile,
//! `target/test-titles/guarded-active/basic.exe` sets `GuardFlags = 0x100` for the typed pre-entry refusal, and
//! `target/test-titles/guarded-zero-table/basic.exe` carries the verified zero-table profile: the backed CFG
//! check/dispatch pair with the table field absent and the count zero.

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
/// The startup variant's own build directory: a distinct tree, so its feature's two runtime-contract imports never
/// leak into the baseline, overlay or graphics images.
const STARTUP_BUILD_DIR: &str = "target/test-titles-build-startup";
/// The feature that adds the startup-entry mode and the two `api-ms-win-crt-runtime-l1-1-0` imports.
const STARTUP_FEATURE: &str = "startup-fixture";
/// The runtime variant's own build directory: a distinct tree, so its feature's three argv imports never leak into
/// the baseline, overlay, graphics or startup images.
const RUNTIME_BUILD_DIR: &str = "target/test-titles-build-runtime";
/// The feature that adds the argv mode and the three `api-ms-win-crt-runtime-l1-1-0` argv imports.
const RUNTIME_FEATURE: &str = "runtime-fixture";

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

/// The sentinel seed and step. Each expected RVA's initial value is derived, so neither the fixture nor this generator
/// carries a table of key-like literals; both use this same derivation.
const GUARD_SENTINEL_SEED: u64 = 0x8F1D_2C4A_6B3E_5A71;
const GUARD_SENTINEL_STEP: u64 = 0x9E37_79B9_7F4A_7C15;

const fn guard_sentinel(index: usize) -> u64 {
    let mixed = GUARD_SENTINEL_SEED.wrapping_add(
        (index as u64)
            .wrapping_add(1)
            .wrapping_mul(GUARD_SENTINEL_STEP),
    );
    let mixed = mixed ^ (mixed >> 30);
    let mixed = mixed.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed ^ (mixed >> 27)
}

/// The 12 RVAs the guard-probe fixture expects. The fixture carries the same values as its initial values; this
/// generator finds the block once and replaces each sentinel with the artifact's real RVA, so the two cannot silently
/// disagree. Order: load config, CF check slot, CF dispatch slot, CF table, CF check target, CF dispatch target, XFG
/// check slot, XFG dispatch slot, XFG table-dispatch slot, XFG check target, XFG dispatch target, CastGuard slot.
const GUARD_SENTINEL: [u64; 12] = [
    guard_sentinel(0),
    guard_sentinel(1),
    guard_sentinel(2),
    guard_sentinel(3),
    guard_sentinel(4),
    guard_sentinel(5),
    guard_sentinel(6),
    guard_sentinel(7),
    guard_sentinel(8),
    guard_sentinel(9),
    guard_sentinel(10),
    guard_sentinel(11),
];
/// The block's leading and trailing tag. The fixture's static wraps the sentinels in it, so the generator names that
/// one object even when the compiler materialises a second copy of the bare constants for its comparisons.
const GUARD_SENTINEL_TAG: u64 = 0x0E5A_F17E_D00D_5EED;
/// The guard section's name, NUL-padded to the eight bytes a section header holds.
const GUARD_SECTION_NAME: &[u8; 8] = b".emaxgd\0";
/// Initialised data, readable only: the loader rebases it while the mapping is writable, then protects it read-only.
const GUARD_SECTION_CHARACTERISTICS: u32 = 0x4000_0040;
/// The guard section's file and virtual span: the load config, six slots, the table and the cookie slot.
const GUARD_SECTION_LEN: u32 = 0x200;
/// `IMAGE_LOAD_CONFIG_DIRECTORY64`'s proven size.
const LOAD_CONFIG_LEN: u32 = 0x140;
/// The load config's data-directory index.
const LOAD_CONFIG_DIRECTORY: usize = 10;
/// The security-cookie slot, which the existing rule requires to be backed.
const SECURITY_COOKIE_OFFSET: u32 = 0x180;
/// The CFG check and dispatch slots.
const CF_CHECK_SLOT_OFFSET: u32 = 0x140;
const CF_DISPATCH_SLOT_OFFSET: u32 = 0x148;
/// The XFG check, dispatch and table-dispatch slots.
const XFG_CHECK_SLOT_OFFSET: u32 = 0x150;
const XFG_DISPATCH_SLOT_OFFSET: u32 = 0x158;
const XFG_TABLE_DISPATCH_SLOT_OFFSET: u32 = 0x160;
/// The CastGuard failure-mode slot.
const CAST_GUARD_SLOT_OFFSET: u32 = 0x168;
/// The one-entry CF table. Its entry is opaque: the profile never interprets it.
const CF_TABLE_OFFSET: u32 = 0x170;
/// The load-config fields the patch writes, in the order the relocations cover them.
const SECURITY_COOKIE_AT: usize = 0x58;
const CF_CHECK_AT: usize = 0x70;
const CF_DISPATCH_AT: usize = 0x78;
const CF_TABLE_AT: usize = 0x80;
const CF_COUNT_AT: usize = 0x88;
const GUARD_FLAGS_AT: usize = 0x90;
const XFG_CHECK_AT: usize = 0x118;
const XFG_DISPATCH_AT: usize = 0x120;
const XFG_TABLE_DISPATCH_AT: usize = 0x128;
const CAST_GUARD_AT: usize = 0x130;

/// The `DIR64` relocation offsets: every load-config VA field and every nonzero slot content, in table order.
const GUARD_RELOCATION_OFFSETS: [usize; 13] = [
    SECURITY_COOKIE_AT,
    CF_CHECK_AT,
    CF_DISPATCH_AT,
    CF_TABLE_AT,
    XFG_CHECK_AT,
    XFG_DISPATCH_AT,
    XFG_TABLE_DISPATCH_AT,
    CAST_GUARD_AT,
    CF_CHECK_SLOT_OFFSET as usize,
    CF_DISPATCH_SLOT_OFFSET as usize,
    XFG_CHECK_SLOT_OFFSET as usize,
    XFG_DISPATCH_SLOT_OFFSET as usize,
    XFG_TABLE_DISPATCH_SLOT_OFFSET as usize,
];

/// The relocation offsets one guard variant carries. The zero-table profile's table field stays zero on disk, so it
/// has no relocation; every other VA field and nonzero slot content is still covered.
fn guard_relocation_offsets(variant: GuardVariant) -> Vec<usize> {
    GUARD_RELOCATION_OFFSETS
        .into_iter()
        .filter(|offset| !(variant.zero_table() && *offset == CF_TABLE_AT))
        .collect()
}

/// `IMAGE_GUARD_CF_INSTRUMENTED` (`winnt.h`): the active control's flags, refused before entry.
const ACTIVE_GUARD_FLAGS: u32 = 0x100;

/// The guard artifacts the generator derives from the baseline bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GuardVariant {
    /// The accepted table profile: one opaque CF-table entry, `GuardFlags = 0`.
    Table,
    /// The same table profile with `GuardFlags = 0x100`, refused before entry.
    Active,
    /// The verified zero-table profile: the backed CF check/dispatch pair, table absent and count zero, flags zero.
    ZeroTable,
}

impl GuardVariant {
    fn zero_table(self) -> bool {
        self == Self::ZeroTable
    }

    fn flags(self) -> u32 {
        match self {
            Self::Active => ACTIVE_GUARD_FLAGS,
            Self::Table | Self::ZeroTable => 0,
        }
    }
}

/// `IMAGE_DLLCHARACTERISTICS_GUARD_CF` (`winnt.h`): the observed shape sets it.
const GUARD_CF_DLL_CHARACTERISTIC: u16 = 0x4000;
/// `IMAGE_REL_BASED_DIR64` and `IMAGE_REL_BASED_ABSOLUTE` (`winnt.h`).
const KIND_DIR64: u16 = 10;

/// The eight artifacts one generator run produces.
pub struct Artifacts {
    /// `target/test-titles/basic/basic.exe`: the baseline title, with its current build options and import table.
    pub baseline: PathBuf,
    /// `target/test-titles/overlay/basic.exe`: the same title built with [`OVERLAY_FEATURE`].
    pub overlay: PathBuf,
    /// `target/test-titles/graphics/basic.exe`: the same title built with [`GRAPHICS_FEATURE`].
    pub graphics: PathBuf,
    /// `target/test-titles/startup/basic.exe`: the same title built with [`STARTUP_FEATURE`]. The launcher's
    /// `run_test_title_startup_imports_cross_the_mapped_iat` test reads the installed file directly.
    #[expect(
        dead_code,
        reason = "the launcher test consumes the installed artifact, not this return field"
    )]
    pub startup: PathBuf,
    /// `target/test-titles/runtime/basic.exe`: the same title built with [`RUNTIME_FEATURE`]. The launcher's
    /// `run_test_title_argv_is_title_owned` test reads the installed file directly.
    #[expect(
        dead_code,
        reason = "the launcher test consumes the installed artifact, not this return field"
    )]
    pub runtime: PathBuf,
    /// `target/test-titles/guarded/basic.exe`: the baseline bytes with the accepted inactive guard table profile.
    pub guarded: PathBuf,
    /// `target/test-titles/guarded-active/basic.exe`: the same image with `GuardFlags = 0x100`.
    pub guarded_active: PathBuf,
    /// `target/test-titles/guarded-zero-table/basic.exe`: the verified zero-table profile.
    pub guarded_zero_table: PathBuf,
}

pub fn run(root: &Path) -> Result<Artifacts, Box<dyn Error>> {
    let root = without_parent_components(root);
    let (baseline_built, baseline_bytes) = build(&root, None, BUILD_DIR, "basic")?;
    let (overlay_built, overlay_bytes) =
        build(&root, Some(OVERLAY_FEATURE), OVERLAY_BUILD_DIR, "overlay")?;
    let (graphics_built, graphics_bytes) = build(
        &root,
        Some(GRAPHICS_FEATURE),
        GRAPHICS_BUILD_DIR,
        "graphics",
    )?;
    let (startup_built, startup_bytes) =
        build(&root, Some(STARTUP_FEATURE), STARTUP_BUILD_DIR, "startup")?;
    let (runtime_built, runtime_bytes) =
        build(&root, Some(RUNTIME_FEATURE), RUNTIME_BUILD_DIR, "runtime")?;

    // Patch all three guard variants before installing anything: a failed patch leaves the last complete artifact set
    // in place instead of a fresh baseline/overlay beside stale guard artifacts.
    let mut guarded_bytes = baseline_bytes.clone();
    patch_guard_metadata(&mut guarded_bytes, GuardVariant::Table)?;
    let mut guarded_active_bytes = baseline_bytes.clone();
    patch_guard_metadata(&mut guarded_active_bytes, GuardVariant::Active)?;
    let mut guarded_zero_table_bytes = baseline_bytes.clone();
    patch_guard_metadata(&mut guarded_zero_table_bytes, GuardVariant::ZeroTable)?;

    let out_dir = |name: &str| root.join("target").join("test-titles").join(name);
    let baseline = install_bytes(&baseline_bytes, &baseline_built, &out_dir("basic"))?;
    let overlay = install_bytes(&overlay_bytes, &overlay_built, &out_dir("overlay"))?;
    let graphics = install_bytes(&graphics_bytes, &graphics_built, &out_dir("graphics"))?;
    let startup = install_bytes(&startup_bytes, &startup_built, &out_dir("startup"))?;
    let runtime = install_bytes(&runtime_bytes, &runtime_built, &out_dir("runtime"))?;
    let guarded = install_bytes(&guarded_bytes, &baseline_built, &out_dir("guarded"))?;
    let guarded_active = install_bytes(
        &guarded_active_bytes,
        &baseline_built,
        &out_dir("guarded-active"),
    )?;
    let guarded_zero_table = install_bytes(
        &guarded_zero_table_bytes,
        &baseline_built,
        &out_dir("guarded-zero-table"),
    )?;

    Ok(Artifacts {
        baseline,
        overlay,
        graphics,
        startup,
        runtime,
        guarded,
        guarded_active,
        guarded_zero_table,
    })
}

/// Builds one variant and patches the delay section into its bytes. Nothing is installed here: [`run`] installs every
/// artifact only after both guard patches have succeeded.
fn build(
    root: &Path,
    feature: Option<&str>,
    build_dir: &str,
    name: &str,
) -> Result<(PathBuf, Vec<u8>), Box<dyn Error>> {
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
    let mut bytes =
        fs::read(&built).map_err(|error| format!("cannot read {}: {error}", built.display()))?;
    patch_delay_import(&mut bytes)?;
    Ok((built, bytes))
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

/// Appends the guard section, its load config and the relocations that rebase it, then patches the fixture's expected
/// RVAs. [`GuardVariant::Active`] writes `GuardFlags = 0x100` for the pre-entry refusal control; the accepted table
/// profile is [`GuardVariant::Table`], and [`GuardVariant::ZeroTable`] omits the CF table field and its relocation.
///
/// The section is ordinary read-only initialised data. Every VA field and every nonzero slot content carries a `DIR64`
/// relocation, so the loader's ordinary relocation pass rebases them before the section is protected; no runtime guard
/// initialisation is expected.
fn patch_guard_metadata(bytes: &mut Vec<u8>, variant: GuardVariant) -> Result<(), Box<dyn Error>> {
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
    if directory(LOAD_CONFIG_DIRECTORY) + 8 > optional + optional_len {
        return Err("the generated image's optional header has no load config directory".into());
    }
    if read_u32(bytes, directory(LOAD_CONFIG_DIRECTORY))? != 0
        || read_u32(bytes, directory(LOAD_CONFIG_DIRECTORY) + 4)? != 0
    {
        return Err("the generated image already carries a load config directory".into());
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
    let size_of_image = read_u32(bytes, optional + 56)?;
    let preferred_base = read_u64(bytes, optional + 24)?;
    let entry_rva = read_u32(bytes, optional + 16)?;
    let sections = usize::from(read_u16(bytes, coff + 2)?);
    let section_table = optional + optional_len;
    let new_table_end = section_table
        .checked_add(40 * (sections + 1))
        .ok_or("the section table does not fit the image")?;
    if new_table_end > size_of_headers as usize || new_table_end > bytes.len() {
        return Err("the generated image's headers have no room for another section".into());
    }

    let mut reloc = None;
    for index in 0..sections {
        let at = section_table + 40 * index;
        if bytes.get(at..at + 8) == Some(b".reloc\0\0") {
            reloc = Some((
                at,
                read_u32(bytes, at + 8)?,
                read_u32(bytes, at + 12)?,
                read_u32(bytes, at + 16)?,
                read_u32(bytes, at + 20)?,
            ));
        }
    }
    let (reloc_header, reloc_virtual_size, reloc_rva, reloc_raw_size, reloc_raw) =
        reloc.ok_or("the generated image has no .reloc section")?;
    let reloc_directory_rva = read_u32(bytes, directory(5))?;
    let reloc_directory_size = read_u32(bytes, directory(5) + 4)?;
    if reloc_directory_size < 8 || reloc_directory_rva < reloc_rva {
        return Err("the generated image's relocation directory is unusable".into());
    }
    let reloc_directory_offset = reloc_directory_rva - reloc_rva;
    let reloc_directory_end = reloc_directory_offset
        .checked_add(reloc_directory_size)
        .ok_or("the relocation directory does not fit the image")?;
    if reloc_directory_end > reloc_raw_size {
        return Err("the generated image's relocation directory is not inside .reloc".into());
    }

    let sentinel_at = find_guard_sentinel(bytes)?;

    let guard_rva = align_up(size_of_image, section_alignment)?;
    let new_raw = align_up(
        u32::try_from(bytes.len()).map_err(|_| "the generated image is larger than 4 GiB")?,
        file_alignment,
    )?;
    let new_image_len = guard_rva
        .checked_add(align_up(GUARD_SECTION_LEN, section_alignment)?)
        .ok_or("the patched image length does not fit a u32")?;

    let va = |offset: u32| preferred_base.wrapping_add(u64::from(guard_rva + offset));
    let target = preferred_base.wrapping_add(u64::from(entry_rva));
    let mut section = vec![0u8; GUARD_SECTION_LEN as usize];
    write_u32(&mut section, 0, LOAD_CONFIG_LEN)?;
    write_u64(&mut section, SECURITY_COOKIE_AT, va(SECURITY_COOKIE_OFFSET))?;
    write_u64(&mut section, CF_CHECK_AT, va(CF_CHECK_SLOT_OFFSET))?;
    write_u64(&mut section, CF_DISPATCH_AT, va(CF_DISPATCH_SLOT_OFFSET))?;
    if !variant.zero_table() {
        write_u64(&mut section, CF_TABLE_AT, va(CF_TABLE_OFFSET))?;
        write_u64(&mut section, CF_COUNT_AT, 1)?;
    }
    write_u32(&mut section, GUARD_FLAGS_AT, variant.flags())?;
    write_u64(&mut section, XFG_CHECK_AT, va(XFG_CHECK_SLOT_OFFSET))?;
    write_u64(&mut section, XFG_DISPATCH_AT, va(XFG_DISPATCH_SLOT_OFFSET))?;
    write_u64(
        &mut section,
        XFG_TABLE_DISPATCH_AT,
        va(XFG_TABLE_DISPATCH_SLOT_OFFSET),
    )?;
    write_u64(&mut section, CAST_GUARD_AT, va(CAST_GUARD_SLOT_OFFSET))?;
    for offset in [
        CF_CHECK_SLOT_OFFSET,
        CF_DISPATCH_SLOT_OFFSET,
        XFG_CHECK_SLOT_OFFSET,
        XFG_DISPATCH_SLOT_OFFSET,
        XFG_TABLE_DISPATCH_SLOT_OFFSET,
    ] {
        write_u64(&mut section, offset as usize, target)?;
    }
    if !variant.zero_table() {
        write_u32(&mut section, CF_TABLE_OFFSET as usize, entry_rva)?;
    }

    let new_count = u16::try_from(sections + 1)
        .map_err(|_| "the generated image has more sections than a PE header can number")?;
    write_u16(bytes, coff + 2, new_count)?;
    let header = section_table + 40 * sections;
    bytes[header..header + 40].fill(0);
    bytes[header..header + 8].copy_from_slice(GUARD_SECTION_NAME);
    write_u32(bytes, header + 8, GUARD_SECTION_LEN)?;
    write_u32(bytes, header + 12, guard_rva)?;
    write_u32(bytes, header + 16, GUARD_SECTION_LEN)?;
    write_u32(bytes, header + 20, new_raw)?;
    write_u32(bytes, header + 36, GUARD_SECTION_CHARACTERISTICS)?;
    write_u32(bytes, optional + 56, new_image_len)?;
    write_u32(bytes, directory(LOAD_CONFIG_DIRECTORY), guard_rva)?;
    write_u32(bytes, directory(LOAD_CONFIG_DIRECTORY) + 4, LOAD_CONFIG_LEN)?;
    let dll_characteristics = read_u16(bytes, optional + 70)?;
    write_u16(
        bytes,
        optional + 70,
        dll_characteristics | GUARD_CF_DLL_CHARACTERISTIC,
    )?;

    let mut entries: Vec<u16> = guard_relocation_offsets(variant)
        .into_iter()
        .map(|offset| (KIND_DIR64 << 12) | (offset as u16 & 0xFFF))
        .collect();
    // Pad to a 4-byte block length with ABSOLUTE entries, as link.exe does. Each entry is two bytes.
    let unpadded = 8 + 2 * entries.len();
    let padding = ((4 - unpadded % 4) % 4) / 2;
    let len = entries.len();
    entries.resize(len + padding, 0);
    let block_len = u32::try_from(8 + 2 * entries.len())
        .map_err(|_| "the relocation block does not fit a u32")?;
    let new_directory_size = reloc_directory_size
        .checked_add(block_len)
        .ok_or("the relocation directory does not fit a u32")?;
    let block_at = usize::try_from(reloc_raw)
        .map_err(|_| "the relocation raw offset does not fit a usize")?
        + usize::try_from(reloc_directory_offset)
            .map_err(|_| "the relocation directory offset does not fit a usize")?
        + usize::try_from(reloc_directory_size)
            .map_err(|_| "the relocation directory size does not fit a usize")?;
    let new_directory_end = reloc_directory_offset
        .checked_add(new_directory_size)
        .ok_or("the relocation directory does not fit a u32")?;
    if new_directory_end > reloc_raw_size {
        return Err("the generated image's .reloc has no room for another block".into());
    }
    write_u32(bytes, block_at, guard_rva)?;
    write_u32(bytes, block_at + 4, block_len)?;
    for (index, entry) in entries.iter().enumerate() {
        write_u16(bytes, block_at + 8 + 2 * index, *entry)?;
    }
    write_u32(bytes, directory(5) + 4, new_directory_size)?;
    if reloc_virtual_size != 0 && reloc_virtual_size < new_directory_end {
        write_u32(bytes, reloc_header + 8, new_directory_end)?;
    }

    bytes.resize(new_raw as usize, 0);
    bytes.extend_from_slice(&section);

    let expected = [
        u64::from(guard_rva),
        u64::from(guard_rva + CF_CHECK_SLOT_OFFSET),
        u64::from(guard_rva + CF_DISPATCH_SLOT_OFFSET),
        u64::from(guard_rva + CF_TABLE_OFFSET),
        u64::from(entry_rva),
        u64::from(entry_rva),
        u64::from(guard_rva + XFG_CHECK_SLOT_OFFSET),
        u64::from(guard_rva + XFG_DISPATCH_SLOT_OFFSET),
        u64::from(guard_rva + XFG_TABLE_DISPATCH_SLOT_OFFSET),
        u64::from(entry_rva),
        u64::from(entry_rva),
        u64::from(guard_rva + CAST_GUARD_SLOT_OFFSET),
    ];
    for (index, value) in expected.iter().enumerate() {
        let at = sentinel_at + 8 * index;
        bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    Ok(())
}

/// The tagged block the fixture's expected-RVA static holds: the tag, the twelve sentinels, the tag again.
fn guard_sentinel_block() -> Vec<u8> {
    let mut marker = Vec::with_capacity(GUARD_SENTINEL.len() * 8 + 16);
    marker.extend_from_slice(&GUARD_SENTINEL_TAG.to_le_bytes());
    for value in GUARD_SENTINEL {
        marker.extend_from_slice(&value.to_le_bytes());
    }
    marker.extend_from_slice(&GUARD_SENTINEL_TAG.to_le_bytes());
    marker
}

/// The offset of the tagged sentinel block's first value. Zero or several occurrences mean the generator cannot know
/// which static it must patch, so it refuses instead of guessing.
fn find_guard_sentinel(bytes: &[u8]) -> Result<usize, Box<dyn Error>> {
    let marker = guard_sentinel_block();
    let positions: Vec<usize> = bytes
        .windows(marker.len())
        .enumerate()
        .filter_map(|(at, window)| (window == marker).then_some(at))
        .collect();
    match positions.as_slice() {
        [at] => Ok(at + 8),
        [] => Err("the fixture's guard sentinel block is missing from the generated image".into()),
        _ => Err(format!(
            "the fixture's guard sentinel block occurs {} times, so the generator cannot name the static",
            positions.len()
        )
        .into()),
    }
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

fn read_u64(bytes: &[u8], at: usize) -> Result<u64, Box<dyn Error>> {
    let raw = bytes
        .get(at..at + 8)
        .ok_or_else(|| format!("the generated image is truncated at {at:#x}"))?;
    Ok(u64::from_le_bytes(
        raw.try_into().map_err(|_| "eight bytes")?,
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

fn write_u64(bytes: &mut [u8], at: usize, value: u64) -> Result<(), Box<dyn Error>> {
    let raw = bytes
        .get_mut(at..at + 8)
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

    /// The `GuardMemcpyFunctionPointer` field, which the patch leaves zero.
    const GUARD_MEMCPY_AT: usize = 0x138;

    /// The tagged sentinel block, the shape the fixture's static holds before patching.
    fn sentinel_block() -> Vec<u8> {
        guard_sentinel_block()
    }

    /// [`minimal_image`] with a `.reloc` section, its directory and the guard sentinel block in `.data`.
    fn guard_image() -> Vec<u8> {
        let mut bytes = minimal_image();
        bytes.resize(0x800, 0);
        let nt = u32_at(&bytes, 0x3c) as usize;
        let coff = nt + 4;
        let optional = coff + 20;
        write_u16(&mut bytes, coff + 2, 3).expect("section count");
        let table = optional + 0xF0;
        let reloc = table + 80;
        bytes[reloc..reloc + 8].copy_from_slice(b".reloc\0\0");
        write_u32(&mut bytes, reloc + 8, 0x100).expect("reloc virtual size");
        write_u32(&mut bytes, reloc + 12, 0x3000).expect("reloc virtual address");
        write_u32(&mut bytes, reloc + 16, 0x200).expect("reloc raw size");
        write_u32(&mut bytes, reloc + 20, 0x600).expect("reloc raw offset");
        write_u32(&mut bytes, reloc + 36, 0x4200_0040).expect("reloc characteristics");
        write_u32(&mut bytes, optional + 56, 0x4000).expect("size of image");
        write_u32(&mut bytes, optional + 112 + 8 * 5, 0x3000).expect("reloc directory rva");
        write_u32(&mut bytes, optional + 112 + 8 * 5 + 4, 8).expect("reloc directory size");
        // One empty relocation block header at the section's start.
        write_u32(&mut bytes, 0x600, 0x2000).expect("block page");
        write_u32(&mut bytes, 0x604, 8).expect("block size");
        let block = sentinel_block();
        bytes[0x280..0x280 + block.len()].copy_from_slice(&block);
        bytes
    }

    #[test]
    fn guard_patch_writes_the_inactive_profile_and_its_relocations() {
        let mut bytes = guard_image();
        patch_guard_metadata(&mut bytes, GuardVariant::Table).expect("the guard metadata patches");

        let nt = u32_at(&bytes, 0x3c) as usize;
        let coff = nt + 4;
        let optional = coff + 20;
        let preferred = u64_at(&bytes, optional + 24);
        let entry = u32_at(&bytes, optional + 16);
        assert_eq!(u16_at(&bytes, coff + 2), 4, "one section is added");
        assert_eq!(
            directory(&bytes, LOAD_CONFIG_DIRECTORY),
            (0x4000, LOAD_CONFIG_LEN),
            "the load config directory names the new section"
        );
        assert_eq!(
            u16_at(&bytes, optional + 70) & GUARD_CF_DLL_CHARACTERISTIC,
            GUARD_CF_DLL_CHARACTERISTIC,
            "IMAGE_DLLCHARACTERISTICS_GUARD_CF is set"
        );
        assert_eq!(
            u32_at(&bytes, optional + 56),
            0x5000,
            "the image grows by one section alignment"
        );
        let (name, va, vs, raw, rs, characteristics) = sections(&bytes)
            .last()
            .expect("the new section is last")
            .clone();
        assert_eq!(name, ".emaxgd");
        assert_eq!(
            (va, vs, raw, rs),
            (0x4000, GUARD_SECTION_LEN, 0x800, GUARD_SECTION_LEN)
        );
        assert_eq!(characteristics, GUARD_SECTION_CHARACTERISTICS);

        let config = rva_to_offset(&bytes, 0x4000, LOAD_CONFIG_LEN).expect("the config is backed");
        let guard_rva = 0x4000u64;
        assert_eq!(u32_at(&bytes, config), LOAD_CONFIG_LEN);
        assert_eq!(
            u32_at(&bytes, config + GUARD_FLAGS_AT),
            0,
            "inactive guard flags"
        );
        let field = |offset: usize| u64_at(&bytes, config + offset);
        assert_eq!(
            field(SECURITY_COOKIE_AT),
            preferred + guard_rva + u64::from(SECURITY_COOKIE_OFFSET),
            "security cookie"
        );
        assert_eq!(
            field(CF_CHECK_AT),
            preferred + guard_rva + u64::from(CF_CHECK_SLOT_OFFSET),
            "CF check"
        );
        assert_eq!(
            field(CF_DISPATCH_AT),
            preferred + guard_rva + u64::from(CF_DISPATCH_SLOT_OFFSET),
            "CF dispatch"
        );
        assert_eq!(
            field(CF_TABLE_AT),
            preferred + guard_rva + u64::from(CF_TABLE_OFFSET),
            "CF table"
        );
        assert_eq!(field(CF_COUNT_AT), 1, "one opaque table entry");
        assert_eq!(
            field(XFG_CHECK_AT),
            preferred + guard_rva + u64::from(XFG_CHECK_SLOT_OFFSET),
            "XFG check"
        );
        assert_eq!(
            field(XFG_DISPATCH_AT),
            preferred + guard_rva + u64::from(XFG_DISPATCH_SLOT_OFFSET),
            "XFG dispatch"
        );
        assert_eq!(
            field(XFG_TABLE_DISPATCH_AT),
            preferred + guard_rva + u64::from(XFG_TABLE_DISPATCH_SLOT_OFFSET),
            "XFG table dispatch"
        );
        assert_eq!(
            field(CAST_GUARD_AT),
            preferred + guard_rva + u64::from(CAST_GUARD_SLOT_OFFSET),
            "CastGuard failure mode"
        );
        assert_eq!(field(GUARD_MEMCPY_AT), 0, "no GuardMemcpy");

        let slot = |rva: u32| {
            u64_at(
                &bytes,
                rva_to_offset(&bytes, rva, 8).expect("the slot is backed"),
            )
        };
        let target = preferred + u64::from(entry);
        for (offset, what) in [
            (CF_CHECK_SLOT_OFFSET, "CF check"),
            (CF_DISPATCH_SLOT_OFFSET, "CF dispatch"),
            (XFG_CHECK_SLOT_OFFSET, "XFG check"),
            (XFG_DISPATCH_SLOT_OFFSET, "XFG dispatch"),
            (XFG_TABLE_DISPATCH_SLOT_OFFSET, "XFG table dispatch"),
        ] {
            assert_eq!(slot(guard_rva as u32 + offset), target, "{what} slot");
        }
        assert_eq!(
            slot(guard_rva as u32 + CAST_GUARD_SLOT_OFFSET),
            0,
            "the CastGuard slot is inert"
        );
        assert_eq!(
            u32_at(
                &bytes,
                rva_to_offset(&bytes, guard_rva as u32 + CF_TABLE_OFFSET, 4)
                    .expect("the table is backed")
            ),
            entry,
            "the table entry is the opaque target RVA"
        );

        assert!(
            !contains(&bytes, &sentinel_block()),
            "the fixture's expected RVAs were patched"
        );
        let block = &bytes[0x288..0x288 + 12 * 8];
        let expected: Vec<u64> = block
            .as_chunks::<8>()
            .0
            .iter()
            .map(|chunk| u64::from_le_bytes(*chunk))
            .collect();
        assert_eq!(
            expected,
            [
                guard_rva,
                guard_rva + u64::from(CF_CHECK_SLOT_OFFSET),
                guard_rva + u64::from(CF_DISPATCH_SLOT_OFFSET),
                guard_rva + u64::from(CF_TABLE_OFFSET),
                u64::from(entry),
                u64::from(entry),
                guard_rva + u64::from(XFG_CHECK_SLOT_OFFSET),
                guard_rva + u64::from(XFG_DISPATCH_SLOT_OFFSET),
                guard_rva + u64::from(XFG_TABLE_DISPATCH_SLOT_OFFSET),
                u64::from(entry),
                u64::from(entry),
                guard_rva + u64::from(CAST_GUARD_SLOT_OFFSET),
            ]
        );

        let (reloc_rva, reloc_size) = directory(&bytes, 5);
        assert_eq!(reloc_rva, 0x3000);
        assert_eq!(
            reloc_size, 0x2C,
            "the new block is appended to the directory"
        );
        let block_at =
            rva_to_offset(&bytes, reloc_rva + 8, reloc_size - 8).expect("the new block is backed");
        assert_eq!(u32_at(&bytes, block_at), 0x4000, "the block's page");
        assert_eq!(u32_at(&bytes, block_at + 4), 0x24, "the block's size");
        let entries: Vec<u16> = (0..14)
            .map(|index| u16_at(&bytes, block_at + 8 + 2 * index))
            .collect();
        let expected_entries: Vec<u16> = guard_relocation_offsets(GuardVariant::Table)
            .into_iter()
            .map(|offset| (KIND_DIR64 << 12) | (offset as u16 & 0xFFF))
            .collect();
        assert_eq!(
            entries[..expected_entries.len()],
            expected_entries[..],
            "every VA field and every nonzero slot content has a DIR64 entry"
        );
        assert!(
            entries[expected_entries.len()..]
                .iter()
                .all(|entry| *entry == 0),
            "the block is padded with ABSOLUTE entries"
        );
    }

    #[test]
    fn guard_patch_writes_the_zero_table_profile_and_its_relocations() {
        let mut bytes = guard_image();
        patch_guard_metadata(&mut bytes, GuardVariant::ZeroTable)
            .expect("the zero-table metadata patches");

        let nt = u32_at(&bytes, 0x3c) as usize;
        let coff = nt + 4;
        let optional = coff + 20;
        let preferred = u64_at(&bytes, optional + 24);
        let entry = u32_at(&bytes, optional + 16);
        let guard_rva = 0x4000u64;
        let config = rva_to_offset(&bytes, 0x4000, LOAD_CONFIG_LEN).expect("the config is backed");
        assert_eq!(u32_at(&bytes, config), LOAD_CONFIG_LEN);
        assert_eq!(
            u32_at(&bytes, config + GUARD_FLAGS_AT),
            0,
            "inactive guard flags"
        );
        let field = |offset: usize| u64_at(&bytes, config + offset);
        assert_eq!(field(CF_TABLE_AT), 0, "the CF table field is absent");
        assert_eq!(field(CF_COUNT_AT), 0, "the CF table count is zero");
        for (offset, slot) in [
            (SECURITY_COOKIE_AT, SECURITY_COOKIE_OFFSET),
            (CF_CHECK_AT, CF_CHECK_SLOT_OFFSET),
            (CF_DISPATCH_AT, CF_DISPATCH_SLOT_OFFSET),
            (XFG_CHECK_AT, XFG_CHECK_SLOT_OFFSET),
            (XFG_DISPATCH_AT, XFG_DISPATCH_SLOT_OFFSET),
            (XFG_TABLE_DISPATCH_AT, XFG_TABLE_DISPATCH_SLOT_OFFSET),
            (CAST_GUARD_AT, CAST_GUARD_SLOT_OFFSET),
        ] {
            assert_eq!(
                field(offset),
                preferred + guard_rva + u64::from(slot),
                "field {offset:#x} names its in-image slot"
            );
        }
        assert_eq!(field(GUARD_MEMCPY_AT), 0, "no GuardMemcpy");

        let slot = |rva: u32| {
            u64_at(
                &bytes,
                rva_to_offset(&bytes, rva, 8).expect("the slot is backed"),
            )
        };
        let target = preferred + u64::from(entry);
        for (offset, what) in [
            (CF_CHECK_SLOT_OFFSET, "CF check"),
            (CF_DISPATCH_SLOT_OFFSET, "CF dispatch"),
            (XFG_CHECK_SLOT_OFFSET, "XFG check"),
            (XFG_DISPATCH_SLOT_OFFSET, "XFG dispatch"),
            (XFG_TABLE_DISPATCH_SLOT_OFFSET, "XFG table dispatch"),
        ] {
            assert_eq!(slot(guard_rva as u32 + offset), target, "{what} slot");
        }
        assert_eq!(
            slot(guard_rva as u32 + CF_TABLE_OFFSET),
            0,
            "the CF table area stays unused"
        );
        assert!(
            !contains(&bytes, &sentinel_block()),
            "the fixture's expected RVAs were patched"
        );

        let (reloc_rva, reloc_size) = directory(&bytes, 5);
        assert_eq!(reloc_rva, 0x3000);
        assert_eq!(
            reloc_size, 0x28,
            "the zero-table block extends the directory"
        );
        let block_at =
            rva_to_offset(&bytes, reloc_rva + 8, reloc_size - 8).expect("the new block is backed");
        assert_eq!(u32_at(&bytes, block_at), 0x4000, "the block's page");
        assert_eq!(u32_at(&bytes, block_at + 4), 0x20, "the block's size");
        let entries: Vec<u16> = (0..12)
            .map(|index| u16_at(&bytes, block_at + 8 + 2 * index))
            .collect();
        let expected_entries: Vec<u16> = guard_relocation_offsets(GuardVariant::ZeroTable)
            .into_iter()
            .map(|offset| (KIND_DIR64 << 12) | (offset as u16 & 0xFFF))
            .collect();
        assert_eq!(
            entries, expected_entries,
            "every VA field except the absent table field and every nonzero slot content has a DIR64 entry"
        );
        assert!(
            !expected_entries.contains(&((KIND_DIR64 << 12) | (CF_TABLE_AT as u16 & 0xFFF))),
            "the absent table field has no relocation"
        );
    }

    #[test]
    fn guard_patch_sets_the_active_control_flags() {
        let mut bytes = guard_image();
        patch_guard_metadata(&mut bytes, GuardVariant::Active)
            .expect("the active guard metadata patches");

        let config = rva_to_offset(&bytes, 0x4000, LOAD_CONFIG_LEN).expect("the config is backed");
        assert_eq!(u32_at(&bytes, config + 0x90), ACTIVE_GUARD_FLAGS);
    }

    #[test]
    fn guard_patch_refuses_an_image_without_the_sentinel() {
        let mut bytes = guard_image();
        bytes[0x280] ^= 0xFF;

        let message = patch_guard_metadata(&mut bytes, GuardVariant::Table)
            .expect_err("an image the fixture cannot be found in is refused")
            .to_string();

        assert!(message.contains("sentinel"), "{message}");
    }

    #[test]
    fn guard_patch_refuses_a_duplicate_sentinel() {
        let mut bytes = guard_image();
        let block = sentinel_block();
        bytes[0x400..0x400 + block.len()].copy_from_slice(&block);

        let message = patch_guard_metadata(&mut bytes, GuardVariant::Table)
            .expect_err("two sentinel blocks name no single static")
            .to_string();

        assert!(message.contains("occurs 2 times"), "{message}");
    }

    #[test]
    fn guard_patch_refuses_an_image_that_already_has_a_load_config() {
        let mut bytes = guard_image();
        let nt = u32_at(&bytes, 0x3c) as usize;
        let optional = nt + 4 + 20;
        write_u32(
            &mut bytes,
            optional + 112 + 8 * LOAD_CONFIG_DIRECTORY,
            0x2000,
        )
        .expect("load config directory");

        let message = patch_guard_metadata(&mut bytes, GuardVariant::Table)
            .expect_err("a second load config is refused")
            .to_string();

        assert!(
            message.contains("already carries a load config"),
            "{message}"
        );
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

        // The runtime variant is its own build, so the other four images keep the import tables their features own:
        // none carries an argv name, and the startup and graphics images keep their own contract names. The runtime
        // image carries the three argv names and the module they come from.
        const RUNTIME_DLL: &[u8] = b"api-ms-win-crt-runtime-l1-1-0.dll";
        const ARGV_IMPORTS: [&[u8]; 3] = [b"_configure_narrow_argv", b"__p___argc", b"__p___argv"];
        let graphics = fs::read(&artifacts.graphics).expect("read the graphics artifact");
        let installed = |name: &str| {
            root.join("target")
                .join("test-titles")
                .join(name)
                .join("basic.exe")
        };
        let startup = fs::read(installed("startup")).expect("read the startup artifact");
        for (name, image) in [
            ("baseline", bytes.as_slice()),
            ("overlay", overlay.as_slice()),
            ("graphics", graphics.as_slice()),
            ("startup", startup.as_slice()),
        ] {
            for import in ARGV_IMPORTS {
                assert!(
                    !contains_ignore_ascii_case(image, import),
                    "the {name} artifact carries no argv import {import:?}"
                );
            }
        }
        assert!(
            !contains_ignore_ascii_case(&bytes, RUNTIME_DLL),
            "the baseline artifact never imports from the runtime contract"
        );
        assert!(
            contains_ignore_ascii_case(&startup, RUNTIME_DLL)
                && contains_ignore_ascii_case(&startup, b"_initterm_e")
                && contains_ignore_ascii_case(&startup, b"_crt_atexit"),
            "the startup artifact keeps its own runtime-contract imports"
        );
        for name in [
            "D3D12XboxCreateDevice",
            "EmaxSyntheticUnknownGraphicsImport",
        ] {
            assert!(
                contains_ignore_ascii_case(&graphics, name.as_bytes()),
                "the graphics artifact imports {name}"
            );
        }
        let runtime = fs::read(installed("runtime")).expect("read the runtime artifact");
        assert!(
            contains_ignore_ascii_case(&runtime, RUNTIME_DLL),
            "the runtime artifact imports from the runtime contract"
        );
        for import in ARGV_IMPORTS {
            assert!(
                contains_ignore_ascii_case(&runtime, import),
                "the runtime artifact imports {import:?}"
            );
        }

        // The plain control keeps no load config; the guard artifacts carry the proven profile and keep the import
        // table byte-for-byte, so their binding expectations are the plain control's.
        assert_eq!(
            directory(&bytes, LOAD_CONFIG_DIRECTORY),
            (0, 0),
            "the plain control has no load config directory"
        );
        let guarded = fs::read(&artifacts.guarded).expect("read the guarded artifact");
        let active = fs::read(&artifacts.guarded_active).expect("read the active artifact");
        let zero_table =
            fs::read(&artifacts.guarded_zero_table).expect("read the zero-table artifact");
        assert_guard_artifact(&guarded, &bytes, GuardVariant::Table);
        assert_guard_artifact(&active, &bytes, GuardVariant::Active);
        assert_guard_artifact(&zero_table, &bytes, GuardVariant::ZeroTable);
    }

    /// The generated guard artifact's profile: a read-only `.emaxgd` section whose load config names the slots and whose
    /// relocations rebase every VA field and every nonzero slot content. The zero-table variant has no CF table field
    /// (and no relocation for it) and a zero count.
    fn assert_guard_artifact(bytes: &[u8], baseline: &[u8], variant: GuardVariant) {
        let nt = u32_at(bytes, 0x3c) as usize;
        let coff = nt + 4;
        let optional = coff + 20;
        let preferred = u64_at(bytes, optional + 24);
        let entry = u32_at(bytes, optional + 16);
        let guard_rva = 0xA000u64;
        assert_eq!(
            directory(bytes, LOAD_CONFIG_DIRECTORY),
            (guard_rva as u32, LOAD_CONFIG_LEN),
            "the load config directory names the guard section"
        );
        assert_eq!(
            u16_at(bytes, optional + 70) & GUARD_CF_DLL_CHARACTERISTIC,
            GUARD_CF_DLL_CHARACTERISTIC,
            "IMAGE_DLLCHARACTERISTICS_GUARD_CF is set"
        );
        let section = sections(bytes)
            .into_iter()
            .find(|(name, ..)| name == ".emaxgd")
            .expect("the guard section is present");
        assert_eq!(
            (section.1, section.2, section.5),
            (
                guard_rva as u32,
                GUARD_SECTION_LEN,
                GUARD_SECTION_CHARACTERISTICS
            ),
            "the guard section is read-only initialised data"
        );
        let config =
            rva_to_offset(bytes, guard_rva as u32, LOAD_CONFIG_LEN).expect("the config is backed");
        assert_eq!(u32_at(bytes, config), LOAD_CONFIG_LEN);
        assert_eq!(
            u32_at(bytes, config + GUARD_FLAGS_AT),
            variant.flags(),
            "GuardFlags"
        );
        let field = |offset: usize| u64_at(bytes, config + offset);
        if variant.zero_table() {
            assert_eq!(field(CF_TABLE_AT), 0, "the CF table field is absent");
            assert_eq!(field(CF_COUNT_AT), 0, "the CF table count is zero");
        } else {
            assert_eq!(field(CF_COUNT_AT), 1, "one opaque table entry");
        }
        for (offset, slot) in [
            (SECURITY_COOKIE_AT, SECURITY_COOKIE_OFFSET),
            (CF_CHECK_AT, CF_CHECK_SLOT_OFFSET),
            (CF_DISPATCH_AT, CF_DISPATCH_SLOT_OFFSET),
            (CF_TABLE_AT, CF_TABLE_OFFSET),
            (XFG_CHECK_AT, XFG_CHECK_SLOT_OFFSET),
            (XFG_DISPATCH_AT, XFG_DISPATCH_SLOT_OFFSET),
            (XFG_TABLE_DISPATCH_AT, XFG_TABLE_DISPATCH_SLOT_OFFSET),
            (CAST_GUARD_AT, CAST_GUARD_SLOT_OFFSET),
        ] {
            if variant.zero_table() && offset == CF_TABLE_AT {
                continue;
            }
            assert_eq!(
                field(offset),
                preferred + guard_rva + u64::from(slot),
                "field {offset:#x} names its in-image slot"
            );
        }
        assert_eq!(field(GUARD_MEMCPY_AT), 0, "no GuardMemcpy");
        let target = preferred + u64::from(entry);
        for slot in [
            CF_CHECK_SLOT_OFFSET,
            CF_DISPATCH_SLOT_OFFSET,
            XFG_CHECK_SLOT_OFFSET,
            XFG_DISPATCH_SLOT_OFFSET,
            XFG_TABLE_DISPATCH_SLOT_OFFSET,
        ] {
            let at = rva_to_offset(bytes, guard_rva as u32 + slot, 8).expect("the slot is backed");
            assert_eq!(
                u64_at(bytes, at),
                target,
                "slot {slot:#x} holds the preferred-base entry address"
            );
        }
        assert_eq!(
            u64_at(
                bytes,
                rva_to_offset(bytes, guard_rva as u32 + CAST_GUARD_SLOT_OFFSET, 8)
                    .expect("the CastGuard slot is backed")
            ),
            0,
            "the CastGuard slot is inert"
        );
        let table_at = rva_to_offset(bytes, guard_rva as u32 + CF_TABLE_OFFSET, 4)
            .expect("the table area is backed");
        if variant.zero_table() {
            assert_eq!(u32_at(bytes, table_at), 0, "the CF table area stays unused");
        } else {
            assert_eq!(
                u32_at(bytes, table_at),
                entry,
                "the table entry is the opaque target RVA"
            );
        }
        let (reloc_rva, reloc_size) = directory(bytes, 5);
        assert_eq!(reloc_rva, 0x8000);
        let (expected_reloc_size, block_size, entry_count) = if variant.zero_table() {
            (0x44, 0x20, 12)
        } else {
            (0x48, 0x24, 14)
        };
        assert_eq!(
            reloc_size, expected_reloc_size,
            "the new block extends the directory"
        );
        let block_at =
            rva_to_offset(bytes, reloc_rva + 0x24, block_size).expect("the block is backed");
        assert_eq!(
            u32_at(bytes, block_at),
            guard_rva as u32,
            "the block's page"
        );
        assert_eq!(u32_at(bytes, block_at + 4), block_size, "the block's size");
        let entries: Vec<u16> = (0..entry_count)
            .map(|index| u16_at(bytes, block_at + 8 + 2 * index))
            .collect();
        let expected_entries: Vec<u16> = guard_relocation_offsets(variant)
            .into_iter()
            .map(|offset| (KIND_DIR64 << 12) | (offset as u16 & 0xFFF))
            .collect();
        assert_eq!(
            entries[..expected_entries.len()],
            expected_entries[..],
            "every VA field and every nonzero slot content has a DIR64 entry"
        );
        assert!(
            entries[expected_entries.len()..]
                .iter()
                .all(|entry| *entry == 0),
            "the block is padded with ABSOLUTE entries"
        );
        assert!(
            !contains(bytes, &guard_sentinel_block()),
            "the fixture's expected RVAs were patched"
        );
        assert_eq!(
            directory(bytes, 1),
            directory(baseline, 1),
            "the guard section does not change the import table"
        );
    }
}
