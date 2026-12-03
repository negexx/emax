//! Writes the synthetic seed corpus: `cargo run --bin seeds -- <corpus-dir>`.
//!
//! The seeds are generated rather than committed because `cargo xtask policy` rejects binary
//! files in the tree, and every seed is built here from constants, never from a title file.

use std::fs;
use std::io;
use std::path::Path;

use zlib_rs::{DeflateConfig, ReturnCode, compress_bound, compress_slice};

const NT_OFFSET: usize = 0x40;
const OPTIONAL_LEN: usize = 240;
const OPTIONAL_FIXED_LEN: usize = 112;
const FILE_ALIGNMENT: usize = 0x200;
const SECTION_ALIGNMENT: u32 = 0x1000;
const IMAGE_BASE: u64 = 0x1_4000_0000;
const DATA_RVA: u32 = 0x2000;

fn put(file: &mut Vec<u8>, at: usize, data: &[u8]) {
    if file.len() < at + data.len() {
        file.resize(at + data.len(), 0);
    }
    file[at..at + data.len()].copy_from_slice(data);
}

fn put_u16(file: &mut Vec<u8>, at: usize, value: u16) {
    put(file, at, &value.to_le_bytes());
}

fn put_u32(file: &mut Vec<u8>, at: usize, value: u32) {
    put(file, at, &value.to_le_bytes());
}

fn put_u64(file: &mut Vec<u8>, at: usize, value: u64) {
    put(file, at, &value.to_le_bytes());
}

/// A PE32+ AMD64 image with `.text` at 0x1000 and `.rdata` at `DATA_RVA` holding `data`.
/// Each directory is `(index, offset inside data, size)`.
fn pe_image(data: &[u8], directories: &[(usize, u32, u32)]) -> Vec<u8> {
    let sections: [(&[u8; 8], u32, Vec<u8>, u32); 2] = [
        (b".text\0\0\0", 0x1000, vec![0xC3; 0x30], 0x6000_0020),
        (b".rdata\0\0", DATA_RVA, data.to_vec(), 0x4000_0040),
    ];
    let table = NT_OFFSET + 24 + OPTIONAL_LEN;
    let headers_len = (table + 40 * sections.len()).div_ceil(FILE_ALIGNMENT) * FILE_ALIGNMENT;
    let mut file = vec![0u8; headers_len];
    let mut raw_offsets = Vec::new();
    for (_, _, raw, _) in &sections {
        file.resize(file.len().div_ceil(FILE_ALIGNMENT) * FILE_ALIGNMENT, 0);
        raw_offsets.push(file.len());
        file.extend_from_slice(raw);
    }
    let image_end = DATA_RVA + data.len() as u32;
    let image_len = image_end.div_ceil(SECTION_ALIGNMENT) * SECTION_ALIGNMENT;

    put(&mut file, 0, b"MZ");
    put_u32(&mut file, 0x3C, NT_OFFSET as u32);
    put(&mut file, NT_OFFSET, b"PE\0\0");
    let file_header = NT_OFFSET + 4;
    put_u16(&mut file, file_header, 0x8664);
    put_u16(&mut file, file_header + 2, sections.len() as u16);
    put_u16(&mut file, file_header + 16, OPTIONAL_LEN as u16);
    put_u16(&mut file, file_header + 18, 0x0022);
    let optional = NT_OFFSET + 24;
    put_u16(&mut file, optional, 0x020B);
    put_u32(&mut file, optional + 16, 0x1000);
    put_u64(&mut file, optional + 24, IMAGE_BASE);
    put_u32(&mut file, optional + 32, SECTION_ALIGNMENT);
    put_u32(&mut file, optional + 36, FILE_ALIGNMENT as u32);
    put_u32(&mut file, optional + 56, image_len);
    put_u32(&mut file, optional + 60, headers_len as u32);
    put_u16(&mut file, optional + 68, 3);
    put_u16(&mut file, optional + 70, 0x0140);
    put_u32(&mut file, optional + 108, 16);
    for &(index, offset, size) in directories {
        let at = optional + OPTIONAL_FIXED_LEN + 8 * index;
        put_u32(&mut file, at, DATA_RVA + offset);
        put_u32(&mut file, at + 4, size);
    }
    for (index, ((name, rva, raw, flags), raw_offset)) in
        sections.iter().zip(raw_offsets).enumerate()
    {
        let at = table + 40 * index;
        put(&mut file, at, *name);
        put_u32(&mut file, at + 8, raw.len() as u32);
        put_u32(&mut file, at + 12, *rva);
        put_u32(&mut file, at + 16, raw.len() as u32);
        put_u32(&mut file, at + 20, raw_offset as u32);
        put_u32(&mut file, at + 36, *flags);
    }
    file
}

/// An import directory naming one module with one named and one ordinal entry, two DIR64
/// relocations, and a TLS directory.
fn pe_with_directories() -> Vec<u8> {
    let rva = |offset: u32| u64::from(DATA_RVA + offset);
    let mut data = vec![0u8; 0x200];
    put_u32(&mut data, 0x00, DATA_RVA + 0x40);
    put_u32(&mut data, 0x0C, DATA_RVA + 0x80);
    put_u32(&mut data, 0x10, DATA_RVA + 0x60);
    for table in [0x40, 0x60] {
        put_u64(&mut data, table, rva(0xA0));
        put_u64(&mut data, table + 8, (1 << 63) | 7);
    }
    put(&mut data, 0x80, b"synthetic.dll\0");
    put_u16(&mut data, 0xA0, 1);
    put(&mut data, 0xA2, b"SyntheticEntry\0");

    put_u32(&mut data, 0x100, 0x1000);
    put_u32(&mut data, 0x104, 12);
    put_u16(&mut data, 0x108, 0xA010);
    put_u16(&mut data, 0x10A, 0xA018);

    let va = |offset: u32| IMAGE_BASE + rva(offset);
    put_u64(&mut data, 0x140, va(0x180));
    put_u64(&mut data, 0x148, va(0x190));
    put_u64(&mut data, 0x150, va(0x1A0));
    put_u64(&mut data, 0x158, 0);
    put_u32(&mut data, 0x160, 8);
    put(&mut data, 0x180, &[0xAB; 16]);

    pe_image(&data, &[(1, 0, 40), (5, 0x100, 12), (9, 0x140, 40)])
}

fn zlib(data: &[u8], level: i32) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; compress_bound(data.len())];
    let (compressed, code) = compress_slice(&mut out, data, DeflateConfig::new(level));
    if code != ReturnCode::Ok {
        return Err(io::Error::other(format!("zlib-rs returned {code:?}")));
    }
    Ok(compressed.to_vec())
}

/// A zlib_inflate input: the declared length, a flags byte (framing bit, chunk size), an output
/// buffer size byte, then the stream.
fn inflate_seed(plain: &[u8], level: i32, raw: bool) -> io::Result<Vec<u8>> {
    let stream = zlib(plain, level)?;
    let body = if raw {
        &stream[2..stream.len() - 4]
    } else {
        &stream[..]
    };
    let mut seed = (plain.len() as u32).to_le_bytes().to_vec();
    seed.extend([(31 << 1) | u8::from(raw), 255]);
    seed.extend_from_slice(body);
    Ok(seed)
}

fn write_all(dir: &Path, seeds: &[(String, Vec<u8>)]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    for (name, bytes) in seeds {
        fs::write(dir.join(name), bytes)?;
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let Some(root) = std::env::args_os().nth(1) else {
        return Err(io::Error::other("usage: seeds <corpus-dir>"));
    };
    let root = Path::new(&root);

    write_all(
        &root.join("pe_parse"),
        &[
            ("minimal".to_owned(), pe_image(&[0u8; 0x40], &[])),
            ("directories".to_owned(), pe_with_directories()),
        ],
    )?;

    let text: Vec<u8> = b"emax synthetic seed text "
        .iter()
        .copied()
        .cycle()
        .take(3000)
        .collect();
    let noise: Vec<u8> = (0u32..2048)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let mut inflate = Vec::new();
    for (label, plain) in [("empty", &[][..]), ("text", &text), ("noise", &noise)] {
        for level in [0, 1, 9] {
            for raw in [false, true] {
                let framing = if raw { "raw" } else { "zlib" };
                inflate.push((
                    format!("{label}-{level}-{framing}"),
                    inflate_seed(plain, level, raw)?,
                ));
            }
        }
    }
    write_all(&root.join("zlib_inflate"), &inflate)
}
