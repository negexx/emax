//! The C3 lowering's containers are accepted by the same `dxil.dll` validator D3D12 uses.
//!
//! Every program is written with our own encoder, translated by [`translate_compute`], never
//! compiled by DXC and never taken from a title. The pinned validator reads the finished
//! container (ADR 0005).
#![cfg(feature = "shader-oracle")]

use std::collections::BTreeSet;
use std::collections::HashMap;

use emax_shader::error::ShaderError;
use emax_shader::generated::{Encoding, Opcode};
use emax_shader::isa::{Instr, encode};
use emax_shader::lower::{ComputeInterface, translate_compute};
use emax_shader_tests::oracle::disasm;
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

fn s_cmp_eq_u32(a: u8, b: u8) -> Instr {
    instr(
        Opcode::SCmpEqU32,
        &[("SSRC0", u32::from(a)), ("SSRC1", u32::from(b))],
    )
}

fn cbranch(opcode: Opcode, delta: i16) -> Instr {
    assert!(
        matches!(opcode, Opcode::SCbranchScc0 | Opcode::SCbranchScc1),
        "a scalar conditional branch"
    );
    instr(opcode, &[("SIMM16", u32::from(delta as u16))])
}

fn s_branch(delta: i16) -> Instr {
    instr(Opcode::SBranch, &[("SIMM16", u32::from(delta as u16))])
}

/// A forward uniform diamond: the entry compares two runtime SGPRs and branches on SCC. The
/// fall-through arm writes the integer `v2 = s3` and reads the root dword `s2`; the branch
/// target writes `v2` from f32 arithmetic and reads the same `s2`; the join adds the merged
/// values and stores the result. Direction 0 is `s_cbranch_scc1`, direction 1 `s_cbranch_scc0`;
/// the branch target is the f32 arm either way, so the polarities exercise the inverted
/// condition rather than a different CFG.
fn uniform_diamond(branch: Opcode) -> Vec<Instr> {
    vec![
        s_cmp_eq_u32(0, 1),
        cbranch(branch, 3),
        // Fall-through arm: the integer definition of v2.
        mov_v(6, 2), // v6 = s2 (root dword)
        mov_v(2, 3), // v2 = s3 (root dword)
        s_branch(4),
        // Branch target: the float definition of v2, and the same root dword again.
        mov_v(6, 2),
        mov_v(2, 240), // 0.5f
        mov_v(3, 242), // 1.0f
        vop2(Opcode::VAddF32, 2, 256 + 2, 3),
        // Join: v2 = (arm value) + (merged root dword), then store it.
        vop2(Opcode::VAddNcU32, 2, 256 + 2, 6),
        mov_v(4, 128), // byte offset 0
        mov_v(5, 128), // window 0
        global(Opcode::GlobalStoreDword, 4, 2),
        end(),
    ]
}

fn translate_validate_disassemble(instrs: &[Instr], what: &str) -> String {
    let code: Vec<u32> = instrs.iter().flat_map(encode).collect();
    let translated = translate_compute(&code, &iface(8))
        .unwrap_or_else(|error| panic!("{what}: the program translates: {error}"));
    assert_eq!(&translated.dxil[..4], b"DXBC", "{what}: a container");
    let signed = validate(&translated.dxil)
        .unwrap_or_else(|error| panic!("{what}: the pinned dxil.dll rejected the module: {error}"));
    disasm::disassemble(&signed)
        .unwrap_or_else(|error| panic!("{what}: the container disassembles: {error}"))
}

/// The two block labels of the one conditional branch in a disassembly.
fn conditional_branch_labels(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| line.trim_start().starts_with("br i1 "))
        .collect();
    assert_eq!(lines.len(), 1, "one conditional branch: {text}");
    let mut labels = Vec::new();
    for part in lines[0].split("label %").skip(1) {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        assert!(!digits.is_empty(), "a branch label: {}", lines[0]);
        labels.push(digits);
    }
    assert_eq!(labels.len(), 2, "two ways out: {}", lines[0]);
    labels
}

/// The incoming block labels of every `phi i32` in a disassembly.
fn phi_incoming_labels(text: &str) -> Vec<Vec<String>> {
    let mut all = Vec::new();
    for line in text.lines().filter(|line| line.contains(" = phi i32 ")) {
        let mut labels = Vec::new();
        for part in line.split('[').skip(1) {
            let inner = part.split(']').next().unwrap_or(part);
            let label = inner.rsplit(',').next().unwrap_or("").trim();
            let label = label.strip_prefix('%').unwrap_or(label);
            assert!(
                label.chars().all(|c| c.is_ascii_digit()),
                "a phi edge label: {line}"
            );
            labels.push(label.to_owned());
        }
        assert!(!labels.is_empty(), "a phi without incoming blocks: {line}");
        all.push(labels);
    }
    all
}

#[test]
fn uniform_diamond_validates_with_entry_values_used_in_both_arms() {
    for (branch, what) in [
        (Opcode::SCbranchScc1, "scc1"),
        (Opcode::SCbranchScc0, "scc0"),
    ] {
        let text = translate_validate_disassemble(&uniform_diamond(branch), what);

        let branch_labels = conditional_branch_labels(&text);
        let ways: BTreeSet<&String> = branch_labels.iter().collect();
        assert_eq!(ways.len(), 2, "{what}: two distinct arms\n{text}");

        // Both joins -- the dword merge and the root-input merge -- name exactly the two
        // emitted predecessors the conditional branch selects, never another block.
        let phis = phi_incoming_labels(&text);
        assert!(!phis.is_empty(), "{what}: a join phi survives\n{text}");
        for incoming in &phis {
            let edges: BTreeSet<&String> = incoming.iter().collect();
            assert_eq!(
                edges, ways,
                "{what}: a phi incoming does not match the actual DXIL predecessor edge\n{text}"
            );
        }

        // The mixed f32/i32 merge is converted where it enters the join, and the join is i32.
        assert!(text.contains("fadd float"), "{what}: the f32 arm\n{text}");
        assert!(
            text.contains("bitcast float"),
            "{what}: the f32 definition is converted on its incoming edge\n{text}"
        );

        // The root CBV handle and the dword s2 are first needed in the arms but are
        // materialized in the entry, so one root read dominates the branch and both arms.
        let branch_line = text
            .lines()
            .position(|line| line.trim_start().starts_with("br i1 "))
            .unwrap_or_else(|| panic!("{what}: the compare's branch\n{text}"));
        let loads: Vec<usize> = text
            .lines()
            .enumerate()
            .filter(|(_, line)| {
                line.contains("call") && line.contains("@dx.op.cbufferLoadLegacy.i32(")
            })
            .map(|(index, _)| index)
            .collect();
        assert_eq!(loads.len(), 1, "{what}: one shared root row read\n{text}");
        assert!(
            loads[0] < branch_line,
            "{what}: the root read is emitted in the entry, before the branch\n{text}"
        );
    }
}

#[test]
fn a_conditional_branch_to_one_block_is_refused_as_malformed() {
    // `s_cbranch_scc1 0` branches to the instruction it would fall through to: two ways to one
    // target is not a diamond.
    let instrs = [s_cmp_eq_u32(0, 1), cbranch(Opcode::SCbranchScc1, 0), end()];
    let code: Vec<u32> = instrs.iter().flat_map(encode).collect();
    let error = translate_compute(&code, &iface(8))
        .expect_err("a branch whose two ways are one block is not a uniform diamond");
    assert_eq!(
        error,
        ShaderError::Malformed {
            pc: 1,
            what: "a conditional branch whose two ways are one block",
        }
    );
}

#[test]
fn an_scc_producer_other_than_the_compare_is_refused() {
    // A well-formed diamond, but SCC comes from `s_and_b32` rather than `s_cmp_eq_u32`.
    let instrs = vec![
        sop2(Opcode::SAndB32, 0, 0, 1),
        cbranch(Opcode::SCbranchScc1, 3),
        mov_v(0, 128),
        s_branch(2),
        mov_v(1, 128), // never decoded: the arm's branch skips it
        mov_v(1, 128),
        mov_v(2, 128),
        mov_v(3, 128),
        global(Opcode::GlobalStoreDword, 2, 0),
        end(),
    ];
    let code: Vec<u32> = instrs.iter().flat_map(encode).collect();
    let error = translate_compute(&code, &iface(8))
        .expect_err("only s_cmp_eq_u32 may produce the uniform diamond's SCC");
    assert_eq!(
        error,
        ShaderError::Unsupported {
            pc: 0,
            mnemonic: "s_and_b32",
        }
    );
}

#[test]
fn a_uniform_loop_inside_an_arm_validates() {
    // The fall-through arm loops back to its own first instruction: a uniform loop inside an
    // arm of the diamond, which the generic uniform path lowers.
    let instrs = vec![
        s_cmp_eq_u32(0, 1),
        cbranch(Opcode::SCbranchScc1, 3),
        mov_v(6, 2),
        s_cmp_eq_u32(2, 3),
        cbranch(Opcode::SCbranchScc1, -3),
        mov_v(6, 2),
        mov_v(2, 3),
        mov_v(4, 128),
        mov_v(5, 128),
        global(Opcode::GlobalStoreDword, 4, 2),
        end(),
    ];
    translates_and_validates(&instrs, 8, "a uniform loop inside an arm");
}

/// A compute interface for the EXEC fixture: one group of eight invocations, as the design's
/// lane-preservation evidence requires.
fn exec_iface(wave64: bool) -> ComputeInterface {
    ComputeInterface {
        wave64,
        vgprs: 8,
        user_sgprs: 4,
        threads: [8, 1, 1],
    }
}

/// One instruction and its dword width, while the EXEC fixture's branch targets are patched.
#[derive(Default)]
struct Asm {
    instrs: Vec<Instr>,
    patches: Vec<(usize, &'static str)>,
}

impl Asm {
    fn push(&mut self, instr: Instr) {
        self.instrs.push(instr);
    }

    /// A conditional branch whose target label is resolved by [`Asm::finish`].
    fn branch(&mut self, opcode: Opcode, label: &'static str) {
        let index = self.instrs.len();
        let mut instr = Instr::canonical(opcode);
        assert!(instr.fields.set("SIMM16", 0));
        self.instrs.push(instr);
        self.patches.push((index, label));
    }

    fn finish(mut self, labels: &HashMap<&'static str, usize>) -> Vec<Instr> {
        let mut pcs = Vec::with_capacity(self.instrs.len());
        let mut pc = 0usize;
        for instr in &self.instrs {
            pcs.push(pc);
            pc += usize::from(instr.len);
        }
        for (index, label) in self.patches {
            let target = pcs[*labels
                .get(label)
                .unwrap_or_else(|| panic!("the fixture defines `{label}`"))];
            let delta = target as i64 - (pcs[index] as i64 + 1);
            let delta =
                i16::try_from(delta).unwrap_or_else(|_| panic!("the `{label}` branch offset fits"));
            assert!(
                self.instrs[index]
                    .fields
                    .set("SIMM16", u32::from(delta as u16))
            );
        }
        self.instrs
    }
}

fn global_offset(opcode: Opcode, addr: u8, data: u8, offset: u32) -> Instr {
    instr(
        opcode,
        &[
            ("ADDR", u32::from(addr)),
            ("DATA", u32::from(data)),
            ("SADDR", 125),
            ("OFFSET", offset),
        ],
    )
}

/// `v_cmpx_eq_u32` against zero: the VOPC form carries the constant in the 9-bit source and the
/// lane value in the 8-bit VGPR field; the VOP3 form uses its encoded VDST only to prove it is
/// ignored.
fn exec_compare(vop3: bool, lane: u8) -> Instr {
    if vop3 {
        instr(
            Opcode::VCmpxEqU32,
            &[
                ("VDST", 106),
                ("SRC0", 256 + u32::from(lane)),
                ("SRC1", 128),
            ],
        )
    } else {
        let mut instr = Instr::new(Opcode::VCmpxEqU32, Encoding::Vopc);
        assert!(instr.fields.set("SRC0", 128));
        assert!(instr.fields.set("VSRC1", u32::from(lane)));
        instr
    }
}

/// The canonical EXEC `if/else` from the design, for eight invocations: a window-0 load is the
/// predicate source, the result VGPR `v1` is preinitialized in the entry and overwritten on the
/// then path only, each arm stores to its own window-1 range, and the joined result is stored
/// after the restore. The saved mask is b32 in wave32 and b64 in wave64.
fn exec_diamond(wave64: bool, vop3: bool, branches: bool) -> Vec<Instr> {
    let mov = if wave64 {
        Opcode::SMovB64
    } else {
        Opcode::SMovB32
    };
    let andn2 = if wave64 {
        Opcode::SAndn2B64
    } else {
        Opcode::SAndn2B32
    };
    let mut asm = Asm::default();
    let mut labels = HashMap::new();

    // Entry: local X, the preinitialized result, the saved mask, a window-0 input load, the
    // per-lane predicate and the skip of the then arm.
    asm.push(vop2(Opcode::VLshlrevB32, 2, 130, 0)); // v2 = 4 * local X
    asm.push(mov_v(1, 130)); // v1 = 2
    asm.push(instr(mov, &[("SDST", 8), ("SSRC0", 126)])); // s8 = exec
    asm.push(mov_v(3, 128)); // window 0
    asm.push(global(Opcode::GlobalLoadDword, 2, 4)); // v4 = input[local X]
    asm.push(exec_compare(vop3, 4));
    asm.branch(Opcode::SCbranchExecz, "C");

    // Then: the result is overwritten; a disjoint window-1 store.
    asm.push(mov_v(1, 133)); // v1 = 5
    asm.push(mov_v(4, 129)); // data 1
    asm.push(vop2(Opcode::VAddNcU32, 5, 128, 2)); // address = 4 * local X
    asm.push(mov_v(6, 129)); // window 1
    asm.push(global(Opcode::GlobalStoreDword, 5, 4));
    if branches {
        asm.branch(Opcode::SBranch, "C");
    }

    // Transition: the complementary lanes, and the skip of the else arm.
    labels.insert("C", asm.instrs.len());
    asm.push(instr(andn2, &[("SDST", 126), ("SSRC0", 8), ("SSRC1", 126)]));
    asm.branch(Opcode::SCbranchExecz, "E");

    // Else: leaves `v1` intact and reads it through the transition phi; its own store slot.
    labels.insert("D", asm.instrs.len());
    asm.push(mov_v(6, 129));
    asm.push(vop2(Opcode::VAddNcU32, 5, 160, 2)); // address = 4 * local X + 32
    asm.push(global(Opcode::GlobalStoreDword, 5, 1));
    if branches {
        asm.branch(Opcode::SBranch, "E");
    }

    // Join: the restore, then the joined result's store.
    labels.insert("E", asm.instrs.len());
    asm.push(instr(mov, &[("SDST", 126), ("SSRC0", 8)]));
    asm.push(mov_v(3, 129)); // window 1
    asm.push(global_offset(Opcode::GlobalStoreDword, 2, 1, 64));
    asm.push(end());

    asm.finish(&labels)
}

#[test]
fn exec_diamond_validates_with_a_preserved_lane_value() {
    for (wave64, vop3, branches, what) in [
        (false, false, false, "wave32 VOPC, fall-through arms"),
        (false, true, true, "wave32 VOP3, explicit branches"),
        (true, false, true, "wave64 VOPC, explicit branches"),
        (true, true, false, "wave64 VOP3, fall-through arms"),
    ] {
        let instrs = exec_diamond(wave64, vop3, branches);
        let code: Vec<u32> = instrs.iter().flat_map(encode).collect();
        let translated = translate_compute(&code, &exec_iface(wave64))
            .unwrap_or_else(|error| panic!("{what}: the program translates: {error}"));
        assert_eq!(&translated.dxil[..4], b"DXBC", "{what}: a container");
        let signed = validate(&translated.dxil).unwrap_or_else(|error| {
            panic!("{what}: the pinned dxil.dll rejected the module: {error}")
        });
        let text = disasm::disassemble(&signed)
            .unwrap_or_else(|error| panic!("{what}: the container disassembles: {error}"));

        assert!(
            !text.contains("WaveSize"),
            "{what}: the EXEC form asks for no wave width\n{text}"
        );
        assert_eq!(
            text.matches("call %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32")
                .count(),
            1,
            "{what}: the entry's window-0 load\n{text}"
        );
        assert_eq!(
            text.matches("call void @dx.op.rawBufferStore.i32").count(),
            3,
            "{what}: one store per arm and one after the join\n{text}"
        );
        assert_eq!(
            text.matches("br i1 ").count(),
            1,
            "{what}: the per-lane diamond has one conditional branch\n{text}"
        );
    }
}

/// The canonical EXEC `if/else` where the then arm writes `v0` and the output window register.
/// The else arm's address is `4 * v0 + 32` with the high dword still the entry's window 1: in
/// the serial SSA both operands are the transition phis, so the address proof has to resolve
/// them to the entry side the projected else arm actually reads.
fn exec_projected_address_diamond(wave64: bool) -> Vec<Instr> {
    let mov = if wave64 {
        Opcode::SMovB64
    } else {
        Opcode::SMovB32
    };
    let andn2 = if wave64 {
        Opcode::SAndn2B64
    } else {
        Opcode::SAndn2B32
    };
    let mut asm = Asm::default();
    let mut labels = HashMap::new();

    asm.push(vop2(Opcode::VLshlrevB32, 2, 130, 0)); // v2 = 4 * local X
    asm.push(mov_v(1, 130)); // v1 = 2
    asm.push(instr(mov, &[("SDST", 8), ("SSRC0", 126)])); // s8 = exec
    asm.push(mov_v(3, 128)); // window 0
    asm.push(global(Opcode::GlobalLoadDword, 2, 4)); // v4 = input[4 * x]
    asm.push(mov_v(6, 129)); // v6 = 1: the output window
    asm.push(exec_compare(false, 4));
    asm.branch(Opcode::SCbranchExecz, "C");

    // Then: writes v0 and the window register, so both become transition phis.
    asm.push(mov_v(0, 131)); // v0 = 3
    asm.push(mov_v(6, 130)); // v6 = 2

    labels.insert("C", asm.instrs.len());
    asm.push(instr(andn2, &[("SDST", 126), ("SSRC0", 8), ("SSRC1", 126)]));
    asm.branch(Opcode::SCbranchExecz, "E");

    // Else: 4 * (entry v0) + 32, high dword the entry's window 1 through the phis.
    labels.insert("D", asm.instrs.len());
    asm.push(vop2(Opcode::VLshlrevB32, 5, 130, 0));
    asm.push(global_offset(Opcode::GlobalStoreDword, 5, 1, 32));

    labels.insert("E", asm.instrs.len());
    asm.push(instr(mov, &[("SDST", 126), ("SSRC0", 8)]));
    asm.push(mov_v(3, 129)); // window 1
    asm.push(global_offset(Opcode::GlobalStoreDword, 2, 1, 64));
    asm.push(end());
    asm.finish(&labels)
}

#[test]
fn exec_else_address_reads_projected_entry_values() {
    for wave64 in [false, true] {
        let what = if wave64 { "wave64" } else { "wave32" };
        let instrs = exec_projected_address_diamond(wave64);
        let code: Vec<u32> = instrs.iter().flat_map(encode).collect();
        let translated = translate_compute(&code, &exec_iface(wave64))
            .unwrap_or_else(|error| panic!("{what}: the program translates: {error}"));
        let signed = validate(&translated.dxil).unwrap_or_else(|error| {
            panic!("{what}: the pinned dxil.dll rejected the module: {error}")
        });
        let text = disasm::disassemble(&signed)
            .unwrap_or_else(|error| panic!("{what}: the container disassembles: {error}"));
        assert_eq!(
            text.matches("call void @dx.op.rawBufferStore.i32").count(),
            2,
            "{what}: the else store and the join store\n{text}"
        );
        assert!(
            text.contains("@dx.op.threadIdInGroup.i32"),
            "{what}: the else address uses the group-local X\n{text}"
        );
        assert!(
            !text.contains("@dx.op.threadId.i32"),
            "{what}: no dispatch-wide X\n{text}"
        );
        assert!(
            !text.contains("WaveSize"),
            "{what}: the EXEC form asks for no wave width\n{text}"
        );
    }
}

/// The nested uniform loops from the differential case: the outer loop runs `outer_raw & 7`
/// times, the inner loop `raw & 63` times with one accumulator add per iteration, and the exit
/// stores `acc`, `i` and `j` into window 1. The stores sit outside both cycles, so P11 admits
/// the 64-invocation interface even though every invocation computes the same values.
#[test]
fn nested_uniform_loops_validate() {
    let mut asm = Asm::default();
    let mut labels = HashMap::new();

    asm.push(sop2(Opcode::SAndB32, 6, 0, 128 + 63)); // bound
    asm.push(sop2(Opcode::SAndB32, 8, 3, 128 + 7)); // outer count
    asm.push(mov_s(9, 128)); // j
    asm.push(mov_s(4, 128)); // i
    asm.push(mov_s(7, 1)); // acc = seed

    labels.insert("outer", asm.instrs.len());
    asm.push(s_cmp_eq_u32(9, 8));
    asm.branch(Opcode::SCbranchScc1, "exit");
    asm.push(mov_s(4, 128));

    labels.insert("inner", asm.instrs.len());
    asm.push(s_cmp_eq_u32(4, 6));
    asm.branch(Opcode::SCbranchScc1, "latch");
    asm.push(sop2(Opcode::SAddU32, 7, 7, 2));
    asm.push(sop2(Opcode::SAddU32, 4, 4, 129));
    asm.branch(Opcode::SBranch, "inner");

    labels.insert("latch", asm.instrs.len());
    asm.push(sop2(Opcode::SAddU32, 9, 9, 129));
    asm.branch(Opcode::SBranch, "outer");

    labels.insert("exit", asm.instrs.len());
    asm.push(mov_v(2, 128)); // low dword zero
    asm.push(mov_v(3, 129)); // window 1
    asm.push(mov_v(0, 7)); // acc
    asm.push(global_offset(Opcode::GlobalStoreDword, 2, 0, 0));
    asm.push(mov_v(0, 4)); // i
    asm.push(global_offset(Opcode::GlobalStoreDword, 2, 0, 4));
    asm.push(mov_v(0, 9)); // j
    asm.push(global_offset(Opcode::GlobalStoreDword, 2, 0, 8));
    asm.push(end());

    let instrs = asm.finish(&labels);
    translates_and_validates(&instrs, 4, "nested uniform loops");
}

/// A conditional branch to two separate `s_endpgm` blocks: both arms end the program and the
/// generic uniform path joins them onto one return.
#[test]
fn two_uniform_ends_join_and_validate() {
    let mut asm = Asm::default();
    let mut labels = HashMap::new();

    asm.push(s_cmp_eq_u32(0, 1));
    asm.branch(Opcode::SCbranchScc1, "T");

    asm.push(mov_v(4, 128)); // low dword zero
    asm.push(mov_v(5, 129)); // window 1
    asm.push(mov_v(6, 130)); // 2
    asm.push(global_offset(Opcode::GlobalStoreDword, 4, 6, 0));
    asm.push(end());

    labels.insert("T", asm.instrs.len());
    asm.push(mov_v(4, 128));
    asm.push(mov_v(5, 129));
    asm.push(mov_v(6, 131)); // 3
    asm.push(global_offset(Opcode::GlobalStoreDword, 4, 6, 32));
    asm.push(end());

    let instrs = asm.finish(&labels);
    translates_and_validates(&instrs, 8, "two ends");
}

/// A cycle with no end at all: every block is on the loop, so the entry is the first block in
/// `ir::block_order` that cannot reach an end. The refusal is P12's, at the entry's jump.
#[test]
fn a_loop_with_no_end_is_refused() {
    let mut asm = Asm::default();
    let mut labels = HashMap::new();

    asm.branch(Opcode::SBranch, "H");
    labels.insert("H", asm.instrs.len());
    asm.push(s_cmp_eq_u32(0, 1));
    asm.branch(Opcode::SCbranchScc1, "H");
    asm.branch(Opcode::SBranch, "H");

    let instrs = asm.finish(&labels);
    let code: Vec<u32> = instrs.iter().flat_map(encode).collect();
    let error = translate_compute(&code, &iface(8)).expect_err("a loop with no end is not lowered");
    assert_eq!(
        error,
        ShaderError::Unsupported {
            pc: 0,
            mnemonic: "s_branch",
        }
    );
}

/// One arm ends the program; the other enters a spin that never leaves. An end exists, but the
/// first block in `ir::block_order` that cannot reach one is the spin, whose back branch is the
/// refusal's site.
#[test]
fn a_spin_beside_an_end_is_refused() {
    let mut asm = Asm::default();
    let mut labels = HashMap::new();

    asm.push(s_cmp_eq_u32(0, 1));
    asm.branch(Opcode::SCbranchScc1, "SPIN");

    asm.push(mov_v(4, 128));
    asm.push(mov_v(5, 129));
    asm.push(mov_v(6, 130));
    asm.push(global_offset(Opcode::GlobalStoreDword, 4, 6, 0));
    asm.push(end());

    labels.insert("SPIN", asm.instrs.len());
    asm.push(sop2(Opcode::SAddU32, 2, 2, 129));
    asm.branch(Opcode::SBranch, "SPIN");

    let instrs = asm.finish(&labels);
    let branch_pc: usize = instrs[..instrs.len() - 1]
        .iter()
        .map(|inst| usize::from(inst.len))
        .sum();
    let code: Vec<u32> = instrs.iter().flat_map(encode).collect();
    let error =
        translate_compute(&code, &iface(8)).expect_err("a spin beside an end is not lowered");
    assert_eq!(
        error,
        ShaderError::Unsupported {
            pc: branch_pc,
            mnemonic: "s_branch",
        }
    );
}
