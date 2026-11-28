//! The size-versioned `IMAGE_LOAD_CONFIG_DIRECTORY64` and its readiness classification.
//!
//! Structural problems (a truncated table, a size field that cannot be read) are [`PeError`]s. A structurally valid
//! table that asks for a feature this loader does not support is a typed [`UnsupportedLoadConfig`] from
//! [`LoadConfig::boot_support`], so the A5b report can keep the two apart.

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
    /// backed storage. Every CFG/guard feature, dynamic relocation and hybrid-machine requirement is a typed blocker.
    pub fn boot_support(&self) -> Result<(), UnsupportedLoadConfig> {
        if let Some(flags) = self.guard_flags {
            if flags != 0 {
                return Err(UnsupportedLoadConfig::GuardFlags { flags });
            }
        }
        for (what, value) in [
            ("SEHandlerTable", self.se_handler_table),
            (
                "GuardCFCheckFunctionPointer",
                self.guard_cf_check_function_pointer,
            ),
            (
                "GuardCFDispatchFunctionPointer",
                self.guard_cf_dispatch_function_pointer,
            ),
            ("GuardCFFunctionTable", self.guard_cf_function_table),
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
            (
                "GuardXFGCheckFunctionPointer",
                self.guard_xfg_check_function_pointer,
            ),
            (
                "GuardXFGDispatchFunctionPointer",
                self.guard_xfg_dispatch_function_pointer,
            ),
            (
                "GuardXFGTableDispatchFunctionPointer",
                self.guard_xfg_table_dispatch_function_pointer,
            ),
            (
                "CastGuardOsDeterminedFailureMode",
                self.cast_guard_os_determined_failure_mode,
            ),
            (
                "GuardMemcpyFunctionPointer",
                self.guard_memcpy_function_pointer,
            ),
        ] {
            if value.is_some() {
                return Err(UnsupportedLoadConfig::GuardTable { what });
            }
        }
        for (what, value) in [
            ("SEHandlerCount", self.se_handler_count),
            ("GuardCFFunctionCount", self.guard_cf_function_count),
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
        if let Some(cookie) = self.security_cookie {
            if !self.security_cookie_backed {
                return Err(UnsupportedLoadConfig::SecurityCookieUnbacked { va: cookie.get() });
            }
        }
        Ok(())
    }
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
    use crate::test_builder::{IMAGE_BASE, PeBuilder, put_u32, put_u64};
    use crate::{DirectoryIndex, PeError, PeImage, TitleVa};

    const CONFIG_RVA: u32 = 0x2040;
    const COOKIE_RVA: u32 = 0x2020;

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
        assert_eq!(parsed.boot_support(), Ok(()));

        // The smallest valid table carries only its own size; every later field is absent.
        let bytes = image_with_config(&config(4), 4);
        let parsed = load(&bytes)
            .expect("the minimal table parses")
            .expect("the table is present");
        assert_eq!(parsed.size, 4);
        assert_eq!(parsed.security_cookie, None);
        assert_eq!(parsed.boot_support(), Ok(()));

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
        let parsed = load(&bytes)
            .expect("the guarded table parses")
            .expect("the table is present");
        assert_eq!(
            parsed.boot_support(),
            Err(UnsupportedLoadConfig::GuardFlags { flags: 0x100 })
        );

        // A guard table pointer without guard flags is still a guarded feature.
        let mut table = config(0xA0);
        put_u64(&mut table, 0x80, 1);
        let bytes = image_with_config(&table, 0xA0);
        let parsed = load(&bytes)
            .expect("the table parses")
            .expect("the table is present");
        assert_eq!(
            parsed.boot_support(),
            Err(UnsupportedLoadConfig::GuardTable {
                what: "GuardCFFunctionTable"
            })
        );

        // Dynamic relocations.
        let mut dynamic = config(0xC8);
        put_u64(&mut dynamic, 0xC0, 1);
        let bytes = image_with_config(&dynamic, 0xC8);
        let parsed = load(&bytes)
            .expect("the table parses")
            .expect("the table is present");
        assert_eq!(
            parsed.boot_support(),
            Err(UnsupportedLoadConfig::DynamicRelocations)
        );

        // Hybrid-machine loader metadata.
        let mut hybrid = config(0xD0);
        put_u64(&mut hybrid, 0xC8, 1);
        let bytes = image_with_config(&hybrid, 0xD0);
        let parsed = load(&bytes)
            .expect("the table parses")
            .expect("the table is present");
        assert_eq!(
            parsed.boot_support(),
            Err(UnsupportedLoadConfig::HybridMachine)
        );

        // A cookie slot that is not backed by any mapped section is unsupported.
        let mut unbacked = config(0x70);
        put_u64(&mut unbacked, 0x58, IMAGE_BASE + 0x9000);
        let bytes = image_with_config(&unbacked, 0x70);
        let parsed = load(&bytes)
            .expect("the table parses")
            .expect("the table is present");
        assert_eq!(
            parsed.boot_support(),
            Err(UnsupportedLoadConfig::SecurityCookieUnbacked {
                va: IMAGE_BASE + 0x9000
            })
        );
    }
}
