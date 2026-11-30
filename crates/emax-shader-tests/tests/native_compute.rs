//! Bounded parsing of one packed native compute program from a console shader
//! container: DXBC directory, DXIL part, XDAT table, XBCH inflation and the FSSM record.
//!
//! Every container is built by `support/native_fixture.rs`; no input comes from a title.

#[path = "support/native_fixture.rs"]
mod native_fixture;

use std::error::Error;

use emax_shader::native::{ContainerLayer, NativeCompute, NativeShaderError, parse_compute};

use native_fixture::{container, dxbc, dxil_part, fssm, fssm_at, xbch};

#[cfg(feature = "shader-oracle")]
use emax_shader::lower::translate_compute;
#[cfg(feature = "shader-oracle")]
use emax_shader_tests::harness::{Harness, WINDOW_WORDS};

#[cfg(feature = "shader-oracle")]
use on_warp::{ORACLE_HLSL, RSRC2, parsed_interface, program, raw_interface};

const FSSM_HEADER: usize = 0x10;
const RECORD: usize = 0x68;
const STAGE: usize = RECORD + 0x54;
const ABSENT: u64 = 0xDEAD_BEEF_DEAD_BEEF;

fn code_bytes(code: &[u32]) -> Vec<u8> {
    code.iter().flat_map(|word| word.to_le_bytes()).collect()
}

fn wrap_part(part: &[u8]) -> Vec<u8> {
    dxbc(&[(*b"DXIL", part)])
}

fn wrap_native(blob: &[u8]) -> Vec<u8> {
    wrap_part(&dxil_part(&[(0x0d, blob)]))
}

fn wrap_fssm(blob: &[u8]) -> Vec<u8> {
    wrap_native(&xbch(blob))
}

fn parse_wrapped(blob: &[u8]) -> Result<NativeCompute, NativeShaderError> {
    parse_compute(&wrap_fssm(blob))
}

fn patch_u16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn patch_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn patch_u64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    let mut value = [0u8; 8];
    value.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(value)
}

fn expect_malformed(
    result: Result<NativeCompute, NativeShaderError>,
    layer: ContainerLayer,
) -> &'static str {
    match result {
        Err(NativeShaderError::Malformed {
            layer: actual,
            what,
        }) => {
            assert_eq!(actual, layer);
            what
        }
        other => panic!("expected Malformed/{layer:?}, got {other:?}"),
    }
}

fn expect_unsupported(result: Result<NativeCompute, NativeShaderError>, layer: ContainerLayer) {
    match result {
        Err(NativeShaderError::Unsupported { layer: actual, .. }) => assert_eq!(actual, layer),
        other => panic!("expected Unsupported/{layer:?}, got {other:?}"),
    }
}

fn expect_missing(result: Result<NativeCompute, NativeShaderError>, layer: ContainerLayer) {
    match result {
        Err(NativeShaderError::Missing { layer: actual, .. }) => assert_eq!(actual, layer),
        other => panic!("expected Missing/{layer:?}, got {other:?}"),
    }
}

fn expect_limit(
    result: Result<NativeCompute, NativeShaderError>,
    layer: ContainerLayer,
    limit: usize,
) {
    match result {
        Err(NativeShaderError::Limit {
            layer: actual,
            limit: actual_limit,
            ..
        }) => {
            assert_eq!(actual, layer);
            assert_eq!(actual_limit, limit);
        }
        other => panic!("expected Limit/{layer:?}/{limit}, got {other:?}"),
    }
}

fn expect_inflate(result: Result<NativeCompute, NativeShaderError>) {
    match result {
        Err(error @ NativeShaderError::Inflate(_)) => {
            let Some(source) = error.source() else {
                panic!("the compression error is the source");
            };
            assert!(
                !source.to_string().is_empty(),
                "the compression error has a message"
            );
        }
        other => panic!("expected Inflate, got {other:?}"),
    }
}

fn reject_dxbc(mut bytes: Vec<u8>, mutate: impl FnOnce(&mut Vec<u8>)) {
    mutate(&mut bytes);
    expect_malformed(parse_compute(&bytes), ContainerLayer::Dxbc);
}

fn reject_fssm(mut blob: Vec<u8>, mutate: impl FnOnce(&mut Vec<u8>)) {
    mutate(&mut blob);
    expect_malformed(parse_wrapped(&blob), ContainerLayer::Fssm);
}

fn absent_fssm() -> Vec<u8> {
    let payload_len = RECORD;
    let mut blob = vec![0u8; FSSM_HEADER + payload_len];
    blob[..4].copy_from_slice(b"FSSM");
    patch_u32(&mut blob, 4, 0x101);
    patch_u64(&mut blob, 8, payload_len as u64);
    patch_u64(&mut blob, FSSM_HEADER, 6);
    for at in [0x08, 0x10, 0x18, 0x20, 0x28, 0x30, 0x48, 0x60] {
        patch_u64(&mut blob, FSSM_HEADER + at, ABSENT);
    }
    blob
}

#[test]
fn reads_compute_code_and_metadata() {
    let code = [0x0123_4567u32, 0x89ab_cdef];
    let expected = NativeCompute {
        code: code.to_vec(),
        wave64: false,
        vgprs: 32,
        threads: [1, 1, 1],
        rsrc2: 0x80,
    };
    let bytes = container(&code);
    assert_eq!(
        parse_compute(&bytes).expect("the fixture container parses"),
        expected
    );

    let raw = code_bytes(&code);
    let mut wave64 = fssm(&raw);
    patch_u32(&mut wave64, FSSM_HEADER + RECORD + 0x14, 0);
    let parsed = parse_wrapped(&wave64).expect("a wave64 record parses");
    assert!(parsed.wave64, "a clear bit 5 selects wave64");
    assert_eq!(parsed.code, expected.code);

    let mut prefixed = vec![0xA5];
    prefixed.extend_from_slice(&bytes);
    assert_eq!(
        parse_compute(&prefixed[1..]).expect("an unaligned host slice parses"),
        expected
    );

    let mut groups = fssm(&raw);
    patch_u32(&mut groups, FSSM_HEADER + STAGE + 0x28, 8);
    patch_u32(&mut groups, FSSM_HEADER + STAGE + 0x2C, 4);
    patch_u32(&mut groups, FSSM_HEADER + STAGE + 0x30, 2);
    let parsed = parse_wrapped(&groups).expect("group dimensions parse");
    assert_eq!(parsed.threads, [8, 4, 2]);
}

#[test]
fn validates_dxbc_directory_and_declared_size() {
    let code = [0x0123_4567u32, 0x89ab_cdef];
    let native = xbch(&fssm(&code_bytes(&code)));
    let dxil = dxil_part(&[(0x0d, &native)]);
    let valid = dxbc(&[(*b"DXIL", &dxil)]);

    let reordered = dxbc(&[(*b"STAT", &b"stat"[..]), (*b"DXIL", &dxil)]);
    assert_eq!(
        parse_compute(&reordered)
            .expect("a reordered directory parses")
            .code,
        code
    );
    let dxil_first = dxbc(&[(*b"DXIL", &dxil), (*b"STAT", &b"stat"[..])]);
    assert_eq!(
        parse_compute(&dxil_first)
            .expect("an opaque part after DXIL parses")
            .code,
        code
    );

    // Only the two directory values move: the part payloads stay in their normal
    // `STAT`-then-`DXIL` layout, so the directory now descends in offset order.
    let mut descending = dxbc(&[(*b"STAT", &b"stat"[..]), (*b"DXIL", &dxil)]);
    let (stat_at, dxil_at) = (le32(&descending, 0x20), le32(&descending, 0x24));
    assert!(stat_at < dxil_at, "the opaque part is physically first");
    patch_u32(&mut descending, 0x20, dxil_at);
    patch_u32(&mut descending, 0x24, stat_at);
    assert_eq!(
        parse_compute(&descending)
            .expect("a descending directory parses")
            .code,
        code
    );

    reject_dxbc(valid.clone(), |bytes| bytes[0] = b'X');

    // A two-entry directory needs 0x28 bytes; this container declares 0x24.
    let mut short_directory = vec![0u8; 0x24];
    short_directory[..4].copy_from_slice(b"DXBC");
    patch_u16(&mut short_directory, 0x14, 1);
    patch_u16(&mut short_directory, 0x16, 0);
    patch_u32(&mut short_directory, 0x18, 0x24);
    patch_u32(&mut short_directory, 0x1C, 2);
    assert_eq!(
        expect_malformed(parse_compute(&short_directory), ContainerLayer::Dxbc),
        "DXBC part directory is truncated",
        "the directory-fit check must reject a table that does not fit the container"
    );
    reject_dxbc(valid.clone(), |bytes| patch_u32(bytes, 0x20, 0x20));
    reject_dxbc(valid.clone(), |bytes| {
        let part = le32(bytes, 0x20) as usize;
        patch_u32(bytes, part + 4, u32::MAX);
    });

    let two = dxbc(&[(*b"DXIL", &dxil), (*b"STAT", &b"stat"[..])]);
    reject_dxbc(two, |bytes| {
        let first = le32(bytes, 0x20);
        patch_u32(bytes, 0x24, first + 4);
    });

    let three = dxbc(&[
        (*b"DXIL", &dxil),
        (*b"STAT", &b"one"[..]),
        (*b"HASH", &b"two"[..]),
    ]);
    reject_dxbc(three, |bytes| {
        let second = le32(bytes, 0x24);
        patch_u32(bytes, 0x28, second);
    });

    reject_dxbc(
        dxbc(&[
            (*b"DXIL", &dxil),
            (*b"DXIL", &dxil),
            (*b"STAT", &b"stat"[..]),
        ]),
        |_| {},
    );
    reject_dxbc(valid.clone(), |bytes| bytes.push(0));

    for len in 0..valid.len() {
        assert!(
            parse_compute(&valid[..len]).is_err(),
            "a {len}-byte prefix of a valid container parses"
        );
    }

    let mut version = valid.clone();
    patch_u16(&mut version, 0x14, 2);
    expect_unsupported(parse_compute(&version), ContainerLayer::Dxbc);

    expect_missing(
        parse_compute(&dxbc(&[(*b"STAT", &b"stat"[..])])),
        ContainerLayer::Dxbc,
    );

    let mut counted = valid.clone();
    patch_u32(&mut counted, 0x1C, 257);
    expect_limit(parse_compute(&counted), ContainerLayer::Dxbc, 256);

    expect_limit(
        parse_compute(&vec![0u8; (32 << 20) + 1]),
        ContainerLayer::Dxbc,
        32 << 20,
    );
}

#[test]
fn validates_xdat_before_selecting_a_blob() {
    let code = [0x0123_4567u32, 0x89ab_cdef];
    let native = xbch(&fssm(&code_bytes(&code)));

    let accepted = dxil_part(&[(0x07, &b"opaque"[..]), (0x0d, &native)]);
    assert_eq!(
        parse_compute(&wrap_part(&accepted))
            .expect("an opaque entry plus one packed entry parses")
            .code,
        code
    );

    let empty_first = dxil_part(&[(0x07, &b""[..]), (0x0d, &native)]);
    let packed_at = le32(&empty_first, 0x34) as usize;
    let mut empty_first = empty_first;
    patch_u32(&mut empty_first, 0x28, (packed_at + 4) as u32);
    assert_eq!(
        parse_compute(&wrap_part(&empty_first))
            .expect("an empty opaque entry inside a later packed entry parses")
            .code,
        code
    );

    let empty_last = dxil_part(&[(0x0d, &native), (0x07, &b""[..])]);
    let packed_at = le32(&empty_last, 0x28) as usize;
    let mut empty_last = empty_last;
    patch_u32(&mut empty_last, 0x34, (packed_at + 4) as u32);
    assert_eq!(
        parse_compute(&wrap_part(&empty_last))
            .expect("an empty opaque entry after a packed entry parses")
            .code,
        code
    );

    expect_missing(
        parse_compute(&wrap_part(&[0u8; 0x24])),
        ContainerLayer::Xdat,
    );
    expect_missing(
        parse_compute(&wrap_part(&dxil_part(&[(0x07, &b"opaque"[..])]))),
        ContainerLayer::Xdat,
    );

    let mut counted = dxil_part(&[(0x0d, &native)]);
    patch_u32(&mut counted, 0x1C, 65);
    expect_limit(
        parse_compute(&wrap_part(&counted)),
        ContainerLayer::Xdat,
        64,
    );

    let mut truncated = dxil_part(&[(0x0d, &native)]);
    truncated.truncate(0x28);
    expect_malformed(parse_compute(&wrap_part(&truncated)), ContainerLayer::Xdat);

    let mut inside = dxil_part(&[(0x0d, &native)]);
    patch_u32(&mut inside, 0x28, 0x24);
    expect_malformed(parse_compute(&wrap_part(&inside)), ContainerLayer::Xdat);

    let mut huge = dxil_part(&[(0x0d, &native)]);
    patch_u32(&mut huge, 0x28, u32::MAX);
    expect_malformed(parse_compute(&wrap_part(&huge)), ContainerLayer::Xdat);

    let mut crossing = dxil_part(&[(0x07, &b"four"[..])]);
    patch_u32(&mut crossing, 0x2C, 0x100);
    let filler = vec![0u8; 0x100];
    let outer = dxbc(&[(*b"DXIL", &crossing), (*b"STAT", &filler[..])]);
    expect_malformed(parse_compute(&outer), ContainerLayer::Xdat);

    let empty = dxil_part(&[(0x0d, &b""[..])]);
    expect_malformed(parse_compute(&wrap_part(&empty)), ContainerLayer::Xdat);

    let mut overlapping = dxil_part(&[(0x07, &b"aaaa"[..]), (0x07, &b"bbbb"[..]), (0x0d, &native)]);
    let first = le32(&overlapping, 0x28);
    patch_u32(&mut overlapping, 0x34, first);
    expect_malformed(
        parse_compute(&wrap_part(&overlapping)),
        ContainerLayer::Xdat,
    );

    let two_packed = dxil_part(&[(0x0d, &b"junk"[..]), (0x0d, &native)]);
    expect_unsupported(parse_compute(&wrap_part(&two_packed)), ContainerLayer::Xdat);
}

#[test]
fn checks_xbch_sizes_and_inflate_failures() {
    let code = [0x0123_4567u32, 0x89ab_cdef];
    let plain = fssm(&code_bytes(&code));
    let blob = xbch(&plain);

    let mut magic = blob.clone();
    magic[0] = b'Y';
    expect_malformed(parse_compute(&wrap_native(&magic)), ContainerLayer::Xbch);

    expect_malformed(
        parse_compute(&wrap_native(&blob[..0x10])),
        ContainerLayer::Xbch,
    );

    let mut packed_max = blob.clone();
    patch_u64(&mut packed_max, 8, u64::MAX);
    expect_malformed(
        parse_compute(&wrap_native(&packed_max)),
        ContainerLayer::Xbch,
    );

    let mut packed_short = blob.clone();
    patch_u64(&mut packed_short, 8, (blob.len() - 0x18) as u64 - 1);
    expect_malformed(
        parse_compute(&wrap_native(&packed_short)),
        ContainerLayer::Xbch,
    );

    let mut version = blob.clone();
    patch_u32(&mut version, 4, 4);
    expect_unsupported(parse_compute(&wrap_native(&version)), ContainerLayer::Xbch);

    let mut unpacked_big = blob.clone();
    patch_u64(&mut unpacked_big, 16, (16 << 20) + 1);
    expect_limit(
        parse_compute(&wrap_native(&unpacked_big)),
        ContainerLayer::Xbch,
        16 << 20,
    );

    let mut truncated = blob.clone();
    truncated.pop();
    let truncated_field = (truncated.len() - 0x18) as u64;
    patch_u64(&mut truncated, 8, truncated_field);
    expect_inflate(parse_compute(&wrap_native(&truncated)));

    let mut checksum = blob.clone();
    let last = checksum.len() - 1;
    checksum[last] ^= 0xFF;
    expect_inflate(parse_compute(&wrap_native(&checksum)));

    for delta in [-1i64, 1] {
        let mut declared = blob.clone();
        patch_u64(&mut declared, 16, (plain.len() as i64 + delta) as u64);
        expect_inflate(parse_compute(&wrap_native(&declared)));
    }

    let mut trailing = blob.clone();
    trailing.push(0);
    let trailing_field = (trailing.len() - 0x18) as u64;
    patch_u64(&mut trailing, 8, trailing_field);
    assert_eq!(
        parse_compute(&wrap_native(&trailing))
            .expect("trailing bytes inside the packed field are ignored")
            .code,
        code
    );
}

#[test]
fn validates_fssm_record_and_code_spans() {
    let valid = fssm(&code_bytes(&[0x0123_4567u32, 0x89ab_cdef]));
    let code_at = FSSM_HEADER + RECORD;
    let length_at = code_at + 8;

    reject_fssm(valid.clone(), |blob| blob[0] = b'X');
    expect_malformed(parse_wrapped(&valid[..8]), ContainerLayer::Fssm);
    reject_fssm(valid.clone(), |blob| {
        let size = le64(blob, 8);
        patch_u64(blob, 8, size + 1);
    });
    reject_fssm(valid.clone(), |blob| patch_u64(blob, FSSM_HEADER, 5));

    let mut short = valid.clone();
    short.truncate(FSSM_HEADER + 0x60);
    patch_u64(&mut short, 8, 0x60);
    expect_malformed(parse_wrapped(&short), ContainerLayer::Fssm);

    reject_fssm(valid.clone(), |blob| {
        patch_u64(blob, FSSM_HEADER + 0x60, 0x60);
    });
    reject_fssm(valid.clone(), |blob| {
        patch_u64(blob, FSSM_HEADER + 0x60, u64::MAX);
    });

    let raw = code_bytes(&[0x0123_4567u32, 0x89ab_cdef]);
    let before_record = fssm_at(&raw, 0x70, 0x68);
    assert_eq!(
        parse_wrapped(&before_record)
            .expect("the code-before-record fixture parses")
            .code,
        [0x0123_4567u32, 0x89ab_cdef]
    );
    let mut missing_metadata = before_record;
    missing_metadata.pop();
    let missing_payload = (missing_metadata.len() - FSSM_HEADER) as u64;
    patch_u64(&mut missing_metadata, 8, missing_payload);
    assert_eq!(
        expect_malformed(parse_wrapped(&missing_metadata), ContainerLayer::Fssm),
        "compute record or its stage data is truncated",
        "the extent check must reject the missing stage byte before the stage reads or code span"
    );

    reject_fssm(valid.clone(), |blob| patch_u64(blob, code_at, 0x20));
    reject_fssm(valid.clone(), |blob| patch_u64(blob, code_at, 0x70));
    reject_fssm(valid.clone(), |blob| patch_u64(blob, code_at, 0x1000));
    reject_fssm(valid.clone(), |blob| patch_u64(blob, length_at, 0));
    reject_fssm(valid.clone(), |blob| patch_u64(blob, length_at, 5));
    reject_fssm(valid.clone(), |blob| patch_u64(blob, code_at, 0xF2));
    reject_fssm(valid.clone(), |blob| patch_u64(blob, length_at, u64::MAX));

    let mut version = valid.clone();
    patch_u32(&mut version, 4, 0x102);
    expect_unsupported(parse_wrapped(&version), ContainerLayer::Fssm);

    expect_missing(parse_wrapped(&absent_fssm()), ContainerLayer::Fssm);

    for at in [0x08usize, 0x48] {
        let mut present = valid.clone();
        patch_u64(&mut present, FSSM_HEADER + at, RECORD as u64);
        expect_unsupported(parse_wrapped(&present), ContainerLayer::Fssm);
    }

    for at in [0x38usize, 0x3C] {
        let mut counts = valid.clone();
        patch_u32(&mut counts, FSSM_HEADER + RECORD + at, 1);
        expect_unsupported(parse_wrapped(&counts), ContainerLayer::Fssm);
    }
}

#[test]
fn validates_register_and_thread_limits() {
    let valid = fssm(&code_bytes(&[0x0123_4567u32, 0x89ab_cdef]));
    let regs_at = FSSM_HEADER + RECORD + 0x50;
    let threads_at = FSSM_HEADER + STAGE + 0x28;

    for vgprs in [0u32, 256] {
        let mut blob = valid.clone();
        patch_u32(&mut blob, regs_at, vgprs);
        let parsed = parse_wrapped(&blob).expect("a supported VGPR count parses");
        assert_eq!(parsed.vgprs, vgprs as u16);
    }

    let mut too_many = valid.clone();
    patch_u32(&mut too_many, regs_at, 257);
    expect_malformed(parse_wrapped(&too_many), ContainerLayer::Fssm);

    for threads in [[1024u32, 1, 1], [1, 1024, 1], [1, 1, 64], [16, 16, 4]] {
        let mut blob = valid.clone();
        for (index, value) in threads.iter().enumerate() {
            patch_u32(&mut blob, threads_at + 4 * index, *value);
        }
        let parsed = parse_wrapped(&blob).expect("a supported thread-group parses");
        assert_eq!(parsed.threads, threads);
    }

    for threads in [
        [0u32, 1, 1],
        [1025, 1, 1],
        [1, 1025, 1],
        [1, 1, 65],
        [33, 32, 1],
        [u32::MAX, 2, 2],
    ] {
        let mut blob = valid.clone();
        for (index, value) in threads.iter().enumerate() {
            patch_u32(&mut blob, threads_at + 4 * index, *value);
        }
        expect_malformed(parse_wrapped(&blob), ContainerLayer::Fssm);
    }
}

/// Fixtures for the C2b WARP acceptance: the raw program and the two interfaces the container's
/// program is compared through. Gated with the test, because only `shader-oracle` builds a device.
#[cfg(feature = "shader-oracle")]
mod on_warp {
    use emax_shader::generated::{Encoding, Opcode};
    use emax_shader::isa::{Instr, encode};
    use emax_shader::lower::ComputeInterface;
    use emax_shader::native::NativeCompute;

    /// The VGPR count the fixture's compute record declares.
    const VGPRS: u16 = 32;
    /// The fixture's compute stage `RSRC2`, carried as metadata by this slice.
    pub(super) const RSRC2: u32 = 0x80;
    /// The fixture records no user-data layout, so the caller supplies the binding itself.
    const USER_SGPRS: u8 = 0;
    const THREADS: [u32; 3] = [1, 1, 1];

    fn instr(opcode: Opcode, fields: &[(&str, u32)]) -> Instr {
        let mut instr = Instr::canonical(opcode);
        for (name, value) in fields {
            assert!(instr.fields.set(name, *value), "no field {name}");
        }
        instr
    }

    fn lit_v(dst: u8, value: u32) -> Instr {
        let mut instr = Instr::new(Opcode::VMovB32, Encoding::Vop1InstLiteral);
        assert!(instr.fields.set("VDST", u32::from(dst)));
        assert!(instr.fields.set_literal(value));
        instr
    }

    /// A load through the null scalar base, whose address is the VGPR pair starting at `addr`.
    fn global_load(addr: u8, dst: u8, offset: u32) -> Instr {
        instr(
            Opcode::GlobalLoadDword,
            &[
                ("ADDR", u32::from(addr)),
                ("VDST", u32::from(dst)),
                ("SADDR", 125),
                ("OFFSET", offset),
            ],
        )
    }

    /// A store through the null scalar base, whose address is the VGPR pair starting at `addr`.
    fn global_store(addr: u8, data: u8, offset: u32) -> Instr {
        instr(
            Opcode::GlobalStoreDword,
            &[
                ("ADDR", u32::from(addr)),
                ("DATA", u32::from(data)),
                ("SADDR", 125),
                ("OFFSET", offset),
            ],
        )
    }

    /// `dst = src + addend`, with `addend` as an inline integer constant: codes `128..=192`
    /// stand for `0..=64`, so the VOP2 source field carries `128 + addend`.
    fn add_inline(dst: u8, addend: i32, src: u8) -> Instr {
        assert!(
            (0..=64).contains(&addend),
            "the inline integer table stops at 64, not {addend}"
        );
        instr(
            Opcode::VAddNcU32,
            &[
                ("VDST", u32::from(dst)),
                ("SRC0", 128 + addend as u32),
                ("VSRC1", u32::from(src)),
            ],
        )
    }

    /// Read window 0 word 0, add the inline constant, write the sum to window 1 word 1, end.
    ///
    /// `v[0:1]` is the 64-bit global address: `v0` is its low dword (the byte within a window)
    /// and `v1` its high dword (the window, ADR 0003).
    pub(super) fn program(addend: i32) -> Vec<u32> {
        let instrs = [
            lit_v(0, 0),          // byte 0 of window 0
            lit_v(1, 0),          // window 0: the input
            global_load(0, 2, 0), // v2 = input word 0
            instr(Opcode::SWaitcnt, &[("SIMM16", 0)]),
            add_inline(2, addend, 2), // v2 = addend + v2
            lit_v(1, 1),              // window 1: the output; v0 stays 0
            global_store(0, 2, 4),    // window 1 byte 4 is output word 1
            Instr::canonical(Opcode::SEndpgm),
        ];
        instrs.iter().flat_map(encode).collect()
    }

    /// The raw words' interface, written out from the fixture's declared metadata by hand.
    pub(super) fn raw_interface() -> ComputeInterface {
        ComputeInterface {
            wave64: false,
            vgprs: VGPRS,
            user_sgprs: USER_SGPRS,
            threads: THREADS,
        }
    }

    /// The container's interface: what it returns, with the user-data binding supplied by the
    /// caller because the first slice interprets no resource or root-layout table.
    pub(super) fn parsed_interface(parsed: &NativeCompute) -> ComputeInterface {
        ComputeInterface {
            wave64: parsed.wave64,
            vgprs: parsed.vgprs,
            user_sgprs: USER_SGPRS,
            threads: parsed.threads,
        }
    }

    pub(super) const ORACLE_HLSL: &str = r#"
[numthreads(1, 1, 1)]
void main()
{
    RWByteAddressBuffer input = ResourceDescriptorHeap[NonUniformResourceIndex(0)];
    RWByteAddressBuffer output = ResourceDescriptorHeap[NonUniformResourceIndex(1)];
    output.Store(4, input.Load(0) + 7u);
}
"#;
}

/// On WARP, the program the container parser returns must translate and run exactly like the raw
/// dwords and like an independently written HLSL shader.
#[cfg(feature = "shader-oracle")]
#[test]
fn parsed_compute_matches_raw_code_and_hlsl_on_warp() {
    let code = program(7);
    let bytes = container(&code);
    let parsed = parse_compute(&bytes).expect("the generated container parses");
    assert_eq!(
        parsed.code, code,
        "the container returns the dwords the fixture wrapped"
    );

    let raw_iface = raw_interface();
    let parsed_iface = parsed_interface(&parsed);
    assert_eq!(
        parsed_iface, raw_iface,
        "the parsed metadata matches the independently written interface"
    );
    assert_eq!(parsed.rsrc2, RSRC2, "the fixture's raw compute-stage RSRC2");

    let raw = translate_compute(&code, &raw_iface).expect("the raw dwords translate");
    let from_container =
        translate_compute(&parsed.code, &parsed_iface).expect("the parsed dwords translate");
    assert_eq!(
        from_container, raw,
        "the whole translated program is the same from either input"
    );

    // Input word 0 is 40, so the translated program and the HLSL both write 47 to word 1 and
    // nothing anywhere else.
    let mut expected = vec![0u32; WINDOW_WORDS];
    expected[1] = 47;

    let harness = Harness::new().expect("the WARP differential harness starts");
    let (raw_lowered, raw_oracle) = harness
        .run_with_hlsl(&code, &raw_iface, &[40], &[], ORACLE_HLSL)
        .unwrap_or_else(|error| panic!("the raw program: {error}"));
    let (parsed_lowered, parsed_oracle) = harness
        .run_with_hlsl(&parsed.code, &parsed_iface, &[40], &[], ORACLE_HLSL)
        .unwrap_or_else(|error| panic!("the parsed program: {error}"));

    assert_eq!(
        raw_lowered, expected,
        "raw: the translated program's whole output window"
    );
    assert_eq!(
        raw_oracle, expected,
        "raw: the independent HLSL's whole output window"
    );
    assert_eq!(
        parsed_lowered, expected,
        "parsed: the translated program's whole output window"
    );
    assert_eq!(
        parsed_oracle, expected,
        "parsed: the independent HLSL's whole output window"
    );
    assert_eq!(
        raw_lowered, parsed_lowered,
        "the raw and parsed translated windows agree"
    );
    assert_eq!(
        raw_oracle, parsed_oracle,
        "the raw and parsed oracle windows agree"
    );
}
