//! VIctory's seven `ir.rs` tests on encoder-built programs, snapshots of three small programs,
//! and the uniformity analysis.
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

/// `s_mov_b64 dst, src`.
fn s_mov_b64(dst: u8, src: u32) -> Instr {
    built(Opcode::SMovB64, &[("SDST", dst.into()), ("SSRC0", src)])
}

/// `v_mov_b32 vdst, src`, the source as a 9-bit VALU code.
fn v_mov_b32(vdst: u8, src: u32) -> Instr {
    built(Opcode::VMovB32, &[("VDST", vdst.into()), ("SRC0", src)])
}

/// `if (v0 < s0) { <body> } s6 = s20; <after>`: the shape VIctory's skip test builds, with the
/// scalar in s6 saved in s20 and the EXEC mask in s[12:13].
fn skip(body: &[Instr], after: &[Instr]) -> Function {
    let mut instrs = vec![
        s_mov_b32(20, 6), // s20 = s6
        built(
            Opcode::VCmpGtU32, // v_cmp_gt_u32 vcc, s0, v0
            &[("VDST", 106), ("SRC0", 0), ("SRC1", 257)],
        ),
        built(
            Opcode::SAndSaveexecB64, // s[12:13] = exec; exec &= vcc
            &[("SDST", 12), ("SSRC0", 106)],
        ),
        built(
            Opcode::SCbranchExecz, // past the body when no lane is left
            &[("SIMM16", body.len() as u32)],
        ),
    ];
    instrs.extend_from_slice(body);
    instrs.push(s_mov_b64(126, 12)); // exec = s[12:13]
    instrs.extend_from_slice(after);
    instrs.push(Instr::canonical(Opcode::SEndpgm));
    build(&instrs, true, 256)
}

fn skips(f: &Function) -> usize {
    f.blocks
        .iter()
        .filter(|b| {
            b.insts
                .last()
                .is_some_and(|i| i.instr.opcode == Opcode::SCbranchExecz)
        })
        .count()
}

fn vgprs(regs: &[(Reg, Value)]) -> Vec<u8> {
    regs.iter()
        .filter_map(|(reg, _)| match reg {
            Reg::V(reg) => Some(*reg),
            _ => None,
        })
        .collect()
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
fn a_skip_is_left_out_when_the_scalars_it_changes_come_back_or_are_not_read() {
    let set = s_mov_b32(6, 133); // s6 = 5
    let use_it = v_mov_b32(1, 6); // v1 = s6
    let back = s_mov_b32(6, 20); // s6 = s20
    let read = v_mov_b32(2, 6); // v2 = s6

    // s6 is changed in the body and read after the join: the branch stays.
    let kept = skip(&[set.clone(), use_it.clone()], std::slice::from_ref(&read));
    assert_eq!(skips(&kept), 1);
    assert!(ir::without_skips(&kept, false).is_none());
    assert!(ir::without_skips(&kept, true).is_none());

    // ... put back by a copy of what it held (as a scalar parked in a VGPR lane comes back):
    // every lane may walk the body.
    let restored = skip(
        &[set.clone(), use_it.clone(), back],
        std::slice::from_ref(&read),
    );
    assert!(ir::without_skips(&restored, false).is_none());
    assert_eq!(
        skips(&ir::without_skips(&restored, true).expect("left out")),
        0
    );

    // ... or not read after the join at all.
    let unread = skip(&[set, use_it], &[]);
    assert_eq!(
        skips(&ir::without_skips(&unread, false).expect("left out")),
        0
    );
    assert_eq!(
        skips(&ir::without_skips(&unread, true).expect("left out")),
        0
    );

    // ... or read only by a restore of EXEC that nothing uses before the next one
    // (`exec = s[6:7]; exec = s[12:13]; v2 = s0`).
    let idle = skip(
        &[s_mov_b32(6, 133), v_mov_b32(1, 6)],
        &[s_mov_b64(126, 6), s_mov_b64(126, 12), v_mov_b32(2, 0)],
    );
    assert!(ir::without_skips(&idle, false).is_none());
    assert_eq!(skips(&ir::without_skips(&idle, true).expect("left out")), 0);
}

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

#[test]
fn scalar_results_are_uniform() {
    let f = build(
        &[
            s_mov_b32(0, 133), // s0 = 5
            built(Opcode::SAddU32, &[("SDST", 1), ("SSRC0", 0), ("SSRC1", 0)]),
            v_mov_b32(0, 1), // v0 = s1
            built(Opcode::VAddF32, &[("VDST", 1), ("SRC0", 256), ("VSRC1", 0)]), // v1 = v0 + v0
            Instr::canonical(Opcode::SEndpgm),
        ],
        true,
        256,
    );
    let u = ir::uniformity(&f);
    let insts = &f.blocks[0].insts;
    for (index, reg) in [
        (0, Reg::S(0)),
        (1, Reg::S(1)),
        (2, Reg::V(0)),
        (3, Reg::V(1)),
    ] {
        let value = insts[index].write(reg).expect("the write");
        assert!(u.is_uniform(value), "{reg:?} is computed only from scalars");
    }
    assert!(
        u.is_uniform(insts[1].write(Reg::Scc).expect("scc")),
        "SCC is a scalar"
    );

    // A VGPR nothing defines uniformly is per-lane.
    let per_lane = build(
        &[v_mov_b32(0, 256), Instr::canonical(Opcode::SEndpgm)],
        true,
        256,
    );
    let u = ir::uniformity(&per_lane);
    assert!(!u.is_uniform(input(&per_lane, Reg::V(0))));
    assert!(!u.is_uniform(per_lane.blocks[0].insts[0].write(Reg::V(0)).expect("v0")));
}

#[test]
fn lane_ids_are_not_uniform() {
    let f = build(
        &[
            // v_mbcnt_lo_u32_b32 v0, exec_lo, v1: the lane's index, not a scalar.
            built(
                Opcode::VMbcntLoU32B32,
                &[("VDST", 0), ("SRC0", 126), ("SRC1", 257)],
            ),
            Instr::canonical(Opcode::SEndpgm),
        ],
        true,
        256,
    );
    let u = ir::uniformity(&f);
    assert!(!u.is_uniform(input(&f, Reg::S(126))), "EXEC is a lane mask");
    assert!(!u.is_uniform(f.blocks[0].insts[0].write(Reg::V(0)).expect("v0")));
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
