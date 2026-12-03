//! Which SSA values hold the same content on every lane.
//!
//! A value written to a scalar register (an SGPR, a trap temporary, M0, SCC) is uniform, unless
//! it is derived from a lane mask: the SGPR pair a `v_cmp*` writes, the old EXEC a
//! `*_saveexec*` leaves in its destination, a bitwise operation over either, the SCC a mask
//! operation writes, and anything computed from any of them are per-lane. Otherwise a value
//! computed only from uniform values is uniform: an instruction whose operand reads are all
//! uniform produces the same result in every lane, whatever lanes EXEC masks off, because the
//! lanes it leaves alone keep a value that was uniform too. Two things are deliberately not
//! operand reads: the EXEC mask the instruction is executed under ([`Inst::exec_mask`]) and the
//! destination dwords masked lanes keep ([`Inst::preserved`]) — neither changes the result.
//!
//! A `writes` value is the instruction's result **among the lanes that participated**; the merge
//! with what the masked-off lanes keep ([`Inst::preserved`]) happens at the use site, when the
//! next reader of that dword names the merged value. The analysis therefore reasons about the
//! computed value, not about the merge.
//!
//! Some instructions produce a per-lane result whatever their operands are — the lane index, the
//! interpolators (which read per-lane state the fields do not name), a lane-addressed move — and
//! [`lane_dependent`] names them.
//!
//! VCC and EXEC are lane masks, not scalars: a value computed from one is per-lane (a compare's
//! mask, a lane index), and a `v_cmp*` result written to an SGPR is that same mask. The analysis
//! is conservative: it may call a uniform value per-lane, never the reverse.

use crate::generated::Encoding;

use super::{Function, Inst, Phi, Reg, Value, ValueId};

/// For each value of a [`Function`], whether it is uniform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uniformity {
    uniform: Vec<bool>,
}

impl Uniformity {
    /// Whether `value` holds the same content on every lane. A value that does not belong to
    /// this function is reported per-lane.
    pub fn is_uniform(&self, value: ValueId) -> bool {
        self.uniform.get(value.0 as usize).copied().unwrap_or(false)
    }
}

/// Where a value comes from.
enum Definition<'a> {
    /// A register read before any write, with its value on entry.
    Input(Reg),
    Phi(&'a Phi),
    Inst(&'a Inst, Reg),
}

/// The uniformity of every value in `f`.
pub fn uniformity(f: &Function) -> Uniformity {
    let mut count = 0usize;
    let mut note = |value: Value| count = count.max(value.0 as usize + 1);
    for (_, value) in &f.inputs {
        note(*value);
    }
    for block in &f.blocks {
        for phi in &block.phis {
            note(phi.value);
            for &arg in &phi.args {
                note(arg);
            }
        }
        for inst in &block.insts {
            for &(_, value) in inst
                .reads
                .iter()
                .chain(&inst.exec_mask)
                .chain(&inst.preserved)
                .chain(&inst.writes)
            {
                note(value);
            }
        }
    }
    let mut defs: Vec<Option<Definition<'_>>> = (0..count).map(|_| None).collect();
    for (reg, value) in &f.inputs {
        defs[value.0 as usize] = Some(Definition::Input(*reg));
    }
    for block in &f.blocks {
        for phi in &block.phis {
            defs[phi.value.0 as usize] = Some(Definition::Phi(phi));
        }
        for inst in &block.insts {
            for &(reg, value) in &inst.writes {
                defs[value.0 as usize] = Some(Definition::Inst(inst, reg));
            }
        }
    }

    let mut uniform = vec![false; count];
    let mut changed = true;
    while changed {
        changed = false;
        for value in 0..count {
            if uniform[value] {
                continue;
            }
            let now = match &defs[value] {
                None => false,
                Some(Definition::Input(reg)) => reg_is_uniform(*reg),
                Some(Definition::Phi(phi)) => phi_is_uniform(phi, &uniform),
                Some(Definition::Inst(inst, reg)) => inst_is_uniform(inst, *reg, &uniform),
            };
            if now {
                uniform[value] = true;
                changed = true;
            }
        }
    }
    Uniformity { uniform }
}

/// A phi is uniform when every argument that is not the phi itself is; VCC and EXEC are lane
/// masks whatever their arguments are. A self-argument is a loop-carried value the phi already
/// describes, so it does not make the phi per-lane on its own.
fn phi_is_uniform(phi: &Phi, uniform: &[bool]) -> bool {
    !is_lane_mask(phi.reg)
        && !phi.args.is_empty()
        && phi
            .args
            .iter()
            .all(|&arg| arg == phi.value || uniform[arg.0 as usize])
}

/// A result is uniform when every operand read is, unless the instruction produces a lane mask:
/// a write to VCC or EXEC, a mask written to an SGPR, or a mask operation's SCC is per-lane
/// whatever its inputs.
fn inst_is_uniform(inst: &Inst, reg: Reg, uniform: &[bool]) -> bool {
    if is_lane_mask(reg) || writes_lane_mask(inst, reg) || lane_dependent(inst) {
        return false;
    }
    inst.reads
        .iter()
        .all(|&(_, value)| uniform[value.0 as usize])
}

/// Instructions whose result differs per lane whatever their operands are, plus the cross-lane
/// forms the whole-wave pass (C6) will need:
///
/// * `v_mbcnt_lo/hi_u32_b32` count the bits below the lane in the mask they are given, so their
///   result is the lane index plus the addend;
/// * `v_interp_*` read the lane's interpolation parameters, which the decoded fields do not
///   name (`v_interp_mov_f32` reads only M0 and a parameter selector);
/// * `v_writelane_b32` writes one lane of a VGPR and leaves the others;
/// * the DPP8/DPP16 forms permute across lanes. A permutation of uniform values would still be
///   uniform, but the wave-splitting pass cannot know the lanes it sees are the whole wave, so
///   this is deliberately conservative.
fn lane_dependent(inst: &Inst) -> bool {
    matches!(
        inst.instr.encoding,
        Encoding::Vop1VopDpp8
            | Encoding::Vop1VopDpp16
            | Encoding::Vop2VopDpp8
            | Encoding::Vop2VopDpp16
    ) || matches!(
        inst.name(),
        "v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32" | "v_writelane_b32"
    ) || inst.name().starts_with("v_interp_")
}

/// An entry value in a scalar register is wave-wide; VCC and EXEC are lane masks, and an entry
/// VGPR is per-lane until something makes it uniform. A value the program computes is judged by
/// [`inst_is_uniform`] instead.
fn reg_is_uniform(reg: Reg) -> bool {
    match reg {
        Reg::S(code) => matches!(code, 0..=105 | 108..=124),
        Reg::Scc => true,
        Reg::V(_) => false,
    }
}

/// VCC (106/107) and EXEC (126/127) are lane masks: every dword of them is per-lane.
fn is_lane_mask(reg: Reg) -> bool {
    matches!(reg, Reg::S(106 | 107 | 126 | 127))
}

/// Whether the instruction writes a lane mask into `reg`: the SGPR pair a `v_cmp*` forms, the
/// old EXEC a `*_saveexec*` leaves in its SDST, and the SCC such a saveexec writes. Their
/// readers observe more than one lane, so the analysis calls them per-lane.
fn writes_lane_mask(inst: &Inst, reg: Reg) -> bool {
    match reg {
        Reg::S(_) => inst.name().starts_with("v_cmp") || inst.name().contains("saveexec"),
        Reg::Scc => inst.name().contains("saveexec"),
        Reg::V(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generated::{Encoding, Opcode};
    use crate::ir;
    use crate::isa::{Instr, decode_program, encode};

    fn built(opcode: Opcode, fields: &[(&str, u32)]) -> Instr {
        let mut instr = Instr::canonical(opcode);
        for (name, value) in fields {
            assert!(instr.fields.set(name, *value), "no field {name}");
        }
        instr
    }

    fn function(instrs: &[Instr]) -> Function {
        let mut code = Vec::new();
        for instr in instrs {
            code.extend(encode(instr));
        }
        let program =
            decode_program(&code).unwrap_or_else(|error| panic!("the program decodes: {error}"));
        ir::build(&program, true, 256).unwrap_or_else(|error| panic!("the program builds: {error}"))
    }

    fn input(f: &Function, reg: Reg) -> Value {
        f.inputs
            .iter()
            .find(|(r, _)| *r == reg)
            .map(|(_, value)| *value)
            .unwrap_or_else(|| panic!("no input {reg:?}"))
    }

    #[test]
    fn scalar_results_are_uniform() {
        let f = function(&[
            built(Opcode::SMovB32, &[("SDST", 0), ("SSRC0", 133)]),
            built(Opcode::SAddU32, &[("SDST", 1), ("SSRC0", 0), ("SSRC1", 0)]),
            built(Opcode::VMovB32, &[("VDST", 0), ("SRC0", 1)]), // v0 = s1
            built(Opcode::VAddF32, &[("VDST", 1), ("SRC0", 256), ("VSRC1", 0)]), // v1 = v0 + v0
            Instr::canonical(Opcode::SEndpgm),
        ]);
        let u = uniformity(&f);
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
        let per_lane = function(&[
            built(Opcode::VMovB32, &[("VDST", 0), ("SRC0", 256)]),
            Instr::canonical(Opcode::SEndpgm),
        ]);
        let u = uniformity(&per_lane);
        assert!(!u.is_uniform(input(&per_lane, Reg::V(0))));
        assert!(!u.is_uniform(per_lane.blocks[0].insts[0].write(Reg::V(0)).expect("v0")));
    }

    #[test]
    fn lane_ids_are_not_uniform() {
        // The lane index from EXEC: its mask operand is per-lane already.
        let from_mask = function(&[
            built(
                Opcode::VMbcntLoU32B32,
                &[("VDST", 0), ("SRC0", 126), ("SRC1", 257)],
            ),
            Instr::canonical(Opcode::SEndpgm),
        ]);
        let u = uniformity(&from_mask);
        assert!(
            !u.is_uniform(input(&from_mask, Reg::S(126))),
            "EXEC is a lane mask"
        );
        assert!(!u.is_uniform(from_mask.blocks[0].insts[0].write(Reg::V(0)).expect("v0")));

        // The same lane index over an all-ones constant and a uniform addend: every operand is
        // uniform, and the opcode is what makes the result per-lane.
        let from_constant = function(&[
            built(Opcode::VMovB32, &[("VDST", 1), ("SRC0", 3)]), // v1 = s3
            built(
                Opcode::VMbcntLoU32B32,
                &[("VDST", 0), ("SRC0", 193), ("SRC1", 257)], // v0 = mbcnt(-1, v1)
            ),
            Instr::canonical(Opcode::SEndpgm),
        ]);
        let u = uniformity(&from_constant);
        let insts = &from_constant.blocks[0].insts;
        assert!(u.is_uniform(insts[0].write(Reg::V(1)).expect("v1")));
        assert!(
            !u.is_uniform(insts[1].write(Reg::V(0)).expect("v0")),
            "the lane index is per-lane even when every operand is uniform"
        );

        // An interpolator names no per-lane source at all (M0 only) and is still per-lane.
        let interp = function(&[
            built(
                Opcode::VInterpMovF32,
                &[("VDST", 0), ("VSRC", 0), ("ATTR", 0), ("ATTRCHAN", 0)],
            ),
            Instr::canonical(Opcode::SEndpgm),
        ]);
        let u = uniformity(&interp);
        assert!(!u.is_uniform(interp.blocks[0].insts[0].write(Reg::V(0)).expect("v0")));
    }

    #[test]
    fn a_saveexec_destination_is_per_lane() {
        // `s_and_saveexec_b32 s8, s16` leaves the old EXEC in s8: a lane mask, not a scalar,
        // even though s16 is a uniform root constant.
        let f = function(&[
            built(Opcode::SAndSaveexecB32, &[("SDST", 8), ("SSRC0", 16)]),
            Instr::canonical(Opcode::SEndpgm),
        ]);
        let u = uniformity(&f);
        let saved = f.blocks[0].insts[0].write(Reg::S(8)).expect("s8");
        assert!(
            !u.is_uniform(saved),
            "a saveexec destination is a lane mask"
        );
    }

    #[test]
    fn a_vop3_compare_sgpr_result_is_per_lane() {
        // The VOP3 form writes the compare's mask to an SGPR pair (s8 and s9 in wave64),
        // whatever its operands are.
        let mut compare = Instr::new(Opcode::VCmpEqU32, Encoding::Vop3);
        for (name, value) in [("VDST", 8), ("SRC0", 0), ("SRC1", 1)] {
            assert!(compare.fields.set(name, value), "no field {name}");
        }
        let f = function(&[compare, Instr::canonical(Opcode::SEndpgm)]);
        let u = uniformity(&f);
        let inst = &f.blocks[0].insts[0];
        assert!(
            !u.is_uniform(inst.write(Reg::S(8)).expect("s8")),
            "a VOP3 compare's low mask dword is per-lane"
        );
        assert!(
            !u.is_uniform(inst.write(Reg::S(9)).expect("s9")),
            "a VOP3 compare's high mask dword is per-lane"
        );
    }

    #[test]
    fn scc_from_a_mask_op_is_per_lane() {
        // The SCC of a saveexec is the operation's "any lane set", a whole-wave observation.
        let f = function(&[
            built(Opcode::SAndSaveexecB32, &[("SDST", 8), ("SSRC0", 16)]),
            Instr::canonical(Opcode::SEndpgm),
        ]);
        let u = uniformity(&f);
        let scc = f.blocks[0].insts[0].write(Reg::Scc).expect("scc");
        assert!(!u.is_uniform(scc), "a saveexec's SCC is a lane mask");
    }

    #[test]
    fn an_add_of_a_saveexec_destination_is_per_lane() {
        // Anything computed from the saved mask is per-lane too, its SCC included.
        let f = function(&[
            built(Opcode::SAndSaveexecB32, &[("SDST", 8), ("SSRC0", 16)]),
            built(
                Opcode::SAddU32,
                &[("SDST", 10), ("SSRC0", 8), ("SSRC1", 16)],
            ),
            Instr::canonical(Opcode::SEndpgm),
        ]);
        let u = uniformity(&f);
        let inst = &f.blocks[0].insts[1];
        assert!(
            !u.is_uniform(inst.write(Reg::S(10)).expect("s10")),
            "an add of a saved mask is per-lane"
        );
        assert!(
            !u.is_uniform(inst.write(Reg::Scc).expect("scc")),
            "the add's SCC, computed from a saved mask, is per-lane"
        );
    }

    #[test]
    fn a_plain_root_constant_add_stays_uniform() {
        // Stage one's case: a scalar add of two root constants, with no mask in sight.
        let f = function(&[
            built(Opcode::SAddU32, &[("SDST", 0), ("SSRC0", 1), ("SSRC1", 2)]),
            Instr::canonical(Opcode::SEndpgm),
        ]);
        let u = uniformity(&f);
        let inst = &f.blocks[0].insts[0];
        assert!(
            u.is_uniform(inst.write(Reg::S(0)).expect("s0")),
            "a root-constant add is uniform"
        );
        assert!(
            u.is_uniform(inst.write(Reg::Scc).expect("scc")),
            "the add's SCC is uniform"
        );
    }
}
