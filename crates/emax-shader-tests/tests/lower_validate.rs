//! The C3 lowering's containers are accepted by the same `dxil.dll` validator D3D12 uses.
//!
//! Every program is written with our own encoder, translated by [`translate_compute`], never
//! compiled by DXC and never taken from a title. The pinned validator reads the finished
//! container (ADR 0005).
#![cfg(feature = "shader-oracle")]

use emax_shader::generated::Opcode;
use emax_shader::isa::{Instr, encode};
use emax_shader::lower::{ComputeInterface, translate_compute};
use emax_shader_tests::validate::validate;

fn instr(opcode: Opcode, fields: &[(&str, u32)]) -> Instr {
    let mut instr = Instr::canonical(opcode);
    for (name, value) in fields {
        assert!(instr.fields.set(name, *value), "no field {name}");
    }
    instr
}

fn mov_s(dst: u8, src: u32) -> Instr {
    instr(Opcode::SMovB32, &[("SDST", u32::from(dst)), ("SSRC0", src)])
}

fn mov_v(dst: u8, src: u32) -> Instr {
    instr(Opcode::VMovB32, &[("VDST", u32::from(dst)), ("SRC0", src)])
}

fn sop2(opcode: Opcode, dst: u8, a: u32, b: u32) -> Instr {
    instr(
        opcode,
        &[("SDST", u32::from(dst)), ("SSRC0", a), ("SSRC1", b)],
    )
}

fn vop1(opcode: Opcode, dst: u8, src: u32) -> Instr {
    instr(opcode, &[("VDST", u32::from(dst)), ("SRC0", src)])
}

fn vop2(opcode: Opcode, dst: u8, src0: u32, src1: u8) -> Instr {
    instr(
        opcode,
        &[
            ("VDST", u32::from(dst)),
            ("SRC0", src0),
            ("VSRC1", u32::from(src1)),
        ],
    )
}

fn vop3(opcode: Opcode, dst: u8, a: u32, b: u32, c: u32) -> Instr {
    instr(
        opcode,
        &[
            ("VDST", u32::from(dst)),
            ("SRC0", a),
            ("SRC1", b),
            ("SRC2", c),
        ],
    )
}

fn global(opcode: Opcode, addr: u8, dst_or_data: u8) -> Instr {
    let field = if opcode == Opcode::GlobalLoadDword {
        "VDST"
    } else {
        "DATA"
    };
    instr(
        opcode,
        &[
            ("ADDR", u32::from(addr)),
            (field, u32::from(dst_or_data)),
            ("SADDR", 125),
            ("OFFSET", 0),
        ],
    )
}

fn end() -> Instr {
    Instr::canonical(Opcode::SEndpgm)
}

fn iface(vgprs: u16) -> ComputeInterface {
    ComputeInterface {
        wave64: false,
        vgprs,
        user_sgprs: 8,
        threads: [64, 1, 1],
    }
}

fn translates_and_validates(instrs: &[Instr], vgprs: u16, what: &str) {
    let code: Vec<u32> = instrs.iter().flat_map(encode).collect();
    let translated = translate_compute(&code, &iface(vgprs))
        .unwrap_or_else(|error| panic!("{what}: the program translates: {error}"));
    assert_eq!(&translated.dxil[..4], b"DXBC", "{what}: a container");
    if let Err(error) = validate(&translated.dxil) {
        panic!("{what}: the pinned dxil.dll rejected the module: {error}");
    }
}

#[test]
fn an_empty_compute_program_passes_the_validator() {
    translates_and_validates(&[end()], 4, "empty");
}

#[test]
fn root_constants_and_a_store_pass_the_validator() {
    // The root constant feeds a store, so the CBV stays declared.
    let instrs = vec![
        mov_v(2, 0), // v2 = s0
        mov_v(4, 128),
        mov_v(5, 128),
        global(Opcode::GlobalStoreDword, 4, 2),
        end(),
    ];
    translates_and_validates(&instrs, 8, "root constants");
}

#[test]
fn a_load_and_a_store_pass_the_validator() {
    let instrs = vec![
        mov_v(2, 128),
        mov_v(3, 130),
        global(Opcode::GlobalLoadDword, 2, 4),
        global(Opcode::GlobalStoreDword, 2, 4),
        end(),
    ];
    translates_and_validates(&instrs, 8, "load and store");
}

#[test]
fn every_alu_instruction_passes_the_validator() {
    // Every C3 ALU instruction, chained so nothing is dead, then stored.
    let instrs = vec![
        // Scalar ALU.
        mov_s(0, 130),
        sop2(Opcode::SAddU32, 1, 0, 0),
        sop2(Opcode::SSubU32, 2, 1, 0),
        sop2(Opcode::SAndB32, 3, 1, 2),
        sop2(Opcode::SOrB32, 4, 1, 2),
        sop2(Opcode::SXorB32, 5, 3, 4),
        sop2(Opcode::SLshlB32, 6, 1, 0),
        sop2(Opcode::SLshrB32, 7, 1, 0),
        sop2(Opcode::SMulI32, 8, 1, 2),
        // Integer VALU.
        mov_v(0, 130), // 2
        vop2(Opcode::VAddNcU32, 1, 256, 0),
        vop2(Opcode::VSubNcU32, 2, 256, 0),
        vop2(Opcode::VAndB32, 3, 256, 1),
        vop2(Opcode::VOrB32, 4, 256, 2),
        vop2(Opcode::VXorB32, 5, 256, 3),
        vop2(Opcode::VLshlrevB32, 6, 256, 4),
        vop2(Opcode::VLshrrevB32, 7, 256, 5),
        vop3(Opcode::VMulLoU32, 8, 256, 257, 0),
        // Float VALU.
        mov_v(9, 240),  // 0.5
        mov_v(10, 242), // 1.0
        vop2(Opcode::VAddF32, 11, 256 + 9, 10),
        vop2(Opcode::VSubF32, 12, 256 + 9, 10),
        vop2(Opcode::VMulF32, 13, 256 + 9, 10),
        vop3(Opcode::VFmaF32, 14, 256 + 9, 256 + 10, 256 + 11),
        vop1(Opcode::VCvtF32U32, 15, 256 + 8),
        vop1(Opcode::VCvtU32F32, 16, 256 + 15),
        // Scalar results feed the stored value.
        mov_v(17, 8), // v17 = s8
        vop2(Opcode::VXorB32, 18, 256 + 16, 17),
        mov_v(19, 128),
        mov_v(20, 128),
        global(Opcode::GlobalStoreDword, 19, 18),
        end(),
    ];
    translates_and_validates(&instrs, 32, "every ALU instruction");
}
