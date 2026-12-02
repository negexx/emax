//! The C4 differential tests: a uniform SCC diamond and the canonical EXEC `if/else`, run on
//! WARP against hand-written HLSL that shares no region recognition, instruction translation or
//! SSA with the lowering.
//!
//! Every program is built with our own encoder; no program comes from a title. The oracle's
//! HLSL is compiled at test time with the pinned DXC and the translated container is validated
//! with the pinned `dxil.dll` first (ADR 0005). The output windows are compared whole, so a
//! skipped arm, a stray store into a zero slot or a value lost at the join fails the test.
#![cfg(feature = "shader-oracle")]

use std::collections::HashMap;

use emax_shader::generated::{Encoding, Opcode};
use emax_shader::isa::{Instr, encode};
use emax_shader::lower::{ComputeInterface, translate_compute};
use emax_shader_tests::harness::{Harness, WINDOW_WORDS};
use emax_shader_tests::oracle::disasm;

const VGPRS: u16 = 8;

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

fn mov_v(dst: u8, src: u32) -> Instr {
    instr(Opcode::VMovB32, &[("VDST", u32::from(dst)), ("SRC0", src)])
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

/// A window-0 load through the null SCALAR base, the C3 test ABI's input window.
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

/// A window-1 store through the null SCALAR base, the C3 test ABI's output window.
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

fn end() -> Instr {
    Instr::canonical(Opcode::SEndpgm)
}

/// One instruction and its dword width, while a fixture's branch targets are patched.
///
/// `Instr::len` accounts for the extra dword of a VOP1 literal and of the two-dword GLOBAL
/// encodings, so the computed targets are dword-accurate branch offsets.
#[derive(Default)]
struct Asm {
    instrs: Vec<Instr>,
    patches: Vec<(usize, &'static str)>,
}

impl Asm {
    fn push(&mut self, instr: Instr) {
        self.instrs.push(instr);
    }

    /// A branch whose target label is resolved by [`Asm::finish`].
    fn branch(&mut self, opcode: Opcode, label: &'static str) {
        let index = self.instrs.len();
        let mut instr = Instr::canonical(opcode);
        assert!(instr.fields.set("SIMM16", 0));
        self.instrs.push(instr);
        self.patches.push((index, label));
    }

    fn finish(mut self, labels: &HashMap<&'static str, usize>) -> Vec<u32> {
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
        self.instrs.iter().flat_map(encode).collect()
    }
}

fn uniform_iface() -> ComputeInterface {
    ComputeInterface {
        wave64: false,
        vgprs: VGPRS,
        user_sgprs: 8,
        threads: [8, 1, 1],
    }
}

/// The uniform diamond: the entry compares the two bound root dwords, one arm stores
/// `0x11, 1` into words 0 and 1, the other `0x22, 2` into words 2 and 3, and both store their
/// own `v1` into word 4 at the join.
fn uniform_program() -> Vec<u32> {
    let mut asm = Asm::default();
    let mut labels = HashMap::new();

    asm.push(instr(Opcode::SCmpEqU32, &[("SSRC0", 0), ("SSRC1", 1)]));
    asm.branch(Opcode::SCbranchScc0, "else");

    // Then: equal roots. The address pair is `v[2:3]`, window 1.
    asm.push(lit_v(1, 0x11));
    asm.push(mov_v(2, 128)); // 0 bytes
    asm.push(mov_v(3, 129)); // window 1
    asm.push(mov_v(4, 129)); // 1
    asm.push(global_store(2, 1, 0));
    asm.push(global_store(2, 4, 4));
    asm.branch(Opcode::SBranch, "join");

    // Else: unequal roots.
    labels.insert("else", asm.instrs.len());
    asm.push(lit_v(1, 0x22));
    asm.push(mov_v(2, 128));
    asm.push(mov_v(3, 129));
    asm.push(mov_v(4, 130)); // 2
    asm.push(global_store(2, 1, 8));
    asm.push(global_store(2, 4, 12));
    asm.branch(Opcode::SBranch, "join");

    // Join: the arm's `v1` merged over the two branches.
    labels.insert("join", asm.instrs.len());
    asm.push(global_store(2, 1, 16));
    asm.push(end());
    asm.finish(&labels)
}

/// The expected whole window when `a == b` selects the then arm and its `0x11` values, or the
/// else arm and its `0x22` values. Every other word stays the harness's zeroed output.
fn uniform_expected(then: bool) -> Vec<u32> {
    let mut expected = vec![0u32; WINDOW_WORDS];
    if then {
        expected[0] = 0x11;
        expected[1] = 1;
        expected[4] = 0x11;
    } else {
        expected[2] = 0x22;
        expected[3] = 2;
        expected[4] = 0x22;
    }
    expected
}

const UNIFORM_HLSL: &str = r#"
cbuffer Root : register(b0) { uint4 root[2]; }
[numthreads(8, 1, 1)]
void main()
{
    uint a = root[0][0];
    uint b = root[0][1];
    RWByteAddressBuffer output = ResourceDescriptorHeap[NonUniformResourceIndex(1)];
    if (a == b) {
        output.Store(0, 0x11u);
        output.Store(4, 1u);
        output.Store(16, 0x11u);
    } else {
        output.Store(8, 0x22u);
        output.Store(12, 2u);
        output.Store(16, 0x22u);
    }
}
"#;

#[test]
fn c4_uniform_diamond_matches_hlsl_in_both_directions() {
    let harness = Harness::new().expect("the WARP differential harness starts");
    let code = uniform_program();
    let iface = uniform_iface();

    // `s_cmp_eq_u32 s0, s1` then `s_cbranch_scc0 else`: equal roots fall into the then arm,
    // unequal roots branch to the else arm.
    for (name, roots, then) in [
        ("then", vec![5, 5, 0, 0, 0, 0, 0, 0], true),
        ("else", vec![5, 6, 0, 0, 0, 0, 0, 0], false),
    ] {
        let expected = uniform_expected(then);
        let (lowered, oracle) = harness
            .run_with_hlsl(&code, &iface, &[], &roots, UNIFORM_HLSL)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(
            lowered, oracle,
            "{name}: the lowering and the oracle disagree on the whole output window"
        );
        assert_eq!(
            lowered, expected,
            "{name}: both arms write distinct words and the join's value is observed"
        );
    }
}

/// The uniform diamond whose branch target is only a scheduling hint, so the IR drops its
/// instruction and the taken arm is an empty block that falls through to the join. The entry
/// preinitializes `v1 = 2`; the fall-through arm overwrites it with 5; the join stores the
/// merged value into word 0.
fn uniform_empty_arm_program() -> Vec<u32> {
    let mut asm = Asm::default();
    let mut labels = HashMap::new();

    asm.push(mov_v(1, 130)); // v1 = 2
    asm.push(instr(Opcode::SCmpEqU32, &[("SSRC0", 0), ("SSRC1", 1)]));
    asm.branch(Opcode::SCbranchScc1, "empty");
    asm.push(mov_v(1, 133)); // v1 = 5
    asm.branch(Opcode::SBranch, "join");

    // Equal roots branch here; `s_nop` is dropped, so the arm has no instructions.
    labels.insert("empty", asm.instrs.len());
    asm.push(Instr::canonical(Opcode::SNop));

    labels.insert("join", asm.instrs.len());
    asm.push(mov_v(2, 128)); // 0 bytes
    asm.push(mov_v(3, 129)); // window 1
    asm.push(global_store(2, 1, 0));
    asm.push(end());
    asm.finish(&labels)
}

const UNIFORM_EMPTY_ARM_HLSL: &str = r#"
cbuffer Root : register(b0) { uint4 root[2]; }
[numthreads(8, 1, 1)]
void main()
{
    uint a = root[0][0];
    uint b = root[0][1];
    uint value = 2;
    if (a != b) {
        value = 5;
    }
    RWByteAddressBuffer output = ResourceDescriptorHeap[NonUniformResourceIndex(1)];
    output.Store(0, value);
}
"#;

#[test]
fn c4_uniform_empty_arm_matches_hlsl_in_both_directions() {
    let harness = Harness::new().expect("the WARP differential harness starts");
    let code = uniform_empty_arm_program();
    let iface = uniform_iface();

    // `s_cmp_eq_u32 s0, s1` then `s_cbranch_scc1 empty`: equal roots take the arm the dropped
    // `s_nop` emptied and keep 2; unequal roots take the written arm's 5.
    for (name, roots, value) in [
        ("empty arm", vec![5, 5, 0, 0, 0, 0, 0, 0], 2u32),
        ("written arm", vec![5, 6, 0, 0, 0, 0, 0, 0], 5u32),
    ] {
        let mut expected = vec![0u32; WINDOW_WORDS];
        expected[0] = value;
        let (lowered, oracle) = harness
            .run_with_hlsl(&code, &iface, &[], &roots, UNIFORM_EMPTY_ARM_HLSL)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(
            lowered, oracle,
            "{name}: the lowering and the oracle disagree on the whole output window"
        );
        assert_eq!(
            lowered, expected,
            "{name}: the emptied arm contributes the entry's value"
        );
    }
}

fn exec_iface(wave64: bool) -> ComputeInterface {
    ComputeInterface {
        wave64,
        vgprs: VGPRS,
        user_sgprs: 0,
        threads: [8, 1, 1],
    }
}

/// `v_cmpx_eq_u32`: the constant 0 is the 9-bit source, the lane value the 8-bit VGPR field.
fn exec_compare(lane: u8) -> Instr {
    let mut instr = Instr::new(Opcode::VCmpxEqU32, Encoding::Vopc);
    assert!(instr.fields.set("SRC0", 128));
    assert!(instr.fields.set("VSRC1", u32::from(lane)));
    instr
}

/// The canonical EXEC `if/else` at `[8, 1, 1]`: the entry saves EXEC and compares the window-0
/// predicate with zero; the then arm overwrites `v1` with `200 + i` and stores 1 into word `i`;
/// the else arm leaves `v1` as the entry's `100 + i` and stores 2 into word `8 + i`; the join
/// restores EXEC and stores `v1` into word `16 + i`.
fn exec_program(wave64: bool) -> Vec<u32> {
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

    // Entry: 4 * local X, the window-0 predicate source, 100 + i, and the saved mask.
    asm.push(vop2(Opcode::VLshlrevB32, 2, 130, 0));
    asm.push(mov_v(3, 128)); // window 0
    asm.push(lit_v(5, 100));
    asm.push(vop2(Opcode::VAddNcU32, 1, 256, 5));
    asm.push(instr(mov, &[("SDST", 8), ("SSRC0", 126)]));
    asm.push(global_load(2, 4, 0));
    asm.push(exec_compare(4));
    asm.branch(Opcode::SCbranchExecz, "C");

    // Then: predicate true, so `v1` becomes 200 + i and word `i` gets 1.
    asm.push(lit_v(5, 200));
    asm.push(vop2(Opcode::VAddNcU32, 1, 256, 5));
    asm.push(mov_v(5, 129));
    asm.push(mov_v(3, 129));
    asm.push(global_store(2, 5, 0));
    asm.branch(Opcode::SBranch, "C");

    // Transition: the complementary lanes, and the skip of the else arm.
    labels.insert("C", asm.instrs.len());
    asm.push(instr(andn2, &[("SDST", 126), ("SSRC0", 8), ("SSRC1", 126)]));
    asm.branch(Opcode::SCbranchExecz, "E");

    // Else: predicate false, so `v1` keeps 100 + i and word `8 + i` gets 2.
    asm.push(mov_v(5, 130));
    asm.push(mov_v(3, 129));
    asm.push(global_store(2, 5, 32));
    asm.branch(Opcode::SBranch, "E");

    // Join: restore EXEC and store the joined value into word `16 + i`.
    labels.insert("E", asm.instrs.len());
    asm.push(instr(mov, &[("SDST", 126), ("SSRC0", 8)]));
    asm.push(mov_v(3, 129));
    asm.push(global_store(2, 1, 64));
    asm.push(end());
    asm.finish(&labels)
}

/// The whole output window the EXEC program must produce for `input`: word `i` is set by the
/// then arm when `input[i] == 0`, word `8 + i` by the else arm otherwise, and word `16 + i`
/// carries the joined value (`200 + i` or the preserved `100 + i`).
fn exec_expected(input: &[u32]) -> Vec<u32> {
    let mut expected = vec![0u32; WINDOW_WORDS];
    for (i, &predicate) in input.iter().enumerate() {
        if predicate == 0 {
            expected[i] = 1;
            expected[16 + i] = 200 + i as u32;
        } else {
            expected[8 + i] = 2;
            expected[16 + i] = 100 + i as u32;
        }
    }
    expected
}

const EXEC_HLSL: &str = r#"
[numthreads(8, 1, 1)]
void main(uint3 tid : SV_GroupThreadID)
{
    uint i = tid.x;
    RWByteAddressBuffer input = ResourceDescriptorHeap[NonUniformResourceIndex(0)];
    RWByteAddressBuffer output = ResourceDescriptorHeap[NonUniformResourceIndex(1)];
    uint predicate = input.Load(4 * i);
    uint value = 100 + i;
    if (predicate == 0) {
        value = 200 + i;
        output.Store(4 * i, 1);
    } else {
        output.Store(4 * (8 + i), 2);
    }
    output.Store(4 * (16 + i), value);
}
"#;

#[test]
fn c4_exec_diamond_matches_hlsl_and_preserves_inactive_values() {
    let harness = Harness::new().expect("the WARP differential harness starts");

    for wave64 in [false, true] {
        let width = if wave64 { 64 } else { 32 };
        let code = exec_program(wave64);
        let iface = exec_iface(wave64);

        // Neither the program nor the lowering asks for a physical wave width: the mask width
        // only selects the b32 or b64 bookkeeping the fixture writes.
        let translated = translate_compute(&code, &iface)
            .unwrap_or_else(|error| panic!("wave{width}: the program translates: {error}"));
        let text = disasm::disassemble(&translated.dxil)
            .unwrap_or_else(|error| panic!("wave{width}: the container disassembles: {error}"));
        assert!(
            text.contains("MinimumExpectedWaveLaneCount: 0"),
            "wave{width}: the EXEC form requests no minimum physical wave width\n{text}"
        );
        assert!(
            text.contains("MaximumExpectedWaveLaneCount: 4294967295"),
            "wave{width}: the EXEC form requests no maximum physical wave width\n{text}"
        );

        for (name, input) in [
            ("alternating", vec![0, 1, 0, 1, 0, 1, 0, 1]),
            ("all-zero", vec![0; 8]),
            ("all-one", vec![1; 8]),
        ] {
            let expected = exec_expected(&input);
            let (lowered, oracle) = harness
                .run_with_hlsl(&code, &iface, &input, &[], EXEC_HLSL)
                .unwrap_or_else(|error| panic!("wave{width} {name}: {error}"));
            assert_eq!(
                lowered, oracle,
                "wave{width} {name}: the lowering and the oracle disagree on the whole output window"
            );
            assert_eq!(
                lowered, expected,
                "wave{width} {name}: the per-lane arms and the preserved join value"
            );
            assert_eq!(
                lowered.len(),
                WINDOW_WORDS,
                "wave{width} {name}: the whole output window"
            );
        }
    }
}

/// The runtime-bounded uniform loop: `bound = raw_count & 63`, `i` from zero, `acc` from the
/// seed, and one accumulator add per iteration. The window-1 address pair is `v[2:3]`; the
/// stores write `acc` to word 0 and `i` to word 1.
fn counted_program() -> Vec<u32> {
    let mut asm = Asm::default();
    let mut labels = HashMap::new();

    asm.push(instr(
        Opcode::SAndB32,
        &[("SDST", 3), ("SSRC0", 0), ("SSRC1", 128 + 63)],
    ));
    asm.push(instr(Opcode::SMovB32, &[("SDST", 4), ("SSRC0", 128)]));
    asm.push(instr(Opcode::SMovB32, &[("SDST", 5), ("SSRC0", 1)]));

    labels.insert("header", asm.instrs.len());
    asm.push(instr(Opcode::SCmpEqU32, &[("SSRC0", 4), ("SSRC1", 3)]));
    asm.branch(Opcode::SCbranchScc1, "exit");

    labels.insert("body", asm.instrs.len());
    asm.push(instr(
        Opcode::SAddU32,
        &[("SDST", 5), ("SSRC0", 5), ("SSRC1", 2)],
    ));
    asm.push(instr(
        Opcode::SAddU32,
        &[("SDST", 4), ("SSRC0", 4), ("SSRC1", 129)],
    ));
    asm.branch(Opcode::SBranch, "header");

    labels.insert("exit", asm.instrs.len());
    asm.push(mov_v(2, 128)); // low dword zero
    asm.push(mov_v(3, 129)); // window 1
    asm.push(mov_v(0, 5)); // acc
    asm.push(global_store(2, 0, 0));
    asm.push(mov_v(0, 4)); // i
    asm.push(global_store(2, 0, 4));
    asm.push(end());
    asm.finish(&labels)
}

const COUNTED_HLSL: &str = r#"
cbuffer Root : register(b0) { uint4 root[1]; }
[numthreads(1, 1, 1)]
void main()
{
    uint raw_count = root[0][0];
    uint seed = root[0][1];
    uint step = root[0][2];
    uint bound = raw_count & 63u;
    uint i = 0u;
    uint acc = seed;
    for (; i != bound; ++i) {
        acc += step;
    }
    RWByteAddressBuffer output = ResourceDescriptorHeap[NonUniformResourceIndex(1)];
    output.Store(0, acc);
    output.Store(4, i);
}
"#;

#[test]
fn c4_counted_loop_matches_hlsl_and_wraps() {
    let harness = Harness::new().expect("the WARP differential harness starts");
    let code = counted_program();
    let iface = ComputeInterface {
        wave64: false,
        vgprs: 4,
        user_sgprs: 3,
        threads: [1, 1, 1],
    };

    for (raw_count, seed, step, acc, i) in [
        (64u32, 0x1357_9BDFu32, 9u32, 0x1357_9BDFu32, 0u32),
        (65, 0xFFFF_FFFE, 5, 3, 1),
        (5, 7, 3, 22, 5),
        (u32::MAX, 7, 3, 196, 63),
    ] {
        let roots = [raw_count, seed, step, 0];
        let mut expected = vec![0u32; WINDOW_WORDS];
        expected[0] = acc;
        expected[1] = i;
        let (lowered, oracle) = harness
            .run_with_hlsl(&code, &iface, &[], &roots, COUNTED_HLSL)
            .unwrap_or_else(|error| panic!("raw_count {raw_count:#x}: {error}"));
        assert_eq!(
            lowered, oracle,
            "raw_count {raw_count:#x}: the lowering and the oracle disagree on the whole output window"
        );
        assert_eq!(
            lowered, expected,
            "raw_count {raw_count:#x}: the count is masked to six bits and the accumulator wraps"
        );
    }
}

/// The nested uniform loops: `bound = raw_count & 63`, `outer = outer_raw & 7`, `acc` starts
/// at the seed and takes one `step` add per inner iteration, `j` counts the outer iterations,
/// and `i` is reset at the start of every outer body. The window-1 address pair is `v[2:3]`;
/// the exit stores `acc`, `i` and `j` into words 0, 1 and 2.
fn nested_program() -> Vec<u32> {
    let mut asm = Asm::default();
    let mut labels = HashMap::new();

    asm.push(instr(
        Opcode::SAndB32,
        &[("SDST", 6), ("SSRC0", 0), ("SSRC1", 128 + 63)],
    ));
    asm.push(instr(
        Opcode::SAndB32,
        &[("SDST", 8), ("SSRC0", 3), ("SSRC1", 128 + 7)],
    ));
    asm.push(instr(Opcode::SMovB32, &[("SDST", 9), ("SSRC0", 128)]));
    asm.push(instr(Opcode::SMovB32, &[("SDST", 4), ("SSRC0", 128)]));
    asm.push(instr(Opcode::SMovB32, &[("SDST", 7), ("SSRC0", 1)]));

    labels.insert("outer", asm.instrs.len());
    asm.push(instr(Opcode::SCmpEqU32, &[("SSRC0", 9), ("SSRC1", 8)]));
    asm.branch(Opcode::SCbranchScc1, "exit");
    asm.push(instr(Opcode::SMovB32, &[("SDST", 4), ("SSRC0", 128)]));

    labels.insert("inner", asm.instrs.len());
    asm.push(instr(Opcode::SCmpEqU32, &[("SSRC0", 4), ("SSRC1", 6)]));
    asm.branch(Opcode::SCbranchScc1, "latch");
    asm.push(instr(
        Opcode::SAddU32,
        &[("SDST", 7), ("SSRC0", 7), ("SSRC1", 2)],
    ));
    asm.push(instr(
        Opcode::SAddU32,
        &[("SDST", 4), ("SSRC0", 4), ("SSRC1", 129)],
    ));
    asm.branch(Opcode::SBranch, "inner");

    labels.insert("latch", asm.instrs.len());
    asm.push(instr(
        Opcode::SAddU32,
        &[("SDST", 9), ("SSRC0", 9), ("SSRC1", 129)],
    ));
    asm.branch(Opcode::SBranch, "outer");

    labels.insert("exit", asm.instrs.len());
    asm.push(mov_v(2, 128)); // low dword zero
    asm.push(mov_v(3, 129)); // window 1
    asm.push(mov_v(0, 7)); // acc
    asm.push(global_store(2, 0, 0));
    asm.push(mov_v(0, 4)); // i
    asm.push(global_store(2, 0, 4));
    asm.push(mov_v(0, 9)); // j
    asm.push(global_store(2, 0, 8));
    asm.push(end());
    asm.finish(&labels)
}

/// The nested loops' oracle for one `numthreads` width: only the launch width changes between
/// the two runs, not the uniform computation.
fn nested_hlsl(threads: u32) -> String {
    format!(
        r#"
cbuffer Root : register(b0) {{ uint4 root[1]; }}
[numthreads({threads}, 1, 1)]
void main()
{{
    uint bound = root[0][0] & 63u;
    uint outer = root[0][3] & 7u;
    uint acc = root[0][1];
    uint i = 0u;
    uint j = 0u;
    for (; j != outer; ++j) {{
        for (i = 0u; i != bound; ++i) {{
            acc += root[0][2];
        }}
    }}
    RWByteAddressBuffer output = ResourceDescriptorHeap[NonUniformResourceIndex(1)];
    output.Store(0, acc);
    output.Store(4, i);
    output.Store(8, j);
}}
"#
    )
}

#[test]
fn c4_nested_uniform_loops_match_hlsl() {
    let harness = Harness::new().expect("the WARP differential harness starts");
    let code = nested_program();

    for threads in [[1u32, 1, 1], [8, 1, 1]] {
        let iface = ComputeInterface {
            wave64: false,
            vgprs: 4,
            user_sgprs: 4,
            threads,
        };
        let hlsl = nested_hlsl(threads[0]);

        for (raw_count, seed, step, outer_raw, acc, i, j) in [
            (5u32, 7u32, 3u32, 2u32, 37u32, 5u32, 2u32),
            (64, 1, 9, 3, 1, 0, 3),
            (u32::MAX, 0xFFFF_FFF0, 1, 8, 0xFFFF_FFF0, 0, 0),
            (63, 0xFFFF_FFFF, 2, 7, 881, 63, 7),
        ] {
            let roots = [raw_count, seed, step, outer_raw];
            let mut expected = vec![0u32; WINDOW_WORDS];
            expected[0] = acc;
            expected[1] = i;
            expected[2] = j;
            let (lowered, oracle) = harness
                .run_with_hlsl(&code, &iface, &[], &roots, &hlsl)
                .unwrap_or_else(|error| panic!("threads {threads:?}, roots {roots:x?}: {error}"));
            assert_eq!(
                lowered, oracle,
                "threads {threads:?}, roots {roots:x?}: the lowering and the oracle disagree on the whole output window"
            );
            assert_eq!(
                lowered, expected,
                "threads {threads:?}, roots {roots:x?}: the masked counts and the wrapped accumulator"
            );
        }
    }
}
