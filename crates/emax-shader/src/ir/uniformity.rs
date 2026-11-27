//! Which SSA values hold the same content on every lane.
//!
//! A value written to a scalar register (an SGPR, a trap temporary, M0, SCC) is uniform. So is a
//! value computed only from uniform values: an instruction whose operand reads are all uniform
//! produces the same result in every lane, whatever lanes EXEC masks off, because the lanes it
//! leaves alone keep a value that was uniform too. Two things are deliberately not operand
//! reads: the EXEC mask the instruction is executed under ([`Inst::exec_mask`]) and the
//! destination dwords masked lanes keep ([`Inst::preserved`]) — neither changes the result.
//!
//! VCC and EXEC are lane masks, not scalars: a value computed from one is per-lane (a compare's
//! mask, a lane index). The analysis is conservative: it may call a uniform value per-lane, never
//! the reverse.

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
                Some(Definition::Phi(phi)) => {
                    reg_is_uniform(phi.reg)
                        || !phi.args.is_empty()
                            && phi
                                .args
                                .iter()
                                .all(|&arg| arg == phi.value || uniform[arg.0 as usize])
                }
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

/// A value written into a VGPR is uniform when every operand it is computed from is; a write to
/// a lane mask (VCC, EXEC) is not uniform whatever its inputs.
fn inst_is_uniform(inst: &Inst, reg: Reg, uniform: &[bool]) -> bool {
    if reg_is_uniform(reg) {
        return true;
    }
    if !matches!(reg, Reg::V(_)) {
        return false;
    }
    inst.reads
        .iter()
        .all(|&(_, value)| uniform[value.0 as usize])
}

/// Scalar registers are wave-wide; VCC and EXEC are lane masks, and a VGPR is per-lane until
/// something makes it uniform.
fn reg_is_uniform(reg: Reg) -> bool {
    match reg {
        Reg::S(code) => matches!(code, 0..=105 | 108..=124),
        Reg::Scc => true,
        Reg::V(_) => false,
    }
}
