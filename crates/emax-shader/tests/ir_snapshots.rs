//! VIctory's `ir.rs` tests on encoder-built programs, effect-derivation coverage for every
//! instruction family, and snapshots of three small programs.
//!
//! The seventh `ir.rs` test (`without_skips`) lives beside that pass in `ir/mod.rs`, which is
//! crate-visible only; the uniformity analysis is tested in its own module.
//!
//! Every program here is built with [`Instr::canonical`]/[`encode`] and then decoded, so the
//! input is the same hand-written machine code the console's compiler would emit, never a
//! title's shader.

use emax_shader::error::ShaderError;
use emax_shader::generated::{Encoding, Opcode};
use emax_shader::ir::{self, Exit, Function, Reg, Value};
use emax_shader::isa::{Instr, decode_program, encode};

/// An instruction with a field set for each pair.
fn built(opcode: Opcode, fields: &[(&str, u32)]) -> Instr {
    let mut instr = Instr::canonical(opcode);
    for (name, value) in fields {
        assert!(
            instr.fields.set(name, *value),
            "{:?} has no field {name}",
            instr.encoding
        );
    }
    instr
}

/// The program the encoder writes for `instrs`, decoded from dword 0.
fn program(instrs: &[Instr]) -> emax_shader::isa::Program {
    let mut code = Vec::new();
    for instr in instrs {
        code.extend(encode(instr));
    }
    decode_program(&code).unwrap_or_else(|error| panic!("the test program decodes: {error}"))
}

fn build(instrs: &[Instr], wave64: bool, vgprs: u16) -> Function {
    ir::build(&program(instrs), wave64, vgprs)
        .unwrap_or_else(|error| panic!("the test program builds: {error}"))
}

fn input(f: &Function, reg: Reg) -> Value {
    f.inputs
        .iter()
        .find(|(r, _)| *r == reg)
        .map(|(_, value)| *value)
        .unwrap_or_else(|| panic!("no input {reg:?}"))
}

/// `s_mov_b32 dst, src`.
fn s_mov_b32(dst: u8, src: u32) -> Instr {
    built(Opcode::SMovB32, &[("SDST", dst.into()), ("SSRC0", src)])
}

/// `v_mov_b32 vdst, src`, the source as a 9-bit VALU code.
fn v_mov_b32(vdst: u8, src: u32) -> Instr {
    built(Opcode::VMovB32, &[("VDST", vdst.into()), ("SRC0", src)])
}

fn vgprs(regs: &[(Reg, Value)]) -> Vec<u8> {
    regs.iter()
        .filter_map(|(reg, _)| match reg {
            Reg::V(reg) => Some(*reg),
            _ => None,
        })
        .collect()
}

/// The scalar register codes of `regs`, masks and SCC included.
fn sgprs(regs: &[(Reg, Value)]) -> Vec<u8> {
    regs.iter()
        .filter_map(|(reg, _)| match reg {
            Reg::S(code) => Some(*code),
            _ => None,
        })
        .collect()
}

fn unique(mut regs: Vec<u8>) -> Vec<u8> {
    regs.sort_unstable();
    regs.dedup();
    regs
}

fn names(f: &Function, block: usize) -> Vec<&'static str> {
    f.blocks[block]
        .insts
        .iter()
        .map(|i| i.instr.opcode.mnemonic())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// VIctory's ir.rs tests, on encoder-built programs
// ---------------------------------------------------------------------------------------------

#[test]
fn joins_get_phis_only_where_values_differ() {
    let instrs = [
        built(Opcode::SCmpEqU32, &[("SSRC0", 0), ("SSRC1", 1)]),
        built(Opcode::SCbranchScc1, &[("SIMM16", 1)]),
        s_mov_b32(2, 128), // s2 = 0
        v_mov_b32(0, 2),   // v0 = s2
        v_mov_b32(1, 0),   // v1 = s0
        Instr::canonical(Opcode::SEndpgm),
    ];
    for wave64 in [false, true] {
        let p = build(&instrs, wave64, 256);
        let [b0, b1, b2] = &p.blocks[..] else {
            panic!("{:?}", p.blocks)
        };
        assert_eq!(
            b0.exit,
            Exit::Branch {
                taken: 2,
                not_taken: 1
            }
        );
        assert_eq!(b1.exit, Exit::Jump(2));
        assert_eq!(b2.preds, [0, 1]);
        assert_eq!(b0.insts[1].read(Reg::Scc), b0.insts[0].write(Reg::Scc));

        // s2 differs per path; s0, EXEC, v0 and v1 do not.
        let [phi] = &b2.phis[..] else {
            panic!("{:?}", b2.phis)
        };
        assert_eq!(phi.reg, Reg::S(2));
        assert_eq!(
            phi.args,
            [input(&p, Reg::S(2)), b1.insts[0].write(Reg::S(2)).unwrap()]
        );
        let [mov0, mov1, end] = &b2.insts[..] else {
            panic!()
        };
        assert_eq!(mov0.read(Reg::S(2)), Some(phi.value));
        assert_eq!(mov1.read(Reg::S(0)), Some(input(&p, Reg::S(0))));
        // The old v1 is read: lanes outside EXEC keep it.
        assert_eq!(mov1.read(Reg::V(1)), Some(input(&p, Reg::V(1))));
        assert_eq!(mov1.exec_mask.len(), 1 + usize::from(wave64));
        assert_eq!(mov1.exec_mask[0].1, input(&p, Reg::S(126)));
        assert_eq!((end.name(), b2.exit), ("s_endpgm", Exit::End));
    }
}

#[test]
fn in_place_scalar_ops_read_their_destination() {
    let p = build(
        &[
            built(Opcode::SBitset1B32, &[("SDST", 13), ("SSRC0", 148)]), // s_bitset1_b32 s13, 20
            built(Opcode::SAddkI32, &[("SDST", 14), ("SIMM16", 0x10)]),
            s_mov_b32(15, 128), // s15 = 0
            Instr::canonical(Opcode::SEndpgm),
        ],
        false,
        256,
    );
    let [bitset, addk, mov, _] = &p.blocks[0].insts[..] else {
        panic!("{:?}", p.blocks[0].insts)
    };
    assert_eq!(bitset.read(Reg::S(13)), Some(input(&p, Reg::S(13))));
    assert_eq!(addk.read(Reg::S(14)), Some(input(&p, Reg::S(14))));
    assert_eq!(mov.read(Reg::S(15)), None);
}

#[test]
fn bitset_sets_the_carry_bit() {
    // AMD's ISA has `s_bitset0/1_b32` set SCC to the bit's previous value; VIctory's table omits
    // it, so the port adds it (see `writes_scc`). A carry-in here must read the bitset's SCC.
    let f = build(
        &[
            built(Opcode::SBitset1B32, &[("SDST", 13), ("SSRC0", 148)]), // s_bitset1_b32 s13, 20
            built(
                Opcode::SAddcU32,
                &[("SDST", 0), ("SSRC0", 0), ("SSRC1", 128)],
            ),
            Instr::canonical(Opcode::SEndpgm),
        ],
        false,
        256,
    );
    let insts = &f.blocks[0].insts;
    assert!(
        insts[0].write(Reg::Scc).is_some(),
        "s_bitset1_b32 writes SCC"
    );
    assert_eq!(insts[1].read(Reg::Scc), insts[0].write(Reg::Scc));
}

#[test]
fn loops_carry_values_through_phis() {
    let p = build(
        &[
            s_mov_b32(0, 128), // s0 = 0
            built(
                Opcode::SAddU32,
                &[("SDST", 0), ("SSRC0", 0), ("SSRC1", 128)],
            ),
            built(Opcode::SCmpLgU32, &[("SSRC0", 0), ("SSRC1", 132)]),
            built(Opcode::SCbranchScc1, &[("SIMM16", 0xfffd)]), // -> the s_add_u32
            Instr::canonical(Opcode::SEndpgm),
        ],
        true,
        256,
    );
    assert!(p.inputs.is_empty(), "{:?}", p.inputs);
    let [b0, b1, b2] = &p.blocks[..] else {
        panic!()
    };
    assert_eq!(b1.preds, [0, 1]);
    assert_eq!(
        b1.exit,
        Exit::Branch {
            taken: 1,
            not_taken: 2
        }
    );
    let [phi] = &b1.phis[..] else {
        panic!("{:?}", b1.phis)
    };
    let add = &b1.insts[0];
    assert_eq!(phi.reg, Reg::S(0));
    assert_eq!(
        phi.args,
        [
            b0.insts[0].write(Reg::S(0)).unwrap(),
            add.write(Reg::S(0)).unwrap()
        ]
    );
    assert_eq!(add.read(Reg::S(0)), Some(phi.value));
    assert_eq!(b1.insts[1].read(Reg::S(0)), add.write(Reg::S(0)));
    assert_eq!(b2.insts[0].name(), "s_endpgm");
}

#[test]
fn drops_scheduling_and_follows_far_jumps() {
    let mut getpc = Instr::new(Opcode::SGetpcB64, Encoding::Sop1);
    assert!(getpc.fields.set("SDST", 8));
    let mut add = Instr::new(Opcode::SAddU32, Encoding::Sop2InstLiteral);
    assert!(add.fields.set("SDST", 8));
    assert!(add.fields.set("SSRC0", 8));
    assert!(add.fields.set("SSRC1", 0xff));
    // `s_getpc_b64` yields a byte address and the literal is a byte delta: 16 bytes is four
    // dwords, so the target is dword 2 (the instruction after `s_getpc_b64`) + 4 = 6.
    assert!(add.fields.set("LITERAL", 16));
    let mut addc = Instr::canonical(Opcode::SAddcU32);
    assert!(addc.fields.set("SDST", 9));
    assert!(addc.fields.set("SSRC0", 9));
    assert!(addc.fields.set("SSRC1", 128));
    let mut setpc = Instr::new(Opcode::SSetpcB64, Encoding::Sop1);
    assert!(setpc.fields.set("SSRC0", 8));

    let instrs = vec![
        built(Opcode::SNop, &[("SIMM16", 0)]),
        getpc,
        add,
        addc,
        setpc,
        Instr::canonical(Opcode::SEndpgm),
    ];
    let p = build(&instrs, false, 256);
    assert_eq!(
        names(&p, 0),
        ["s_getpc_b64", "s_add_u32", "s_addc_u32", "s_setpc_b64"]
    );
    assert_eq!(p.blocks[0].exit, Exit::Jump(1));
    assert_eq!(p.blocks[1].pc, 6);
    // s_addc_u32 reads the carry s_add_u32 left in SCC.
    let i = &p.blocks[0].insts;
    assert_eq!(i[2].read(Reg::Scc), i[1].write(Reg::Scc));
}

#[test]
fn reports_what_it_cannot_express() {
    let mut code = encode(&built(Opcode::SMovrelsB32, &[("SDST", 0), ("SSRC0", 1)]));
    code.extend(encode(&Instr::canonical(Opcode::SEndpgm)));
    assert_eq!(
        ir::build(&decode_program(&code).expect("decodes"), false, 256),
        Err(ShaderError::Unsupported {
            pc: 0,
            mnemonic: "s_movrels_b32"
        })
    );
}

#[test]
fn relative_vgpr_access_spans_up_to_the_vgpr_count() {
    let instrs = [
        // v_movreld_b32 v2, v1: v[2 + m0] = v1.
        built(Opcode::VMovreldB32, &[("VDST", 2), ("SRC0", 257)]),
        // v_movrels_b32 v0, v4: v0 = v[4 + m0].
        built(Opcode::VMovrelsB32, &[("VDST", 0), ("SRC0", 260)]),
        Instr::canonical(Opcode::SEndpgm),
    ];
    let p = build(&instrs, false, 6);
    let [movreld, movrels, _] = &p.blocks[0].insts[..] else {
        panic!()
    };
    assert_eq!(vgprs(&movreld.writes), [2, 3, 4, 5]);
    // v1 is the source; v2-v5 are read for the lanes and indices not written.
    assert_eq!(vgprs(&movreld.reads), [1]);
    assert_eq!(vgprs(&movreld.preserved), [2, 3, 4, 5]);
    assert!(movreld.read(Reg::S(124)).is_some());
    assert_eq!(vgprs(&movrels.writes), [0]);
    assert_eq!(vgprs(&movrels.reads), [4, 5]);
    assert_eq!(vgprs(&movrels.preserved), [0]);
    assert_eq!(movrels.read(Reg::V(4)), movreld.write(Reg::V(4)));
    assert!(
        ir::build(&program(&instrs), false, 4).is_err(),
        "v4 is past 4 VGPRs"
    );
}

// ---------------------------------------------------------------------------------------------
// Behaviour the port adds for emax
// ---------------------------------------------------------------------------------------------

#[test]
fn sdwa_sources_are_registers() {
    // `v_add_f32 v1, v2, v3` in the SDWA encoding: `S0`/`S1` clear mean the 8-bit fields are
    // VGPRs; set, they are scalar codes (sp3's reading of the same fields).
    let sdwa = |s0: u32, src0: u32| {
        let mut instr = Instr::new(Opcode::VAddF32, Encoding::Vop2VopSdwa);
        for (name, value) in [
            ("SRC0", 0xf9),
            ("VDST", 1),
            ("VSRC0", src0),
            ("VSRC1", 3),
            ("S0", s0),
            ("S1", 0),
            ("DST_SEL", 6),
            ("SRC0_SEL", 6),
            ("SRC1_SEL", 6),
        ] {
            assert!(instr.fields.set(name, value), "no field {name}");
        }
        instr
    };
    let read = |instr: Instr| {
        let p = build(&[instr, Instr::canonical(Opcode::SEndpgm)], true, 256);
        let inst = &p.blocks[0].insts[0];
        let mut regs: Vec<Reg> = inst.reads.iter().map(|pair| pair.0).collect();
        regs.retain(|reg| !matches!(reg, Reg::S(126) | Reg::S(127)));
        assert!(inst.write(Reg::V(1)).is_some());
        regs
    };
    assert_eq!(read(sdwa(0, 2)), [Reg::V(2), Reg::V(3)]);
    assert_eq!(read(sdwa(1, 5)), [Reg::S(5), Reg::V(3)]);
}

#[test]
fn a_program_with_omitted_code_is_incomplete() {
    let mut swap = Instr::new(Opcode::SSwappcB64, Encoding::Sop1);
    assert!(swap.fields.set("SSRC0", 0));
    let decoded = decode_program(&encode(&swap)).expect("decodes");
    assert_eq!(decoded.omitted, [0]);

    assert_eq!(
        ir::build(&decoded, false, 256),
        Err(ShaderError::Incomplete { pc: 0 })
    );
}

// ---------------------------------------------------------------------------------------------
// Effect derivation, one test per instruction family
// ---------------------------------------------------------------------------------------------

#[test]
fn valu_effects_span_their_sources() {
    // v_fma_f32 v0, v1, 0.5, v2: VOP3 takes three sources.
    let fma = built(
        Opcode::VFmaF32,
        &[("VDST", 0), ("SRC0", 257), ("SRC1", 240), ("SRC2", 258)],
    );
    // v_pk_add_f16 v3, v4, v5: the packed VOP3P add takes two.
    let packed = built(
        Opcode::VPkAddF16,
        &[("VDST", 3), ("SRC0", 260), ("SRC1", 261)],
    );
    // v_pk_fma_f16 v6, v7, v8, v9: the packed fma takes three.
    let packed_fma = built(
        Opcode::VPkFmaF16,
        &[("VDST", 6), ("SRC0", 263), ("SRC1", 264), ("SRC2", 265)],
    );
    let f = build(
        &[fma, packed, packed_fma, Instr::canonical(Opcode::SEndpgm)],
        true,
        256,
    );
    let [fma, packed, packed_fma, _] = &f.blocks[0].insts[..] else {
        panic!("{:?}", f.blocks[0].insts)
    };
    assert_eq!(vgprs(&fma.reads), [1, 2]);
    assert_eq!(vgprs(&fma.preserved), [0]);
    assert_eq!(vgprs(&packed.reads), [4, 5]);
    assert_eq!(vgprs(&packed.preserved), [3]);
    assert_eq!(vgprs(&packed_fma.reads), [7, 8, 9]);
    assert_eq!(vgprs(&packed_fma.preserved), [6]);
}

#[test]
fn relative_moves_and_swaps_read_what_they_exchange() {
    // v_movrelsd_2_b32 v0, v2 with four VGPRs: both sides span v0..v3 / v2..v3.
    let movrel = built(Opcode::VMovrelsd2B32, &[("VDST", 0), ("SRC0", 258)]);
    // v_swaprel_b32 v0, v1: the source register is written and the destination read.
    let swaprel = built(Opcode::VSwaprelB32, &[("VDST", 0), ("SRC0", 257)]);
    let f = build(
        &[movrel, swaprel, Instr::canonical(Opcode::SEndpgm)],
        true,
        4,
    );
    let [movrel, swaprel, _] = &f.blocks[0].insts[..] else {
        panic!("{:?}", f.blocks[0].insts)
    };
    assert_eq!(vgprs(&movrel.reads), [2, 3]);
    assert_eq!(vgprs(&movrel.writes), [0, 1, 2, 3]);
    assert_eq!(vgprs(&movrel.preserved), [0, 1]);
    assert!(movrel.read(Reg::S(124)).is_some(), "the index is in M0");
    assert_eq!(unique(vgprs(&swaprel.reads)), [0, 1, 2, 3]);
    assert_eq!(unique(vgprs(&swaprel.writes)), [0, 1, 2, 3]);
    assert!(swaprel.read(Reg::S(124)).is_some());
}

#[test]
fn div_fmas_reads_its_carry() {
    // v_div_fmas_f32 v0, s1, v1, v2: the carry arrives in VCC, which no field names.
    let f = build(
        &[
            built(
                Opcode::VDivFmasF32,
                &[("VDST", 0), ("SRC0", 1), ("SRC1", 257), ("SRC2", 258)],
            ),
            Instr::canonical(Opcode::SEndpgm),
        ],
        true,
        256,
    );
    let inst = &f.blocks[0].insts[0];
    assert!(
        inst.reads.iter().any(|(reg, _)| *reg == Reg::S(106)),
        "v_div_fmas reads VCC"
    );
}

#[test]
fn memory_effects_span_their_operands() {
    // buffer_load_dwordx2 v[4:5], v[2:3], s[8:11], s1 idxen offen
    let buffer = built(
        Opcode::BufferLoadDwordx2,
        &[
            ("VDATA", 4),
            ("VADDR", 2),
            ("SRSRC", 2),
            ("SOFFSET", 1),
            ("OFFEN", 1),
            ("IDXEN", 1),
        ],
    );
    // image_sample_lz v[8:9], v[1:2], s[16:23], s[4:7] dmask:0x7 dim:2D d16
    let image = built(
        Opcode::ImageSampleLz,
        &[
            ("VDATA", 8),
            ("VADDR", 1),
            ("SRSRC", 4),
            ("SSAMP", 1),
            ("DMASK", 7),
            ("DIM", 1),
            ("D16", 1),
        ],
    );
    // ds_read2_b32 v[6:7], v1
    let ds = built(Opcode::DsRead2B32, &[("VDST", 6), ("ADDR", 1)]);
    let f = build(
        &[buffer, image, ds, Instr::canonical(Opcode::SEndpgm)],
        true,
        256,
    );
    let [buffer, image, ds, _] = &f.blocks[0].insts[..] else {
        panic!("{:?}", f.blocks[0].insts)
    };
    assert_eq!(vgprs(&buffer.reads), [2, 3]);
    assert_eq!(sgprs(&buffer.reads), [8, 9, 10, 11, 1]);
    assert_eq!(vgprs(&buffer.writes), [4, 5]);
    assert_eq!(vgprs(&buffer.preserved), [4, 5]);
    assert_eq!(vgprs(&image.reads), [1, 2]);
    assert_eq!(
        sgprs(&image.reads),
        [16, 17, 18, 19, 20, 21, 22, 23, 4, 5, 6, 7]
    );
    assert_eq!(vgprs(&image.writes), [8, 9]);
    assert_eq!(vgprs(&image.preserved), [8, 9]);
    assert_eq!(vgprs(&ds.reads), [1]);
    assert_eq!(vgprs(&ds.writes), [6, 7]);
    assert_eq!(vgprs(&ds.preserved), [6, 7]);
}

#[test]
fn flat_and_export_effects_span_their_operands() {
    // flat_load_dword v1, v[2:3], s[0:1]: FLAT adds the SGPR pair, which LLVM's text omits.
    let flat = built(
        Opcode::FlatLoadDword,
        &[("VDST", 1), ("ADDR", 2), ("SADDR", 0), ("OFFSET", 4)],
    );
    // global_load_dword v3, v2, s[0:1]: one VGPR address dword when SADDR is not null.
    let global = built(
        Opcode::GlobalLoadDword,
        &[("VDST", 3), ("ADDR", 2), ("SADDR", 0)],
    );
    // exp mrt0, v2, v2, v3, v3 done compr vm
    let exp = built(
        Opcode::Exp,
        &[
            ("TGT", 0),
            ("EN", 0xf),
            ("COMPR", 1),
            ("VSRC0", 2),
            ("VSRC1", 3),
            ("DONE", 1),
            ("VM", 1),
        ],
    );
    let f = build(
        &[flat, global, exp, Instr::canonical(Opcode::SEndpgm)],
        true,
        256,
    );
    let [flat, global, exp, _] = &f.blocks[0].insts[..] else {
        panic!("{:?}", f.blocks[0].insts)
    };
    assert_eq!(vgprs(&flat.reads), [2, 3]);
    assert_eq!(sgprs(&flat.reads), [0, 1], "FLAT's SGPR base is an operand");
    assert_eq!(vgprs(&flat.writes), [1]);
    assert_eq!(vgprs(&flat.preserved), [1]);
    assert_eq!(vgprs(&global.reads), [2]);
    assert_eq!(sgprs(&global.reads), [0, 1]);
    assert_eq!(vgprs(&global.writes), [3]);
    assert_eq!(vgprs(&exp.reads), [2, 3]);
    assert!(exp.writes.is_empty());
}

// ---------------------------------------------------------------------------------------------
// Snapshots
// ---------------------------------------------------------------------------------------------

#[test]
fn ir_of_straight_line_alu() {
    let f = build(
        &[
            s_mov_b32(0, 133), // s0 = 5
            built(Opcode::SAddU32, &[("SDST", 1), ("SSRC0", 0), ("SSRC1", 0)]),
            v_mov_b32(0, 1), // v0 = s1
            built(Opcode::VAddF32, &[("VDST", 1), ("SRC0", 256), ("VSRC1", 0)]),
            Instr::canonical(Opcode::SEndpgm),
        ],
        true,
        256,
    );
    insta::assert_snapshot!(ir::print(&f));
}

#[test]
fn ir_of_a_divergent_if() {
    let f = build(
        &[
            built(Opcode::SCmpEqU32, &[("SSRC0", 0), ("SSRC1", 1)]),
            built(Opcode::SCbranchScc0, &[("SIMM16", 2)]), // -> the else
            s_mov_b32(2, 129),                             // s2 = 1
            built(Opcode::SBranch, &[("SIMM16", 1)]),      // -> the join
            s_mov_b32(2, 130),                             // s2 = 2
            v_mov_b32(0, 2),                               // v0 = s2
            Instr::canonical(Opcode::SEndpgm),
        ],
        true,
        256,
    );
    insta::assert_snapshot!(ir::print(&f));
}

#[test]
fn ir_of_a_loop() {
    let f = build(
        &[
            s_mov_b32(0, 128), // s0 = 0
            built(
                Opcode::SAddU32,
                &[("SDST", 0), ("SSRC0", 0), ("SSRC1", 132)],
            ),
            built(Opcode::SCmpLgU32, &[("SSRC0", 0), ("SSRC1", 136)]),
            built(Opcode::SCbranchScc1, &[("SIMM16", 0xfffd)]), // -> the s_add_u32
            v_mov_b32(0, 0),
            Instr::canonical(Opcode::SEndpgm),
        ],
        true,
        256,
    );
    insta::assert_snapshot!(ir::print(&f));
}
