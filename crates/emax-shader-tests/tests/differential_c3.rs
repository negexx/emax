//! The C3 differential tests: the lowering and an independently written oracle must agree on
//! WARP, and a core set of programs must match values written out by hand from AMD's ISA text.
//!
//! Every program is built with our own encoder; no program comes from a title. The oracle's
//! HLSL is compiled at test time with the pinned DXC and the translated container is validated
//! with the pinned `dxil.dll` first (ADR 0005).
#![cfg(feature = "shader-oracle")]

use emax_shader::generated::{Encoding, Opcode};
use emax_shader::isa::{Instr, encode};
use emax_shader::lower::{ComputeInterface, translate_compute};
use emax_shader_tests::harness::{Harness, OUTPUT_WINDOW, WINDOW_WORDS, root_constant};
use emax_shader_tests::oracle::disasm;

const VGPRS: u16 = 32;
const USER_SGPRS: u8 = 8;

/// The C3 subset, in the plan's order (28 mnemonics).
const SUBSET: &[&str] = &[
    "s_mov_b32",
    "s_add_u32",
    "s_sub_u32",
    "s_and_b32",
    "s_or_b32",
    "s_xor_b32",
    "s_lshl_b32",
    "s_lshr_b32",
    "s_mul_i32",
    "v_mov_b32",
    "v_add_nc_u32",
    "v_sub_nc_u32",
    "v_and_b32",
    "v_or_b32",
    "v_xor_b32",
    "v_lshlrev_b32",
    "v_lshrrev_b32",
    "v_mul_lo_u32",
    "v_add_f32",
    "v_sub_f32",
    "v_mul_f32",
    "v_fma_f32",
    "v_cvt_f32_u32",
    "v_cvt_u32_f32",
    "global_load_dword",
    "global_store_dword",
    "s_waitcnt",
    "s_endpgm",
];

// Inline integer constants: codes 128..=192 are 0..=64, 193..=208 are -1..=-16.
fn inline_int(value: i32) -> u32 {
    if value >= 0 {
        128 + value as u32
    } else {
        192 + value.unsigned_abs()
    }
}

// Inline f32 constants: the RDNA2 table at codes 240..=247.
const F_HALF: u32 = 240; // 0.5
const F_ONE: u32 = 242; // 1.0
const F_TWO: u32 = 244; // 2.0
const F_FOUR: u32 = 246; // 4.0

fn iface() -> ComputeInterface {
    ComputeInterface {
        wave64: false,
        vgprs: VGPRS,
        user_sgprs: USER_SGPRS,
        threads: [64, 1, 1],
    }
}

fn instr(opcode: Opcode, fields: &[(&str, u32)]) -> Instr {
    let mut instr = Instr::canonical(opcode);
    for (name, value) in fields {
        assert!(instr.fields.set(name, *value), "no field {name}");
    }
    instr
}

fn lit_s(dst: u8, value: u32) -> Instr {
    let mut instr = Instr::new(Opcode::SMovB32, Encoding::Sop1InstLiteral);
    assert!(instr.fields.set("SDST", u32::from(dst)));
    assert!(instr.fields.set_literal(value));
    instr
}

fn lit_v(dst: u8, value: u32) -> Instr {
    let mut instr = Instr::new(Opcode::VMovB32, Encoding::Vop1InstLiteral);
    assert!(instr.fields.set("VDST", u32::from(dst)));
    assert!(instr.fields.set_literal(value));
    instr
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

fn waitcnt() -> Instr {
    instr(Opcode::SWaitcnt, &[("SIMM16", 0)])
}

fn end() -> Instr {
    Instr::canonical(Opcode::SEndpgm)
}

fn global(opcode: Opcode, addr: u8, dst_or_data: u8, saddr: u32, offset: u32) -> Instr {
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
            ("SADDR", saddr),
            ("OFFSET", offset),
        ],
    )
}

/// Sets the 64-bit address pair `v[reg:reg+1]`.
fn set_addr(reg: u8, address: u64) -> Vec<Instr> {
    vec![
        lit_v(reg, address as u32),
        lit_v(reg + 1, (address >> 32) as u32),
    ]
}

/// Stores `value_reg` to output word `word` (window 1).
fn store_word(word: usize, value_reg: u8) -> Vec<Instr> {
    let address = (u64::from(OUTPUT_WINDOW) << 32) | (word as u64 * 4);
    let mut instrs = set_addr(20, address);
    instrs.push(global(Opcode::GlobalStoreDword, 20, value_reg, 125, 0));
    instrs
}

fn program(instrs: &[Instr]) -> Vec<u32> {
    instrs.iter().flat_map(encode).collect()
}

fn run(harness: &Harness, name: &str, instrs: &[Instr], input: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let code = program(instrs);
    match harness.run(&code, &iface(), input) {
        Ok(pair) => pair,
        Err(error) => panic!("{name}: {error}"),
    }
}

fn assert_same(name: &str, lowered: &[u32], oracle: &[u32]) {
    if lowered != oracle {
        let at = lowered
            .iter()
            .zip(oracle)
            .position(|(left, right)| left != right);
        panic!(
            "{name}: the lowering and the oracle disagree at output word {at:?}\nlowering: {lowered:?}\noracle:   {oracle:?}"
        );
    }
}

/// One hand-computed program: its instructions and the output words whose values come from
/// the ISA text, not from either path.
struct Case {
    name: &'static str,
    instrs: Vec<Instr>,
    expected: Vec<(usize, u32)>,
}

fn push_case(
    cases: &mut Vec<Case>,
    name: &'static str,
    mut instrs: Vec<Instr>,
    expected: Vec<(usize, u32)>,
) {
    instrs.push(end());
    cases.push(Case {
        name,
        instrs,
        expected,
    });
}

fn cases() -> Vec<Case> {
    let mut cases = Vec::new();

    // V_MOV_B32: D = S0. Inline constant 240 is 0.5f; 0.5f is 0x3F000000.
    let mut p = vec![vop1(Opcode::VMovB32, 0, F_HALF)];
    p.extend(store_word(0, 0));
    push_case(&mut cases, "v_mov_b32", p, vec![(0, 0x3F00_0000)]);

    // V_ADD_F32: D = S0 + S1. 0.5 + 1.0 = 1.5, which is 0x3FC00000.
    let mut p = vec![mov_v(0, F_HALF), mov_v(1, F_ONE)];
    p.push(vop2(Opcode::VAddF32, 2, 256, 1));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_add_f32", p, vec![(0, 0x3FC0_0000)]);

    // V_SUB_F32: D = S0 - S1. 1.0 - 2.0 = -1.0, which is 0xBF800000.
    let mut p = vec![mov_v(0, F_ONE), mov_v(1, F_TWO)];
    p.push(vop2(Opcode::VSubF32, 2, 256, 1));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_sub_f32", p, vec![(0, 0xBF80_0000)]);

    // V_MUL_F32: D = S0 * S1. 2.0 * 4.0 = 8.0, which is 0x41000000.
    let mut p = vec![mov_v(0, F_TWO), mov_v(1, F_FOUR)];
    p.push(vop2(Opcode::VMulF32, 2, 256, 1));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_mul_f32", p, vec![(0, 0x4100_0000)]);

    // V_FMA_F32: D = S0 * S1 + S2. 0.5 * 1.0 + 2.0 = 2.5 = 0x40200000. Every partial product
    // and the sum are exact, so a fused and an unfused evaluation agree bit-for-bit.
    let mut p = vec![mov_v(0, F_HALF), mov_v(1, F_ONE), mov_v(2, F_TWO)];
    p.push(vop3(Opcode::VFmaF32, 3, 256, 257, 258));
    p.extend(store_word(0, 3));
    push_case(&mut cases, "v_fma_f32", p, vec![(0, 0x4020_0000)]);

    // V_FMA_F32: 3.0 * 4.0 + 0.5 = 12.5 = 0x41480000. 3.0f is not an inline constant, so it
    // arrives as a literal (0x40400000); 4.0 is inline 246 and 0.5 inline 240. All exact.
    let mut p = vec![lit_v(0, 0x4040_0000), mov_v(1, F_FOUR), mov_v(2, F_HALF)];
    p.push(vop3(Opcode::VFmaF32, 3, 256, 257, 258));
    p.extend(store_word(0, 3));
    push_case(
        &mut cases,
        "v_fma_f32 exact larger",
        p,
        vec![(0, 0x4148_0000)],
    );

    // V_CVT_F32_U32: D = unsigned integer S0 as f32. 42 -> 42.0f = 0x42280000.
    let mut p = vec![lit_v(0, 42), vop1(Opcode::VCvtF32U32, 1, 256)];
    p.extend(store_word(0, 1));
    push_case(&mut cases, "v_cvt_f32_u32", p, vec![(0, 0x4228_0000)]);

    // V_CVT_U32_F32: D = unsigned integer conversion of S0 (truncation toward zero).
    // 2.5f is 0x40200000 and truncates to 2.
    let mut p = vec![lit_v(0, 0x4020_0000), vop1(Opcode::VCvtU32F32, 1, 256)];
    p.extend(store_word(0, 1));
    push_case(&mut cases, "v_cvt_u32_f32", p, vec![(0, 2)]);

    // V_ADD_NC_U32: D = S0 + S1 modulo 2^32. 0xFFFFFFFF + 1 = 0.
    let mut p = vec![lit_v(0, 0xFFFF_FFFF), lit_v(1, 1)];
    p.push(vop2(Opcode::VAddNcU32, 2, 256, 1));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_add_nc_u32 wraps", p, vec![(0, 0)]);

    // V_SUB_NC_U32: D = S0 - S1 modulo 2^32. 0 - 1 = 0xFFFFFFFF.
    let mut p = vec![lit_v(0, 0), lit_v(1, 1)];
    p.push(vop2(Opcode::VSubNcU32, 2, 256, 1));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_sub_nc_u32 wraps", p, vec![(0, 0xFFFF_FFFF)]);

    // V_LSHLREV_B32: D = S1 << (S0 & 31). 3 << 1 = 6.
    let mut p = vec![lit_v(0, 1), lit_v(1, 3)];
    p.push(vop2(Opcode::VLshlrevB32, 2, 256, 1));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_lshlrev_b32", p, vec![(0, 6)]);

    // V_LSHRREV_B32: D = S1 >> (S0 & 31), logical. 0x80000000 >> 4 = 0x08000000.
    let mut p = vec![lit_v(0, 4), lit_v(1, 0x8000_0000)];
    p.push(vop2(Opcode::VLshrrevB32, 2, 256, 1));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_lshrrev_b32", p, vec![(0, 0x0800_0000)]);

    // V_LSHLREV_B32: the shift amount is masked to five bits; 33 & 31 = 1, so 1 << 1 = 2.
    let mut p = vec![lit_v(0, 33), lit_v(1, 1)];
    p.push(vop2(Opcode::VLshlrevB32, 2, 256, 1));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_lshlrev_b32 masks the shift", p, vec![(0, 2)]);

    // V_MUL_LO_U32: D = low 32 bits of S0 * S1. 0xFFFFFFFF * 2 = 0xFFFFFFFE.
    let mut p = vec![lit_v(0, 0xFFFF_FFFF), lit_v(1, 2)];
    p.push(vop3(Opcode::VMulLoU32, 2, 256, 257, inline_int(0)));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_mul_lo_u32", p, vec![(0, 0xFFFF_FFFE)]);

    // V_AND_B32: D = S0 & S1. 0xF0F0F0F0 & 0x0FF00FFF = 0x00F000F0.
    let mut p = vec![lit_v(0, 0xF0F0_F0F0), lit_v(1, 0x0FF0_0FFF)];
    p.push(vop2(Opcode::VAndB32, 2, 256, 1));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_and_b32", p, vec![(0, 0x00F0_00F0)]);

    // S_MOV_B32: D = S0. A 32-bit literal keeps every bit.
    let mut p = vec![lit_s(0, 0x1234_5678), mov_v(0, 0)];
    p.extend(store_word(0, 0));
    push_case(&mut cases, "s_mov_b32", p, vec![(0, 0x1234_5678)]);

    // S_ADD_U32: D = S0 + S1. 5 + 7 = 12.
    let mut p = vec![lit_s(0, 5), lit_s(1, 7), sop2(Opcode::SAddU32, 2, 0, 1)];
    p.push(mov_v(0, 2));
    p.extend(store_word(0, 0));
    push_case(&mut cases, "s_add_u32", p, vec![(0, 12)]);

    // S_SUB_U32: D = S0 - S1 modulo 2^32. 5 - 7 = 0xFFFFFFFE.
    let mut p = vec![lit_s(0, 5), lit_s(1, 7), sop2(Opcode::SSubU32, 2, 0, 1)];
    p.push(mov_v(0, 2));
    p.extend(store_word(0, 0));
    push_case(&mut cases, "s_sub_u32", p, vec![(0, 0xFFFF_FFFE)]);

    // S_LSHL_B32: D = S0 << (S1 & 31). 1 << (33 & 31) = 2.
    let mut p = vec![lit_s(0, 1), lit_s(1, 33), sop2(Opcode::SLshlB32, 2, 0, 1)];
    p.push(mov_v(0, 2));
    p.extend(store_word(0, 0));
    push_case(&mut cases, "s_lshl_b32 masks the shift", p, vec![(0, 2)]);

    // S_LSHR_B32: D = S0 >> (S1 & 31), logical. 0x80000000 >> 4 = 0x08000000.
    let mut p = vec![
        lit_s(0, 0x8000_0000),
        lit_s(1, 4),
        sop2(Opcode::SLshrB32, 2, 0, 1),
    ];
    p.push(mov_v(0, 2));
    p.extend(store_word(0, 0));
    push_case(&mut cases, "s_lshr_b32", p, vec![(0, 0x0800_0000)]);

    // S_MUL_I32: D = low 32 bits of S0 * S1. 0x10000 * 0x10000 = 0x1_0000_0000 -> 0.
    let mut p = vec![
        lit_s(0, 0x0001_0000),
        lit_s(1, 0x0001_0000),
        sop2(Opcode::SMulI32, 2, 0, 1),
    ];
    p.push(mov_v(0, 2));
    p.extend(store_word(0, 0));
    push_case(&mut cases, "s_mul_i32", p, vec![(0, 0)]);

    // S_OR_B32 / S_XOR_B32 follow the same bitwise definition as the V forms.
    let mut p = vec![
        lit_s(0, 0xF0F0_0000),
        lit_s(1, 0x0F0F_0000),
        sop2(Opcode::SOrB32, 2, 0, 1),
    ];
    p.push(mov_v(0, 2));
    p.extend(store_word(0, 0));
    push_case(&mut cases, "s_or_b32", p, vec![(0, 0xFFFF_0000)]);

    // GLOBAL_LOAD_DWORD from window 0 (the input), word 5. Input word 5 is 66.
    let mut p = set_addr(20, 5 * 4);
    p.push(global(Opcode::GlobalLoadDword, 20, 4, 125, 0));
    p.extend(store_word(0, 4));
    let mut load_case = Case {
        name: "global_load_dword",
        instrs: p,
        expected: vec![(0, 66)],
    };
    load_case.instrs.push(end());
    cases.push(load_case);

    // GLOBAL_STORE_DWORD with the 12-bit instruction offset. Base 0x1_0000_0004 + 4 =
    // 0x1_0000_0008, which is output word 2.
    let mut p = set_addr(20, (u64::from(OUTPUT_WINDOW) << 32) | 4);
    p.push(lit_v(0, 0xDEAD_BEEF));
    p.push(global(Opcode::GlobalStoreDword, 20, 0, 125, 4));
    push_case(
        &mut cases,
        "global_store_dword offset",
        p,
        vec![(2, 0xDEAD_BEEF)],
    );

    // A negative instruction offset is sign-extended into the 64-bit address: base
    // 0x1_0000_0008 + (-4) = 0x1_0000_0004, output word 1.
    let mut p = set_addr(20, (u64::from(OUTPUT_WINDOW) << 32) | 8);
    p.push(lit_v(0, 0xF00D));
    p.push(global(Opcode::GlobalStoreDword, 20, 0, 125, 0xFFC));
    push_case(
        &mut cases,
        "global_store_dword negative offset",
        p,
        vec![(1, 0xF00D)],
    );

    // A positive offset that carries: 0x0000_0000_FFFF_FFFC + 8 = 0x0000_0001_0000_0004,
    // so the store lands in window 1 at byte 4.
    let mut p = set_addr(20, 0x0000_0000_FFFF_FFFC);
    p.push(lit_v(0, 0xFEED));
    p.push(global(Opcode::GlobalStoreDword, 20, 0, 125, 8));
    push_case(
        &mut cases,
        "global_store_dword carries the window",
        p,
        vec![(1, 0xFEED)],
    );

    // The SGPR-base address form: s[2:3] holds 0x1_0000_0004 and the VGPR addend is zero.
    // `v21` is garbage: with an SGPR base the ISA reads only `v[ADDR]`, never `v[ADDR+1]`.
    let mut p = vec![
        lit_s(2, 4),
        lit_s(3, 1),
        lit_v(20, 0),
        lit_v(21, 0xFFFF_FFFF),
    ];
    p.push(lit_v(0, 0xCAFE));
    p.push(global(Opcode::GlobalStoreDword, 20, 0, 2, 0));
    push_case(
        &mut cases,
        "global_store_dword sgpr base",
        p,
        vec![(1, 0xCAFE)],
    );

    // The SGPR base carries into the window: 0x0000_0000_FFFF_FFFC + 8 = 0x1_0000_0004, so the
    // store lands in window 1 at byte 4. `v21` is garbage and is not read either.
    let mut p = vec![
        lit_s(2, 0xFFFF_FFFC),
        lit_s(3, 0),
        lit_v(20, 8),
        lit_v(21, 0xFFFF_FFFF),
    ];
    p.push(lit_v(0, 0xBEEF));
    p.push(global(Opcode::GlobalStoreDword, 20, 0, 2, 0));
    push_case(
        &mut cases,
        "global_store_dword sgpr base carries",
        p,
        vec![(1, 0xBEEF)],
    );

    // User SGPR s0 arrives as the root constant the harness binds; see `root_constant`.
    let mut p = vec![mov_v(0, 0)];
    p.extend(store_word(0, 0));
    push_case(
        &mut cases,
        "user sgpr is a root constant",
        p,
        vec![(0, root_constant(0))],
    );

    // S_AND_B32 / S_XOR_B32.
    let mut p = vec![
        lit_s(0, 0xF0F0_F0F0),
        lit_s(1, 0x0FF0_0FFF),
        sop2(Opcode::SAndB32, 2, 0, 1),
    ];
    p.push(mov_v(0, 2));
    p.extend(store_word(0, 0));
    push_case(&mut cases, "s_and_b32", p, vec![(0, 0x00F0_00F0)]);

    let mut p = vec![
        lit_s(0, 0xFFFF_0000),
        lit_s(1, 0x00FF_00FF),
        sop2(Opcode::SXorB32, 2, 0, 1),
    ];
    p.push(mov_v(0, 2));
    p.extend(store_word(0, 0));
    push_case(&mut cases, "s_xor_b32", p, vec![(0, 0xFF00_00FF)]);

    // V_OR_B32 / V_XOR_B32.
    let mut p = vec![lit_v(0, 0xF0F0_0000), lit_v(1, 0x0F0F_0000)];
    p.push(vop2(Opcode::VOrB32, 2, 256, 1));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_or_b32", p, vec![(0, 0xFFFF_0000)]);

    let mut p = vec![lit_v(0, 0xFFFF_0000), lit_v(1, 0x00FF_00FF)];
    p.push(vop2(Opcode::VXorB32, 2, 256, 1));
    p.extend(store_word(0, 2));
    push_case(&mut cases, "v_xor_b32", p, vec![(0, 0xFF00_00FF)]);

    cases
}

#[test]
fn hand_computed_results_match_both_paths() {
    let harness = Harness::new().expect("the WARP differential harness starts");
    let cases = cases();
    assert!(cases.len() >= 10, "at least ten hand-computed programs");
    let input: Vec<u32> = (0..16).map(|i| (i + 1) * 11).collect();

    for case in cases {
        let (lowered, oracle) = run(&harness, case.name, &case.instrs, &input);
        assert_same(case.name, &lowered, &oracle);
        for &(word, expected) in &case.expected {
            assert_eq!(
                lowered[word], expected,
                "{}: output word {word} is the value derived by hand from the ISA text",
                case.name
            );
        }
        assert_eq!(
            lowered.len(),
            WINDOW_WORDS,
            "{}: the output window",
            case.name
        );
    }
}

/// One DXIL disassembly per hand-computed program, pending for the user's `cargo insta review`.
///
/// `.claude/rules/shader-compiler.md` requires DXIL disassembly snapshots of small hand-written
/// programs. These are the C3 programs the test writes from AMD's ISA text, disassembled out of
/// the container our own lowering emits, so the emitted operations can be read back without
/// trusting WARP, `dxil.dll` or VIctory's byte-identical modules.
#[test]
fn every_hand_computed_program_disassembles_to_its_snapshot() {
    let cases = cases();
    assert_eq!(
        cases.len(),
        33,
        "one snapshot per hand-computed program; a dropped case must not shrink the set silently"
    );
    for case in cases {
        let code = program(&case.instrs);
        let translated = translate_compute(&code, &iface())
            .unwrap_or_else(|error| panic!("{}: the program translates: {error}", case.name));
        let text = disasm::disassemble(&translated.dxil)
            .unwrap_or_else(|error| panic!("{}: the container disassembles: {error}", case.name));
        let name = format!("dxil_disassembly_{}", case.name.replace(' ', "_"));
        insta::assert_snapshot!(name, disasm::redact(&text));
    }
}

/// A small xorshift so every row's operands are fixed by the seed and printed on failure.
struct XorShift(u64);

impl XorShift {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next_u32(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        (x >> 32) as u32
    }

    fn pick<T: Copy>(&mut self, values: &[T]) -> T {
        values[(self.next_u32() as usize) % values.len()]
    }
}

/// Values whose f32 add/sub/mul and fused multiply-add are exact for the operands used here,
/// so a fused and an unfused FMad agree and a one-ULP difference is never blamed on the
/// oracle: 0, ±0.5, ±1, ±2, 3, 4, 0.25, ±100, 1024, 0.125.
const FLOAT_VALUES: &[f32] = &[
    0.0, 0.5, -0.5, 1.0, -1.0, 2.0, -2.0, 3.0, 4.0, 0.25, 100.0, -100.0, 1024.0, 0.125,
];

fn rows() -> Vec<(&'static str, Vec<Instr>, Vec<u32>)> {
    let mut rng = XorShift::new(0x005E_EDC3);
    let mut rows = Vec::new();
    let store = |reg: u8| store_word(0, reg);
    let mut add = |name: &'static str, mut instrs: Vec<Instr>, input: Vec<u32>| {
        instrs.push(end());
        rows.push((name, instrs, input));
    };

    // S_ENDpgm on its own: nothing runs and both output windows stay zero.
    add("s_endpgm", Vec::new(), Vec::new());

    let value = rng.next_u32();
    let mut p = vec![lit_s(0, value), mov_v(0, 0)];
    p.extend(store(0));
    add("s_mov_b32", p, Vec::new());

    for (name, opcode) in [
        ("s_add_u32", Opcode::SAddU32),
        ("s_sub_u32", Opcode::SSubU32),
        ("s_and_b32", Opcode::SAndB32),
        ("s_or_b32", Opcode::SOrB32),
        ("s_xor_b32", Opcode::SXorB32),
        ("s_lshl_b32", Opcode::SLshlB32),
        ("s_lshr_b32", Opcode::SLshrB32),
        ("s_mul_i32", Opcode::SMulI32),
    ] {
        let a = rng.next_u32();
        let b = rng.next_u32();
        let mut p = vec![lit_s(0, a), lit_s(1, b), sop2(opcode, 2, 0, 1), mov_v(0, 2)];
        p.extend(store(0));
        add(name, p, Vec::new());
    }

    let bits = rng.next_u32();
    let mut p = vec![lit_v(0, bits)];
    p.extend(store(0));
    add("v_mov_b32", p, Vec::new());

    for (name, opcode) in [
        ("v_add_nc_u32", Opcode::VAddNcU32),
        ("v_sub_nc_u32", Opcode::VSubNcU32),
        ("v_and_b32", Opcode::VAndB32),
        ("v_or_b32", Opcode::VOrB32),
        ("v_xor_b32", Opcode::VXorB32),
    ] {
        let a = rng.next_u32();
        let b = rng.next_u32();
        let mut p = vec![lit_v(0, a), lit_v(1, b), vop2(opcode, 2, 256, 1)];
        p.extend(store(2));
        add(name, p, Vec::new());
    }

    for (name, opcode) in [
        ("v_lshlrev_b32", Opcode::VLshlrevB32),
        ("v_lshrrev_b32", Opcode::VLshrrevB32),
    ] {
        // S0 is the shift amount and S1 the value; random shifts exercise the & 31 mask.
        let shift = rng.next_u32();
        let value = rng.next_u32();
        let mut p = vec![lit_v(0, shift), lit_v(1, value), vop2(opcode, 2, 256, 1)];
        p.extend(store(2));
        add(name, p, Vec::new());
    }

    let a = rng.next_u32();
    let b = rng.next_u32();
    let mut p = vec![
        lit_v(0, a),
        lit_v(1, b),
        vop3(Opcode::VMulLoU32, 2, 256, 257, inline_int(0)),
    ];
    p.extend(store(2));
    add("v_mul_lo_u32", p, Vec::new());

    for (name, opcode) in [
        ("v_add_f32", Opcode::VAddF32),
        ("v_sub_f32", Opcode::VSubF32),
        ("v_mul_f32", Opcode::VMulF32),
    ] {
        let a = rng.pick(FLOAT_VALUES).to_bits();
        let b = rng.pick(FLOAT_VALUES).to_bits();
        let mut p = vec![lit_v(0, a), lit_v(1, b), vop2(opcode, 2, 256, 1)];
        p.extend(store(2));
        add(name, p, Vec::new());
    }

    let a = rng.pick(FLOAT_VALUES).to_bits();
    let b = rng.pick(FLOAT_VALUES).to_bits();
    let c = rng.pick(FLOAT_VALUES).to_bits();
    let mut p = vec![
        lit_v(0, a),
        lit_v(1, b),
        lit_v(2, c),
        vop3(Opcode::VFmaF32, 3, 256, 257, 258),
    ];
    p.extend(store(3));
    add("v_fma_f32", p, Vec::new());

    let value = rng.next_u32() & 0x00FF_FFFF;
    let mut p = vec![lit_v(0, value), vop1(Opcode::VCvtF32U32, 1, 256)];
    p.extend(store(1));
    add("v_cvt_f32_u32", p, Vec::new());

    let value = ((rng.next_u32() % 1000) as f32).to_bits();
    let mut p = vec![lit_v(0, value), vop1(Opcode::VCvtU32F32, 1, 256)];
    p.extend(store(1));
    add("v_cvt_u32_f32", p, Vec::new());

    // A wait for every counter before a load and its store: it has no data effect.
    let mut p = vec![waitcnt()];
    p.extend(set_addr(20, 7 * 4));
    p.push(global(Opcode::GlobalLoadDword, 20, 4, 125, 0));
    p.push(waitcnt());
    p.extend(store_word(0, 4));
    let input: Vec<u32> = (0..16).map(|_| rng.next_u32()).collect();
    add("s_waitcnt", p, input);

    let mut p = set_addr(20, 9 * 4);
    p.push(global(Opcode::GlobalLoadDword, 20, 4, 125, 0));
    p.extend(store_word(0, 4));
    let input: Vec<u32> = (0..16).map(|_| rng.next_u32()).collect();
    add("global_load_dword", p, input);

    let value = rng.next_u32();
    let mut p = vec![lit_v(0, value)];
    p.extend(store_word(3, 0));
    add("global_store_dword", p, Vec::new());

    rows
}

#[test]
fn every_subset_instruction_matches_the_oracle() {
    let harness = Harness::new().expect("the WARP differential harness starts");
    let rows = rows();
    assert_eq!(rows.len(), SUBSET.len(), "one row per subset instruction");

    for (name, instrs, input) in rows {
        assert!(
            SUBSET.contains(&name),
            "{name} is not in the plan's subset table"
        );
        let (lowered, oracle) = run(&harness, name, &instrs, &input);
        assert_same(name, &lowered, &oracle);
        if name != "s_endpgm" {
            assert!(
                lowered.iter().any(|&word| word != 0),
                "{name}: neither path wrote anything, so their agreement is vacuous"
            );
        }
    }
}

#[test]
fn the_oracle_shares_no_code_with_the_lowering() {
    let source = include_str!("../src/oracle/semantics.rs");
    for forbidden in [
        "emax_shader::lower",
        "lower::",
        "translate_compute",
        "ComputeInterface",
        "ir::build",
    ] {
        assert!(
            !source.contains(forbidden),
            "oracle/semantics.rs must not reach the lowering through `{forbidden}`"
        );
    }
    // The property is only meaningful if the file actually carries the subset's semantics.
    for mnemonic in SUBSET {
        assert!(
            source.contains(mnemonic),
            "oracle/semantics.rs has no semantics for {mnemonic}"
        );
    }
}
