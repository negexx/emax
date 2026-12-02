//! The counted uniform loop: `bound = raw_count & 63`, an induction variable from zero to that
//! bound, and one accumulator add per iteration.
//!
//! The shape is the canonical four blocks: the preheader computes the six-bit bound and the two
//! initial values, the header compares the induction against the bound and leaves for the exit
//! on a true equality, the body updates both loop-carried values once and jumps back, and the
//! exit ends the program with plain `v_mov_b32` and window-1 `global_store_dword`. The bound and
//! step stay invariant, so the preheader's `s_and_b32` value is used directly and only the two
//! loop-carried values become DXIL phis.
//!
//! Everything the loop emits is the existing straight-line lowering: the scalar ALU, the
//! equality, the `i32` phi writer and the raw-window stores. What this module adds is the proof
//! and the block structure. The proof is the security boundary, so it validates the decoded
//! operands, the CFG edges, the SSA definitions and the phi arguments together before anything
//! is emitted:
//!
//! - exactly four blocks in dword-PC order: the entry preheader, the header, the body and the
//!   exit, with the preheader jumping to the header, the header branching true to the exit and
//!   false to the body, the body jumping back to the header, and the exit ending the program;
//! - the header's two predecessors are the preheader and the body, and the body and exit each
//!   have only the header, so no extra edge can reach the loop;
//! - the preheader is exactly `s_and_b32 bound, raw_count, 63`, `s_mov_b32 i, 0` and
//!   `s_mov_b32 acc, seed`; the header exactly `s_cmp_eq_u32 i, bound` and `s_cbranch_scc1 exit`;
//!   the body exactly the accumulator add, the induction add and `s_branch header`;
//! - `raw_count`, `seed` and `step` are three distinct user SGPR live-ins read at exactly those
//!   operands, `bound`, `i` and `acc` are three distinct ordinary SGPRs disjoint from them, and
//!   the header phi for each loop-carried register takes the preheader definition on the
//!   preheader edge and the body definition on the body edge;
//! - the exit is `v_mov_b32`, `global_store_dword` and a final `s_endpgm` only, and it reads the
//!   loop-carried values through the header phis;
//! - no instruction writes EXEC or VCC, and no live-in other than the three user SGPRs is used
//!   as an operand. Implicit full-EXEC reads on the exit's vector instructions are bookkeeping
//!   the projection drops.
//!
//! A well-formed loop outside the shape is [`ShaderError::Unsupported`] at the instruction that
//! leaves it; an IR state the shape cannot produce (a target past the function, a phi with the
//! wrong arity) is [`ShaderError::Malformed`]. Neither emits anything.

use std::collections::HashMap;

use crate::dxil::bitcode::Term;
use crate::error::ShaderError;
use crate::ir::{self, Exit, Reg};
use crate::isa::Operand;

use super::{
    dominate_inputs, lower_checked, lower_compare, plain_operands, source, unsupported,
    unsupported_at,
};
use crate::lower::{ComputeInterface, Kind, Lowerer, Typed};

/// The proved counted loop, by IR block index and SSA value.
struct CountedLoop {
    header: usize,
    body: usize,
    exit: usize,
    /// The header's phi for the induction variable.
    induction: ir::Value,
    /// The header's phi for the accumulator.
    accumulator: ir::Value,
    /// The preheader's `s_mov_b32 i, 0` and `s_mov_b32 acc, seed` definitions.
    induction_init: ir::Value,
    accumulator_init: ir::Value,
    /// The body's updated `i` and `acc` definitions.
    induction_next: ir::Value,
    accumulator_next: ir::Value,
}

/// Lowers a loop candidate that starts with the preheader, header and body of the counted
/// shape. The parent finalizes the returned lowerer with [`Lowerer::finish`].
pub(super) fn build(
    function: &ir::Function,
    iface: &ComputeInterface,
) -> Result<Lowerer, ShaderError> {
    let shape = prove(function, iface)?;
    let mut lowerer = Lowerer::new(iface);
    lowerer.inputs = function
        .inputs
        .iter()
        .map(|&(reg, value)| (value, reg))
        .collect();
    dominate_inputs(&mut lowerer, function, false)?;

    // The preheader: every root input is materialized before it, and its branch is the only way
    // into the header.
    let entry = lowerer.block;
    let preheader = &function.blocks[0];
    for inst in &preheader.insts {
        lower_checked(&mut lowerer, inst)?;
    }
    let induction_init = value(&lowerer, shape.induction_init, &preheader.insts[1])?;
    let induction_init = lowerer.as_kind(induction_init, Kind::I32)?;
    let accumulator_init = value(&lowerer, shape.accumulator_init, &preheader.insts[2])?;
    let accumulator_init = lowerer.as_kind(accumulator_init, Kind::I32)?;

    let header_dx = lowerer.m.new_block();
    let body_dx = lowerer.m.new_block();
    let exit_dx = lowerer.m.new_block();
    lowerer.m.terminate(entry, Term::Br(header_dx))?;

    // The header: bind the two loop-carried phis before lowering the equality that reads them.
    lowerer.block = header_dx;
    let induction_phi = lowerer.m.phi(header_dx, lowerer.types.i32)?;
    lowerer.values.insert(
        shape.induction,
        Typed {
            v: induction_phi,
            kind: Kind::I32,
        },
    );
    let accumulator_phi = lowerer.m.phi(header_dx, lowerer.types.i32)?;
    lowerer.values.insert(
        shape.accumulator,
        Typed {
            v: accumulator_phi,
            kind: Kind::I32,
        },
    );
    let compare = &function.blocks[shape.header].insts[0];
    let condition = lower_compare(&mut lowerer, compare)?;
    // A true equality targets the exit; the false fall-through is the body.
    lowerer
        .m
        .terminate(header_dx, Term::CondBr(condition, exit_dx, body_dx))?;

    // The body: resolve both updated values on the back edge before terminating.
    lowerer.block = body_dx;
    let body = &function.blocks[shape.body];
    lower_checked(&mut lowerer, &body.insts[0])?;
    let accumulator_next = value(&lowerer, shape.accumulator_next, &body.insts[0])?;
    let accumulator_next = lowerer.as_kind(accumulator_next, Kind::I32)?;
    lower_checked(&mut lowerer, &body.insts[1])?;
    let induction_next = value(&lowerer, shape.induction_next, &body.insts[1])?;
    let induction_next = lowerer.as_kind(induction_next, Kind::I32)?;
    lowerer.m.terminate(body_dx, Term::Br(header_dx))?;
    lowerer.m.set_phi(
        induction_phi,
        vec![(induction_init, entry), (induction_next, body_dx)],
    )?;
    lowerer.m.set_phi(
        accumulator_phi,
        vec![(accumulator_init, entry), (accumulator_next, body_dx)],
    )?;

    // The exit: plain moves and window-1 stores reading the header phis. The final `s_endpgm`
    // is the module end; `finish` writes the return.
    lowerer.block = exit_dx;
    for inst in &function.blocks[shape.exit].insts {
        lower_checked(&mut lowerer, inst)?;
    }
    Ok(lowerer)
}

/// The value `value` as it was lowered, or the refusal at `inst` when nothing defined it.
fn value(lowerer: &Lowerer, value: ir::Value, inst: &ir::Inst) -> Result<Typed, ShaderError> {
    lowerer
        .values
        .get(&value)
        .copied()
        .ok_or_else(|| unsupported(inst))
}

/// Proves the complete shape before any DXIL exists.
fn prove(function: &ir::Function, iface: &ComputeInterface) -> Result<CountedLoop, ShaderError> {
    let Some(entry) = function.blocks.first() else {
        return Err(ShaderError::Malformed {
            pc: 0,
            what: "a function without a block",
        });
    };
    let Some(first) = entry.insts.first() else {
        return Err(ShaderError::Malformed {
            pc: entry.pc,
            what: "an entry block without instructions",
        });
    };
    // The path is a `[1, 1, 1]` group: one lane, so the per-lane projection is the program.
    if iface.threads != [1, 1, 1] {
        return Err(unsupported(first));
    }

    // The four blocks in dword-PC order: preheader, header, body, exit.
    let Some(entry_last) = entry.insts.last() else {
        return Err(ShaderError::Malformed {
            pc: entry.pc,
            what: "an entry block without instructions",
        });
    };
    let Exit::Jump(header) = entry.exit else {
        return Err(unsupported(entry_last));
    };
    if header == 0 || header >= function.blocks.len() {
        return Err(ShaderError::Malformed {
            pc: entry_last.pc,
            what: "a branch target past the function",
        });
    }
    let header_block = &function.blocks[header];
    let Some(branch) = header_block.insts.last() else {
        return Err(ShaderError::Malformed {
            pc: header_block.pc,
            what: "a header without instructions",
        });
    };
    // A true equality targets the exit; the other polarity would leave after the first failure.
    if branch.name() != "s_cbranch_scc1" {
        return Err(unsupported(branch));
    }
    let Exit::Branch {
        taken: exit,
        not_taken: body,
    } = header_block.exit
    else {
        return Err(unsupported(branch));
    };
    if exit == body {
        return Err(ShaderError::Malformed {
            pc: branch.pc,
            what: "a conditional branch whose two ways are one block",
        });
    }
    if exit >= function.blocks.len() || body >= function.blocks.len() {
        return Err(ShaderError::Malformed {
            pc: branch.pc,
            what: "a conditional branch target past the function",
        });
    }
    if exit == 0 || body == 0 || exit == header || body == header {
        return Err(unsupported(branch));
    }
    if function.blocks.len() != 4 {
        let expected = [0, header, body, exit];
        let extra = (0..function.blocks.len()).find(|block| !expected.contains(block));
        return Err(match extra {
            Some(extra) => unsupported_at(&function.blocks[extra]),
            None => unsupported(branch),
        });
    }
    let body_block = &function.blocks[body];
    let exit_block = &function.blocks[exit];
    if !(entry.pc < header_block.pc
        && header_block.pc < body_block.pc
        && body_block.pc < exit_block.pc)
    {
        return Err(unsupported(branch));
    }
    if body_block.exit != Exit::Jump(header) {
        return Err(unsupported_at(body_block));
    }
    if !matches!(exit_block.exit, Exit::End) {
        return Err(unsupported_at(exit_block));
    }
    // The header is entered only by the preheader and the back edge; the body and exit only by
    // the header. With four blocks this leaves no extra edge into the loop.
    if header_block.preds.len() != 2
        || !header_block.preds.contains(&0)
        || !header_block.preds.contains(&body)
    {
        return Err(unsupported_at(header_block));
    }
    if body_block.preds != [header] {
        return Err(unsupported_at(body_block));
    }
    if exit_block.preds != [header] {
        return Err(unsupported_at(exit_block));
    }

    // The preheader: exactly the bound, the induction and the accumulator initialization.
    const PREHEADER: [&str; 3] = ["s_and_b32", "s_mov_b32", "s_mov_b32"];
    for (index, inst) in entry.insts.iter().enumerate() {
        match PREHEADER.get(index) {
            Some(&name) if inst.name() == name => {}
            _ => return Err(unsupported(inst)),
        }
    }
    if entry.insts.len() != 3 {
        return Err(unsupported_at(entry));
    }
    let bound_reg = destination(&entry.insts[0])?;
    let induction_reg = destination(&entry.insts[1])?;
    let accumulator_reg = destination(&entry.insts[2])?;
    if bound_reg == induction_reg {
        return Err(unsupported(&entry.insts[1]));
    }
    if bound_reg == accumulator_reg || induction_reg == accumulator_reg {
        return Err(unsupported(&entry.insts[2]));
    }

    let raw_reg = match source(&entry.insts[0], "SSRC0")? {
        Operand::Sgpr(code) => code,
        _ => return Err(unsupported(&entry.insts[0])),
    };
    if constant(source(&entry.insts[0], "SSRC1")?) != Some(63) {
        return Err(unsupported(&entry.insts[0]));
    }
    if constant(source(&entry.insts[1], "SSRC0")?) != Some(0) {
        return Err(unsupported(&entry.insts[1]));
    }
    let seed_reg = match source(&entry.insts[2], "SSRC0")? {
        Operand::Sgpr(code) => code,
        _ => return Err(unsupported(&entry.insts[2])),
    };
    if raw_reg == seed_reg {
        return Err(unsupported(&entry.insts[2]));
    }
    for (reg, inst) in [
        (bound_reg, &entry.insts[0]),
        (induction_reg, &entry.insts[1]),
        (accumulator_reg, &entry.insts[2]),
    ] {
        if reg == raw_reg || reg == seed_reg {
            return Err(unsupported(inst));
        }
    }

    // The header: exactly the equality and the branch, with the branch reading its SCC.
    if header_block.insts.len() < 2 {
        return Err(unsupported(branch));
    }
    if header_block.insts.len() > 2 {
        return Err(unsupported(&header_block.insts[1]));
    }
    let compare = &header_block.insts[0];
    if compare.name() != "s_cmp_eq_u32" {
        return Err(unsupported(compare));
    }
    let Some(scc) = compare.write(Reg::Scc) else {
        return Err(unsupported(compare));
    };
    if branch.read(Reg::Scc) != Some(scc) {
        return Err(unsupported(branch));
    }
    if source(compare, "SSRC0")? != Operand::Sgpr(induction_reg)
        || source(compare, "SSRC1")? != Operand::Sgpr(bound_reg)
    {
        return Err(unsupported(compare));
    }

    // The body: exactly the two adds and the back edge.
    const BODY: [&str; 3] = ["s_add_u32", "s_add_u32", "s_branch"];
    for (index, inst) in body_block.insts.iter().enumerate() {
        match BODY.get(index) {
            Some(&name) if inst.name() == name => {}
            _ => return Err(unsupported(inst)),
        }
    }
    if body_block.insts.len() != 3 {
        return Err(unsupported_at(body_block));
    }
    let accumulator_add = &body_block.insts[0];
    let induction_add = &body_block.insts[1];
    if destination(accumulator_add)? != accumulator_reg
        || source(accumulator_add, "SSRC0")? != Operand::Sgpr(accumulator_reg)
    {
        return Err(unsupported(accumulator_add));
    }
    let step_reg = match source(accumulator_add, "SSRC1")? {
        Operand::Sgpr(code) => code,
        _ => return Err(unsupported(accumulator_add)),
    };
    if [raw_reg, seed_reg, bound_reg, induction_reg, accumulator_reg].contains(&step_reg) {
        return Err(unsupported(accumulator_add));
    }
    if destination(induction_add)? != induction_reg
        || source(induction_add, "SSRC0")? != Operand::Sgpr(induction_reg)
        || constant(source(induction_add, "SSRC1")?) != Some(1)
    {
        return Err(unsupported(induction_add));
    }

    // The three live-ins are distinct `s0..` dwords within the interface's user SGPRs.
    let inputs: HashMap<Reg, ir::Value> = function.inputs.iter().copied().collect();
    let user_input = |reg: u8, inst: &ir::Inst| -> Result<ir::Value, ShaderError> {
        if reg >= iface.user_sgprs {
            return Err(unsupported(inst));
        }
        inputs
            .get(&Reg::S(reg))
            .copied()
            .ok_or_else(|| unsupported(inst))
    };
    let raw = user_input(raw_reg, &entry.insts[0])?;
    let seed = user_input(seed_reg, &entry.insts[2])?;
    let step = user_input(step_reg, accumulator_add)?;
    if entry.insts[0].read(Reg::S(raw_reg)) != Some(raw)
        || entry.insts[2].read(Reg::S(seed_reg)) != Some(seed)
        || accumulator_add.read(Reg::S(step_reg)) != Some(step)
    {
        return Err(unsupported(accumulator_add));
    }

    // The loop-carried definitions, and the header phis that merge them on the two edges.
    let bound = entry.insts[0]
        .write(Reg::S(bound_reg))
        .ok_or_else(|| unsupported(&entry.insts[0]))?;
    let induction_init = entry.insts[1]
        .write(Reg::S(induction_reg))
        .ok_or_else(|| unsupported(&entry.insts[1]))?;
    let accumulator_init = entry.insts[2]
        .write(Reg::S(accumulator_reg))
        .ok_or_else(|| unsupported(&entry.insts[2]))?;
    let accumulator_next = accumulator_add
        .write(Reg::S(accumulator_reg))
        .ok_or_else(|| unsupported(accumulator_add))?;
    let induction_next = induction_add
        .write(Reg::S(induction_reg))
        .ok_or_else(|| unsupported(induction_add))?;

    let mut induction_phi = None;
    let mut accumulator_phi = None;
    for phi in &header_block.phis {
        if phi.reg == Reg::S(induction_reg) {
            induction_phi = Some(phi);
        } else if phi.reg == Reg::S(accumulator_reg) {
            accumulator_phi = Some(phi);
        }
    }
    let (Some(induction_phi), Some(accumulator_phi)) = (induction_phi, accumulator_phi) else {
        return Err(unsupported(compare));
    };
    if induction_phi.args.len() != 2 || accumulator_phi.args.len() != 2 {
        return Err(ShaderError::Malformed {
            pc: header_block.pc,
            what: "a loop phi with fewer incoming values than predecessors",
        });
    }
    // A phi for any other register is only the masked-lane background of an exit write; the
    // projected program never reads it. A phi something reads as an operand has no projection.
    for phi in &header_block.phis {
        if phi.value == induction_phi.value || phi.value == accumulator_phi.value {
            continue;
        }
        if let Some(inst) = operand_use(function, phi.value) {
            return Err(unsupported(inst));
        }
    }

    let Some(pre_position) = header_block.preds.iter().position(|&pred| pred == 0) else {
        return Err(ShaderError::Malformed {
            pc: header_block.pc,
            what: "a counted-loop header without the preheader as predecessor",
        });
    };
    let Some(body_position) = header_block.preds.iter().position(|&pred| pred == body) else {
        return Err(ShaderError::Malformed {
            pc: header_block.pc,
            what: "a counted-loop header without the body as predecessor",
        });
    };
    if induction_phi.args.get(pre_position).copied() != Some(induction_init)
        || induction_phi.args.get(body_position).copied() != Some(induction_next)
    {
        return Err(ShaderError::Malformed {
            pc: header_block.pc,
            what: "an induction phi whose incoming values are not the preheader and body definitions",
        });
    }
    if accumulator_phi.args.get(pre_position).copied() != Some(accumulator_init)
        || accumulator_phi.args.get(body_position).copied() != Some(accumulator_next)
    {
        return Err(ShaderError::Malformed {
            pc: header_block.pc,
            what: "an accumulator phi whose incoming values are not the preheader and body definitions",
        });
    }
    if compare.read(Reg::S(induction_reg)) != Some(induction_phi.value)
        || compare.read(Reg::S(bound_reg)) != Some(bound)
    {
        return Err(unsupported(compare));
    }
    if accumulator_add.read(Reg::S(accumulator_reg)) != Some(accumulator_phi.value) {
        return Err(unsupported(accumulator_add));
    }
    if induction_add.read(Reg::S(induction_reg)) != Some(induction_phi.value) {
        return Err(unsupported(induction_add));
    }

    // The exit: plain moves and raw-window stores only, then `s_endpgm`.
    if !exit_block.phis.is_empty() {
        return Err(ShaderError::Malformed {
            pc: exit_block.pc,
            what: "a phi in the exit of a counted loop",
        });
    }
    let Some(end) = exit_block.insts.last() else {
        return Err(ShaderError::Malformed {
            pc: exit_block.pc,
            what: "an exit without instructions",
        });
    };
    if end.name() != "s_endpgm" {
        return Err(unsupported(end));
    }
    for inst in &exit_block.insts[..exit_block.insts.len() - 1] {
        match inst.name() {
            "v_mov_b32" => plain_operands(inst)?,
            "global_store_dword" => {}
            _ => return Err(unsupported(inst)),
        }
    }
    for inst in &exit_block.insts {
        for &(reg, read) in &inst.reads {
            let expected = match reg {
                Reg::S(code) if code == induction_reg => Some(induction_phi.value),
                Reg::S(code) if code == accumulator_reg => Some(accumulator_phi.value),
                Reg::S(code) if code == bound_reg => Some(bound),
                Reg::S(code) if code == raw_reg => Some(raw),
                Reg::S(code) if code == seed_reg => Some(seed),
                Reg::S(code) if code == step_reg => Some(step),
                _ => None,
            };
            if expected.is_some_and(|expected| expected != read) {
                return Err(ShaderError::Malformed {
                    pc: inst.pc,
                    what: "an exit read of a value the header does not carry",
                });
            }
        }
    }

    // Every other live-in is masked-lane bookkeeping on the exit: the old content of an exit
    // VGPR write, or the implicit full EXEC of an exit vector instruction. Nothing may read one
    // as an operand, and nothing outside the exit may name one.
    for &(reg, value) in &function.inputs {
        let counted = matches!(
            reg,
            Reg::S(code)
                if code < iface.user_sgprs
                    && (code == raw_reg || code == seed_reg || code == step_reg)
        );
        if counted {
            continue;
        }
        if let Some(inst) = operand_use(function, value) {
            return Err(unsupported(inst));
        }
        if let Some(inst) = bookkeeping_use(function, value, exit) {
            return Err(unsupported(inst));
        }
    }

    // No instruction writes EXEC or VCC; the only SCC read is the branch's.
    for (index, block) in function.blocks.iter().enumerate() {
        for inst in &block.insts {
            for &(reg, _) in &inst.reads {
                if matches!(reg, Reg::S(code) if code >= 106) {
                    return Err(unsupported(inst));
                }
                if reg == Reg::Scc && !(index == header && inst.pc == branch.pc) {
                    return Err(unsupported(inst));
                }
            }
            for &(reg, _) in &inst.writes {
                if matches!(reg, Reg::S(code) if code >= 106) {
                    return Err(unsupported(inst));
                }
            }
            for &(reg, _) in &inst.exec_mask {
                if index != exit || !matches!(reg, Reg::S(126) | Reg::S(127)) {
                    return Err(unsupported(inst));
                }
            }
            for &(reg, _) in &inst.preserved {
                if index != exit || !matches!(reg, Reg::V(_)) {
                    return Err(unsupported(inst));
                }
            }
        }
    }

    Ok(CountedLoop {
        header,
        body,
        exit,
        induction: induction_phi.value,
        accumulator: accumulator_phi.value,
        induction_init,
        accumulator_init,
        induction_next,
        accumulator_next,
    })
}

/// The destination SGPR of a scalar instruction, or the refusal when it is not an ordinary
/// register (`null`, VCC, EXEC, a trap temporary, M0).
fn destination(inst: &ir::Inst) -> Result<u8, ShaderError> {
    match inst.instr.fields.scalar("SDST") {
        Some(Operand::Sgpr(code)) => Ok(code),
        _ => Err(unsupported(inst)),
    }
}

/// The 32-bit value a scalar word operand carries, when it is a constant.
fn constant(operand: Operand) -> Option<u32> {
    match operand {
        Operand::Null => Some(0),
        Operand::Inline(value) => Some(value as u32),
        Operand::Literal(value) => Some(value),
        _ => None,
    }
}

/// The first instruction that reads `value` as an operand.
fn operand_use(function: &ir::Function, value: ir::Value) -> Option<&ir::Inst> {
    for block in &function.blocks {
        for inst in &block.insts {
            if inst.reads.iter().any(|&(_, read)| read == value) {
                return Some(inst);
            }
        }
    }
    None
}

/// The first instruction outside the exit block that names `value` only as an implicit mask or a
/// preserved lane value.
fn bookkeeping_use(function: &ir::Function, value: ir::Value, exit: usize) -> Option<&ir::Inst> {
    for (index, block) in function.blocks.iter().enumerate() {
        for inst in &block.insts {
            if index != exit
                && inst
                    .exec_mask
                    .iter()
                    .chain(&inst.preserved)
                    .any(|&(_, seen)| seen == value)
            {
                return Some(inst);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::dxil::bitcode::{Op, Term, TypeDef, V, for_each_operand, pred};
    use crate::error::{DecodeError, ShaderError};
    use crate::generated::Opcode;
    use crate::ir::{self, Reg};
    use crate::isa::Instr;
    use crate::lower::ComputeInterface;
    use crate::lower::test_support::*;

    const RAW: u32 = 0;
    const SEED: u32 = 1;
    const STEP: u32 = 2;
    const BOUND: u8 = 6;
    const INDUCTION: u8 = 4;
    const ACC: u8 = 7;

    /// One instruction, a branch to a label, or the label itself. Branch offsets are patched
    /// from the assembled dword positions.
    enum Item {
        Inst(Instr),
        Branch(Opcode, &'static str),
        Label(&'static str),
    }

    fn counted_iface() -> ComputeInterface {
        ComputeInterface {
            wave64: false,
            vgprs: 4,
            user_sgprs: 3,
            threads: [1, 1, 1],
        }
    }

    fn cmp_eq(a: u8, b: u8) -> Instr {
        with(
            Opcode::SCmpEqU32,
            &[("SSRC0", u32::from(a)), ("SSRC1", u32::from(b))],
        )
    }

    fn store(offset: u32) -> Instr {
        with(
            Opcode::GlobalStoreDword,
            &[("ADDR", 2), ("DATA", 0), ("SADDR", 125), ("OFFSET", offset)],
        )
    }

    /// The supported shape with registers chosen by the shader: three distinct user SGPRs,
    /// three distinct ordinary SGPRs, and a window-1 address pair in `v[2:3]`.
    fn counted_items() -> Vec<Item> {
        vec![
            Item::Inst(sop2(Opcode::SAndB32, BOUND, RAW, 128 + 63)),
            Item::Inst(mov_s(INDUCTION, 128)),
            Item::Inst(mov_s(ACC, SEED)),
            Item::Label("header"),
            Item::Inst(cmp_eq(INDUCTION, BOUND)),
            Item::Branch(Opcode::SCbranchScc1, "exit"),
            Item::Label("body"),
            Item::Inst(sop2(Opcode::SAddU32, ACC, u32::from(ACC), STEP)),
            Item::Inst(sop2(
                Opcode::SAddU32,
                INDUCTION,
                u32::from(INDUCTION),
                128 + 1,
            )),
            Item::Branch(Opcode::SBranch, "header"),
            Item::Label("exit"),
            Item::Inst(mov_v(2, 128)),
            Item::Inst(mov_v(3, 129)),
            Item::Inst(mov_v(0, u32::from(ACC))),
            Item::Inst(store(0)),
            Item::Inst(mov_v(0, u32::from(INDUCTION))),
            Item::Inst(store(4)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
        ]
    }

    /// Assembles the items, patching every branch from the dword positions of the labels.
    fn assemble(items: &[Item]) -> Vec<Instr> {
        let mut pcs = Vec::with_capacity(items.len());
        let mut labels = HashMap::new();
        let mut pc = 0usize;
        for item in items {
            pcs.push(pc);
            match item {
                Item::Inst(inst) => pc += usize::from(inst.len),
                Item::Branch(..) => pc += 1,
                Item::Label(name) => {
                    labels.insert(*name, pc);
                }
            }
        }
        let mut instrs = Vec::new();
        for (index, item) in items.iter().enumerate() {
            match item {
                Item::Inst(inst) => instrs.push(inst.clone()),
                Item::Branch(opcode, label) => {
                    let target = *labels
                        .get(label)
                        .unwrap_or_else(|| panic!("the `{label}` label"));
                    let delta = target as i64 - (pcs[index] as i64 + 1);
                    let mut inst = Instr::canonical(*opcode);
                    assert!(inst.fields.set("SIMM16", u32::from(delta as i16 as u16)));
                    instrs.push(inst);
                }
                Item::Label(_) => {}
            }
        }
        instrs
    }

    /// The dword PC of the item at `index`.
    fn item_pc(items: &[Item], index: usize) -> usize {
        items[..index]
            .iter()
            .map(|item| match item {
                Item::Inst(inst) => usize::from(inst.len),
                Item::Branch(..) => 1,
                Item::Label(_) => 0,
            })
            .sum()
    }

    /// The index of the `nth` instruction item with mnemonic `name`.
    fn item_index(items: &[Item], name: &str, nth: usize) -> usize {
        items
            .iter()
            .enumerate()
            .filter(|(_, item)| matches!(item, Item::Inst(inst) if inst.opcode.mnemonic() == name))
            .nth(nth)
            .map(|(index, _)| index)
            .unwrap_or_else(|| panic!("the fixture has a `{name}`"))
    }

    /// The index of the `nth` branch item with `opcode`.
    fn branch_index(items: &[Item], opcode: Opcode, nth: usize) -> usize {
        items
            .iter()
            .enumerate()
            .filter(|(_, item)| matches!(item, Item::Branch(branch, _) if *branch == opcode))
            .nth(nth)
            .map(|(index, _)| index)
            .unwrap_or_else(|| panic!("the fixture has a `{}` branch", opcode.mnemonic()))
    }

    /// The index of a label item.
    fn label_index(items: &[Item], name: &str) -> usize {
        items
            .iter()
            .position(|item| matches!(item, Item::Label(label) if *label == name))
            .unwrap_or_else(|| panic!("the fixture has the `{name}` label"))
    }

    fn set_field(items: &mut [Item], at: usize, name: &str, value: u32) {
        let Item::Inst(inst) = &mut items[at] else {
            panic!("the item is an instruction");
        };
        assert!(inst.fields.set(name, value), "no field {name}");
    }

    /// The refusal `try_build` gives; a lowered or delegated program is a test failure.
    fn refusal(function: &ir::Function, iface: &ComputeInterface) -> ShaderError {
        match super::super::try_build(function, iface) {
            Err(error) => error,
            Ok(_) => panic!("the program lowered or delegated, expected a refusal"),
        }
    }

    fn refusal_items(items: &[Item], iface: &ComputeInterface) -> ShaderError {
        refusal(&function(&assemble(items), iface), iface)
    }

    #[test]
    fn counted_loop_uses_two_i32_header_phis_on_real_edges() {
        let iface = counted_iface();
        let function = function(&assemble(&counted_items()), &iface);
        let built = super::super::try_build(&function, &iface)
            .expect("the counted loop lowers")
            .expect("the counted loop is not the C3 path");
        let m = &built.module;
        assert_eq!(m.blocks.len(), 4, "preheader, header, body and exit");
        let Some(Term::Br(header)) = m.blocks[0].term else {
            panic!("the preheader falls through to the header");
        };
        assert_eq!(header, 1, "the header is emitted second");
        assert_eq!(m.blocks[header].phis.len(), 2, "i and acc");
        for &phi in &m.blocks[header].phis {
            assert!(
                matches!(
                    m.types.get(m.insts[phi as usize].ty.0 as usize),
                    Some(TypeDef::Int(32))
                ),
                "a loop-carried value is an i32"
            );
        }
        let Some(Term::CondBr(condition, exit, body)) = m.blocks[header].term else {
            panic!("the header ends in the conditional branch");
        };
        assert_ne!(exit, body, "the true and false ways differ");
        let Some(Term::Br(back)) = m.blocks[body].term else {
            panic!("the body ends in a branch");
        };
        assert_eq!(back, header, "the body branches back to the header");
        let Some(Term::Ret) = m.blocks[exit].term else {
            panic!("the exit ends the program");
        };

        for &phi in &m.blocks[header].phis {
            let Op::Phi(incoming) = &m.insts[phi as usize].op else {
                panic!("a header phi");
            };
            let mut blocks: Vec<usize> = incoming.iter().map(|&(_, block)| block).collect();
            blocks.sort_unstable();
            assert_eq!(
                blocks,
                vec![0, body],
                "each phi pairs the preheader and body edges"
            );
        }

        let V::Inst(compare) = condition else {
            panic!("the branch condition is the lowered equality");
        };
        assert!(
            matches!(m.insts[compare as usize].op, Op::Cmp(pred::EQ, ..)),
            "the header compares for equality"
        );

        for name in [
            "dx.op.createHandleFromBinding",
            "dx.op.cbufferLoadLegacy.i32",
        ] {
            let sites = call_sites(m, name);
            assert_eq!(sites.len(), 1, "one `{name}`");
            assert_eq!(sites[0].0, 0, "`{name}` is materialized in the preheader");
            let index = sites[0].1;
            let position = m.blocks[0]
                .body
                .iter()
                .position(|&i| i == index)
                .expect("the root read is in the preheader body");
            for (block, body) in m.blocks.iter().enumerate() {
                for &i in &body.body {
                    if i == index {
                        continue;
                    }
                    let mut uses = false;
                    for_each_operand(&m.insts[i as usize].op, |v| uses |= v == V::Inst(index));
                    if !uses {
                        continue;
                    }
                    if block == 0 {
                        let use_position = m.blocks[0]
                            .body
                            .iter()
                            .position(|&use_index| use_index == i)
                            .expect("the use is in the preheader body");
                        assert!(
                            use_position > position,
                            "the `{name}` result is read after it is made"
                        );
                    }
                    // Every other block is reached from the entry, so block 0 dominates it.
                }
            }
        }

        let loads = call_sites(m, "dx.op.rawBufferLoad.i32");
        assert!(loads.is_empty(), "the loop performs no loads");
        let stores = call_sites(m, "dx.op.rawBufferStore.i32");
        assert_eq!(stores.len(), 2, "two exit stores");
        for &(block, _) in &stores {
            assert_eq!(block, exit, "memory operations occur only on the exit");
        }
        let phis: Vec<V> = m.blocks[header].phis.iter().map(|&i| V::Inst(i)).collect();
        let mut stored = Vec::new();
        for &(_, index) in &stores {
            let Op::Call(_, args) = &m.insts[index as usize].op else {
                panic!("the raw buffer store call");
            };
            stored.push(args[4]);
        }
        assert!(
            stored.iter().all(|value| phis.contains(value)),
            "the exit stores both loop-carried values"
        );
        assert_ne!(stored[0], stored[1], "acc and i are distinct");
    }

    /// Every `dx.op.<name>` call with the block that holds it, in layout order.
    fn call_sites(m: &crate::dxil::bitcode::Module, name: &str) -> Vec<(usize, u32)> {
        let mut found = Vec::new();
        for (block, body) in m.blocks.iter().enumerate() {
            for &index in body.phis.iter().chain(&body.body) {
                if let Some(Op::Call(f, _)) = m.insts.get(index as usize).map(|inst| &inst.op)
                    && m.funcs[*f as usize].name == name
                {
                    found.push((block, index));
                }
            }
        }
        found
    }

    #[test]
    fn counted_loop_refuses_unproven_control_flow() {
        // An altered mask: `raw_count & 64` is zero for every high-bit input.
        let mut items = counted_items();
        let at = item_index(&items, "s_and_b32", 0);
        set_field(&mut items, at, "SSRC1", 128 + 64);
        assert_eq!(
            refusal_items(&items, &counted_iface()),
            ShaderError::Unsupported {
                pc: item_pc(&items, at),
                mnemonic: "s_and_b32",
            },
            "the bound is `raw_count & 63`"
        );

        // An altered induction increment.
        let mut items = counted_items();
        let at = item_index(&items, "s_add_u32", 1);
        set_field(&mut items, at, "SSRC1", 128 + 2);
        assert_eq!(
            refusal_items(&items, &counted_iface()),
            ShaderError::Unsupported {
                pc: item_pc(&items, at),
                mnemonic: "s_add_u32",
            },
            "the increment advances by one"
        );

        // A body add that updates a register other than the loop-carried one.
        let mut items = counted_items();
        let at = item_index(&items, "s_add_u32", 0);
        set_field(&mut items, at, "SDST", 8);
        assert_eq!(
            refusal_items(&items, &counted_iface()),
            ShaderError::Unsupported {
                pc: item_pc(&items, at),
                mnemonic: "s_add_u32",
            },
            "the accumulator update writes the accumulator"
        );

        // An altered branch polarity: taking the exit when the equality is false would leave
        // the loop after the first iteration.
        let mut items = counted_items();
        let at = branch_index(&items, Opcode::SCbranchScc1, 0);
        items[at] = Item::Branch(Opcode::SCbranchScc0, "exit");
        assert_eq!(
            refusal_items(&items, &counted_iface()),
            ShaderError::Unsupported {
                pc: item_pc(&items, at),
                mnemonic: "s_cbranch_scc0",
            },
            "a true equality targets the exit"
        );

        // A different compare: only `s_cmp_eq_u32` is the recognized producer.
        let mut items = counted_items();
        let at = item_index(&items, "s_cmp_eq_u32", 0);
        items[at] = Item::Inst(with(
            Opcode::SCmpLgU32,
            &[("SSRC0", u32::from(INDUCTION)), ("SSRC1", u32::from(BOUND))],
        ));
        assert_eq!(
            refusal_items(&items, &counted_iface()),
            ShaderError::Unsupported {
                pc: item_pc(&items, at),
                mnemonic: "s_cmp_lg_u32",
            },
            "the equality is the SCC producer the branch reads"
        );

        // The branch reads an SCC that is not the header compare's definition.
        let iface = counted_iface();
        let mut mutated = function(&assemble(&counted_items()), &iface);
        let branch = mutated.blocks[1]
            .insts
            .last_mut()
            .expect("the header branch");
        let scc = branch
            .reads
            .iter_mut()
            .find(|(reg, _)| *reg == Reg::Scc)
            .expect("the branch reads SCC");
        scc.1 = ir::Value(u32::MAX);
        assert_eq!(
            refusal(&mutated, &iface),
            ShaderError::Unsupported {
                pc: item_pc(
                    &counted_items(),
                    branch_index(&counted_items(), Opcode::SCbranchScc1, 0)
                ),
                mnemonic: "s_cbranch_scc1",
            },
            "the branch reads the compare's SCC"
        );

        // An extra edge into the body: `preds` no longer names the header alone. The uniform
        // proof's predecessor rule reports before the counted shape checks it.
        let mut mutated = function(&assemble(&counted_items()), &iface);
        mutated.blocks[2].preds.push(0);
        assert_eq!(
            refusal(&mutated, &iface),
            ShaderError::Malformed {
                pc: mutated.blocks[2].pc,
                what: "predecessors that do not match the branches",
            },
            "the body has exactly the header as predecessor"
        );

        // A memory operation in the body.
        let mut items = counted_items();
        let at = label_index(&items, "body") + 1;
        items.insert(at, Item::Inst(store(0)));
        assert_eq!(
            refusal_items(&items, &counted_iface()),
            ShaderError::Unsupported {
                pc: item_pc(&items, at),
                mnemonic: "global_store_dword",
            },
            "the body has no memory or synchronization effects"
        );

        // A write to EXEC in the preheader.
        let mut items = counted_items();
        let at = label_index(&items, "header");
        items.insert(at, Item::Inst(mov_s(126, 128)));
        assert_eq!(
            refusal_items(&items, &counted_iface()),
            ShaderError::Unsupported {
                pc: item_pc(&items, at),
                mnemonic: "s_mov_b32",
            },
            "the loop never writes EXEC"
        );

        // A write to VCC in the preheader.
        let mut items = counted_items();
        let at = label_index(&items, "header");
        items.insert(at, Item::Inst(sop2(Opcode::SAndB32, 106, RAW, SEED)));
        assert_eq!(
            refusal_items(&items, &counted_iface()),
            ShaderError::Unsupported {
                pc: item_pc(&items, at),
                mnemonic: "s_and_b32",
            },
            "the loop never writes VCC"
        );

        // The path supports one dispatched `[1, 1, 1]` group.
        let mut iface = counted_iface();
        iface.threads = [2, 1, 1];
        assert_eq!(
            refusal_items(&counted_items(), &iface),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "s_and_b32",
            },
            "a multi-invocation group is outside the counted shape"
        );

        // A branch the decoder cannot place keeps its decode error.
        let mut items = counted_items();
        let at = branch_index(&items, Opcode::SBranch, 0);
        items[at] = Item::Inst(with(Opcode::SBranch, &[("SIMM16", 0x7fff)]));
        let error = crate::lower::translate_compute(&program(&assemble(&items)), &counted_iface())
            .expect_err("a branch out of range does not decode");
        assert!(
            matches!(
                error,
                ShaderError::Decode(DecodeError::BranchOutOfRange { pc, .. }) if pc == item_pc(&items, at)
            ),
            "the decoder's target error survives: {error:?}"
        );

        // A scheduling hint the IR drops leaves the shape and its behavior intact.
        let mut items = counted_items();
        let at = label_index(&items, "body") + 1;
        items.insert(at, Item::Inst(with(Opcode::SWaitcnt, &[("SIMM16", 0)])));
        let function = function(&assemble(&items), &counted_iface());
        assert!(
            super::super::try_build(&function, &counted_iface())
                .expect("the hint does not change the shape")
                .is_some(),
            "the counted loop still lowers"
        );
    }
}
