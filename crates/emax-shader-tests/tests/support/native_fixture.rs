// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/dxbc.rs and crates/victory-shader/src/native.rs @ 4c60466140f4. Changes: synthetic compute-only fixtures; the DXBC directory, XDAT table and FSSM/XBCH builders are adapted for these tests; the zlib stream is a hand-built final stored DEFLATE block plus Adler-32 so no compression crate is needed; every wire field is written here without importing the parser's constants, readers or offset helpers, so a shared mistake cannot make fixture and parser agree; `fssm_at` supports the record/code layouts the extent tests need.

//! Synthetic console shader containers for the packed native compute parser tests.
//!
//! Test-only. Every wire field is written here from the format note in the C2b design,
//! without importing the parser's constants, readers or offset helpers, so a shared
//! mistake cannot make the fixture and the parser agree. The zlib stream is a final
//! stored DEFLATE block plus an Adler-32 trailer, so no compression crate is needed.

/// The compute record offset the fixture writes into the FSSM slot table.
const RECORD: usize = 0x68;
/// The compute record's fixed size.
const RECORD_BYTES: usize = 0x54;
/// The first compute stage bytes the parser reads (RSRC2 and the three dimensions).
const STAGE_BYTES: usize = 0x34;
/// The payload-relative byte offset where the code starts.
const CODE: usize = RECORD + RECORD_BYTES + STAGE_BYTES;
/// The FSSM marker for an absent stage slot.
const ABSENT: u64 = 0xDEAD_BEEF_DEAD_BEEF;

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    let mut low = 1u32;
    let mut high = 0u32;
    for &byte in data {
        low = (low + u32::from(byte)) % 65_521;
        high = (high + low) % 65_521;
    }
    (high << 16) | low
}

/// A zlib stream of final stored blocks: `0x78 0x01`, then `LEN`/`NLEN` blocks, then
/// the big-endian Adler-32 of `data`.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut chunks = data.chunks(0xFFFF).peekable();
    if chunks.peek().is_none() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
    }
    while let Some(chunk) = chunks.next() {
        let last = chunks.peek().is_none();
        out.push(u8::from(last));
        let len = chunk.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

/// A valid container wrapping one packed kind-`0x0d` compute program.
pub fn container(code: &[u32]) -> Vec<u8> {
    let bytes: Vec<u8> = code.iter().flat_map(|word| word.to_le_bytes()).collect();
    let native = xbch(&fssm(&bytes));
    let part = dxil_part(&[(0x0d, &native)]);
    dxbc(&[(*b"DXIL", &part)])
}

/// An FSSM payload with one compute program: record at `0x68`, code at `0xf0`, flags
/// `0x20` (wave32), 32 of 31 SGPRs in the packed register field, group `[1, 1, 1]`,
/// `rsrc2` `0x80`, zero root/used counts, and every other stage absent.
pub fn fssm(code_bytes: &[u8]) -> Vec<u8> {
    fssm_at(code_bytes, RECORD, CODE)
}

/// An FSSM payload like `fssm`, but with the compute record and code at the given
/// payload-relative offsets, so a test can place the code before the record.
pub fn fssm_at(code_bytes: &[u8], record: usize, code: usize) -> Vec<u8> {
    let payload_len = (record + RECORD_BYTES + STAGE_BYTES).max(code + code_bytes.len());
    let mut payload = vec![0u8; payload_len];
    put_u64(&mut payload, 0, 6);
    for at in [0x08, 0x10, 0x18, 0x20, 0x28, 0x30, 0x48] {
        put_u64(&mut payload, at, ABSENT);
    }
    put_u64(&mut payload, 0x60, record as u64);
    put_u64(&mut payload, record, code as u64);
    put_u64(&mut payload, record + 0x08, code_bytes.len() as u64);
    put_u32(&mut payload, record + 0x14, 0x20);
    put_u32(&mut payload, record + 0x50, 32 | (31 << 20));
    let stage = record + RECORD_BYTES;
    put_u32(&mut payload, stage + 0x24, 0x80);
    put_u32(&mut payload, stage + 0x28, 1);
    put_u32(&mut payload, stage + 0x2C, 1);
    put_u32(&mut payload, stage + 0x30, 1);
    payload[code..code + code_bytes.len()].copy_from_slice(code_bytes);

    let mut out = b"FSSM".to_vec();
    out.extend_from_slice(&0x101u32.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

/// An XBCH v3 entry whose packed field is a zlib stream of `unpacked`.
pub fn xbch(unpacked: &[u8]) -> Vec<u8> {
    let stream = zlib_stored(unpacked);
    let mut out = Vec::with_capacity(0x18 + stream.len());
    out.extend_from_slice(b"XBCH");
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&(stream.len() as u64).to_le_bytes());
    out.extend_from_slice(&(unpacked.len() as u64).to_le_bytes());
    out.extend_from_slice(&stream);
    out
}

/// A `DXIL` part payload: program header, `XDAT` table, then the entries' blobs laid
/// out after the table in order. Entry offsets are payload-relative.
pub fn dxil_part(entries: &[(u32, &[u8])]) -> Vec<u8> {
    let table_end = 0x24 + 12 * entries.len();
    let mut out = vec![0u8; 0x18];
    out.extend_from_slice(b"XDAT");
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x24u32.to_le_bytes());
    let mut offset = table_end;
    for &(kind, blob) in entries {
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        out.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        offset += blob.len();
    }
    for &(_, blob) in entries {
        out.extend_from_slice(blob);
    }
    out
}

/// A `DXBC` v1.0 container with the parts placed in the given order.
pub fn dxbc(parts: &[([u8; 4], &[u8])]) -> Vec<u8> {
    let table = 0x20 + 4 * parts.len();
    let total = table + parts.iter().map(|(_, data)| 8 + data.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"DXBC");
    out.extend_from_slice(&[0u8; 16]);
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(parts.len() as u32).to_le_bytes());
    let mut offset = table;
    for (_, data) in parts {
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += 8 + data.len();
    }
    for (fourcc, data) in parts {
        out.extend_from_slice(fourcc);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    }
    out
}
