//! The size-versioned `IMAGE_LOAD_CONFIG_DIRECTORY64` and its readiness classification.
//!
//! Structural problems (a truncated table, a size field that cannot be read) are [`PeError`]s. A structurally valid
//! table that asks for a feature this loader does not support is a typed [`UnsupportedLoadConfig`] from
//! [`LoadConfig::boot_support`], so the A5b report can keep the two apart.
//!
//! The supported baseline is metadata-only. A `GuardFlags == 0` table may carry coherent, backed CFG, XFG and
//! CastGuard metadata; it is classified here, never initialized, and its CF table entries are never interpreted.

use std::fmt;

use crate::TitleVa;
use crate::error::PeError;
use crate::headers::{DirectoryIndex, Rva};
use crate::image::PeImage;

const SIZE_AT: usize = 0x00;
const SECURITY_COOKIE_AT: usize = 0x58;
const SE_HANDLER_TABLE_AT: usize = 0x60;
const SE_HANDLER_COUNT_AT: usize = 0x68;
const GUARD_CF_CHECK_AT: usize = 0x70;
const GUARD_CF_DISPATCH_AT: usize = 0x78;
const GUARD_CF_TABLE_AT: usize = 0x80;
const GUARD_CF_COUNT_AT: usize = 0x88;
const GUARD_FLAGS_AT: usize = 0x90;
const GUARD_ADDRESS_TAKEN_TABLE_AT: usize = 0xA0;
const GUARD_ADDRESS_TAKEN_COUNT_AT: usize = 0xA8;
const GUARD_LONG_JUMP_TABLE_AT: usize = 0xB0;
const GUARD_LONG_JUMP_COUNT_AT: usize = 0xB8;
const DYNAMIC_VALUE_RELOC_TABLE_AT: usize = 0xC0;
const CHPE_METADATA_AT: usize = 0xC8;
const GUARD_RF_FAILURE_ROUTINE_AT: usize = 0xD0;
const GUARD_RF_FAILURE_ROUTINE_POINTER_AT: usize = 0xD8;
const DYNAMIC_VALUE_RELOC_OFFSET_AT: usize = 0xE0;
const DYNAMIC_VALUE_RELOC_SECTION_AT: usize = 0xE4;
const GUARD_RF_VERIFY_STACK_POINTER_AT: usize = 0xE8;
const GUARD_EH_CONTINUATION_TABLE_AT: usize = 0x108;
const GUARD_EH_CONTINUATION_COUNT_AT: usize = 0x110;
const GUARD_XFG_CHECK_AT: usize = 0x118;
const GUARD_XFG_DISPATCH_AT: usize = 0x120;
const GUARD_XFG_TABLE_DISPATCH_AT: usize = 0x128;
const CAST_GUARD_FAILURE_MODE_AT: usize = 0x130;
const GUARD_MEMCPY_AT: usize = 0x138;
/// A CF table entry's size in the supported profile: a four-byte RVA, without the metadata byte a nonzero
/// `IMAGE_GUARD_CF_FUNCTION_TABLE_SIZE_MASK` would add.
const CF_ENTRY_BYTES: u64 = 4;

/// One structurally valid `IMAGE_LOAD_CONFIG_DIRECTORY64`. Every field is `None` unless the table's declared size
/// includes it; a present zero VA is normalised to `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadConfig {
    pub rva: Rva,
    pub size: u32,
    pub security_cookie: Option<TitleVa>,
    /// True when the cookie is absent or eight bytes of it lie inside a mapped section.
    pub security_cookie_backed: bool,
    pub se_handler_table: Option<TitleVa>,
    pub se_handler_count: Option<u64>,
    pub guard_cf_check_function_pointer: Option<TitleVa>,
    pub guard_cf_dispatch_function_pointer: Option<TitleVa>,
    pub guard_cf_function_table: Option<TitleVa>,
    pub guard_cf_function_count: Option<u64>,
    pub guard_flags: Option<u32>,
    pub guard_address_taken_iat_entry_table: Option<TitleVa>,
    pub guard_address_taken_iat_entry_count: Option<u64>,
    pub guard_long_jump_target_table: Option<TitleVa>,
    pub guard_long_jump_target_count: Option<u64>,
    pub dynamic_value_reloc_table: Option<TitleVa>,
    pub chpe_metadata_pointer: Option<TitleVa>,
    pub guard_rf_failure_routine: Option<TitleVa>,
    pub guard_rf_failure_routine_function_pointer: Option<TitleVa>,
    pub dynamic_value_reloc_table_offset: Option<u32>,
    pub dynamic_value_reloc_table_section: Option<u16>,
    pub guard_rf_verify_stack_pointer_function_pointer: Option<TitleVa>,
    pub guard_eh_continuation_table: Option<TitleVa>,
    pub guard_eh_continuation_count: Option<u64>,
    pub guard_xfg_check_function_pointer: Option<TitleVa>,
    pub guard_xfg_dispatch_function_pointer: Option<TitleVa>,
    pub guard_xfg_table_dispatch_function_pointer: Option<TitleVa>,
    pub cast_guard_os_determined_failure_mode: Option<TitleVa>,
    pub guard_memcpy_function_pointer: Option<TitleVa>,
}

/// A structurally valid load config that asks for a feature this loader does not support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsupportedLoadConfig {
    /// `GuardFlags` is non-zero: CFG, RF, XFG, retpoline, cast guard or a related guarded feature.
    GuardFlags { flags: u32 },
    /// A guard table, handler pointer or handler count is named.
    GuardTable { what: &'static str },
    /// The image uses dynamic value relocations.
    DynamicRelocations,
    /// The image requires hybrid-machine (CHPE) loader metadata.
    HybridMachine,
    /// The security cookie VA is not backed by eight bytes of a mapped section.
    SecurityCookieUnbacked { va: u64 },
}

impl fmt::Display for UnsupportedLoadConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GuardFlags { flags } => {
                write!(f, "the load config requests guard flags {flags:#x}")
            }
            Self::GuardTable { what } => write!(f, "the load config names {what}"),
            Self::DynamicRelocations => f.write_str("dynamic value relocations are unsupported"),
            Self::HybridMachine => f.write_str("hybrid-machine loader metadata is unsupported"),
            Self::SecurityCookieUnbacked { va } => write!(
                f,
                "the security cookie VA {va:#x} is not backed by a mapped section"
            ),
        }
    }
}

impl std::error::Error for UnsupportedLoadConfig {}

fn read_u64(config: &[u8], size: u32, at: usize) -> Option<u64> {
    if size as usize >= at + 8 {
        config
            .get(at..at + 8)?
            .try_into()
            .ok()
            .map(u64::from_le_bytes)
    } else {
        None
    }
}

fn read_u32(config: &[u8], size: u32, at: usize) -> Option<u32> {
    if size as usize >= at + 4 {
        config
            .get(at..at + 4)?
            .try_into()
            .ok()
            .map(u32::from_le_bytes)
    } else {
        None
    }
}

fn read_u16(config: &[u8], size: u32, at: usize) -> Option<u16> {
    if size as usize >= at + 2 {
        config
            .get(at..at + 2)?
            .try_into()
            .ok()
            .map(u16::from_le_bytes)
    } else {
        None
    }
}

fn read_va(config: &[u8], size: u32, at: usize) -> Option<TitleVa> {
    read_u64(config, size, at)
        .map(TitleVa::new)
        .filter(|va| va.get() != 0)
}

impl LoadConfig {
    /// The supported baseline: an absent config, or a size-valid metadata-only one whose security cookie, if any, has
    /// backed storage.
    ///
    /// `Ok` is metadata-only eligibility: the loader performs no guard initialization. A `GuardFlags == 0` table may
    /// name coherent, backed CFG, XFG and CastGuard metadata, either with a coherent CF table or with the table absent
    /// and a zero count (the verified zero-table profile); the CF table's entries are never interpreted and the slots'
    /// contents are never read. Any active flags, unresolved guard shape, dynamic relocation or hybrid-machine
    /// requirement is a typed blocker.
    pub fn boot_support(&self, image: &PeImage<'_>) -> Result<(), UnsupportedLoadConfig> {
        match self.guard_flags {
            Some(flags) if flags != 0 => {
                return Err(UnsupportedLoadConfig::GuardFlags { flags });
            }
            None if self.guard_fields_present() => {
                return Err(UnsupportedLoadConfig::GuardTable { what: "GuardFlags" });
            }
            Some(_) => self.check_inactive_guards(image)?,
            None => {}
        }
        self.check_other_features()
    }

    /// True when any guard-specific field is present, so an absent `GuardFlags` leaves the metadata uninterpretable.
    fn guard_fields_present(&self) -> bool {
        self.guard_cf_check_function_pointer.is_some()
            || self.guard_cf_dispatch_function_pointer.is_some()
            || self.guard_cf_function_table.is_some()
            || self.guard_cf_function_count.is_some_and(|count| count != 0)
            || self.guard_xfg_check_function_pointer.is_some()
            || self.guard_xfg_dispatch_function_pointer.is_some()
            || self.guard_xfg_table_dispatch_function_pointer.is_some()
            || self.cast_guard_os_determined_failure_mode.is_some()
            || self.guard_memcpy_function_pointer.is_some()
    }

    /// The proven `GuardFlags == 0` profile: every present guard pointer is backed and the CFG/XFG groups are coherent.
    /// The CFG group may name a backed table with a coherent count, or the verified zero-table pair with neither.
    /// Nothing here is initialized at run time.
    fn check_inactive_guards(&self, image: &PeImage<'_>) -> Result<(), UnsupportedLoadConfig> {
        self.check_cfg_group(image)?;
        self.check_xfg_group(image)?;
        if let Some(pointer) = self.cast_guard_os_determined_failure_mode
            && !image.va_is_backed(pointer, 8)
        {
            return Err(UnsupportedLoadConfig::GuardTable {
                what: "CastGuardOsDeterminedFailureMode",
            });
        }
        if self.guard_memcpy_function_pointer.is_some() {
            return Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardMemcpyFunctionPointer",
            });
        }
        Ok(())
    }

    /// The CFG group is all absent/zero, the verified zero-table profile, or the coherent table profile. Check and
    /// dispatch name eight backed bytes. When a table is present, its start is backed, and the count, in four-byte
    /// entries, is bounded by the table section's remaining virtual span. The entries are not read.
    fn check_cfg_group(&self, image: &PeImage<'_>) -> Result<(), UnsupportedLoadConfig> {
        let check = self.guard_cf_check_function_pointer;
        let dispatch = self.guard_cf_dispatch_function_pointer;
        let table = self.guard_cf_function_table;
        let count = self.guard_cf_function_count.unwrap_or(0);
        if check.is_none() && dispatch.is_none() && table.is_none() && count == 0 {
            return Ok(());
        }
        match (table.is_some(), count != 0) {
            (true, false) => {
                return Err(UnsupportedLoadConfig::GuardTable {
                    what: "GuardCFFunctionCount",
                });
            }
            (false, true) => {
                return Err(UnsupportedLoadConfig::GuardTable {
                    what: "GuardCFFunctionTable",
                });
            }
            _ => {}
        }
        let Some(check) = check else {
            return Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFCheckFunctionPointer",
            });
        };
        let Some(dispatch) = dispatch else {
            return Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFDispatchFunctionPointer",
            });
        };
        if !image.va_is_backed(check, 8) {
            return Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFCheckFunctionPointer",
            });
        }
        if !image.va_is_backed(dispatch, 8) {
            return Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFDispatchFunctionPointer",
            });
        }
        let Some(table) = table else {
            // The verified zero-table profile: both slots are backed and the count is zero, so there is no table to
            // bound and nothing to interpret. Windows performs no guard initialization for this shape.
            return Ok(());
        };
        let Some(remaining) = section_remaining(image, table) else {
            return Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFFunctionTable",
            });
        };
        if count > remaining / CF_ENTRY_BYTES {
            return Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFFunctionCount",
            });
        }
        Ok(())
    }

    /// The XFG group is all absent/zero or all present, with each pointer backed by eight bytes. Slot contents are not
    /// read.
    fn check_xfg_group(&self, image: &PeImage<'_>) -> Result<(), UnsupportedLoadConfig> {
        let check = self.guard_xfg_check_function_pointer;
        let dispatch = self.guard_xfg_dispatch_function_pointer;
        let table_dispatch = self.guard_xfg_table_dispatch_function_pointer;
        if check.is_none() && dispatch.is_none() && table_dispatch.is_none() {
            return Ok(());
        }
        let Some(check) = check else {
            return Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardXFGCheckFunctionPointer",
            });
        };
        let Some(dispatch) = dispatch else {
            return Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardXFGDispatchFunctionPointer",
            });
        };
        let Some(table_dispatch) = table_dispatch else {
            return Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardXFGTableDispatchFunctionPointer",
            });
        };
        for (what, pointer) in [
            ("GuardXFGCheckFunctionPointer", check),
            ("GuardXFGDispatchFunctionPointer", dispatch),
            ("GuardXFGTableDispatchFunctionPointer", table_dispatch),
        ] {
            if !image.va_is_backed(pointer, 8) {
                return Err(UnsupportedLoadConfig::GuardTable { what });
            }
        }
        Ok(())
    }

    /// Every non-guard-profile feature keeps its existing typed refusal: SEH handlers, address-taken IAT, long-jump
    /// tables, RF pointers, EH continuation tables, dynamic value relocations, hybrid metadata and an unbacked cookie.
    fn check_other_features(&self) -> Result<(), UnsupportedLoadConfig> {
        for (what, value) in [
            ("SEHandlerTable", self.se_handler_table),
            (
                "GuardAddressTakenIatEntryTable",
                self.guard_address_taken_iat_entry_table,
            ),
            (
                "GuardLongJumpTargetTable",
                self.guard_long_jump_target_table,
            ),
            ("GuardRFFailureRoutine", self.guard_rf_failure_routine),
            (
                "GuardRFFailureRoutineFunctionPointer",
                self.guard_rf_failure_routine_function_pointer,
            ),
            (
                "GuardRFVerifyStackPointerFunctionPointer",
                self.guard_rf_verify_stack_pointer_function_pointer,
            ),
            ("GuardEHContinuationTable", self.guard_eh_continuation_table),
        ] {
            if value.is_some() {
                return Err(UnsupportedLoadConfig::GuardTable { what });
            }
        }
        for (what, value) in [
            ("SEHandlerCount", self.se_handler_count),
            (
                "GuardAddressTakenIatEntryCount",
                self.guard_address_taken_iat_entry_count,
            ),
            (
                "GuardLongJumpTargetCount",
                self.guard_long_jump_target_count,
            ),
            ("GuardEHContinuationCount", self.guard_eh_continuation_count),
        ] {
            if value.is_some_and(|count| count != 0) {
                return Err(UnsupportedLoadConfig::GuardTable { what });
            }
        }
        if self.dynamic_value_reloc_table.is_some()
            || self
                .dynamic_value_reloc_table_offset
                .is_some_and(|offset| offset != 0)
            || self
                .dynamic_value_reloc_table_section
                .is_some_and(|section| section != 0)
        {
            return Err(UnsupportedLoadConfig::DynamicRelocations);
        }
        if self.chpe_metadata_pointer.is_some() {
            return Err(UnsupportedLoadConfig::HybridMachine);
        }
        if let Some(cookie) = self.security_cookie
            && !self.security_cookie_backed
        {
            return Err(UnsupportedLoadConfig::SecurityCookieUnbacked { va: cookie.get() });
        }
        Ok(())
    }
}

/// The bytes between `va` and the end of the section whose virtual span contains it, or `None` when no section
/// contains it. The CF table's count is bounded by this span, not by the file length: its entries are not interpreted.
fn section_remaining(image: &PeImage<'_>, va: TitleVa) -> Option<u64> {
    let rva = u32::try_from(va.get().checked_sub(image.headers().preferred_base.get())?).ok()?;
    let start = u64::from(rva);
    image.sections().iter().find_map(|section| {
        let section_start = u64::from(section.virtual_address.0);
        let section_end = section_start.checked_add(u64::from(section.virtual_span()))?;
        (start >= section_start && start < section_end).then(|| section_end - start)
    })
}

impl PeImage<'_> {
    /// Reads the size-versioned load config, or returns `None` when the image declares none.
    ///
    /// Structural errors are [`PeError`]s: a directory too short for `Size`, a `Size` below 4 or past the directory,
    /// or a table that is not file-backed. Feature support is [`LoadConfig::boot_support`]'s separate classification.
    pub fn load_config(&self) -> Result<Option<LoadConfig>, PeError> {
        let Some(directory) = self.data_directory(DirectoryIndex::LoadConfig) else {
            return Ok(None);
        };
        if directory.size < 4 {
            return Err(PeError::Malformed {
                what: "load config size",
                offset: directory.rva.0 as usize,
            });
        }
        let (offset, header) = self.range_at_rva(directory.rva, 4, "load config size")?;
        let size = crate::read::u32_at(header, SIZE_AT, "load config size")?;
        if size < 4 || size > directory.size {
            return Err(PeError::Malformed {
                what: "load config size",
                offset,
            });
        }
        let (_, config) = self.range_at_rva(directory.rva, size, "load config")?;
        let security_cookie = read_va(config, size, SECURITY_COOKIE_AT);
        let security_cookie_backed = match security_cookie {
            Some(cookie) => self.va_is_backed(cookie, 8),
            None => true,
        };
        Ok(Some(LoadConfig {
            rva: directory.rva,
            size,
            security_cookie,
            security_cookie_backed,
            se_handler_table: read_va(config, size, SE_HANDLER_TABLE_AT),
            se_handler_count: read_u64(config, size, SE_HANDLER_COUNT_AT),
            guard_cf_check_function_pointer: read_va(config, size, GUARD_CF_CHECK_AT),
            guard_cf_dispatch_function_pointer: read_va(config, size, GUARD_CF_DISPATCH_AT),
            guard_cf_function_table: read_va(config, size, GUARD_CF_TABLE_AT),
            guard_cf_function_count: read_u64(config, size, GUARD_CF_COUNT_AT),
            guard_flags: read_u32(config, size, GUARD_FLAGS_AT),
            guard_address_taken_iat_entry_table: read_va(
                config,
                size,
                GUARD_ADDRESS_TAKEN_TABLE_AT,
            ),
            guard_address_taken_iat_entry_count: read_u64(
                config,
                size,
                GUARD_ADDRESS_TAKEN_COUNT_AT,
            ),
            guard_long_jump_target_table: read_va(config, size, GUARD_LONG_JUMP_TABLE_AT),
            guard_long_jump_target_count: read_u64(config, size, GUARD_LONG_JUMP_COUNT_AT),
            dynamic_value_reloc_table: read_va(config, size, DYNAMIC_VALUE_RELOC_TABLE_AT),
            chpe_metadata_pointer: read_va(config, size, CHPE_METADATA_AT),
            guard_rf_failure_routine: read_va(config, size, GUARD_RF_FAILURE_ROUTINE_AT),
            guard_rf_failure_routine_function_pointer: read_va(
                config,
                size,
                GUARD_RF_FAILURE_ROUTINE_POINTER_AT,
            ),
            dynamic_value_reloc_table_offset: read_u32(config, size, DYNAMIC_VALUE_RELOC_OFFSET_AT),
            dynamic_value_reloc_table_section: read_u16(
                config,
                size,
                DYNAMIC_VALUE_RELOC_SECTION_AT,
            ),
            guard_rf_verify_stack_pointer_function_pointer: read_va(
                config,
                size,
                GUARD_RF_VERIFY_STACK_POINTER_AT,
            ),
            guard_eh_continuation_table: read_va(config, size, GUARD_EH_CONTINUATION_TABLE_AT),
            guard_eh_continuation_count: read_u64(config, size, GUARD_EH_CONTINUATION_COUNT_AT),
            guard_xfg_check_function_pointer: read_va(config, size, GUARD_XFG_CHECK_AT),
            guard_xfg_dispatch_function_pointer: read_va(config, size, GUARD_XFG_DISPATCH_AT),
            guard_xfg_table_dispatch_function_pointer: read_va(
                config,
                size,
                GUARD_XFG_TABLE_DISPATCH_AT,
            ),
            cast_guard_os_determined_failure_mode: read_va(
                config,
                size,
                CAST_GUARD_FAILURE_MODE_AT,
            ),
            guard_memcpy_function_pointer: read_va(config, size, GUARD_MEMCPY_AT),
        }))
    }

    /// True when `len` bytes at `va` lie inside a mapped section's virtual span.
    fn va_is_backed(&self, va: TitleVa, len: u32) -> bool {
        let Some(rva) = va
            .get()
            .checked_sub(self.headers().preferred_base.get())
            .and_then(|rva| u32::try_from(rva).ok())
        else {
            return false;
        };
        let start = u64::from(rva);
        let end = start + u64::from(len);
        self.sections().iter().any(|section| {
            let section_start = u64::from(section.virtual_address.0);
            let section_end = section_start + u64::from(section.virtual_span());
            start >= section_start && end <= section_end
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{LoadConfig, UnsupportedLoadConfig};
    use crate::test_builder::{IMAGE_BASE, PeBuilder, put_u16, put_u32, put_u64};
    use crate::{DirectoryIndex, PeError, PeImage, TitleVa};

    const CONFIG_RVA: u32 = 0x2040;
    const COOKIE_RVA: u32 = 0x2020;
    /// The inactive-guard profile's slots, past the 0x140-byte table inside `.data` (RVA 0x2000..0x2200).
    const CHECK_SLOT_RVA: u32 = 0x2180;
    const DISPATCH_SLOT_RVA: u32 = 0x2188;
    const CF_TABLE_RVA: u32 = 0x2190;
    const CAST_GUARD_SLOT_RVA: u32 = 0x2198;
    const DATA_END_RVA: u32 = 0x2200;

    fn image_with_config(config: &[u8], directory_size: u32) -> Vec<u8> {
        let mut data = vec![0u8; 0x200];
        put_u64(&mut data, 0x20, IMAGE_BASE + u64::from(COOKIE_RVA));
        data[0x40..0x40 + config.len()].copy_from_slice(config);
        PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x10], 0x40)
            .section(".data", 0x2000, &data, 0x200)
            .section_characteristics(0xC000_0040)
            .directory(
                DirectoryIndex::LoadConfig as usize,
                CONFIG_RVA,
                directory_size,
            )
            .build()
    }

    fn config(size: u32) -> Vec<u8> {
        let mut config = vec![0u8; size as usize];
        put_u32(&mut config, 0, size);
        config
    }

    fn load(bytes: &[u8]) -> Result<Option<LoadConfig>, PeError> {
        PeImage::parse(bytes)
            .expect("the fixture parses")
            .load_config()
    }

    /// The image and its parsed load config, so a support check sees both.
    fn parsed(bytes: &[u8]) -> (PeImage<'_>, LoadConfig) {
        let image = PeImage::parse(bytes).expect("the fixture parses");
        let config = image
            .load_config()
            .expect("the table parses")
            .expect("the table is present");
        (image, config)
    }

    fn support(bytes: &[u8]) -> Result<(), UnsupportedLoadConfig> {
        let (image, config) = parsed(bytes);
        config.boot_support(&image)
    }

    /// The approved profile: `GuardFlags == 0` with coherent CFG, XFG and CastGuard metadata backed by `.data`.
    fn inactive_guard_config() -> Vec<u8> {
        let mut config = config(0x140);
        put_u64(&mut config, 0x58, IMAGE_BASE + u64::from(COOKIE_RVA));
        put_u64(&mut config, 0x70, IMAGE_BASE + u64::from(CHECK_SLOT_RVA));
        put_u64(&mut config, 0x78, IMAGE_BASE + u64::from(DISPATCH_SLOT_RVA));
        put_u64(&mut config, 0x80, IMAGE_BASE + u64::from(CF_TABLE_RVA));
        put_u64(&mut config, 0x88, 4);
        put_u32(&mut config, 0x90, 0);
        put_u64(&mut config, 0x118, IMAGE_BASE + u64::from(CHECK_SLOT_RVA));
        put_u64(
            &mut config,
            0x120,
            IMAGE_BASE + u64::from(DISPATCH_SLOT_RVA),
        );
        put_u64(&mut config, 0x128, IMAGE_BASE + u64::from(CF_TABLE_RVA));
        put_u64(
            &mut config,
            0x130,
            IMAGE_BASE + u64::from(CAST_GUARD_SLOT_RVA),
        );
        config
    }

    #[test]
    fn size_versioned_load_config_has_typed_readiness() {
        // An absent directory is valid and needs no readiness check.
        let absent = PeBuilder::new()
            .section(".text", 0x1000, &[0xC3; 0x10], 0x40)
            .build();
        assert_eq!(load(&absent).expect("an absent table is valid"), None);

        // Metadata-only with an ordinary, backed security cookie is supported.
        let mut with_cookie = config(0x70);
        put_u64(&mut with_cookie, 0x58, IMAGE_BASE + u64::from(COOKIE_RVA));
        let bytes = image_with_config(&with_cookie, 0x70);
        let parsed = load(&bytes)
            .expect("the table parses")
            .expect("the table is present");
        assert_eq!(parsed.size, 0x70);
        assert_eq!(
            parsed.security_cookie,
            Some(TitleVa::new(IMAGE_BASE + u64::from(COOKIE_RVA)))
        );
        assert!(parsed.security_cookie_backed);
        assert_eq!(parsed.guard_flags, None);
        assert_eq!(support(&bytes), Ok(()));

        // The smallest valid table carries only its own size; every later field is absent.
        let bytes = image_with_config(&config(4), 4);
        let parsed = load(&bytes)
            .expect("the minimal table parses")
            .expect("the table is present");
        assert_eq!(parsed.size, 4);
        assert_eq!(parsed.security_cookie, None);
        assert_eq!(support(&bytes), Ok(()));

        // Short input: the directory cannot even hold the Size field.
        let bytes = image_with_config(&config(0x70), 2);
        assert!(matches!(
            load(&bytes),
            Err(PeError::Malformed {
                what: "load config size",
                ..
            })
        ));

        // The declared size runs past the directory.
        let bytes = image_with_config(&config(0xC0), 0x80);
        assert!(matches!(
            load(&bytes),
            Err(PeError::Malformed {
                what: "load config size",
                ..
            })
        ));

        // Guard-instrumented.
        let mut guarded = config(0x94);
        put_u32(&mut guarded, 0x90, 0x100);
        let bytes = image_with_config(&guarded, 0x94);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardFlags { flags: 0x100 })
        );

        // A guard field without guard flags is an unresolved shape: the flags field is what makes it interpretable.
        let mut table = config(0x90);
        put_u64(&mut table, 0x80, 1);
        put_u64(&mut table, 0x88, 4);
        let bytes = image_with_config(&table, 0x90);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable { what: "GuardFlags" })
        );

        // Dynamic relocations.
        let mut dynamic = config(0xC8);
        put_u64(&mut dynamic, 0xC0, 1);
        let bytes = image_with_config(&dynamic, 0xC8);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::DynamicRelocations)
        );

        // Hybrid-machine loader metadata.
        let mut hybrid = config(0xD0);
        put_u64(&mut hybrid, 0xC8, 1);
        let bytes = image_with_config(&hybrid, 0xD0);
        assert_eq!(support(&bytes), Err(UnsupportedLoadConfig::HybridMachine));

        // A cookie slot that is not backed by any mapped section is unsupported.
        let mut unbacked = config(0x70);
        put_u64(&mut unbacked, 0x58, IMAGE_BASE + 0x9000);
        let bytes = image_with_config(&unbacked, 0x70);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::SecurityCookieUnbacked {
                va: IMAGE_BASE + 0x9000
            })
        );
    }

    #[test]
    fn every_field_width_is_decoded_at_its_exact_size() {
        let mut table = config(0xE6);
        put_u64(&mut table, 0x68, 0x11);
        put_u32(&mut table, 0x90, 0x22);
        put_u32(&mut table, 0xE0, 0x33);
        put_u16(&mut table, 0xE4, 0x44);
        let bytes = image_with_config(&table, 0xE6);
        let parsed = load(&bytes)
            .expect("the table parses")
            .expect("the table is present");
        assert_eq!(parsed.se_handler_count, Some(0x11));
        assert_eq!(parsed.guard_flags, Some(0x22));
        assert_eq!(parsed.dynamic_value_reloc_table_offset, Some(0x33));
        assert_eq!(parsed.dynamic_value_reloc_table_section, Some(0x44));

        // One byte short of the u16 field: the offset still parses, the section does not.
        let mut table = config(0xE5);
        put_u32(&mut table, 0xE0, 0x33);
        let bytes = image_with_config(&table, 0xE5);
        let parsed = load(&bytes)
            .expect("the table parses")
            .expect("the table is present");
        assert_eq!(parsed.dynamic_value_reloc_table_offset, Some(0x33));
        assert_eq!(parsed.dynamic_value_reloc_table_section, None);
    }

    #[test]
    fn a_cf_table_at_a_section_end_is_not_interpreted() {
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x80, IMAGE_BASE + u64::from(DATA_END_RVA));
        put_u64(&mut config, 0x88, 1);
        let bytes = image_with_config(&config, 0x140);
        let (image, parsed) = parsed(&bytes);

        assert_eq!(
            parsed.boot_support(&image),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFFunctionTable",
            })
        );
    }

    #[test]
    fn a_cookie_that_runs_past_its_section_is_unbacked() {
        let mut table = config(0x70);
        let cookie_va = IMAGE_BASE + u64::from(DATA_END_RVA - 4);
        put_u64(&mut table, 0x58, cookie_va);
        let bytes = image_with_config(&table, 0x70);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::SecurityCookieUnbacked { va: cookie_va })
        );
    }

    /// The verified zero-table profile: the same backed check/dispatch, XFG and CastGuard metadata with the CF table
    /// field absent and the count zero.
    fn zero_table_guard_config() -> Vec<u8> {
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x80, 0);
        put_u64(&mut config, 0x88, 0);
        config
    }

    #[test]
    fn inactive_guard_metadata_with_zero_flags_is_supported() {
        let bytes = image_with_config(&inactive_guard_config(), 0x140);
        let (image, parsed) = parsed(&bytes);

        assert_eq!(parsed.guard_flags, Some(0));
        assert_eq!(
            parsed.guard_cf_function_table,
            Some(TitleVa::new(IMAGE_BASE + u64::from(CF_TABLE_RVA)))
        );
        assert_eq!(parsed.guard_cf_function_count, Some(4));
        assert_eq!(
            parsed.boot_support(&image),
            Ok(()),
            "the proven metadata-only profile needs no runtime guard setup"
        );
    }

    #[test]
    fn zero_table_inactive_guard_metadata_is_supported() {
        let bytes = image_with_config(&zero_table_guard_config(), 0x140);
        let (image, parsed) = parsed(&bytes);

        assert_eq!(parsed.guard_flags, Some(0));
        assert_eq!(
            parsed.guard_cf_function_table, None,
            "the CF table field is absent"
        );
        assert_eq!(parsed.guard_cf_function_count, Some(0));
        assert_eq!(
            parsed.guard_cf_check_function_pointer,
            Some(TitleVa::new(IMAGE_BASE + u64::from(CHECK_SLOT_RVA)))
        );
        assert_eq!(
            parsed.guard_cf_dispatch_function_pointer,
            Some(TitleVa::new(IMAGE_BASE + u64::from(DISPATCH_SLOT_RVA)))
        );
        assert_eq!(
            parsed.boot_support(&image),
            Ok(()),
            "Windows performs no guard initialization for the verified zero-table profile"
        );
    }

    #[test]
    fn nonzero_guard_flags_are_refused() {
        let mut config = inactive_guard_config();
        put_u32(&mut config, 0x90, 0x100);
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardFlags { flags: 0x100 })
        );
    }

    #[test]
    fn guard_fields_without_guard_flags_are_refused() {
        // The declared size reaches the table and count but not `GuardFlags`.
        let mut config = config(0x90);
        put_u64(&mut config, 0x80, IMAGE_BASE + u64::from(CF_TABLE_RVA));
        put_u64(&mut config, 0x88, 4);
        let bytes = image_with_config(&config, 0x90);
        let (_, parsed) = parsed(&bytes);
        assert_eq!(parsed.guard_flags, None);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable { what: "GuardFlags" })
        );
    }

    #[test]
    fn out_of_image_guard_check_pointer_is_refused() {
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x70, IMAGE_BASE + 0x9000);
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFCheckFunctionPointer"
            })
        );
    }

    #[test]
    fn out_of_image_guard_dispatch_pointer_is_refused() {
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x78, IMAGE_BASE + 0x9000);
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFDispatchFunctionPointer"
            })
        );
    }

    #[test]
    fn zero_table_cfg_with_an_unbacked_check_or_dispatch_is_refused() {
        // The backing checks must run before the zero-table acceptance, or this pair would slip through.
        let mut config = zero_table_guard_config();
        put_u64(&mut config, 0x70, IMAGE_BASE + 0x9000);
        let bytes = image_with_config(&config, 0x140);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFCheckFunctionPointer"
            })
        );

        let mut config = zero_table_guard_config();
        put_u64(&mut config, 0x78, IMAGE_BASE + 0x9000);
        let bytes = image_with_config(&config, 0x140);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFDispatchFunctionPointer"
            })
        );
    }

    #[test]
    fn out_of_image_guard_table_is_refused() {
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x80, IMAGE_BASE + 0x9000);
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFFunctionTable"
            })
        );
    }

    #[test]
    fn out_of_image_xfg_check_pointer_is_refused() {
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x118, IMAGE_BASE + 0x9000);
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardXFGCheckFunctionPointer"
            })
        );
    }

    #[test]
    fn out_of_image_xfg_dispatch_pointer_is_refused() {
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x120, IMAGE_BASE + 0x9000);
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardXFGDispatchFunctionPointer"
            })
        );
    }

    #[test]
    fn out_of_image_xfg_table_dispatch_pointer_is_refused() {
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x128, IMAGE_BASE + 0x9000);
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardXFGTableDispatchFunctionPointer"
            })
        );
    }

    #[test]
    fn incomplete_cfg_groups_are_refused() {
        // A table and count without the check and dispatch slots.
        let mut table_and_count = config(0x140);
        put_u64(
            &mut table_and_count,
            0x80,
            IMAGE_BASE + u64::from(CF_TABLE_RVA),
        );
        put_u64(&mut table_and_count, 0x88, 4);
        put_u32(&mut table_and_count, 0x90, 0);
        let bytes = image_with_config(&table_and_count, 0x140);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFCheckFunctionPointer"
            })
        );

        // A lone check slot without the dispatch slot, table or count.
        let mut check_only = config(0x140);
        put_u64(
            &mut check_only,
            0x70,
            IMAGE_BASE + u64::from(CHECK_SLOT_RVA),
        );
        put_u32(&mut check_only, 0x90, 0);
        let bytes = image_with_config(&check_only, 0x140);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFDispatchFunctionPointer"
            })
        );

        // A lone dispatch slot without the check slot, table or count.
        let mut dispatch_only = config(0x140);
        put_u64(
            &mut dispatch_only,
            0x78,
            IMAGE_BASE + u64::from(DISPATCH_SLOT_RVA),
        );
        put_u32(&mut dispatch_only, 0x90, 0);
        let bytes = image_with_config(&dispatch_only, 0x140);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFCheckFunctionPointer"
            })
        );

        // A count without a table stays a mismatch even with the backed check/dispatch pair.
        let mut count_without_table = zero_table_guard_config();
        put_u64(&mut count_without_table, 0x88, 4);
        let bytes = image_with_config(&count_without_table, 0x140);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFFunctionTable"
            })
        );
    }

    #[test]
    fn cfg_table_count_must_fit_the_containing_section() {
        // A table without a count.
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x88, 0);
        let bytes = image_with_config(&config, 0x140);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFFunctionCount"
            })
        );

        // The count is bounded by the table section's remaining virtual span in four-byte entries, not by the file
        // length.
        let remaining = u64::from(DATA_END_RVA - CF_TABLE_RVA);
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x88, remaining / 4);
        let bytes = image_with_config(&config, 0x140);
        assert_eq!(
            support(&bytes),
            Ok(()),
            "a count at the section's entry bound is structurally possible; entries are not interpreted"
        );

        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x88, remaining / 4 + 1);
        let bytes = image_with_config(&config, 0x140);
        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFFunctionCount"
            })
        );
    }

    #[test]
    fn cfg_table_count_at_the_exact_byte_extent_is_accepted() {
        // The table starts eight bytes before the section ends: two four-byte entries fit exactly.
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x80, IMAGE_BASE + u64::from(DATA_END_RVA - 8));
        put_u64(&mut config, 0x88, 2);
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Ok(()),
            "a count whose entries exactly fill the remaining span is accepted"
        );
    }

    #[test]
    fn cfg_table_count_one_entry_past_the_byte_extent_is_refused() {
        // The table starts one byte later, leaving 0x6F bytes; 28 four-byte entries need 0x70.
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x80, IMAGE_BASE + u64::from(CF_TABLE_RVA + 1));
        put_u64(&mut config, 0x88, 28);
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFFunctionCount"
            }),
            "one byte short of the entries' byte extent is refused"
        );
    }

    #[test]
    fn cfg_table_count_one_with_one_byte_left_is_refused() {
        // The table starts at the section's last byte: even one four-byte entry cannot fit.
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x80, IMAGE_BASE + u64::from(DATA_END_RVA - 1));
        put_u64(&mut config, 0x88, 1);
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFFunctionCount"
            }),
            "one entry with only one byte left is refused"
        );
    }

    #[test]
    fn incomplete_xfg_group_is_refused() {
        let mut xfg_check_only = config(0x140);
        put_u64(
            &mut xfg_check_only,
            0x118,
            IMAGE_BASE + u64::from(CHECK_SLOT_RVA),
        );
        put_u32(&mut xfg_check_only, 0x90, 0);
        let bytes = image_with_config(&xfg_check_only, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardXFGDispatchFunctionPointer"
            })
        );
    }

    #[test]
    fn out_of_image_cast_guard_pointer_is_refused() {
        let mut config = inactive_guard_config();
        put_u64(&mut config, 0x130, IMAGE_BASE + 0x9000);
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "CastGuardOsDeterminedFailureMode"
            })
        );
    }

    #[test]
    fn guard_memcpy_pointer_is_refused() {
        let mut config = inactive_guard_config();
        put_u64(
            &mut config,
            0x138,
            IMAGE_BASE + u64::from(CAST_GUARD_SLOT_RVA),
        );
        let bytes = image_with_config(&config, 0x140);

        assert_eq!(
            support(&bytes),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardMemcpyFunctionPointer"
            })
        );
    }

    #[test]
    fn malformed_load_config_size_stays_a_parse_error() {
        // The declared size runs past the directory: malformed metadata, not an unsupported feature.
        let bytes = image_with_config(&inactive_guard_config(), 0x100);

        assert!(matches!(
            load(&bytes),
            Err(PeError::Malformed {
                what: "load config size",
                ..
            })
        ));
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;
        use crate::Rva;
        use crate::test_builder::full_directory_fixture;

        /// A load config with every optional field absent.
        fn blank() -> LoadConfig {
            LoadConfig {
                rva: Rva(CONFIG_RVA),
                size: 0x140,
                security_cookie: None,
                security_cookie_backed: true,
                se_handler_table: None,
                se_handler_count: None,
                guard_cf_check_function_pointer: None,
                guard_cf_dispatch_function_pointer: None,
                guard_cf_function_table: None,
                guard_cf_function_count: None,
                guard_flags: None,
                guard_address_taken_iat_entry_table: None,
                guard_address_taken_iat_entry_count: None,
                guard_long_jump_target_table: None,
                guard_long_jump_target_count: None,
                dynamic_value_reloc_table: None,
                chpe_metadata_pointer: None,
                guard_rf_failure_routine: None,
                guard_rf_failure_routine_function_pointer: None,
                dynamic_value_reloc_table_offset: None,
                dynamic_value_reloc_table_section: None,
                guard_rf_verify_stack_pointer_function_pointer: None,
                guard_eh_continuation_table: None,
                guard_eh_continuation_count: None,
                guard_xfg_check_function_pointer: None,
                guard_xfg_dispatch_function_pointer: None,
                guard_xfg_table_dispatch_function_pointer: None,
                cast_guard_os_determined_failure_mode: None,
                guard_memcpy_function_pointer: None,
            }
        }

        fn boot_support(config: &LoadConfig) -> Result<(), UnsupportedLoadConfig> {
            let bytes = full_directory_fixture();
            let Ok(image) = PeImage::parse(&bytes) else {
                panic!("the fixture parses");
            };
            config.boot_support(&image)
        }

        fn config() -> ProptestConfig {
            ProptestConfig {
                cases: 64,
                failure_persistence: None,
                ..ProptestConfig::default()
            }
        }

        #[test]
        fn an_empty_config_is_supported() {
            assert_eq!(boot_support(&blank()), Ok(()));
            let zero_count = LoadConfig {
                guard_cf_function_count: Some(0),
                ..blank()
            };
            assert_eq!(boot_support(&zero_count), Ok(()));
        }

        proptest! {
            #![proptest_config(config())]

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn any_guard_field_without_guard_flags_is_a_blocker(field in 0usize..9, va in any::<u64>(), count in 1u64..) {
                let va = Some(TitleVa::new(va));
                let mut config = blank();
                match field {
                    0 => config.guard_cf_check_function_pointer = va,
                    1 => config.guard_cf_dispatch_function_pointer = va,
                    2 => config.guard_cf_function_table = va,
                    3 => config.guard_cf_function_count = Some(count),
                    4 => config.guard_xfg_check_function_pointer = va,
                    5 => config.guard_xfg_dispatch_function_pointer = va,
                    6 => config.guard_xfg_table_dispatch_function_pointer = va,
                    7 => config.cast_guard_os_determined_failure_mode = va,
                    _ => config.guard_memcpy_function_pointer = va,
                }
                prop_assert_eq!(
                    boot_support(&config),
                    Err(UnsupportedLoadConfig::GuardTable { what: "GuardFlags" })
                );
            }

            #[test]
            #[cfg_attr(miri, ignore = "proptest case loops are too slow under Miri")]
            fn any_dynamic_relocation_field_is_a_blocker(field in 0usize..3, value in 1u32..) {
                let mut config = blank();
                match field {
                    0 => config.dynamic_value_reloc_table = Some(TitleVa::new(u64::from(value))),
                    1 => config.dynamic_value_reloc_table_offset = Some(value),
                    _ => config.dynamic_value_reloc_table_section = Some(value as u16 | 1),
                }
                prop_assert_eq!(boot_support(&config), Err(UnsupportedLoadConfig::DynamicRelocations));
            }
        }
    }
}
