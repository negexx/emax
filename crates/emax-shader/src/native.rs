// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/dxbc.rs and crates/victory-shader/src/native.rs @ 4c60466140f4. Changes: bounded validation of every layer against its owning slice, one packed compute program instead of every native blob, typed errors that carry the failing layer, and `emax-formats::inflate_exact` in place of a local inflater.

//! Read one packed native compute program from a console shader container.
//!
//! A title's container nests four layers: a `DXBC` directory with a `DXIL` part, an
//! `XDAT` index inside that part, an `XBCH` zlib-packed entry (kind `0x0d`) and, once
//! inflated, an `FSSM` table whose compute slot points to a record. This reader walks
//! those layers, validates every count and span against its immediate owner, and returns
//! the program's owned dwords plus the compute metadata the translator needs.
//!
//! Offsets are relative to their own layer: `XDAT` entries to the `DXIL` part payload,
//! the `XBCH` packed field to offset `0x18` of the selected entry, and `FSSM` records and
//! code to the `FSSM` payload. The first slice accepts one packed compute program with
//! zero root-layout and used-resource entries; interpreting those tables is a later
//! slice. Decoding and lowering keep their existing error types.

use std::fmt;

use emax_formats::{InflateError, inflate_exact};

/// Which container layer refused the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerLayer {
    /// The outer `DXBC` directory.
    Dxbc,
    /// The `XDAT` entry table inside the `DXIL` part.
    Xdat,
    /// The selected packed `XBCH` entry.
    Xbch,
    /// The inflated `FSSM` program table.
    Fssm,
}

impl fmt::Display for ContainerLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dxbc => "DXBC",
            Self::Xdat => "XDAT",
            Self::Xbch => "XBCH",
            Self::Fssm => "FSSM",
        })
    }
}

/// Why a native shader container was refused.
///
/// Every variant names the layer and a fixed context string; raw shader bytes, dwords
/// and paths never appear in the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NativeShaderError {
    /// The layer's wire format or one of its spans is inconsistent.
    Malformed {
        layer: ContainerLayer,
        what: &'static str,
    },
    /// The layer is well-formed but holds a shape this reader does not accept.
    Unsupported {
        layer: ContainerLayer,
        what: &'static str,
    },
    /// A required record, table or program is absent.
    Missing {
        layer: ContainerLayer,
        what: &'static str,
    },
    /// A count or size exceeds the reader's bound.
    Limit {
        layer: ContainerLayer,
        what: &'static str,
        limit: usize,
    },
    /// Inflation failed; preserves the compression error as the source.
    Inflate(InflateError),
}

impl NativeShaderError {
    fn malformed(layer: ContainerLayer, what: &'static str) -> Self {
        Self::Malformed { layer, what }
    }

    fn unsupported(layer: ContainerLayer, what: &'static str) -> Self {
        Self::Unsupported { layer, what }
    }

    fn missing(layer: ContainerLayer, what: &'static str) -> Self {
        Self::Missing { layer, what }
    }

    fn limit(layer: ContainerLayer, what: &'static str, limit: usize) -> Self {
        Self::Limit { layer, what, limit }
    }
}

impl fmt::Display for NativeShaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed { layer, what } => write!(f, "malformed {layer} layer: {what}"),
            Self::Unsupported { layer, what } => write!(f, "unsupported {layer} shape: {what}"),
            Self::Missing { layer, what } => write!(f, "missing {layer} data: {what}"),
            Self::Limit { layer, what, limit } => {
                write!(f, "{layer} {what} exceeds the limit of {limit}")
            }
            Self::Inflate(error) => write!(f, "inflating the native shader failed: {error}"),
        }
    }
}

impl std::error::Error for NativeShaderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Inflate(error) => Some(error),
            Self::Malformed { .. }
            | Self::Unsupported { .. }
            | Self::Missing { .. }
            | Self::Limit { .. } => None,
        }
    }
}

/// One parsed packed native compute program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCompute {
    /// GFX10 machine code as owned little-endian dwords.
    pub code: Vec<u32>,
    /// Runs as 64 lanes per wave; selected by record flags bit 5 being clear.
    pub wave64: bool,
    /// VGPRs the program declares, `0..=256`.
    pub vgprs: u16,
    /// The thread-group dimensions (`numthreads`).
    pub threads: [u32; 3],
    /// Raw `COMPUTE_PGM_RSRC2` for a later binding slice.
    pub rsrc2: u32,
}

const DXBC_MAGIC: &[u8; 4] = b"DXBC";
const DXBC_HEADER: usize = 0x20;
const DXBC_VERSION: (u16, u16) = (1, 0);
const DXBC_MAX_PARTS: usize = 256;
const DXBC_MAX_BYTES: usize = 32 << 20;
const DXIL_MAGIC: &[u8; 4] = b"DXIL";

const XDAT_OFFSET: usize = 0x18;
const XDAT_MAGIC: &[u8; 4] = b"XDAT";
const XDAT_ENTRY_START: usize = 0x24;
const XDAT_ENTRY_SIZE: usize = 12;
const XDAT_MAX_ENTRIES: usize = 64;
const XDAT_NATIVE_KIND: u32 = 0x0d;

const XBCH_MAGIC: &[u8; 4] = b"XBCH";
const XBCH_HEADER: usize = 0x18;
const XBCH_VERSION: u32 = 3;
const XBCH_MAX_UNPACKED: usize = 16 << 20;

const FSSM_MAGIC: &[u8; 4] = b"FSSM";
const FSSM_HEADER: usize = 0x10;
const FSSM_VERSION: u32 = 0x101;
const FSSM_SLOT_TABLE: usize = 0x68;
const FSSM_SLOT_COUNT: u64 = 6;
const FSSM_ABSENT: u64 = 0xDEAD_BEEF_DEAD_BEEF;
const FSSM_COMPUTE_SLOT: usize = 0x60;
/// The graphics slots at `0x08..0x30` in eight-byte steps, then the mesh slot.
const FSSM_NON_COMPUTE_SLOTS: [usize; 7] = [0x08, 0x10, 0x18, 0x20, 0x28, 0x30, 0x48];

const RECORD_CODE_OFFSET: usize = 0x00;
const RECORD_CODE_LENGTH: usize = 0x08;
const RECORD_FLAGS: usize = 0x14;
const RECORD_LAYOUT_COUNT: usize = 0x38;
const RECORD_USED_COUNT: usize = 0x3c;
const RECORD_REGS: usize = 0x50;
const COMPUTE_RECORD: usize = 0x54;
const COMPUTE_STAGE: usize = 0x34;
const WAVE32_FLAG: u32 = 1 << 5;
const VGPR_MASK: u32 = 0x3ff;
const MAX_VGPRS: u32 = 256;
const STAGE_RSRC2: usize = 0x24;
const STAGE_THREADS: usize = 0x28;
const MAX_GROUP_X: u32 = 1024;
const MAX_GROUP_Y: u32 = 1024;
const MAX_GROUP_Z: u32 = 64;
const MAX_THREADS: u64 = 1024;

/// Parse one packed native compute program from a console shader container.
pub fn parse_compute(bytes: &[u8]) -> Result<NativeCompute, NativeShaderError> {
    let part = dxil_part(bytes)?;
    let blob = xdat_blob(part)?;
    let unpacked = unpack(blob)?;
    compute_program(&unpacked)
}

/// The `DXIL` part payload after validating the whole `DXBC` directory.
fn dxil_part(bytes: &[u8]) -> Result<&[u8], NativeShaderError> {
    if bytes.len() > DXBC_MAX_BYTES {
        return Err(NativeShaderError::limit(
            ContainerLayer::Dxbc,
            "container size",
            DXBC_MAX_BYTES,
        ));
    }
    if !bytes.starts_with(DXBC_MAGIC) {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Dxbc,
            "missing DXBC magic",
        ));
    }
    let declared = read_u32(bytes, 0x18, ContainerLayer::Dxbc, "truncated DXBC header")? as usize;
    if declared != bytes.len() {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Dxbc,
            "DXBC total size disagrees with the supplied bytes",
        ));
    }
    let major = read_u16(bytes, 0x14, ContainerLayer::Dxbc, "truncated DXBC header")?;
    let minor = read_u16(bytes, 0x16, ContainerLayer::Dxbc, "truncated DXBC header")?;
    if (major, minor) != DXBC_VERSION {
        return Err(NativeShaderError::unsupported(
            ContainerLayer::Dxbc,
            "DXBC version",
        ));
    }
    let count = read_u32(bytes, 0x1c, ContainerLayer::Dxbc, "truncated DXBC header")? as usize;
    if count > DXBC_MAX_PARTS {
        return Err(NativeShaderError::limit(
            ContainerLayer::Dxbc,
            "part count",
            DXBC_MAX_PARTS,
        ));
    }
    let directory_end = part_directory_end(count)?;
    if directory_end > bytes.len() {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Dxbc,
            "DXBC part directory is truncated",
        ));
    }

    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(count);
    let mut dxil = None;
    let mut dxil_count = 0usize;
    for index in 0..count {
        let at = DXBC_HEADER + 4 * index;
        let start = read_u32(bytes, at, ContainerLayer::Dxbc, "truncated DXBC directory")? as usize;
        if start < directory_end {
            return Err(NativeShaderError::malformed(
                ContainerLayer::Dxbc,
                "DXBC part overlaps the header or directory",
            ));
        }
        let header = subslice(
            bytes,
            start,
            8,
            ContainerLayer::Dxbc,
            "truncated DXBC part header",
        )?;
        let size = read_u32(
            header,
            4,
            ContainerLayer::Dxbc,
            "truncated DXBC part header",
        )? as usize;
        let end = start
            .checked_add(8)
            .and_then(|body| body.checked_add(size))
            .ok_or_else(|| {
                NativeShaderError::malformed(
                    ContainerLayer::Dxbc,
                    "DXBC part span overflows the container",
                )
            })?;
        if end > bytes.len() {
            return Err(NativeShaderError::malformed(
                ContainerLayer::Dxbc,
                "DXBC part extends past the declared container end",
            ));
        }
        if spans
            .iter()
            .any(|&(other_start, other_end)| start < other_end && other_start < end)
        {
            return Err(NativeShaderError::malformed(
                ContainerLayer::Dxbc,
                "DXBC parts overlap",
            ));
        }
        spans.push((start, end));
        if header.starts_with(DXIL_MAGIC) {
            dxil_count += 1;
            dxil = Some(&bytes[start + 8..end]);
        }
    }

    match dxil_count {
        0 => Err(NativeShaderError::missing(
            ContainerLayer::Dxbc,
            "DXIL part",
        )),
        1 => dxil.ok_or_else(|| NativeShaderError::missing(ContainerLayer::Dxbc, "DXIL part")),
        _ => Err(NativeShaderError::malformed(
            ContainerLayer::Dxbc,
            "duplicate DXIL part",
        )),
    }
}

fn part_directory_end(count: usize) -> Result<usize, NativeShaderError> {
    count
        .checked_mul(4)
        .and_then(|bytes| DXBC_HEADER.checked_add(bytes))
        .ok_or_else(|| {
            NativeShaderError::malformed(ContainerLayer::Dxbc, "DXBC part directory size overflows")
        })
}

/// The packed entry span selected by the `XDAT` table inside the `DXIL` payload.
fn xdat_blob(dxil: &[u8]) -> Result<&[u8], NativeShaderError> {
    if dxil.get(XDAT_OFFSET..XDAT_OFFSET + 4) != Some(XDAT_MAGIC) {
        return Err(NativeShaderError::missing(
            ContainerLayer::Xdat,
            "XDAT table",
        ));
    }
    let count = read_u32(
        dxil,
        XDAT_OFFSET + 4,
        ContainerLayer::Xdat,
        "truncated XDAT header",
    )? as usize;
    if count > XDAT_MAX_ENTRIES {
        return Err(NativeShaderError::limit(
            ContainerLayer::Xdat,
            "entry count",
            XDAT_MAX_ENTRIES,
        ));
    }
    let table_end = XDAT_ENTRY_START + XDAT_ENTRY_SIZE * count;
    if table_end > dxil.len() {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Xdat,
            "XDAT entry table is truncated",
        ));
    }

    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(count);
    let mut packed = None;
    let mut packed_count = 0usize;
    for index in 0..count {
        let at = XDAT_ENTRY_START + XDAT_ENTRY_SIZE * index;
        let kind = read_u32(dxil, at, ContainerLayer::Xdat, "truncated XDAT entry")?;
        let offset = read_u32(dxil, at + 4, ContainerLayer::Xdat, "truncated XDAT entry")? as usize;
        let size = read_u32(dxil, at + 8, ContainerLayer::Xdat, "truncated XDAT entry")? as usize;
        if offset < table_end {
            return Err(NativeShaderError::malformed(
                ContainerLayer::Xdat,
                "XDAT entry overlaps its table",
            ));
        }
        let end = offset.checked_add(size).ok_or_else(|| {
            NativeShaderError::malformed(
                ContainerLayer::Xdat,
                "XDAT entry span overflows the DXIL part",
            )
        })?;
        if end > dxil.len() {
            return Err(NativeShaderError::malformed(
                ContainerLayer::Xdat,
                "XDAT entry extends past the DXIL part",
            ));
        }
        if size != 0 {
            if spans
                .iter()
                .any(|&(other_start, other_end)| offset < other_end && other_start < end)
            {
                return Err(NativeShaderError::malformed(
                    ContainerLayer::Xdat,
                    "XDAT entries overlap",
                ));
            }
            spans.push((offset, end));
        }
        if kind == XDAT_NATIVE_KIND {
            packed_count += 1;
            if size == 0 {
                return Err(NativeShaderError::malformed(
                    ContainerLayer::Xdat,
                    "packed native entry is empty",
                ));
            }
            packed = Some(&dxil[offset..end]);
        }
    }

    match (packed_count, packed) {
        (0, _) => Err(NativeShaderError::missing(
            ContainerLayer::Xdat,
            "packed native entry",
        )),
        (1, Some(blob)) => Ok(blob),
        (1, None) => Err(NativeShaderError::missing(
            ContainerLayer::Xdat,
            "packed native entry",
        )),
        (_, _) => Err(NativeShaderError::unsupported(
            ContainerLayer::Xdat,
            "multiple packed native entries",
        )),
    }
}

/// Inflate the selected `XBCH` entry with its declared exact output size.
fn unpack(blob: &[u8]) -> Result<Vec<u8>, NativeShaderError> {
    if !blob.starts_with(XBCH_MAGIC) {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Xbch,
            "missing XBCH magic",
        ));
    }
    if blob.len() < XBCH_HEADER {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Xbch,
            "truncated XBCH header",
        ));
    }
    let version = read_u32(blob, 4, ContainerLayer::Xbch, "truncated XBCH header")?;
    if version != XBCH_VERSION {
        return Err(NativeShaderError::unsupported(
            ContainerLayer::Xbch,
            "XBCH version",
        ));
    }
    let packed = read_u64(blob, 8, ContainerLayer::Xbch, "truncated XBCH header")?;
    let unpacked = read_u64(blob, 16, ContainerLayer::Xbch, "truncated XBCH header")?;
    if unpacked > XBCH_MAX_UNPACKED as u64 {
        return Err(NativeShaderError::limit(
            ContainerLayer::Xbch,
            "unpacked size",
            XBCH_MAX_UNPACKED,
        ));
    }
    let field = &blob[XBCH_HEADER..];
    if packed != field.len() as u64 {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Xbch,
            "XBCH packed size disagrees with its entry",
        ));
    }
    let expected = usize::try_from(unpacked).map_err(|_| {
        NativeShaderError::malformed(
            ContainerLayer::Xbch,
            "unpacked size is not addressable on this host",
        )
    })?;
    inflate_exact(field, expected).map_err(NativeShaderError::Inflate)
}

/// Read the compute record and the code it points at from the inflated `FSSM` payload.
fn compute_program(fssm: &[u8]) -> Result<NativeCompute, NativeShaderError> {
    if !fssm.starts_with(FSSM_MAGIC) {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "missing FSSM magic",
        ));
    }
    if fssm.len() < FSSM_HEADER {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "truncated FSSM header",
        ));
    }
    let version = read_u32(fssm, 4, ContainerLayer::Fssm, "truncated FSSM header")?;
    if version != FSSM_VERSION {
        return Err(NativeShaderError::unsupported(
            ContainerLayer::Fssm,
            "FSSM version",
        ));
    }
    let payload = &fssm[FSSM_HEADER..];
    let declared = read_u64(fssm, 8, ContainerLayer::Fssm, "truncated FSSM header")?;
    if declared != payload.len() as u64 {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "FSSM payload size disagrees with its header",
        ));
    }
    if payload.len() < FSSM_SLOT_TABLE {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "truncated FSSM slot table",
        ));
    }
    let slots = read_u64(
        payload,
        0,
        ContainerLayer::Fssm,
        "truncated FSSM slot table",
    )?;
    if slots != FSSM_SLOT_COUNT {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "unexpected FSSM slot count",
        ));
    }
    for at in FSSM_NON_COMPUTE_SLOTS {
        let slot = read_u64(
            payload,
            at,
            ContainerLayer::Fssm,
            "truncated FSSM slot table",
        )?;
        if slot != FSSM_ABSENT {
            return Err(NativeShaderError::unsupported(
                ContainerLayer::Fssm,
                "a non-compute shader stage is present",
            ));
        }
    }

    let record_at = read_u64(
        payload,
        FSSM_COMPUTE_SLOT,
        ContainerLayer::Fssm,
        "truncated FSSM slot table",
    )?;
    if record_at == FSSM_ABSENT {
        return Err(NativeShaderError::missing(
            ContainerLayer::Fssm,
            "compute program",
        ));
    }
    let record_start = usize::try_from(record_at).map_err(|_| {
        NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute record offset is not addressable on this host",
        )
    })?;
    if record_start < FSSM_SLOT_TABLE {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute record overlaps the slot table",
        ));
    }
    let extent_end = record_start
        .checked_add(COMPUTE_RECORD + COMPUTE_STAGE)
        .ok_or_else(|| {
            NativeShaderError::malformed(
                ContainerLayer::Fssm,
                "compute record span overflows the payload",
            )
        })?;
    let extent = payload.get(record_start..extent_end).ok_or_else(|| {
        NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute record or its stage data is truncated",
        )
    })?;
    let record = &extent[..COMPUTE_RECORD];
    let stage = &extent[COMPUTE_RECORD..];

    let layout_count = read_u32(
        record,
        RECORD_LAYOUT_COUNT,
        ContainerLayer::Fssm,
        "truncated compute record",
    )?;
    let used_count = read_u32(
        record,
        RECORD_USED_COUNT,
        ContainerLayer::Fssm,
        "truncated compute record",
    )?;
    if layout_count != 0 || used_count != 0 {
        return Err(NativeShaderError::unsupported(
            ContainerLayer::Fssm,
            "root-layout or used-resource table is present",
        ));
    }

    let flags = read_u32(
        record,
        RECORD_FLAGS,
        ContainerLayer::Fssm,
        "truncated compute record",
    )?;
    let regs = read_u32(
        record,
        RECORD_REGS,
        ContainerLayer::Fssm,
        "truncated compute record",
    )?;
    let vgprs = regs & VGPR_MASK;
    if vgprs > MAX_VGPRS {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "VGPR count exceeds the register file",
        ));
    }

    let rsrc2 = read_u32(
        stage,
        STAGE_RSRC2,
        ContainerLayer::Fssm,
        "truncated compute stage data",
    )?;
    let threads = [
        read_u32(
            stage,
            STAGE_THREADS,
            ContainerLayer::Fssm,
            "truncated compute stage data",
        )?,
        read_u32(
            stage,
            STAGE_THREADS + 4,
            ContainerLayer::Fssm,
            "truncated compute stage data",
        )?,
        read_u32(
            stage,
            STAGE_THREADS + 8,
            ContainerLayer::Fssm,
            "truncated compute stage data",
        )?,
    ];
    validate_threads(threads)?;

    let code_offset = read_u64(
        record,
        RECORD_CODE_OFFSET,
        ContainerLayer::Fssm,
        "truncated compute record",
    )?;
    let code_length = read_u64(
        record,
        RECORD_CODE_LENGTH,
        ContainerLayer::Fssm,
        "truncated compute record",
    )?;
    if code_length == 0 {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute code is empty",
        ));
    }
    if code_offset & 3 != 0 {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute code offset is not dword-aligned",
        ));
    }
    if code_length & 3 != 0 {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute code length is not a whole number of dwords",
        ));
    }
    let code_start = usize::try_from(code_offset).map_err(|_| {
        NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute code offset is not addressable on this host",
        )
    })?;
    let code_len = usize::try_from(code_length).map_err(|_| {
        NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute code length is not addressable on this host",
        )
    })?;
    let code_end = code_start.checked_add(code_len).ok_or_else(|| {
        NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute code span overflows the payload",
        )
    })?;
    if code_end > payload.len() {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute code extends past the FSSM payload",
        ));
    }
    if code_start < FSSM_SLOT_TABLE {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute code overlaps the slot table",
        ));
    }
    if code_start < extent_end && record_start < code_end {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "compute code overlaps the compute record or its stage data",
        ));
    }

    let code = payload[code_start..code_end]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
        .collect();
    Ok(NativeCompute {
        code,
        wave64: flags & WAVE32_FLAG == 0,
        vgprs: vgprs as u16,
        threads,
        rsrc2,
    })
}

fn validate_threads(threads: [u32; 3]) -> Result<(), NativeShaderError> {
    let [x, y, z] = threads;
    if x == 0 || y == 0 || z == 0 {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "thread-group dimension is zero",
        ));
    }
    if x > MAX_GROUP_X || y > MAX_GROUP_Y || z > MAX_GROUP_Z {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "thread-group dimension exceeds its limit",
        ));
    }
    let total = u64::from(x)
        .checked_mul(u64::from(y))
        .and_then(|product| product.checked_mul(u64::from(z)))
        .ok_or_else(|| {
            NativeShaderError::malformed(ContainerLayer::Fssm, "thread-group product overflows")
        })?;
    if total > MAX_THREADS {
        return Err(NativeShaderError::malformed(
            ContainerLayer::Fssm,
            "thread-group exceeds 1024 threads",
        ));
    }
    Ok(())
}

fn read_u16(
    bytes: &[u8],
    at: usize,
    layer: ContainerLayer,
    what: &'static str,
) -> Result<u16, NativeShaderError> {
    let raw = subslice(bytes, at, 2, layer, what)?;
    Ok(u16::from_le_bytes([raw[0], raw[1]]))
}

fn read_u32(
    bytes: &[u8],
    at: usize,
    layer: ContainerLayer,
    what: &'static str,
) -> Result<u32, NativeShaderError> {
    let raw = subslice(bytes, at, 4, layer, what)?;
    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn read_u64(
    bytes: &[u8],
    at: usize,
    layer: ContainerLayer,
    what: &'static str,
) -> Result<u64, NativeShaderError> {
    let raw = subslice(bytes, at, 8, layer, what)?;
    Ok(u64::from_le_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]))
}

fn subslice<'a>(
    bytes: &'a [u8],
    at: usize,
    len: usize,
    layer: ContainerLayer,
    what: &'static str,
) -> Result<&'a [u8], NativeShaderError> {
    let end = at
        .checked_add(len)
        .ok_or_else(|| NativeShaderError::malformed(layer, what))?;
    bytes
        .get(at..end)
        .ok_or_else(|| NativeShaderError::malformed(layer, what))
}
