//! Control-flow lowering: the uniform SCC diamond, the canonical EXEC `if/else` and the counted
//! uniform loop.
//!
//! C3 lowers one straight-line block. The uniform diamond is a branch every invocation takes
//! together: `s_cmp_eq_u32` on literals or proven-uniform scalar values, `s_cbranch_scc0`/
//! `s_cbranch_scc1`, two arms that both reach the same forward join, and an `s_endpgm`. Inside
//! an arm the instructions are still the plain forms of C3's vector ALU; what the diamond adds
//! is the block structure, the dominating entry values and the dword merge at the join.
//!
//! The EXEC diamond is a per-lane `if/else`: the entry saves EXEC, computes one predicate with
//! `v_cmpx_eq_u32` and skips the then arm with `s_cbranch_execz`; the transition complements the
//! saved mask with the predicate (`s_andn2_b{32,64}`) and skips the else arm; the join restores
//! the saved mask and the suffix ends the program. Each invocation's `then` is its entry mask
//! intersected with the predicate and its `else` the entry mask minus it, so the lowering emits a
//! plain per-invocation `br i1`, both arms from the same entry state, and `i32` phis for the
//! registers the suffix reads from differing arms. The mask bookkeeping is not emitted.
//!
//! The counted loop is the canonical runtime-bounded uniform form: the preheader computes
//! `raw_count & 63`, zero and the seed; the header compares the induction against that bound and
//! leaves for the exit on a true equality; the body adds the step to the accumulator and one to
//! the induction before jumping back. [`counted`] proves the exact four-block shape, the decoded
//! operands and the loop-carried SSA edges, and emits a real DXIL loop with two `i32` header
//! phis. It is recognized before the other two forms whenever the entry jumps to a later block
//! and some later block jumps back to that target.
//!
//! Entry inputs (the root CBV handle and its dwords, and `v0` as the group-local invocation X
//! for the EXEC form) are materialized in the entry block before either arm is lowered: a lazy
//! `cbufferLoadLegacy` or `dx.op.threadIdInGroup` first requested inside an arm would not
//! dominate its sibling.
//!
//! Everything outside the shapes is refused with a typed error at a relevant dword PC: loops
//! outside the counted form, nesting, extra edges, other SCC producers, `s_cbranch_execz` in the
//! uniform form, per-lane compare operands and a group that is not one 1-D group of 1..=1024
//! invocations are [`ShaderError::Unsupported`]; a branch target the IR cannot mean (past the
//! function, or both ways to one block) and a block the shape requires but the IR cannot produce
//! are [`ShaderError::Malformed`]. The EXEC form additionally proves the saved-mask dataflow,
//! the arm contents and every memory address with a lane-private static range before anything
//! is emitted.

mod counted;
mod uniform;

use std::collections::{HashMap, HashSet};

use crate::dxil::bitcode::{Bin, Term, V, pred};
use crate::error::ShaderError;
use crate::generated::Encoding;
use crate::ir::{self, Exit, Reg};
use crate::isa::Operand;

use super::{Built, ComputeInterface, Kind, Lowerer, Typed, unsupported};

/// The recognized diamond, by IR block index.
struct Diamond {
    /// The block the branch instruction reaches when SCC selects it.
    taken: usize,
    /// The block it falls through to.
    falls: usize,
    /// The one block both arms reach, ending the program.
    join: usize,
    /// `true` for `s_cbranch_scc0`: the branch takes `taken` when the compare is false.
    when_zero: bool,
}

/// Lowers the uniform diamond or the canonical EXEC `if/else`, or returns `None` for the C3
/// single-block `End` program that [`super::build`] handles itself. Every other multi-block
/// program is refused here.
pub(super) fn try_build(
    function: &ir::Function,
    iface: &ComputeInterface,
) -> Result<Option<Built>, ShaderError> {
    if function.blocks.len() == 1 && matches!(function.blocks[0].exit, Exit::End) {
        return Ok(None);
    }
    if function.blocks.is_empty() {
        return Ok(None);
    }
    // Both C4 forms are one 1-D group of 1..=1024 invocations: `v0` is the group-local X and
    // the EXEC memory proof is bounded by the group. C3's single block above keeps whatever
    // group the interface declares.
    match iface.threads {
        [lanes, 1, 1] if (1..=1024).contains(&lanes) => {}
        _ => {
            if let Some(first) = function.blocks[0].insts.first() {
                return Err(unsupported(first));
            }
        }
    }
    // The generic uniform proof runs before either hand shape recognizes the program, so a
    // program it refuses never falls through to a shape-specific proof. The EXEC form keeps its
    // own proof until stage two.
    let exec = function.blocks[0]
        .insts
        .last()
        .is_some_and(|inst| inst.name() == "s_cbranch_execz");
    if !exec {
        uniform::prove(function, iface)?;
    }
    // The counted loop is recognized first: its entry is an unconditional jump into the header,
    // which neither of the acyclic forms accepts.
    if loop_candidate(function) {
        return counted::build(function, iface)
            .and_then(Lowerer::finish)
            .map(Some);
    }
    if exec {
        let diamond = recognize_exec(function, iface)?;
        return build_exec(function, iface, &diamond)
            .and_then(Lowerer::finish)
            .map(Some);
    }
    let diamond = recognize(function)?;
    build(function, iface, &diamond)
        .and_then(Lowerer::finish)
        .map(Some)
}

/// Whether the entry jumps to a later block and some later block jumps back to that target.
fn loop_candidate(function: &ir::Function) -> bool {
    let Some(entry) = function.blocks.first() else {
        return false;
    };
    let Exit::Jump(header) = entry.exit else {
        return false;
    };
    if header == 0 || header >= function.blocks.len() {
        return false;
    }
    function.blocks.iter().enumerate().any(|(block, body)| {
        block > header && matches!(body.exit, Exit::Jump(target) if target == header)
    })
}

/// Proves the exact CFG, opcode and operand shape before anything is emitted.
fn recognize(function: &ir::Function) -> Result<Diamond, ShaderError> {
    let entry = &function.blocks[0];
    if !entry.phis.is_empty() {
        return Err(ShaderError::Malformed {
            pc: entry.pc,
            what: "a phi in the entry block of a uniform diamond",
        });
    }
    let Some(branch) = entry.insts.last() else {
        return Err(ShaderError::Malformed {
            pc: entry.pc,
            what: "an entry block without instructions",
        });
    };
    let Exit::Branch { taken, not_taken } = entry.exit else {
        return Err(unsupported(branch));
    };
    let when_zero = match branch.name() {
        "s_cbranch_scc0" => true,
        "s_cbranch_scc1" => false,
        _ => return Err(unsupported(branch)),
    };
    if taken == not_taken {
        return Err(ShaderError::Malformed {
            pc: branch.pc,
            what: "a conditional branch whose two ways are one block",
        });
    }
    if taken >= function.blocks.len() || not_taken >= function.blocks.len() {
        return Err(ShaderError::Malformed {
            pc: branch.pc,
            what: "a conditional branch target past the function",
        });
    }
    if taken == 0 || not_taken == 0 {
        return Err(unsupported(branch)); // a branch back to the entry is a loop
    }

    // The SCC the branch reads must come from `s_cmp_eq_u32` immediately before it.
    let Some(scc) = branch.read(Reg::Scc) else {
        return Err(unsupported(branch));
    };
    let Some((index, compare)) = entry
        .insts
        .iter()
        .enumerate()
        .find(|(_, inst)| inst.write(Reg::Scc) == Some(scc))
    else {
        return Err(unsupported(branch));
    };
    if compare.name() != "s_cmp_eq_u32" || index + 2 != entry.insts.len() {
        return Err(unsupported(compare));
    }
    // Both compare operands are literals or values proven uniform over the wave.
    let uniform = ir::uniformity(function);
    for name in ["SSRC0", "SSRC1"] {
        let code = crate::lower::field(compare, name)?;
        if code == 0xff {
            if compare.instr.fields.literal().is_none() {
                return Err(unsupported(compare));
            }
            continue;
        }
        let operand = crate::isa::scalar_operand(code).ok_or_else(|| unsupported(compare))?;
        if let Some(reg) = scalar_reg(operand) {
            let value = compare.read(reg).ok_or_else(|| unsupported(compare))?;
            if !uniform.is_uniform(value) {
                return Err(unsupported(compare));
            }
        }
    }

    // Two forward arms reaching one common join. Nested branches win over other exits so a
    // loop inside an arm reports the branch that closes it.
    let mut join = None;
    let mut nested = None;
    let mut other = None;
    for arm in [taken, not_taken] {
        let block = &function.blocks[arm];
        match block.exit {
            Exit::Jump(target) if target >= function.blocks.len() => {
                return Err(ShaderError::Malformed {
                    pc: block.insts.last().map_or(block.pc, |inst| inst.pc),
                    what: "a branch target past the function",
                });
            }
            Exit::Jump(target) if target > arm => match join {
                None => join = Some(target),
                Some(current) if current == target => {}
                Some(_) => other = other.or_else(|| Some(unsupported_at(block))),
            },
            Exit::Branch { .. } => nested = nested.or_else(|| Some(unsupported_at(block))),
            _ => other = other.or_else(|| Some(unsupported_at(block))),
        }
    }
    if let Some(error) = nested {
        return Err(error);
    }
    if let Some(error) = other {
        return Err(error);
    }
    let Some(join) = join else {
        return Err(unsupported(branch));
    };
    if join <= taken || join <= not_taken {
        return Err(unsupported(branch)); // one arm reaches the other: not a forward diamond
    }
    for arm in [taken, not_taken] {
        let block = &function.blocks[arm];
        if !block.phis.is_empty() {
            return Err(ShaderError::Malformed {
                pc: block.pc,
                what: "a phi in an arm of a uniform diamond",
            });
        }
    }

    let join_block = &function.blocks[join];
    if join_block.preds.len() != 2
        || !join_block.preds.contains(&taken)
        || !join_block.preds.contains(&not_taken)
    {
        return Err(unsupported(branch)); // an extra edge into the join
    }
    if !matches!(join_block.exit, Exit::End) {
        return Err(unsupported_at(join_block));
    }
    let Some(end) = join_block.insts.last() else {
        return Err(ShaderError::Malformed {
            pc: join_block.pc,
            what: "a join block without instructions",
        });
    };
    if end.name() != "s_endpgm" {
        return Err(unsupported(end));
    }

    // Four blocks exactly: the entry, the two arms and the join. A fifth block is another
    // edge or a nested region the shape does not allow.
    let expected = [taken, not_taken, join];
    if function.blocks.len() != 4 {
        let extra = (1..function.blocks.len()).find(|block| !expected.contains(block));
        return match extra {
            Some(extra) => Err(unsupported_at(&function.blocks[extra])),
            None => Err(unsupported(branch)),
        };
    }

    Ok(Diamond {
        taken,
        falls: not_taken,
        join,
        when_zero,
    })
}

/// Lowers a recognized diamond: entry, both arms, the join and its phis.
fn build(
    function: &ir::Function,
    iface: &ComputeInterface,
    diamond: &Diamond,
) -> Result<Lowerer, ShaderError> {
    let mut lowerer = Lowerer::new(iface);
    lowerer.inputs = function
        .inputs
        .iter()
        .map(|&(reg, value)| (value, reg))
        .collect();
    let entry = lowerer.block;
    dominate_inputs(&mut lowerer, function, false)?;

    // `recognize` proved the compare and the branch are the entry's last two instructions.
    let entry_insts = &function.blocks[0].insts;
    let compare_index = entry_insts.len() - 2;
    for inst in &entry_insts[..compare_index] {
        lower_checked(&mut lowerer, inst)?;
    }
    let condition = lower_compare(&mut lowerer, &entry_insts[compare_index])?;
    let condition = if diamond.when_zero {
        let block = lowerer.block;
        let one = lowerer.m.bool(true);
        lowerer.m.bin(block, Bin::Xor, condition, one)?
    } else {
        condition
    };

    let taken_dx = lowerer.m.new_block();
    let falls_dx = lowerer.m.new_block();
    let join_dx = lowerer.m.new_block();
    lowerer
        .m
        .terminate(entry, Term::CondBr(condition, taken_dx, falls_dx))?;

    // Only the join values C3 actually reads become DXIL phis. The EXEC/VCC dwords the IR
    // tracks for every vector instruction are not read by any lowered operand, so they stay
    // unmaterialized and their incoming values are never requested.
    let join_block = &function.blocks[diamond.join];
    let used: Vec<&ir::Phi> = join_block
        .phis
        .iter()
        .filter(|phi| {
            join_block
                .insts
                .iter()
                .any(|inst| inst.reads.iter().any(|&(_, value)| value == phi.value))
        })
        .collect();
    let mut phis: Vec<(V, Vec<(V, usize)>)> = Vec::with_capacity(used.len());
    for phi in &used {
        let value = lowerer.m.phi(join_dx, lowerer.types.i32)?;
        lowerer.values.insert(
            phi.value,
            Typed {
                v: value,
                kind: Kind::I32,
            },
        );
        phis.push((value, Vec::new()));
    }

    // Lower each arm in its own DXIL block, then resolve the phi values on the edge the
    // emitter actually makes, before terminating the block that defines them.
    for (arm, dx) in [(diamond.falls, falls_dx), (diamond.taken, taken_dx)] {
        lower_arm(&mut lowerer, function, arm, diamond.join, dx)?;
        let block = &function.blocks[arm];
        let context = arm_inst(block, join_block)?;
        let position = join_block
            .preds
            .iter()
            .position(|&pred| pred == arm)
            .ok_or_else(|| ShaderError::internal("a diamond arm is not a join predecessor"))?;
        for (index, phi) in used.iter().enumerate() {
            let arg = *phi.args.get(position).ok_or(ShaderError::Malformed {
                pc: block.pc,
                what: "a phi with fewer incoming values than predecessors",
            })?;
            let typed = lowerer.value(context, arg)?;
            let value = lowerer.as_kind(typed, Kind::I32)?;
            phis[index].1.push((value, dx));
        }
        lowerer.m.terminate(dx, Term::Br(join_dx))?;
    }
    for (phi, incoming) in phis {
        lowerer.m.set_phi(phi, incoming)?;
    }

    lowerer.block = join_dx;
    for inst in &join_block.insts {
        lower_checked(&mut lowerer, inst)?;
    }
    Ok(lowerer)
}

/// Materializes every entry SGPR the function reads in the entry block, so the root CBV handle
/// and its dwords dominate both arms and the join. On the EXEC path the group-local invocation
/// X (`v0`) becomes `dx.op.threadIdInGroup`, also in the entry block.
fn dominate_inputs(
    lowerer: &mut Lowerer,
    function: &ir::Function,
    local: bool,
) -> Result<(), ShaderError> {
    let mut used: HashSet<ir::Value> = HashSet::new();
    for block in &function.blocks {
        for phi in &block.phis {
            used.extend(phi.args.iter().copied());
        }
        for inst in &block.insts {
            used.extend(inst.reads.iter().map(|&(_, value)| value));
            used.extend(inst.exec_mask.iter().map(|&(_, value)| value));
            used.extend(inst.preserved.iter().map(|&(_, value)| value));
        }
    }
    for &(reg, value) in &function.inputs {
        if !used.contains(&value) {
            continue;
        }
        match reg {
            Reg::S(code) if code < lowerer.user_sgprs => {
                let v = lowerer.user_dword(code)?;
                lowerer.values.insert(value, Typed { v, kind: Kind::I32 });
            }
            Reg::V(0) if local => {
                // `v0` is the local invocation X: the group's thread index, not the dispatch
                // thread index. A second group in the dispatch must not read this group's data.
                let zero = lowerer.m.i32(0);
                let i32t = lowerer.types.i32;
                let v = lowerer.op(
                    "threadIdInGroup.i32",
                    crate::dxil::bitcode::Attr::ReadNone,
                    i32t,
                    95,
                    &[zero],
                )?;
                lowerer.values.insert(value, Typed { v, kind: Kind::I32 });
            }
            _ => {}
        }
    }
    Ok(())
}

/// Lowers the entry compare to the `i1` the conditional branch selects on.
fn lower_compare(lowerer: &mut Lowerer, compare: &ir::Inst) -> Result<V, ShaderError> {
    let a = lowerer.operand(compare, source(compare, "SSRC0")?, Kind::I32)?;
    let b = lowerer.operand(compare, source(compare, "SSRC1")?, Kind::I32)?;
    let block = lowerer.block;
    lowerer.m.cmp(block, pred::EQ, a, b)
}

/// The C3 instructions of one arm in its DXIL block, without the `s_branch` that is the DXIL
/// terminator.
fn lower_arm(
    lowerer: &mut Lowerer,
    function: &ir::Function,
    arm: usize,
    join: usize,
    block: usize,
) -> Result<(), ShaderError> {
    let arm_block = &function.blocks[arm];
    if arm_block.exit != Exit::Jump(join) {
        return Err(unsupported_at(arm_block));
    }
    lowerer.block = block;
    match arm_block.insts.last() {
        Some(last) if last.name() == "s_branch" => {
            for inst in &arm_block.insts[..arm_block.insts.len() - 1] {
                lower_checked(lowerer, inst)?;
            }
        }
        Some(_) => {
            for inst in &arm_block.insts {
                lower_checked(lowerer, inst)?;
            }
        }
        // Every machine instruction was a scheduling hint the IR dropped: the arm still exists
        // in the CFG and falls through to the join with the entry's values.
        None => {}
    }
    Ok(())
}

/// The instruction to report an arm's outgoing-value error at: the arm's last instruction, or
/// the join's first when the IR dropped every instruction of the arm.
fn arm_inst<'a>(arm: &'a ir::Block, join: &'a ir::Block) -> Result<&'a ir::Inst, ShaderError> {
    arm.insts
        .last()
        .or_else(|| join.insts.first())
        .ok_or(ShaderError::Malformed {
            pc: join.pc,
            what: "a join without instructions",
        })
}

/// The canonical EXEC `if/else`, by IR block index and entry instruction index.
///
/// Entry: prefix work, `s_mov_b{32,64} saved, exec`, the predicate computation (a window-0 load
/// and vector ALU), `v_cmpx_eq_u32` and `s_cbranch_execz`. Then: the then arm. Transition:
/// `s_andn2_b{32,64} exec, saved, exec` and `s_cbranch_execz`. Else: the else arm. Join:
/// `s_mov_b{32,64} exec, saved` and the straight-line suffix.
struct ExecDiamond {
    then_block: usize,
    transition: usize,
    else_block: usize,
    join: usize,
    /// The `s_mov_b{32,64} saved, exec` instruction in the entry.
    save: usize,
    /// The `v_cmpx_eq_u32` immediately before the entry's `s_cbranch_execz`.
    compare: usize,
    /// The first SGPR dword of the saved mask.
    saved: u8,
    /// The registers the suffix reads through the serial merge.
    joins: Vec<Join>,
}

/// One register whose value after the region is its last arm write, or its pre-region value on
/// an arm that leaves it unwritten.
struct Join {
    then_value: ir::Value,
    else_value: ir::Value,
    /// The transition's serial phi for the register, when the SSA kept one.
    c_phi: Option<ir::Value>,
    /// The join's serial phi for the register, when the SSA kept one.
    e_phi: Option<ir::Value>,
}

/// The EXEC dwords, in register order.
const EXEC_DWORDS: [u8; 2] = [126, 127];
const VCC_DWORDS: [u8; 2] = [106, 107];

fn is_exec(reg: Reg) -> bool {
    matches!(reg, Reg::S(code) if EXEC_DWORDS.contains(&code))
}

fn is_vcc(reg: Reg) -> bool {
    matches!(reg, Reg::S(code) if VCC_DWORDS.contains(&code))
}

/// Proves the exact canonical EXEC shape before anything is emitted: the five blocks, the
/// saved-mask dataflow, the compare operands, the arm contents, the entry inputs, the values
/// each arm and the suffix read, and every memory address.
fn recognize_exec(
    function: &ir::Function,
    iface: &ComputeInterface,
) -> Result<ExecDiamond, ShaderError> {
    let entry = &function.blocks[0];
    let Some(first) = entry.insts.first() else {
        return Err(ShaderError::Malformed {
            pc: entry.pc,
            what: "an entry block without instructions",
        });
    };
    // A branch over the inherited EXEC mask is valid RDNA, but the canonical region saves the
    // mask and computes the predicate with `v_cmpx_eq_u32` first.
    if entry.insts.len() < 3 {
        return Err(unsupported(first));
    }

    let branch = &entry.insts[entry.insts.len() - 1];
    if branch.name() != "s_cbranch_execz" {
        return Err(unsupported(branch));
    }
    let Exit::Branch {
        taken: transition,
        not_taken: then_block,
    } = entry.exit
    else {
        return Err(unsupported(branch));
    };
    if function.blocks.len() != 5 {
        return Err(unsupported(branch));
    }
    if transition <= then_block || then_block == 0 {
        return Err(unsupported(branch));
    }
    if !matches!(function.blocks[then_block].exit, Exit::Jump(target) if target == transition) {
        return Err(unsupported_at(&function.blocks[then_block]));
    }
    let transition_block = &function.blocks[transition];
    let Exit::Branch {
        taken: join,
        not_taken: else_block,
    } = transition_block.exit
    else {
        return Err(unsupported_at(transition_block));
    };
    if join == transition || join <= else_block || else_block <= transition {
        return Err(unsupported_at(transition_block));
    }
    if !matches!(function.blocks[else_block].exit, Exit::Jump(target) if target == join) {
        return Err(unsupported_at(&function.blocks[else_block]));
    }
    if !matches!(function.blocks[join].exit, Exit::End) {
        return Err(unsupported_at(&function.blocks[join]));
    }
    if function.blocks[then_block].preds != [0] {
        return Err(unsupported_at(&function.blocks[then_block]));
    }
    if function.blocks[transition].preds != [0, then_block] {
        return Err(unsupported_at(&function.blocks[transition]));
    }
    if function.blocks[else_block].preds != [transition] {
        return Err(unsupported_at(&function.blocks[else_block]));
    }
    if function.blocks[join].preds != [transition, else_block] {
        return Err(unsupported_at(&function.blocks[join]));
    }

    let compare_index = entry.insts.len() - 2;
    let compare = &entry.insts[compare_index];
    if compare.name() != "v_cmpx_eq_u32" {
        return Err(unsupported(compare));
    }
    compare_operands(compare)?;

    // The saved mask: an ordinary SGPR (an even, non-overlapping pair for wave64), written once
    // from EXEC and read only by the transition and the restore.
    let mut save = None;
    for (index, inst) in entry.insts[..compare_index].iter().enumerate() {
        if matches!(inst.name(), "s_mov_b32" | "s_mov_b64")
            && inst
                .instr
                .fields
                .scalar("SDST")
                .is_some_and(|operand| matches!(operand, Operand::Sgpr(code) if code < 106))
            && inst.instr.fields.scalar("SSRC0") == Some(Operand::Exec)
        {
            if save.is_some() {
                return Err(unsupported(inst));
            }
            save = Some(index);
        }
    }
    let Some(save) = save else {
        return Err(unsupported(compare));
    };
    let save_inst = &entry.insts[save];
    let mov = if iface.wave64 {
        "s_mov_b64"
    } else {
        "s_mov_b32"
    };
    let andn2_name = if iface.wave64 {
        "s_andn2_b64"
    } else {
        "s_andn2_b32"
    };
    if save_inst.name() != mov {
        return Err(unsupported(save_inst));
    }
    let Some(Operand::Sgpr(saved)) = save_inst.instr.fields.scalar("SDST") else {
        return Err(unsupported(save_inst));
    };
    if iface.wave64 && (saved % 2 != 0 || saved > 104) {
        return Err(unsupported(save_inst));
    }

    // The transition: the complementary mask and the skip of the else arm.
    if transition_block.insts.len() != 2 {
        return match transition_block
            .insts
            .get(1)
            .or_else(|| transition_block.insts.first())
        {
            Some(inst) => Err(unsupported(inst)),
            None => Err(ShaderError::Malformed {
                pc: transition_block.pc,
                what: "a transition without instructions",
            }),
        };
    }
    let andn2 = &transition_block.insts[0];
    let c_branch = &transition_block.insts[1];
    if c_branch.name() != "s_cbranch_execz" {
        return Err(unsupported(c_branch));
    }
    if andn2.name() != andn2_name
        || andn2.instr.fields.scalar("SDST") != Some(Operand::Exec)
        || andn2.instr.fields.scalar("SSRC0") != Some(Operand::Sgpr(saved))
        || andn2.instr.fields.scalar("SSRC1") != Some(Operand::Exec)
    {
        return Err(unsupported(andn2));
    }

    // The join: the restore first, the suffix, `s_endpgm` last.
    let join_block = &function.blocks[join];
    let Some(restore) = join_block.insts.first() else {
        return Err(ShaderError::Malformed {
            pc: join_block.pc,
            what: "a join without instructions",
        });
    };
    if restore.name() != mov
        || restore.instr.fields.scalar("SDST") != Some(Operand::Exec)
        || restore.instr.fields.scalar("SSRC0") != Some(Operand::Sgpr(saved))
    {
        return Err(unsupported(restore));
    }
    let Some(end) = join_block.insts.last() else {
        return Err(ShaderError::Malformed {
            pc: join_block.pc,
            what: "a join without instructions",
        });
    };
    if end.name() != "s_endpgm" {
        return Err(unsupported(end));
    }

    // What each region may contain. The entry is C3 scalar/vector ALU plus window-0 loads; the
    // arms are C3 vector ALU plus window-1 stores; the suffix is the same.
    for (index, inst) in entry.insts[..compare_index].iter().enumerate() {
        if index == save {
            continue;
        }
        let name = inst.name();
        if !super::is_scalar_alu(name) && !super::is_vector_alu(name) && name != "global_load_dword"
        {
            return Err(unsupported(inst));
        }
    }
    for block in [then_block, else_block] {
        arm_body(function, block)?;
    }
    for inst in &join_block.insts[1..join_block.insts.len() - 1] {
        let name = inst.name();
        if !super::is_vector_alu(name) && name != "global_store_dword" {
            return Err(unsupported(inst));
        }
    }

    let diamond = ExecDiamond {
        then_block,
        transition,
        else_block,
        join,
        save,
        compare: compare_index,
        saved,
        joins: Vec::new(),
    };
    prove_mask(function, iface, &diamond)?;
    prove_bookkeeping(function, iface, &diamond)?;
    prove_inputs(function, iface)?;
    let joins = prove_values(function, iface, &diamond)?;
    prove_memory(function, iface, &diamond)?;
    Ok(ExecDiamond { joins, ..diamond })
}

/// The saved-mask dataflow: the save reads EXEC and writes the saved dwords, the compare writes
/// the mask the entry branch reads, the `s_andn2` complements the saved mask with it, and the
/// restore reads the saved dwords and writes EXEC.
fn prove_bookkeeping(
    function: &ir::Function,
    iface: &ComputeInterface,
    diamond: &ExecDiamond,
) -> Result<(), ShaderError> {
    let needed = 1 + usize::from(iface.wave64);
    let mask = &EXEC_DWORDS[..needed];
    let entry = &function.blocks[0];
    let save = &entry.insts[diamond.save];
    let compare = &entry.insts[diamond.compare];
    let branch = &entry.insts[entry.insts.len() - 1];
    for (i, &code) in mask.iter().enumerate() {
        if save.read(Reg::S(code)).is_none()
            || save.write(Reg::S(diamond.saved + i as u8)).is_none()
        {
            return Err(unsupported(save));
        }
        if compare.write(Reg::S(code)).is_none()
            || branch.read(Reg::S(code)) != compare.write(Reg::S(code))
        {
            return Err(unsupported(compare));
        }
    }
    if compare.writes.len() != needed {
        return Err(unsupported(compare));
    }

    let transition = &function.blocks[diamond.transition];
    let andn2 = &transition.insts[0];
    let c_branch = &transition.insts[1];
    for (i, &code) in mask.iter().enumerate() {
        if andn2.write(Reg::S(code)).is_none()
            || andn2.read(Reg::S(code)) != compare.write(Reg::S(code))
            || andn2.read(Reg::S(diamond.saved + i as u8))
                != save.write(Reg::S(diamond.saved + i as u8))
            || c_branch.read(Reg::S(code)) != andn2.write(Reg::S(code))
        {
            return Err(unsupported(andn2));
        }
    }

    let join = &function.blocks[diamond.join];
    let restore = &join.insts[0];
    for (i, &code) in mask.iter().enumerate() {
        if restore.write(Reg::S(code)).is_none()
            || restore.read(Reg::S(diamond.saved + i as u8))
                != save.write(Reg::S(diamond.saved + i as u8))
        {
            return Err(unsupported(restore));
        }
    }
    Ok(())
}

/// The compare's two encoded operands: one lane VGPR and one integer constant, in either order,
/// with no NEG/ABS/OMOD/CLAMP/OP_SEL modifier and no SDWA/DPP encoding.
fn compare_operands(compare: &ir::Inst) -> Result<(Operand, Operand), ShaderError> {
    let fields = &compare.instr.fields;
    let (a, b) = match compare.instr.encoding {
        Encoding::Vopc | Encoding::VopcInstLiteral => (
            fields.source("SRC0").ok_or_else(|| unsupported(compare))?,
            fields.vector("VSRC1").ok_or_else(|| unsupported(compare))?,
        ),
        Encoding::Vop3 | Encoding::Vop3InstLiteral => (
            fields.source("SRC0").ok_or_else(|| unsupported(compare))?,
            fields.source("SRC1").ok_or_else(|| unsupported(compare))?,
        ),
        _ => return Err(unsupported(compare)),
    };
    for name in ["ABS", "CLAMP", "NEG", "OMOD", "OP_SEL"] {
        if compare.instr.fields.get(name).unwrap_or(0) != 0 {
            return Err(unsupported(compare));
        }
    }
    let lane_a = matches!(a, Operand::Vgpr(_)) && constant_bits(b).is_some();
    let lane_b = constant_bits(a).is_some() && matches!(b, Operand::Vgpr(_));
    if !lane_a && !lane_b {
        return Err(unsupported(compare));
    }
    Ok((a, b))
}

/// The 32-bit value a VALU source operand carries, when it is a constant.
fn constant_bits(operand: Operand) -> Option<u32> {
    match operand {
        Operand::Inline(value) => Some(value as u32),
        Operand::InlineF32(value) => Some(value.to_bits()),
        Operand::Literal(value) => Some(value),
        Operand::Null => Some(0),
        _ => None,
    }
}

/// The instructions of an arm before its closing `s_branch`, proved to be C3 vector ALU and
/// window-1 stores only.
fn arm_body(function: &ir::Function, block: usize) -> Result<&[ir::Inst], ShaderError> {
    let body = &function.blocks[block];
    let count = match body.insts.last() {
        Some(inst) if inst.name() == "s_branch" => body.insts.len() - 1,
        _ => body.insts.len(),
    };
    for inst in &body.insts[..count] {
        let name = inst.name();
        if !super::is_vector_alu(name) && name != "global_store_dword" {
            return Err(unsupported(inst));
        }
    }
    Ok(&body.insts[..count])
}

/// Refuses every EXEC/VCC observation and every write outside the four bookkeeping points, and
/// every use of the saved register outside the save, the `s_andn2` and the restore.
fn prove_mask(
    function: &ir::Function,
    iface: &ComputeInterface,
    diamond: &ExecDiamond,
) -> Result<(), ShaderError> {
    let needed = 1 + usize::from(iface.wave64);
    let saved: Vec<u8> = (0..needed as u8).map(|i| diamond.saved + i).collect();
    let saved = |reg: Reg| matches!(reg, Reg::S(code) if saved.contains(&code));
    for (b, block) in function.blocks.iter().enumerate() {
        for (index, inst) in block.insts.iter().enumerate() {
            let is_save = b == 0 && index == diamond.save;
            let is_compare = b == 0 && index == diamond.compare;
            let is_andn2 = b == diamond.transition && index == 0;
            let is_restore = b == diamond.join && index == 0;
            let is_branch = (b == 0 || b == diamond.transition) && index + 1 == block.insts.len();
            for &(reg, _) in &inst.reads {
                if reg == Reg::Scc || is_vcc(reg) {
                    return Err(unsupported(inst));
                }
                if is_exec(reg) && !(is_save || is_andn2 || is_restore || is_branch) {
                    return Err(unsupported(inst));
                }
                if saved(reg) && !(is_andn2 || is_restore) {
                    return Err(unsupported(inst));
                }
            }
            for &(reg, _) in inst.exec_mask.iter().chain(&inst.preserved) {
                if reg == Reg::Scc || is_vcc(reg) || saved(reg) {
                    return Err(unsupported(inst));
                }
            }
            for &(reg, _) in &inst.writes {
                if is_vcc(reg) {
                    return Err(unsupported(inst));
                }
                if is_exec(reg) && !(is_compare || is_andn2 || is_restore) {
                    return Err(unsupported(inst));
                }
                if saved(reg) && !is_save {
                    return Err(unsupported(inst));
                }
            }
        }
    }
    Ok(())
}

/// The only live-ins the shape accepts: the entry EXEC mask, user SGPRs and `v0` as local X.
/// A live-in only read as a masked-lane `preserved` value is not an input of the projected
/// per-lane program: the entry runs with full EXEC, so no lane keeps its old register there.
fn prove_inputs(function: &ir::Function, iface: &ComputeInterface) -> Result<(), ShaderError> {
    for &(reg, value) in &function.inputs {
        if accepted_input(reg, iface) {
            continue;
        }
        if let Some(inst) = first_operand_use(function, value) {
            return Err(unsupported(inst));
        }
    }
    Ok(())
}

/// Whether `reg` is an accepted entry input for the EXEC form.
fn accepted_input(reg: Reg, iface: &ComputeInterface) -> bool {
    match reg {
        Reg::S(code) => code < iface.user_sgprs || code == 126 || (code == 127 && iface.wave64),
        Reg::V(0) => true,
        _ => false,
    }
}

/// The first instruction that uses `value` as an operand or implicit mask. A `preserved` read
/// of the value is not a use: the projection never needs the masked-lane background of the entry
/// block. A phi argument is not a use either: the transition and join phis are only consulted
/// for values an arm or the suffix actually reads, and the scope checks refuse an undefined
/// entry-side value there.
fn first_operand_use(function: &ir::Function, value: ir::Value) -> Option<&ir::Inst> {
    for block in &function.blocks {
        for inst in &block.insts {
            if inst
                .reads
                .iter()
                .chain(&inst.exec_mask)
                .any(|&(_, seen)| seen == value)
            {
                return Some(inst);
            }
        }
    }
    None
}

/// The register's value at region entry: an accepted entry input, or the last write before the
/// compare.
fn entry_registers(
    function: &ir::Function,
    iface: &ComputeInterface,
    diamond: &ExecDiamond,
) -> HashMap<Reg, ir::Value> {
    let mut regs: HashMap<Reg, ir::Value> = function
        .inputs
        .iter()
        .filter(|&&(reg, _)| accepted_input(reg, iface))
        .map(|&(reg, value)| (reg, value))
        .collect();
    for (index, inst) in function.blocks[0].insts[..diamond.compare]
        .iter()
        .enumerate()
    {
        if index == diamond.save {
            continue;
        }
        for &(reg, value) in &inst.writes {
            regs.insert(reg, value);
        }
    }
    regs
}

/// The arm's last write to `reg`, if the arm writes it at all.
fn last_write(function: &ir::Function, block: usize, reg: Reg) -> Option<ir::Value> {
    arm_body(function, block)
        .ok()?
        .iter()
        .rev()
        .find_map(|inst| inst.write(reg))
}

/// Proves every value the arms and the suffix read has a projected source, and returns the
/// registers whose value the suffix reads through the serial merge.
///
/// Both arms start from the entry state. The else arm may additionally read a transition phi,
/// which stands for the value the entry path carried into the merge. The suffix maps every
/// transition or join phi it reads for a joined register to that register's projected value.
fn prove_values(
    function: &ir::Function,
    iface: &ComputeInterface,
    diamond: &ExecDiamond,
) -> Result<Vec<Join>, ShaderError> {
    let entry = &function.blocks[0];
    let mut prefix: HashSet<ir::Value> = function
        .inputs
        .iter()
        .filter(|&&(reg, _)| accepted_input(reg, iface))
        .map(|&(_, value)| value)
        .collect();
    for (index, inst) in entry.insts.iter().enumerate() {
        if index == diamond.save {
            continue;
        }
        if index == diamond.compare {
            let (a, b) = compare_operands(inst)?;
            for operand in [a, b] {
                let Operand::Vgpr(code) = operand else {
                    continue;
                };
                let value = inst.read(Reg::V(code)).ok_or_else(|| unsupported(inst))?;
                if !prefix.contains(&value) {
                    return Err(unsupported(inst));
                }
            }
            continue;
        }
        if index + 1 == entry.insts.len() {
            continue; // the `s_cbranch_execz`
        }
        for &(_, value) in &inst.reads {
            if !prefix.contains(&value) {
                return Err(unsupported(inst));
            }
        }
        for &(_, value) in &inst.writes {
            prefix.insert(value);
        }
    }
    let entry_state: HashSet<ir::Value> = prefix;

    // The then arm reads the entry state and its own writes.
    let mut then_available = entry_state.clone();
    for inst in arm_body(function, diamond.then_block)? {
        for &(_, value) in &inst.reads {
            if !then_available.contains(&value) {
                return Err(unsupported(inst));
            }
        }
        for &(_, value) in &inst.writes {
            then_available.insert(value);
        }
    }

    // The else arm starts from the same entry state, never from a value only the then arm
    // wrote. A transition phi read there stands for its entry-side incoming value.
    let transition = &function.blocks[diamond.transition];
    let entry_position = transition.preds.iter().position(|&pred| pred == 0);
    let c_phis: HashMap<ir::Value, &ir::Phi> =
        transition.phis.iter().map(|phi| (phi.value, phi)).collect();
    let mut else_available = entry_state.clone();
    for inst in arm_body(function, diamond.else_block)? {
        for &(_, value) in &inst.reads {
            if else_available.contains(&value) {
                continue;
            }
            let Some(phi) = c_phis.get(&value) else {
                return Err(unsupported(inst));
            };
            let Some(entry_value) = entry_position
                .and_then(|position| phi.args.get(position))
                .copied()
            else {
                return Err(unsupported(inst));
            };
            if !entry_state.contains(&entry_value) {
                return Err(unsupported(inst));
            }
            else_available.insert(value);
        }
        for &(_, value) in &inst.writes {
            else_available.insert(value);
        }
    }

    // The suffix: every read is an entry value, an earlier suffix write, or a transition/join
    // phi for a register whose two projected contributions become a join phi.
    let join_block = &function.blocks[diamond.join];
    let suffix = &join_block.insts[1..join_block.insts.len() - 1];
    let e_phis: HashMap<ir::Value, &ir::Phi> =
        join_block.phis.iter().map(|phi| (phi.value, phi)).collect();
    let mut available = entry_state.clone();
    let mut needed: Vec<(Reg, usize)> = Vec::new();
    for (offset, inst) in suffix.iter().enumerate() {
        for &(_, value) in &inst.reads {
            if available.contains(&value) {
                continue;
            }
            let phi = e_phis.get(&value).or_else(|| c_phis.get(&value));
            let Some(phi) = phi else {
                return Err(unsupported(inst));
            };
            if !needed.iter().any(|&(reg, _)| reg == phi.reg) {
                needed.push((phi.reg, offset));
            }
            available.insert(value);
        }
        for &(_, value) in &inst.writes {
            available.insert(value);
        }
    }

    let entry_regs = entry_registers(function, iface, diamond);
    let mut joins = Vec::with_capacity(needed.len());
    for (reg, offset) in needed {
        let reader = &suffix[offset];
        let then_value =
            last_write(function, diamond.then_block, reg).or_else(|| entry_regs.get(&reg).copied());
        let else_value =
            last_write(function, diamond.else_block, reg).or_else(|| entry_regs.get(&reg).copied());
        let (Some(then_value), Some(else_value)) = (then_value, else_value) else {
            return Err(unsupported(reader));
        };
        if !then_available.contains(&then_value) || !else_available.contains(&else_value) {
            return Err(unsupported(reader));
        }
        joins.push(Join {
            then_value,
            else_value,
            c_phi: c_phis
                .values()
                .find(|phi| phi.reg == reg)
                .map(|phi| phi.value),
            e_phi: e_phis
                .values()
                .find(|phi| phi.reg == reg)
                .map(|phi| phi.value),
        });
    }
    Ok(joins)
}

/// Proves each memory site's window, role, local-X stride and group bound, and that distinct
/// store ranges do not intersect.
///
/// The else arm's serial reads of a register the then arm wrote are the transition phis; the
/// projected else arm reads the entry's value instead, so its address operands are proved
/// against those entry-side values. The mapping stays scoped to the else arm.
fn prove_memory(
    function: &ir::Function,
    iface: &ComputeInterface,
    diamond: &ExecDiamond,
) -> Result<(), ShaderError> {
    let defs = definitions(function);
    let local_x = function
        .inputs
        .iter()
        .find(|&&(reg, _)| reg == Reg::V(0))
        .map(|&(_, value)| value);
    let lanes = u64::from(iface.threads[0]);
    let entry_values = transition_entry_values(function, diamond);
    let direct = HashMap::new();

    for inst in &function.blocks[0].insts[..diamond.compare] {
        if inst.name() == "global_load_dword" {
            prove_site(&defs, local_x, lanes, inst, 0, &direct)?;
        }
    }

    let mut stores: Vec<(&ir::Inst, u64)> = Vec::new();
    for block in [diamond.then_block, diamond.else_block] {
        let entry = if block == diamond.else_block {
            &entry_values
        } else {
            &direct
        };
        for inst in arm_body(function, block)? {
            if inst.name() == "global_store_dword" {
                stores.push((inst, prove_site(&defs, local_x, lanes, inst, 1, entry)?));
            }
        }
    }
    let join_block = &function.blocks[diamond.join];
    for inst in &join_block.insts[1..join_block.insts.len() - 1] {
        if inst.name() == "global_store_dword" {
            stores.push((inst, prove_site(&defs, local_x, lanes, inst, 1, &direct)?));
        }
    }

    let size = 4 * lanes;
    for (index, &(inst, base)) in stores.iter().enumerate() {
        for &(_, other) in &stores[..index] {
            let (low, high) = if base <= other {
                (base, other)
            } else {
                (other, base)
            };
            if high < low + size {
                return Err(unsupported(inst));
            }
        }
    }
    Ok(())
}

/// The value each transition phi carries on the entry side: what the projected else arm reads
/// for a register the then arm wrote.
fn transition_entry_values(
    function: &ir::Function,
    diamond: &ExecDiamond,
) -> HashMap<ir::Value, ir::Value> {
    let transition = &function.blocks[diamond.transition];
    let Some(position) = transition.preds.iter().position(|&pred| pred == 0) else {
        return HashMap::new();
    };
    transition
        .phis
        .iter()
        .filter_map(|phi| phi.args.get(position).map(|&value| (phi.value, value)))
        .collect()
}

/// `value` as the projected arm reads it: a transition phi stands for the value the entry
/// carried into the merge.
fn projected(values: &HashMap<ir::Value, ir::Value>, value: ir::Value) -> ir::Value {
    values.get(&value).copied().unwrap_or(value)
}

/// The value each SSA value is written by, with its block.
fn definitions(function: &ir::Function) -> HashMap<ir::Value, (usize, &ir::Inst)> {
    let mut defs = HashMap::new();
    for (block, body) in function.blocks.iter().enumerate() {
        for inst in &body.insts {
            for &(_, value) in &inst.writes {
                defs.entry(value).or_insert((block, inst));
            }
        }
    }
    defs
}

/// The canonical affine dword address `base_bytes + 4 * local_x`, with the instruction's
/// non-negative 12-bit offset added and the whole group's range proved not to wrap.
fn prove_site(
    defs: &HashMap<ir::Value, (usize, &ir::Inst)>,
    local_x: Option<ir::Value>,
    lanes: u64,
    inst: &ir::Inst,
    window: u32,
    entry: &HashMap<ir::Value, ir::Value>,
) -> Result<u64, ShaderError> {
    if crate::lower::field(inst, "SADDR")? != 125 {
        return Err(unsupported(inst));
    }
    let addr = crate::lower::field(inst, "ADDR")? as u8;
    let Some(high_reg) = addr.checked_add(1) else {
        return Err(unsupported(inst));
    };
    let low = projected(
        entry,
        inst.read(Reg::V(addr)).ok_or_else(|| unsupported(inst))?,
    );
    let high = projected(
        entry,
        inst.read(Reg::V(high_reg))
            .ok_or_else(|| unsupported(inst))?,
    );

    let Some((_, window_inst)) = defs.get(&high) else {
        return Err(unsupported(inst));
    };
    if window_inst.name() != "v_mov_b32"
        || window_inst
            .instr
            .fields
            .source("SRC0")
            .and_then(constant_bits)
            != Some(window)
    {
        return Err(unsupported(inst));
    }

    let Some(mut base) = affine(defs, local_x, low, entry) else {
        return Err(unsupported(inst));
    };
    let offset = crate::lower::field(inst, "OFFSET")?;
    if offset > 0x7ff {
        return Err(unsupported(inst));
    }
    base = base
        .checked_add(u64::from(offset))
        .ok_or_else(|| unsupported(inst))?;
    if base % 4 != 0 || base + 4 * (lanes - 1) > u64::from(u32::MAX) {
        return Err(unsupported(inst));
    }
    Ok(base)
}

/// The base byte offset of `value` when it is `4 * local_x` plus at most one constant add.
fn affine(
    defs: &HashMap<ir::Value, (usize, &ir::Inst)>,
    local_x: Option<ir::Value>,
    value: ir::Value,
    entry: &HashMap<ir::Value, ir::Value>,
) -> Option<u64> {
    let local_x = local_x?;
    let (_, def) = defs.get(&projected(entry, value))?;
    match def.name() {
        "v_lshlrev_b32" => {
            if def.instr.fields.source("SRC0").and_then(constant_bits) != Some(2)
                || def.instr.fields.get("VSRC1")? != 0
                || def.read(Reg::V(0)).map(|value| projected(entry, value)) != Some(local_x)
            {
                return None;
            }
            Some(0)
        }
        "v_add_nc_u32" => {
            let second = match def.instr.encoding {
                Encoding::Vop2 | Encoding::Vop2InstLiteral => def.instr.fields.vector("VSRC1")?,
                Encoding::Vop3 | Encoding::Vop3InstLiteral => def.instr.fields.source("SRC1")?,
                _ => return None,
            };
            let first = def.instr.fields.source("SRC0")?;
            let (constant, register) = match (first, constant_bits(second)) {
                (Operand::Vgpr(reg), Some(constant)) => (constant, reg),
                (_, _) => match (constant_bits(first), second) {
                    (Some(constant), Operand::Vgpr(reg)) => (constant, reg),
                    _ => return None,
                },
            };
            let shifted = projected(entry, def.read(Reg::V(register))?);
            let (_, shift) = defs.get(&shifted)?;
            if shift.name() != "v_lshlrev_b32" {
                return None;
            }
            Some(affine(defs, Some(local_x), shifted, entry)? + u64::from(constant))
        }
        _ => None,
    }
}

/// Lowers a recognized EXEC diamond: the entry, both arms from the same entry state, the join
/// phis and the suffix. Only the per-lane branch structure is emitted; the mask bookkeeping is
/// dropped.
fn build_exec(
    function: &ir::Function,
    iface: &ComputeInterface,
    diamond: &ExecDiamond,
) -> Result<Lowerer, ShaderError> {
    let mut lowerer = Lowerer::new(iface);
    lowerer.inputs = function
        .inputs
        .iter()
        .map(|&(reg, value)| (value, reg))
        .collect();
    dominate_inputs(&mut lowerer, function, true)?;
    let entry = lowerer.block;
    let entry_block = &function.blocks[0];
    for (index, inst) in entry_block.insts[..diamond.compare].iter().enumerate() {
        if index == diamond.save {
            continue;
        }
        lower_checked(&mut lowerer, inst)?;
    }
    let compare = &entry_block.insts[diamond.compare];
    let (a, b) = compare_operands(compare)?;
    let a = lowerer.operand(compare, a, Kind::I32)?;
    let b = lowerer.operand(compare, b, Kind::I32)?;
    let block = lowerer.block;
    let condition = lowerer.m.cmp(block, pred::EQ, a, b)?;
    let prefix = lowerer.values.clone();

    let then_dx = lowerer.m.new_block();
    let else_dx = lowerer.m.new_block();
    let join_dx = lowerer.m.new_block();
    lowerer
        .m
        .terminate(entry, Term::CondBr(condition, then_dx, else_dx))?;

    let mut phis: Vec<(usize, V)> = Vec::new();
    for (index, join) in diamond.joins.iter().enumerate() {
        if join.then_value != join.else_value {
            let phi = lowerer.m.phi(join_dx, lowerer.types.i32)?;
            phis.push((index, phi));
        }
    }

    let mut then_edges: Vec<Option<V>> = vec![None; diamond.joins.len()];
    lowerer.block = then_dx;
    lowerer.values = prefix.clone();
    lower_arm_instructions(&mut lowerer, function, diamond.then_block)?;
    for &(index, _) in &phis {
        let join = &diamond.joins[index];
        let typed = *lowerer
            .values
            .get(&join.then_value)
            .ok_or_else(|| unsupported_at(&function.blocks[diamond.then_block]))?;
        then_edges[index] = Some(lowerer.as_kind(typed, Kind::I32)?);
    }
    lowerer.m.terminate(then_dx, Term::Br(join_dx))?;

    let mut else_edges: Vec<Option<V>> = vec![None; diamond.joins.len()];
    lowerer.block = else_dx;
    lowerer.values = prefix.clone();
    map_transition_phis(&mut lowerer, function, diamond, &prefix);
    lower_arm_instructions(&mut lowerer, function, diamond.else_block)?;
    for &(index, _) in &phis {
        let join = &diamond.joins[index];
        let typed = *lowerer
            .values
            .get(&join.else_value)
            .ok_or_else(|| unsupported_at(&function.blocks[diamond.else_block]))?;
        else_edges[index] = Some(lowerer.as_kind(typed, Kind::I32)?);
    }
    lowerer.m.terminate(else_dx, Term::Br(join_dx))?;

    for &(index, phi) in &phis {
        let then_value = then_edges[index]
            .ok_or_else(|| ShaderError::internal("a join phi without a then edge"))?;
        let else_value = else_edges[index]
            .ok_or_else(|| ShaderError::internal("a join phi without an else edge"))?;
        lowerer
            .m
            .set_phi(phi, vec![(then_value, then_dx), (else_value, else_dx)])?;
    }

    lowerer.block = join_dx;
    let mut suffix = prefix;
    for (index, join) in diamond.joins.iter().enumerate() {
        let value = if join.then_value == join.else_value {
            *suffix.get(&join.then_value).ok_or_else(|| {
                ShaderError::internal("a join reads a value its entry did not materialize")
            })?
        } else {
            Typed {
                v: phis
                    .iter()
                    .find(|&&(phi_index, _)| phi_index == index)
                    .map(|&(_, phi)| phi)
                    .ok_or_else(|| ShaderError::internal("a join without a phi"))?,
                kind: Kind::I32,
            }
        };
        if let Some(phi) = join.c_phi {
            suffix.insert(phi, value);
        }
        if let Some(phi) = join.e_phi {
            suffix.insert(phi, value);
        }
    }
    lowerer.values = suffix;
    let join_block = &function.blocks[diamond.join];
    for inst in &join_block.insts[1..join_block.insts.len() - 1] {
        lower_checked(&mut lowerer, inst)?;
    }
    Ok(lowerer)
}

/// Maps every transition phi in the else arm to its entry-side incoming value, so the arm reads
/// the state the entry carried into the merge and never a value only the then arm wrote.
fn map_transition_phis(
    lowerer: &mut Lowerer,
    function: &ir::Function,
    diamond: &ExecDiamond,
    prefix: &HashMap<ir::Value, Typed>,
) {
    let transition = &function.blocks[diamond.transition];
    let Some(position) = transition.preds.iter().position(|&pred| pred == 0) else {
        return;
    };
    for phi in &transition.phis {
        let Some(&incoming) = phi.args.get(position) else {
            continue;
        };
        if let Some(&typed) = prefix.get(&incoming) {
            lowerer.values.insert(phi.value, typed);
        }
    }
}

/// Lowers an arm's body in the current block, without its closing `s_branch`.
fn lower_arm_instructions(
    lowerer: &mut Lowerer,
    function: &ir::Function,
    block: usize,
) -> Result<(), ShaderError> {
    for inst in arm_body(function, block)? {
        lower_checked(lowerer, inst)?;
    }
    Ok(())
}

/// Lowers one instruction of one of the two C4 shapes, refusing a VALU operand mode the shape
/// does not model before anything is emitted for it.
fn lower_checked(lowerer: &mut Lowerer, inst: &ir::Inst) -> Result<(), ShaderError> {
    if super::is_vector_alu(inst.name()) {
        plain_operands(inst)?;
    }
    lowerer.lower_inst(inst)
}

/// The plain VOP1/VOP2/VOP3 forms only: no SDWA/DPP/SDST encoding and no `ABS`, `CLAMP`, `NEG`,
/// `OMOD` or `OP_SEL` modifier, so a lowered instruction is exactly the unmodified operation its
/// mnemonic names. C3's straight-line path predates this check and does not run it.
fn plain_operands(inst: &ir::Inst) -> Result<(), ShaderError> {
    if !matches!(
        inst.instr.encoding,
        Encoding::Vop1
            | Encoding::Vop1InstLiteral
            | Encoding::Vop2
            | Encoding::Vop2InstLiteral
            | Encoding::Vop3
            | Encoding::Vop3InstLiteral
    ) {
        return Err(unsupported(inst));
    }
    for name in ["ABS", "CLAMP", "NEG", "OMOD", "OP_SEL"] {
        if inst.instr.fields.get(name).unwrap_or(0) != 0 {
            return Err(unsupported(inst));
        }
    }
    Ok(())
}

/// An 8-bit SOPC source field; `0xff` names the instruction's literal dword.
fn source(inst: &ir::Inst, name: &str) -> Result<Operand, ShaderError> {
    let code = crate::lower::field(inst, name)?;
    if code == 0xff {
        let literal = inst
            .instr
            .fields
            .literal()
            .ok_or_else(|| unsupported(inst))?;
        return Ok(Operand::Literal(literal));
    }
    crate::isa::scalar_operand(code).ok_or_else(|| unsupported(inst))
}

/// The register a scalar operand reads, or `None` for a literal or inline constant.
fn scalar_reg(operand: Operand) -> Option<Reg> {
    Some(match operand {
        Operand::Sgpr(code) => Reg::S(code),
        Operand::Ttmp(code) => Reg::S(108 + code),
        Operand::Vcc | Operand::VccZ => Reg::S(106),
        Operand::VccHi => Reg::S(107),
        Operand::Exec | Operand::ExecZ => Reg::S(126),
        Operand::ExecHi => Reg::S(127),
        Operand::M0 => Reg::S(124),
        Operand::Scc => Reg::Scc,
        Operand::Null | Operand::Inline(_) | Operand::InlineF32(_) | Operand::Literal(_) => {
            return None;
        }
        // A SOPC source field is 8 bits, so it cannot name a VGPR; a mutated IR would not
        // lower as the shape proves.
        Operand::Vgpr(_) => return None,
    })
}

/// The refusal for a block whose exit is outside the shape.
fn unsupported_at(block: &ir::Block) -> ShaderError {
    match block.insts.last() {
        Some(inst) => unsupported(inst),
        None => ShaderError::Malformed {
            pc: block.pc,
            what: "a block without instructions",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dxil::bitcode::{Cast, Module, Op, TypeDef};
    use crate::generated::Opcode;
    use crate::isa::Instr;
    use crate::lower::test_support::*;

    fn cmp_eq(a: u8, b: u8) -> Instr {
        with(
            Opcode::SCmpEqU32,
            &[("SSRC0", u32::from(a)), ("SSRC1", u32::from(b))],
        )
    }

    fn cbranch(opcode: Opcode, delta: i16) -> Instr {
        with(opcode, &[("SIMM16", u32::from(delta as u16))])
    }

    fn branch(delta: i16) -> Instr {
        with(Opcode::SBranch, &[("SIMM16", u32::from(delta as u16))])
    }

    /// The same forward diamond the integration test validates: entry compare, integer
    /// fall-through arm, f32 branch target, a join that merges both arm values and the root
    /// dword s2, and a store of the merged result.
    fn diamond(branch_opcode: Opcode) -> Vec<Instr> {
        vec![
            cmp_eq(0, 1),
            cbranch(branch_opcode, 3),
            mov_v(6, 2),
            mov_v(2, 3),
            branch(4),
            mov_v(6, 2),
            mov_v(2, 240),
            mov_v(3, 242),
            vop2(Opcode::VAddF32, 2, 256 + 2, 3),
            vop2(Opcode::VAddNcU32, 2, 256 + 2, 6),
            mov_v(4, 128),
            mov_v(5, 128),
            global(Opcode::GlobalStoreDword, 4, 2),
            Instr::canonical(Opcode::SEndpgm),
        ]
    }

    fn built_diamond(branch_opcode: Opcode) -> Built {
        let function = function(&diamond(branch_opcode), &iface());
        super::try_build(&function, &iface())
            .expect("the diamond lowers")
            .expect("the diamond is not the C3 path")
    }

    /// The block an instruction lives in.
    fn block_of(m: &Module, value: V) -> Option<usize> {
        let V::Inst(index) = value else {
            return None;
        };
        m.blocks
            .iter()
            .position(|block| block.phis.contains(&index) || block.body.contains(&index))
    }

    /// The indices of every instruction a written block calls `name` on.
    fn calls(m: &Module, name: &str) -> Vec<u32> {
        let mut found = Vec::new();
        for block in &m.blocks {
            for &index in block.phis.iter().chain(&block.body) {
                if let Some(Op::Call(f, _)) = m.insts.get(index as usize).map(|inst| &inst.op)
                    && m.funcs[*f as usize].name == name
                {
                    found.push(index);
                }
            }
        }
        found
    }

    /// The refusal `try_build` gives; a lowered or delegated program is a test failure.
    fn refusal(function: &ir::Function) -> ShaderError {
        match super::try_build(function, &iface()) {
            Err(error) => error,
            Ok(Some(_)) => panic!("the program lowered, expected a refusal"),
            Ok(None) => panic!("the program delegated to C3, expected a refusal"),
        }
    }

    #[test]
    fn both_scc_polarities_branch_on_one_bit_and_keep_the_same_arms() {
        for (branch_opcode, inverted) in
            [(Opcode::SCbranchScc1, false), (Opcode::SCbranchScc0, true)]
        {
            let built = built_diamond(branch_opcode);
            let m = &built.module;
            let Some(Term::CondBr(condition, taken, falls)) = m.blocks[0].term else {
                panic!("the entry ends in a conditional branch");
            };
            assert_ne!(taken, falls, "two arms");
            let compare = m.blocks[0]
                .body
                .iter()
                .copied()
                .find(|&index| matches!(m.insts[index as usize].op, Op::Cmp(pred::EQ, ..)))
                .expect("the lowered compare");
            assert!(
                matches!(
                    m.types.get(m.insts[compare as usize].ty.0 as usize),
                    Some(TypeDef::Int(1))
                ),
                "SCC is carried as one bit"
            );
            if inverted {
                let V::Inst(index) = condition else {
                    panic!("the scc0 condition is an instruction");
                };
                match m.insts[index as usize].op {
                    Op::Bin(Bin::Xor, value, one) => {
                        assert_eq!(value, V::Inst(compare), "scc0 inverts the compare");
                        assert_eq!(m.int_value(one), Some(-1), "i1 true");
                    }
                    _ => panic!("scc0 lowers as the inverted compare"),
                }
            } else {
                assert_eq!(condition, V::Inst(compare), "scc1 branches on the compare");
            }
            let float_arm = m.blocks[taken].body.iter().any(|&index| {
                matches!(m.insts[index as usize].op, Op::Bin(Bin::Add, ..))
                    && matches!(
                        m.types.get(m.insts[index as usize].ty.0 as usize),
                        Some(TypeDef::Float)
                    )
            });
            assert!(float_arm, "the branch target is the f32 arm");
            assert!(
                !m.blocks[falls].body.iter().any(|&index| {
                    matches!(m.insts[index as usize].op, Op::Bin(Bin::Add, ..))
                        && matches!(
                            m.types.get(m.insts[index as usize].ty.0 as usize),
                            Some(TypeDef::Float)
                        )
                }),
                "the fall-through arm is the integer one"
            );
        }
    }

    #[test]
    fn join_phi_incoming_edges_match_the_emitted_arms() {
        let built = built_diamond(Opcode::SCbranchScc1);
        let m = &built.module;
        let Some(Term::CondBr(_, taken, falls)) = m.blocks[0].term else {
            panic!("the entry branch");
        };
        let join = m
            .blocks
            .iter()
            .position(|block| matches!(block.term, Some(Term::Ret)))
            .expect("the join");
        assert_eq!(
            m.blocks[join].phis.len(),
            1,
            "the mixed dword survives; the root-input merge folds to its one value"
        );
        let phi = m.blocks[join].phis[0];
        let Op::Phi(incoming) = &m.insts[phi as usize].op else {
            panic!("a join phi");
        };
        assert_eq!(incoming.len(), 2, "one incoming per emitted predecessor");
        let edges: Vec<usize> = incoming.iter().map(|&(_, block)| block).collect();
        assert!(
            edges.contains(&taken) && edges.contains(&falls),
            "the phi names the blocks the conditional branch actually selects"
        );

        let (float_value, edge) = *incoming
            .iter()
            .find(|&&(_, block)| block == taken)
            .expect("the f32 edge");
        assert_eq!(edge, taken);
        assert_eq!(
            block_of(m, float_value),
            Some(taken),
            "the conversion is in the arm that defines the float"
        );
        let V::Inst(cast) = float_value else {
            panic!("the f32 edge carries a bitcast");
        };
        assert!(matches!(
            m.insts[cast as usize].op,
            Op::Cast(Cast::Bitcast, _)
        ));
        assert!(
            matches!(
                m.types.get(m.insts[cast as usize].ty.0 as usize),
                Some(TypeDef::Int(32))
            ),
            "the join value is normalized to i32"
        );

        let (integer_value, fall_edge) = *incoming
            .iter()
            .find(|&&(_, block)| block == falls)
            .expect("the integer edge");
        assert_eq!(fall_edge, falls);
        assert_eq!(
            block_of(m, integer_value),
            Some(0),
            "the root dword dominates the edge from the entry"
        );
        assert_ne!(float_value, integer_value, "the two arms differ");
    }

    #[test]
    fn root_inputs_are_materialized_in_the_entry() {
        let built = built_diamond(Opcode::SCbranchScc0);
        let m = &built.module;
        let loads = calls(m, "dx.op.cbufferLoadLegacy.i32");
        assert_eq!(loads.len(), 1, "one shared root row read");
        assert_eq!(
            block_of(m, V::Inst(loads[0])),
            Some(0),
            "the root dword is read in the entry, before the branch"
        );
        let handles = calls(m, "dx.op.createHandleFromBinding");
        assert_eq!(handles.len(), 1, "one root CBV handle");
        assert_eq!(
            block_of(m, V::Inst(handles[0])),
            Some(0),
            "the handle dominates both arms"
        );
    }

    #[test]
    fn an_entry_prefix_lowers_before_the_branch() {
        // `s4 = 5; SCC = (s0 == s4)`: a proven-uniform computed SGPR as the second operand.
        let instrs = vec![
            mov_s(4, 133),
            cmp_eq(0, 4),
            cbranch(Opcode::SCbranchScc1, 3),
            mov_v(6, 2),
            mov_v(2, 3),
            branch(4),
            mov_v(6, 2),
            mov_v(2, 240),
            mov_v(3, 242),
            vop2(Opcode::VAddF32, 2, 256 + 2, 3),
            vop2(Opcode::VAddNcU32, 2, 256 + 2, 6),
            mov_v(4, 128),
            mov_v(5, 128),
            global(Opcode::GlobalStoreDword, 4, 2),
            Instr::canonical(Opcode::SEndpgm),
        ];
        let function = function(&instrs, &iface());
        let built = super::try_build(&function, &iface())
            .expect("the prefix diamond lowers")
            .expect("not the C3 path");
        let m = &built.module;
        let compare = m.blocks[0]
            .body
            .iter()
            .copied()
            .find(|&index| matches!(m.insts[index as usize].op, Op::Cmp(pred::EQ, ..)))
            .expect("the compare");
        let Op::Cmp(pred::EQ, a, b) = m.insts[compare as usize].op else {
            panic!("the integer compare");
        };
        assert!(
            m.int_value(a) == Some(5) || m.int_value(b) == Some(5),
            "the entry's s4 = 5 reaches the compare"
        );
    }

    #[test]
    fn the_single_block_c3_program_still_delegates() {
        let function = function(
            &[mov_v(0, 128), Instr::canonical(Opcode::SEndpgm)],
            &iface(),
        );
        assert!(
            super::try_build(&function, &iface())
                .expect("the straight-line shape delegates")
                .is_none(),
            "C3 keeps its single-block path"
        );
    }

    #[test]
    fn a_uniform_diamond_group_outside_one_1d_group_is_unsupported() {
        // Both C4 forms are one 1-D group of 1..=1024 invocations. The pinned validator rejects
        // `[1025, 1, 1]`; a multidimensional or empty group is outside the proved shape.
        for threads in [[4, 2, 1], [0, 1, 1], [1025, 1, 1]] {
            let mut iface = iface();
            iface.threads = threads;
            let function = function(&diamond(Opcode::SCbranchScc1), &iface);
            assert_eq!(
                refusal_with(&function, &iface),
                ShaderError::Unsupported {
                    pc: 0,
                    mnemonic: "s_cmp_eq_u32",
                },
                "{threads:?}: outside the C4 group shape"
            );
        }
    }

    #[test]
    fn a_c3_single_block_program_keeps_a_multidimensional_group() {
        // The guard is after the C3 single-block fast path: a straight-line program keeps the
        // group the interface declares.
        let mut iface = iface();
        iface.threads = [4, 2, 1];
        let out = translated(&[mov_v(0, 128), Instr::canonical(Opcode::SEndpgm)], &iface);
        assert_eq!(&out.dxil[..4], b"DXBC", "the C3 container");
    }

    #[test]
    fn an_arm_emptied_by_a_dropped_nop_contributes_its_entry_value() {
        // `s_nop` is a scheduling hint the IR drops, so the branch target `T` is a reachable
        // block with no instructions that falls through to the join. Its lane keeps the entry's
        // `v1 = 2`; the other arm writes 5. The join phi must carry both.
        let items = vec![
            Item::Inst(mov_v(1, 130)), // v1 = 2
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "T"),
            Item::Inst(mov_v(1, 133)), // v1 = 5
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
            Item::Inst(Instr::canonical(Opcode::SNop)), // dropped: T has no instructions
            Item::Label("J"),
            Item::Inst(mov_v(4, 128)),
            Item::Inst(mov_v(5, 129)),
            Item::Inst(global(Opcode::GlobalStoreDword, 4, 1)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
        ];
        let function = function(&assemble(&items), &iface());
        let built = super::try_build(&function, &iface())
            .expect("the empty arm lowers")
            .expect("the diamond is not the C3 path");
        let m = &built.module;
        let Some(Term::CondBr(_, taken_dx, falls_dx)) = m.blocks[0].term else {
            panic!("the entry ends in the conditional branch");
        };
        let join = m
            .blocks
            .iter()
            .position(|block| matches!(block.term, Some(Term::Ret)))
            .expect("the join");
        assert_eq!(m.blocks[join].phis.len(), 1, "the joined v1");
        let phi = m.blocks[join].phis[0];
        let Op::Phi(incoming) = &m.insts[phi as usize].op else {
            panic!("a join phi");
        };
        assert_eq!(incoming.len(), 2, "one incoming per emitted predecessor");
        let on = |block: usize| {
            incoming
                .iter()
                .find(|&&(_, edge)| edge == block)
                .map(|&(value, _)| m.int_value(value))
        };
        assert_eq!(
            on(taken_dx),
            Some(Some(2)),
            "the arm emptied by the dropped nop contributes the entry's v1 = 2"
        );
        assert_eq!(
            on(falls_dx),
            Some(Some(5)),
            "the written arm contributes v1 = 5"
        );
    }

    #[test]
    fn an_scc_producer_other_than_cmp_eq_u32_is_unsupported() {
        let function = function(
            &[
                sop2(Opcode::SAndB32, 0, 0, 1),
                cbranch(Opcode::SCbranchScc1, 1),
                Instr::canonical(Opcode::SEndpgm),
                Instr::canonical(Opcode::SEndpgm),
            ],
            &iface(),
        );
        let error = refusal(&function);
        assert_eq!(
            error,
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "s_and_b32",
            }
        );
    }

    #[test]
    fn a_per_lane_compare_operand_is_unsupported() {
        // `s_cmp_eq_u32 vcc, s0`: VCC is a lane mask, not a proven-uniform scalar.
        let function = function(
            &[
                with(Opcode::SCmpEqU32, &[("SSRC0", 106), ("SSRC1", 0)]),
                cbranch(Opcode::SCbranchScc1, 1),
                Instr::canonical(Opcode::SEndpgm),
                Instr::canonical(Opcode::SEndpgm),
            ],
            &iface(),
        );
        let error = refusal(&function);
        assert_eq!(
            error,
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "s_cmp_eq_u32",
            }
        );
    }

    #[test]
    fn a_back_edge_from_an_arm_is_unsupported() {
        let mut function = function(&diamond(Opcode::SCbranchScc1), &iface());
        let Exit::Branch { not_taken, .. } = function.blocks[0].exit else {
            panic!("the entry branch");
        };
        function.blocks[not_taken].exit = Exit::Jump(0);
        let error = refusal(&function);
        assert_eq!(
            error,
            ShaderError::Unsupported {
                pc: 4,
                mnemonic: "s_branch",
            }
        );
    }

    #[test]
    fn a_branch_target_past_the_function_is_malformed() {
        let mut function = function(&diamond(Opcode::SCbranchScc1), &iface());
        function.blocks[0].exit = Exit::Branch {
            taken: 99,
            not_taken: 1,
        };
        let error = refusal(&function);
        assert_eq!(
            error,
            ShaderError::Malformed {
                pc: 1,
                what: "a conditional branch target past the function",
            }
        );
    }

    /// The refusal `try_build` gives for a chosen interface.
    fn refusal_with(function: &ir::Function, iface: &ComputeInterface) -> ShaderError {
        match super::try_build(function, iface) {
            Err(error) => error,
            Ok(Some(_)) => panic!("the program lowered, expected a refusal"),
            Ok(None) => panic!("the program delegated to C3, expected a refusal"),
        }
    }

    /// The uniform diamond with a computed entry prefix: `s4 = 5` before the compare.
    fn prefixed_diamond() -> Vec<Instr> {
        vec![
            mov_s(4, 133),
            cmp_eq(0, 4),
            cbranch(Opcode::SCbranchScc1, 3),
            mov_v(6, 2),
            mov_v(2, 3),
            branch(4),
            mov_v(6, 2),
            mov_v(2, 240),
            mov_v(3, 242),
            vop2(Opcode::VAddF32, 2, 256 + 2, 3),
            vop2(Opcode::VAddNcU32, 2, 256 + 2, 6),
            mov_v(4, 128),
            mov_v(5, 128),
            global(Opcode::GlobalStoreDword, 4, 2),
            Instr::canonical(Opcode::SEndpgm),
        ]
    }

    /// The uniform diamond refuses a mask write: the arm and entry paths lower through the C3
    /// scalar ALU, whose destination must be an ordinary SGPR.
    #[test]
    fn the_uniform_diamond_refuses_a_mask_write() {
        for (name, mask) in [
            ("s_mov_b32", mov_s(126, 128)),
            ("s_and_b32", sop2(Opcode::SAndB32, 126, 0, 1)),
        ] {
            let mut arm = diamond(Opcode::SCbranchScc1);
            arm[2] = mask.clone();
            assert_eq!(
                refusal(&function(&arm, &iface())),
                ShaderError::Unsupported {
                    pc: 2,
                    mnemonic: name
                },
                "an arm's `{name} exec`"
            );

            let mut prefix = prefixed_diamond();
            prefix[0] = mask;
            assert_eq!(
                refusal(&function(&prefix, &iface())),
                ShaderError::Unsupported {
                    pc: 0,
                    mnemonic: name
                },
                "an entry prefix's `{name} exec`"
            );
        }
    }

    /// The dword PC of the instruction at `index`, from the encoded widths.
    fn instr_pc(instrs: &[Instr], index: usize) -> usize {
        instrs[..index]
            .iter()
            .map(|inst| usize::from(inst.len))
            .sum()
    }

    /// A VOP3 `v_fma_f32` carrying the operand modifier `name`: a mode the C4 shapes do not
    /// model.
    fn modified_fma(name: &str, dst: u8, a: u8, b: u8, c: u8) -> Instr {
        let mut instr = vop3(
            Opcode::VFmaF32,
            dst,
            256 + u32::from(a),
            256 + u32::from(b),
            256 + u32::from(c),
        );
        assert!(instr.fields.set(name, 1), "v_fma_f32 declares {name}");
        instr
    }

    /// A `v_mov_b32` in the VOP1 SDWA encoding: an operand mode the C4 shapes do not model.
    fn sdwa_mov_v(dst: u8, src: u8) -> Instr {
        let mut instr = Instr::new(Opcode::VMovB32, Encoding::Vop1VopSdwa);
        for (name, value) in [
            ("SRC0", 0xf9), // the marker the SDWA encoding's condition selects on
            ("VDST", u32::from(dst)),
            ("VSRC0", u32::from(src)),
            ("S0", 0), // the source is a VGPR base, not a scalar code
            ("DST_SEL", 6),
            ("SRC0_SEL", 6),
        ] {
            assert!(instr.fields.set(name, value), "no field {name}");
        }
        instr
    }

    #[test]
    fn a_vector_modifier_in_a_uniform_arm_is_unsupported() {
        // The fall-through arm's `v2 = 3` becomes a negated multiply-add: the diamond would
        // lower it as an unmodified FMad and quietly negate one operand.
        let mut instrs = diamond(Opcode::SCbranchScc1);
        let at = 3;
        instrs[at] = modified_fma("NEG", 2, 6, 6, 6);
        // The VOP3 form is two dwords wide. The entry branch must reach one dword further to
        // the taken arm; the arm's own branch moves with its target and keeps its distance.
        let target = instr_pc(&instrs, 5);
        let here = instr_pc(&instrs, 1);
        instrs[1] = cbranch(Opcode::SCbranchScc1, (target - here - 1) as i16);
        let pc = instr_pc(&instrs, at);
        assert_eq!(
            refusal(&function(&instrs, &iface())),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_fma_f32",
            }
        );
    }

    // --- the canonical EXEC diamond ---

    use std::collections::HashMap;

    use crate::generated::Encoding;

    /// One item of the canonical EXEC fixture: an instruction, a branch to a label, or the
    /// label itself. Branch offsets are patched from the assembled dword positions.
    enum Item {
        Inst(Instr),
        Branch(Opcode, &'static str),
        Label(&'static str),
    }

    fn exec_compare(vop3: bool, lane: u8) -> Instr {
        if vop3 {
            with(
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

    fn with_offset(opcode: Opcode, addr: u8, data: u8, offset: u32) -> Instr {
        with(
            opcode,
            &[
                ("ADDR", u32::from(addr)),
                ("DATA", u32::from(data)),
                ("SADDR", 125),
                ("OFFSET", offset),
            ],
        )
    }

    /// The canonical EXEC `if/else` from the design, in the unit tests' layout: the result v1
    /// starts at 2 in the entry and is overwritten to 5 on the then path only; the else arm
    /// reads v1 through the transition phi and stores it at 4*x+32; each arm stores to its own
    /// window-1 range; the suffix stores the joined value at 4*x+64.
    fn exec_items(wave64: bool, vop3: bool) -> Vec<Item> {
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
        vec![
            Item::Inst(vop2(Opcode::VLshlrevB32, 2, 130, 0)),
            Item::Inst(mov_v(1, 130)), // v1 = 2
            Item::Inst(with(mov, &[("SDST", 8), ("SSRC0", 126)])),
            Item::Inst(mov_v(3, 128)),
            Item::Inst(global(Opcode::GlobalLoadDword, 2, 4)),
            Item::Inst(exec_compare(vop3, 4)),
            Item::Branch(Opcode::SCbranchExecz, "C"),
            Item::Label("B"),
            Item::Inst(mov_v(1, 133)), // v1 = 5
            Item::Inst(mov_v(4, 129)),
            Item::Inst(vop2(Opcode::VAddNcU32, 5, 128, 2)),
            Item::Inst(mov_v(6, 129)),
            Item::Inst(global(Opcode::GlobalStoreDword, 5, 4)),
            Item::Label("C"),
            Item::Inst(with(andn2, &[("SDST", 126), ("SSRC0", 8), ("SSRC1", 126)])),
            Item::Branch(Opcode::SCbranchExecz, "E"),
            Item::Label("D"),
            Item::Inst(mov_v(6, 129)),
            Item::Inst(vop2(Opcode::VAddNcU32, 5, 160, 2)),
            Item::Inst(global(Opcode::GlobalStoreDword, 5, 1)),
            Item::Label("E"),
            Item::Inst(with(mov, &[("SDST", 126), ("SSRC0", 8)])),
            Item::Inst(mov_v(3, 129)),
            Item::Inst(with_offset(Opcode::GlobalStoreDword, 2, 1, 64)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
        ]
    }

    /// Assembles the items, patching every branch from the dword positions of the labels.
    fn assemble(items: &[Item]) -> Vec<Instr> {
        let mut pc_of = Vec::with_capacity(items.len());
        let mut labels = HashMap::new();
        let mut pc = 0usize;
        for item in items {
            pc_of.push(pc);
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
                    let target = *labels.get(label).expect("a defined branch label");
                    let delta = target as i64 - (pc_of[index] as i64 + 1);
                    let mut inst = Instr::canonical(*opcode);
                    assert!(inst.fields.set("SIMM16", delta as i16 as u16 as u32));
                    instrs.push(inst);
                }
                Item::Label(_) => {}
            }
        }
        instrs
    }

    /// The dword PC of the item at `index`: the sum of the widths before it.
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

    fn exec_iface() -> ComputeInterface {
        let mut iface = iface();
        iface.threads = [8, 1, 1];
        iface
    }

    /// The refusal `try_build` gives for the EXEC fixture's interface.
    fn exec_refusal(function: &ir::Function) -> ShaderError {
        refusal_with(function, &exec_iface())
    }

    /// The recognized EXEC diamond lowered into a module, before the clean-up passes.
    fn lowered_exec(items: &[Item], iface: &ComputeInterface) -> Lowerer {
        let function = function(&assemble(items), iface);
        let diamond = super::recognize_exec(&function, iface).expect("the EXEC diamond");
        super::build_exec(&function, iface, &diamond).expect("the EXEC diamond lowers")
    }

    /// Every `dx.op.<name>` call with the block that holds it, in layout order.
    fn call_sites(m: &Module, name: &str) -> Vec<(usize, u32)> {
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

    /// The three blocks of the emitted per-lane diamond: then, else and join.
    fn exec_blocks(m: &Module) -> (usize, usize, usize) {
        let Some(Term::CondBr(_, then_dx, else_dx)) = m.blocks[0].term else {
            panic!("the entry ends in the per-lane conditional branch");
        };
        let join = |block: usize| match m.blocks[block].term {
            Some(Term::Br(join)) => join,
            _ => panic!("an arm ends in a branch to the join"),
        };
        assert_eq!(join(then_dx), join(else_dx), "both arms reach one join");
        (then_dx, else_dx, join(then_dx))
    }

    #[test]
    fn the_exec_diamond_places_each_memory_op_in_its_branch_block() {
        let lowerer = lowered_exec(&exec_items(false, false), &exec_iface());
        let m = &lowerer.m;
        let (then_dx, else_dx, join) = exec_blocks(m);

        let loads = call_sites(m, "dx.op.rawBufferLoad.i32");
        assert_eq!(loads.len(), 1, "the entry's window-0 load");
        assert_eq!(loads[0].0, 0, "the load is in the entry");
        assert!(
            !m.blocks[0].body.iter().any(|&index| matches!(
                m.insts[index as usize].op,
                Op::Call(f, _) if m.funcs[f as usize].name == "dx.op.rawBufferStore.i32"
            )),
            "the entry stores nothing"
        );

        let stores = call_sites(m, "dx.op.rawBufferStore.i32");
        assert_eq!(stores.len(), 3, "one per arm and one after the join");
        for block in [then_dx, else_dx, join] {
            assert_eq!(
                stores.iter().filter(|&&(site, _)| site == block).count(),
                1,
                "block {block} holds exactly its own store before optimization"
            );
        }
    }

    #[test]
    fn the_else_arm_reads_the_entry_value_through_the_transition_phi() {
        let lowerer = lowered_exec(&exec_items(false, false), &exec_iface());
        let m = &lowerer.m;
        let (_, else_dx, _) = exec_blocks(m);
        let stores = call_sites(m, "dx.op.rawBufferStore.i32");
        let (_, store) = *stores
            .iter()
            .find(|&&(block, _)| block == else_dx)
            .expect("the else arm's store");
        let Op::Call(_, args) = &m.insts[store as usize].op else {
            panic!("the raw buffer store call");
        };
        assert_eq!(
            m.int_value(args[4]),
            Some(2),
            "the else arm stores the value the entry carried, not the then arm's write"
        );
    }

    /// `v0` is the local invocation X (SV_GroupThreadID.x), not the dispatch-wide X. A
    /// `dx.op.threadId` (93) would read another group's X and store into another group's output
    /// once the dispatch has more than one group; the EXEC shape proves one group, so the entry
    /// must materialize `dx.op.threadIdInGroup` (95).
    #[test]
    fn the_exec_diamond_uses_group_local_x() {
        let lowerer = lowered_exec(&exec_items(false, false), &exec_iface());
        let m = &lowerer.m;
        let group_local = call_sites(m, "dx.op.threadIdInGroup.i32");
        assert_eq!(group_local.len(), 1, "one group-local X");
        assert_eq!(group_local[0].0, 0, "materialized in the entry block");
        let Op::Call(_, args) = &m.insts[group_local[0].1 as usize].op else {
            panic!("the thread-id call");
        };
        assert_eq!(
            m.int_value(args[0]),
            Some(95),
            "ThreadIdInGroup, not ThreadId (93)"
        );
        assert!(
            call_sites(m, "dx.op.threadId.i32").is_empty(),
            "dispatch-wide X would address another group"
        );
        let shift = m.blocks[0]
            .body
            .iter()
            .copied()
            .find(|&index| matches!(m.insts[index as usize].op, Op::Bin(Bin::Shl, ..)))
            .expect("the entry's 4 * X");
        let Op::Bin(Bin::Shl, value, _) = m.insts[shift as usize].op else {
            panic!("the shift");
        };
        assert_eq!(
            value,
            V::Inst(group_local[0].1),
            "the entry's shift reads the group-local X"
        );
    }

    #[test]
    fn the_suffix_reads_the_projected_join_phi() {
        let lowerer = lowered_exec(&exec_items(false, false), &exec_iface());
        let m = &lowerer.m;
        let (then_dx, else_dx, join) = exec_blocks(m);
        let stores = call_sites(m, "dx.op.rawBufferStore.i32");
        let (_, store) = *stores
            .iter()
            .find(|&&(block, _)| block == join)
            .expect("the join's store");
        let Op::Call(_, args) = &m.insts[store as usize].op else {
            panic!("the raw buffer store call");
        };
        let V::Inst(value) = args[4] else {
            panic!("the joined value is a phi");
        };
        assert!(
            m.blocks[join].phis.contains(&value),
            "the suffix reads the join's phi, not the serial transition merge"
        );
        let Op::Phi(incoming) = &m.insts[value as usize].op else {
            panic!("a phi instruction");
        };
        let blocks: Vec<usize> = incoming.iter().map(|&(_, block)| block).collect();
        assert!(blocks.contains(&then_dx) && blocks.contains(&else_dx));
        let mut values: Vec<i64> = incoming
            .iter()
            .filter_map(|&(v, _)| m.int_value(v))
            .collect();
        values.sort_unstable();
        assert_eq!(values, [2, 5], "the two projected arm contributions");
    }

    #[test]
    fn an_arm_may_close_with_an_explicit_branch() {
        let mut items = exec_items(false, false);
        for label in ["C", "E"] {
            let at = label_index(&items, label);
            items.insert(at, Item::Branch(Opcode::SBranch, label));
        }
        let lowerer = lowered_exec(&items, &exec_iface());
        assert_eq!(
            call_sites(&lowerer.m, "dx.op.rawBufferStore.i32").len(),
            3,
            "the explicit arm branches lower to the same projection"
        );
    }

    #[test]
    fn the_wave64_mask_width_lowers_with_the_same_projection() {
        let lowerer = lowered_exec(&exec_items(true, false), &{
            let mut iface = exec_iface();
            iface.wave64 = true;
            iface
        });
        let (then_dx, else_dx, join) = exec_blocks(&lowerer.m);
        assert!(then_dx != else_dx && join != then_dx);
    }

    #[test]
    fn a_mask_width_that_does_not_match_the_wave_is_unsupported() {
        // b32 bookkeeping in a wave64 program.
        let mut wave64 = exec_iface();
        wave64.wave64 = true;
        assert_eq!(
            refusal_with(
                &function(&assemble(&exec_items(false, false)), &wave64),
                &wave64
            ),
            ShaderError::Unsupported {
                pc: 2,
                mnemonic: "s_mov_b32",
            }
        );
        // b64 bookkeeping in a wave32 program.
        assert_eq!(
            exec_refusal(&function(
                &assemble(&exec_items(true, false)),
                &exec_iface()
            )),
            ShaderError::Unsupported {
                pc: 2,
                mnemonic: "s_mov_b64",
            }
        );
    }

    #[test]
    fn a_mismatched_saved_register_is_unsupported() {
        let mut items = exec_items(false, false);
        let at = item_index(&items, "s_andn2_b32", 0);
        set_field(&mut items, at, "SSRC0", 10);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: 14,
                mnemonic: "s_andn2_b32",
            }
        );
    }

    #[test]
    fn an_aliasing_saved_register_is_unsupported() {
        // The saved mask read as an ordinary operand of a then-arm instruction.
        let mut items = exec_items(false, false);
        let at = label_index(&items, "B") + 1;
        items.insert(at, Item::Inst(mov_v(4, 8)));
        let pc = item_pc(&items, at);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_mov_b32",
            },
            "a read of the saved mask outside the andn2 and the restore"
        );

        // The saved mask written outside the save. A scalar write cannot appear in an arm, so
        // the entry prefix is where the saved-register rule refuses it before the others do.
        let mut items = exec_items(false, false);
        let at = item_index(&items, "s_mov_b32", 0) + 1;
        items.insert(at, Item::Inst(mov_s(8, 128)));
        let pc = item_pc(&items, at);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_mov_b32",
            },
            "a write of the saved mask outside the save"
        );
    }

    #[test]
    fn a_predicate_modifier_is_unsupported() {
        let mut items = exec_items(false, true);
        let at = item_index(&items, "v_cmpx_eq_u32", 0);
        set_field(&mut items, at, "NEG", 1);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: 6,
                mnemonic: "v_cmpx_eq_u32",
            }
        );
    }

    #[test]
    fn a_vector_modifier_in_an_exec_arm_is_unsupported() {
        // A VOP3 `v_fma_f32` with `src0` negated in the then arm: the shape admits it by
        // mnemonic alone and would lower an unmodified FMad, silently dropping the negation.
        let mut items = exec_items(false, false);
        let at = label_index(&items, "B") + 1;
        items.insert(at, Item::Inst(modified_fma("NEG", 7, 1, 3, 3)));
        let pc = item_pc(&items, at);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_fma_f32",
            }
        );
    }

    #[test]
    fn a_vector_modifier_in_the_exec_entry_prefix_is_unsupported() {
        // The same negated multiply-add in the entry prefix, before the predicate.
        let mut items = exec_items(false, false);
        let at = item_index(&items, "global_load_dword", 0);
        items.insert(at, Item::Inst(modified_fma("NEG", 7, 1, 2, 3)));
        let pc = item_pc(&items, at);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_fma_f32",
            }
        );
    }

    #[test]
    fn every_vector_modifier_is_unsupported() {
        // `plain_operands` loops over these five names; a misspelt or dropped one would admit
        // the instruction with its modifier silently lost. Each name rides its own VOP3
        // `v_fma_f32` in the then arm.
        for name in ["ABS", "CLAMP", "NEG", "OMOD", "OP_SEL"] {
            let mut items = exec_items(false, false);
            let at = label_index(&items, "B") + 1;
            items.insert(at, Item::Inst(modified_fma(name, 7, 1, 3, 3)));
            let pc = item_pc(&items, at);
            assert_eq!(
                exec_refusal(&function(&assemble(&items), &exec_iface())),
                ShaderError::Unsupported {
                    pc,
                    mnemonic: "v_fma_f32",
                },
                "the `{name}` modifier"
            );
        }
    }

    #[test]
    fn an_sdwa_encoded_arm_instruction_is_unsupported() {
        // A SDWA-encoded `v_mov_b32` in the then arm. This pins the end-to-end refusal, not
        // `plain_operands`' encoding arm: the value lowering already refuses the `0xf9` selector
        // on its own.
        let mut items = exec_items(false, false);
        let at = label_index(&items, "B") + 1;
        items.insert(at, Item::Inst(sdwa_mov_v(7, 1)));
        let pc = item_pc(&items, at);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_mov_b32",
            }
        );
    }

    #[test]
    fn scalar_work_inside_an_arm_is_unsupported() {
        let mut items = exec_items(false, false);
        let at = label_index(&items, "B");
        items.insert(at + 1, Item::Inst(mov_s(4, 128)));
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: 8,
                mnemonic: "s_mov_b32",
            }
        );
    }

    #[test]
    fn an_extra_edge_into_the_region_is_unsupported() {
        let mut function = function(&assemble(&exec_items(false, false)), &exec_iface());
        function.blocks[2].preds.push(4);
        assert_eq!(
            refusal(&function),
            ShaderError::Unsupported {
                pc: 15,
                mnemonic: "s_cbranch_execz",
            }
        );
    }

    #[test]
    fn an_uninitialized_value_needed_after_the_join_is_unsupported() {
        let mut items = exec_items(false, false);
        let at = item_index(&items, "global_store_dword", 2);
        set_field(&mut items, at, "DATA", 7);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: 22,
                mnemonic: "global_store_dword",
            }
        );
    }

    #[test]
    fn a_non_1d_group_is_unsupported() {
        let mut iface = exec_iface();
        iface.threads = [8, 1, 2];
        let function = function(&assemble(&exec_items(false, false)), &iface);
        assert_eq!(
            refusal_with(&function, &iface),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "v_lshlrev_b32",
            }
        );
    }

    /// The canonical EXEC shape where the then arm writes `v0` and the output window register,
    /// so the else arm reads both through the transition phis: the entry's local X and window 1
    /// must be resolved through the phis when the else store's address is proved.
    fn projected_address_items() -> Vec<Item> {
        vec![
            Item::Inst(vop2(Opcode::VLshlrevB32, 2, 130, 0)), // v2 = 4 * local X
            Item::Inst(mov_v(1, 130)),                        // v1 = 2
            Item::Inst(with(Opcode::SMovB32, &[("SDST", 8), ("SSRC0", 126)])),
            Item::Inst(mov_v(3, 128)),                         // window 0
            Item::Inst(global(Opcode::GlobalLoadDword, 2, 4)), // v4 = input[4 * x]
            Item::Inst(mov_v(6, 129)),                         // v6 = 1: the output window
            Item::Inst(exec_compare(false, 4)),
            Item::Branch(Opcode::SCbranchExecz, "C"),
            // Then: writes v0 and the window register, creating transition phis for both.
            Item::Inst(mov_v(0, 131)), // v0 = 3
            Item::Inst(mov_v(6, 130)), // v6 = 2
            Item::Label("C"),
            Item::Inst(with(
                Opcode::SAndn2B32,
                &[("SDST", 126), ("SSRC0", 8), ("SSRC1", 126)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "E"),
            Item::Label("D"),
            // Else: 4 * (entry v0) + 32, with the entry's window 1 through the phis.
            Item::Inst(vop2(Opcode::VLshlrevB32, 5, 130, 0)),
            Item::Inst(vop2(Opcode::VAddNcU32, 5, 160, 5)), // v5 = 32 + v5
            Item::Inst(global(Opcode::GlobalStoreDword, 5, 1)),
            Item::Label("E"),
            Item::Inst(with(Opcode::SMovB32, &[("SDST", 126), ("SSRC0", 8)])),
            Item::Inst(mov_v(3, 129)),
            Item::Inst(with_offset(Opcode::GlobalStoreDword, 2, 1, 64)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
        ]
    }

    #[test]
    fn the_else_address_is_proved_from_the_projected_entry_values() {
        let lowerer = lowered_exec(&projected_address_items(), &exec_iface());
        let m = &lowerer.m;
        let (_, else_dx, _) = exec_blocks(m);
        let stores = call_sites(m, "dx.op.rawBufferStore.i32");
        assert_eq!(stores.len(), 2, "the else and join stores");
        let (_, store) = *stores
            .iter()
            .find(|&&(block, _)| block == else_dx)
            .expect("the else arm's store");
        let Op::Call(_, args) = &m.insts[store as usize].op else {
            panic!("the raw buffer store call");
        };
        assert_eq!(
            heap_index(m, args[1]),
            Some(1),
            "the high dword is the entry's window 1 carried through the transition phi"
        );
        let V::Inst(add) = args[2] else {
            panic!("the 32 + shifted local X");
        };
        let Op::Bin(Bin::Add, offset, low) = m.insts[add as usize].op else {
            panic!("the offset add");
        };
        assert_eq!(m.int_value(offset), Some(32), "32 + 4 * local X");
        let V::Inst(shift) = low else {
            panic!("the shifted local X");
        };
        let Op::Bin(Bin::Shl, value, _) = m.insts[shift as usize].op else {
            panic!("the shift");
        };
        let group_local = call_sites(m, "dx.op.threadIdInGroup.i32");
        assert_eq!(group_local.len(), 1);
        assert_eq!(
            value,
            V::Inst(group_local[0].1),
            "the else arm shifts the projected entry's local X, not the then arm's write"
        );
    }

    /// The same shape with a then-arm store whose address is built from the then arm's own `v0`
    /// write. The projected-entry resolution is scoped to the else arm, so the then side keeps
    /// requiring the entry's local X and this lane-private address is refused.
    fn then_own_v0_items() -> Vec<Item> {
        vec![
            Item::Inst(vop2(Opcode::VLshlrevB32, 2, 130, 0)), // v2 = 4 * local X
            Item::Inst(mov_v(1, 130)),                        // v1 = 2
            Item::Inst(with(Opcode::SMovB32, &[("SDST", 8), ("SSRC0", 126)])),
            Item::Inst(mov_v(3, 128)),                         // window 0
            Item::Inst(global(Opcode::GlobalLoadDword, 2, 4)), // v4 = input[4 * x]
            Item::Inst(mov_v(6, 129)),                         // v6 = 1: the output window
            Item::Inst(exec_compare(false, 4)),
            Item::Branch(Opcode::SCbranchExecz, "C"),
            // Then: writes v0 and stores at 4 * its own v0 write.
            Item::Inst(mov_v(0, 131)), // v0 = 3
            Item::Inst(vop2(Opcode::VLshlrevB32, 5, 130, 0)),
            Item::Inst(global(Opcode::GlobalStoreDword, 5, 1)),
            Item::Label("C"),
            Item::Inst(with(
                Opcode::SAndn2B32,
                &[("SDST", 126), ("SSRC0", 8), ("SSRC1", 126)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "E"),
            Item::Label("D"),
            Item::Inst(vop2(Opcode::VLshlrevB32, 5, 130, 0)),
            Item::Inst(with_offset(Opcode::GlobalStoreDword, 5, 1, 32)),
            Item::Label("E"),
            Item::Inst(with(Opcode::SMovB32, &[("SDST", 126), ("SSRC0", 8)])),
            Item::Inst(mov_v(3, 129)),
            Item::Inst(with_offset(Opcode::GlobalStoreDword, 2, 1, 64)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
        ]
    }

    #[test]
    fn a_then_arm_address_through_its_own_v0_is_unsupported() {
        let items = then_own_v0_items();
        let at = item_index(&items, "global_store_dword", 0);
        let pc = item_pc(&items, at);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc,
                mnemonic: "global_store_dword",
            },
            "the then arm's own v0 is not the entry's local X"
        );
    }

    /// A well-formed `s_cbranch_execz` over the inherited EXEC mask at PC 0, with no save and no
    /// compare: valid RDNA outside the canonical region, so unsupported rather than malformed.
    #[test]
    fn an_exec_branch_without_a_save_and_compare_is_unsupported() {
        let items = vec![
            Item::Branch(Opcode::SCbranchExecz, "C"),
            Item::Label("B"),
            Item::Inst(mov_v(1, 130)),
            Item::Label("C"),
            Item::Inst(with(
                Opcode::SAndn2B32,
                &[("SDST", 126), ("SSRC0", 8), ("SSRC1", 126)],
            )),
            Item::Branch(Opcode::SCbranchExecz, "E"),
            Item::Label("D"),
            Item::Inst(mov_v(1, 131)),
            Item::Label("E"),
            Item::Inst(with(Opcode::SMovB32, &[("SDST", 126), ("SSRC0", 8)])),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
        ];
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: 0,
                mnemonic: "s_cbranch_execz",
            }
        );
    }

    #[test]
    fn a_second_saved_mask_is_unsupported() {
        // Two saves are valid RDNA, but the canonical region has exactly one saved mask.
        let mut items = exec_items(false, false);
        let at = item_index(&items, "s_mov_b32", 0) + 1;
        items.insert(at, Item::Inst(mov_s(9, 126)));
        let pc = item_pc(&items, at);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_mov_b32",
            }
        );
    }

    #[test]
    fn a_missing_saved_mask_is_unsupported() {
        // A compare and skip whose mask is never saved: valid RDNA (`if (p) ...`), outside the
        // canonical region.
        let mut items = exec_items(false, false);
        let at = item_index(&items, "s_mov_b32", 0);
        items.remove(at);
        let compare = item_index(&items, "v_cmpx_eq_u32", 0);
        let pc = item_pc(&items, compare);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_cmpx_eq_u32",
            }
        );
    }

    #[test]
    fn a_one_instruction_transition_is_unsupported() {
        // The transition is just the skip of the else arm: valid RDNA for a region that wants
        // the entry's mask, but not the canonical complementary-mask transition.
        let mut items = exec_items(false, false);
        let at = item_index(&items, "s_andn2_b32", 0);
        items.remove(at);
        let pc = item_pc(&items, at);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_execz",
            }
        );
    }

    #[test]
    fn a_join_without_a_restore_is_unsupported() {
        // The canonical fixture with the restore removed: the proof refuses at the first
        // instruction that is not the restore.
        let mut items = exec_items(false, false);
        let at = label_index(&items, "E") + 1;
        items.remove(at);
        let pc = item_pc(&items, at);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_mov_b32",
            }
        );

        // A join that is only the end of the program has no restore either: valid RDNA, since
        // nothing restores a mask at the end, but outside the canonical region.
        let mut items = exec_items(false, false);
        let at = label_index(&items, "E");
        items.drain(at + 1..at + 4);
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: item_pc(&items, at),
                mnemonic: "s_endpgm",
            }
        );
    }

    #[test]
    fn a_join_block_without_instructions_stays_malformed() {
        let mut function = function(&assemble(&exec_items(false, false)), &exec_iface());
        function.blocks[4].insts.clear();
        assert_eq!(
            refusal(&function),
            ShaderError::Malformed {
                pc: function.blocks[4].pc,
                what: "a join without instructions",
            }
        );
    }

    #[test]
    fn a_mask_modification_outside_the_bookkeeping_is_unsupported() {
        let mut items = exec_items(false, false);
        let at = label_index(&items, "B");
        items.insert(at + 1, Item::Inst(mov_s(126, 128)));
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: 8,
                mnemonic: "s_mov_b32",
            }
        );

        let mut items = exec_items(false, false);
        items.insert(2, Item::Inst(sop2(Opcode::SAndB32, 126, 0, 1)));
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: 2,
                mnemonic: "s_and_b32",
            }
        );
    }
    #[test]
    fn an_arm_load_is_unsupported() {
        let mut items = exec_items(false, false);
        let at = label_index(&items, "D");
        items.insert(at + 1, Item::Inst(global(Opcode::GlobalLoadDword, 2, 7)));
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: 16,
                mnemonic: "global_load_dword",
            }
        );
    }

    #[test]
    fn a_lane_shared_store_address_is_unsupported() {
        let mut items = exec_items(false, false);
        let at = item_index(&items, "v_add_nc_u32", 1);
        items[at] = Item::Inst(mov_v(5, 128));
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: 18,
                mnemonic: "global_store_dword",
            }
        );
    }

    #[test]
    fn intersecting_store_ranges_are_unsupported() {
        let mut items = exec_items(false, false);
        let at = item_index(&items, "v_add_nc_u32", 1);
        // The else store's base 4 overlaps the then store's base 0: both cover 32 bytes.
        items[at] = Item::Inst(vop2(Opcode::VAddNcU32, 5, 132, 2));
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: 18,
                mnemonic: "global_store_dword",
            }
        );
    }

    #[test]
    fn a_wrapping_group_offset_is_unsupported() {
        let mut items = exec_items(false, false);
        let at = item_index(&items, "v_add_nc_u32", 1);
        // -4 as a 32-bit offset: the group's last dword crosses 2^32.
        items[at] = Item::Inst(vop2(Opcode::VAddNcU32, 5, 196, 2));
        assert_eq!(
            exec_refusal(&function(&assemble(&items), &exec_iface())),
            ShaderError::Unsupported {
                pc: 18,
                mnemonic: "global_store_dword",
            }
        );
    }

    // --- the accepted plain forms ---

    /// A VOP2 instruction with `SRC0` set to the literal marker: `dst = literal op vsrc1`.
    fn vop2_literal(opcode: Opcode, dst: u8, literal: u32, src1: u8) -> Instr {
        let mut instr = Instr::new(opcode, Encoding::Vop2InstLiteral);
        for (name, value) in [
            ("VDST", u32::from(dst)),
            ("SRC0", 0xff),
            ("VSRC1", u32::from(src1)),
        ] {
            assert!(instr.fields.set(name, value), "no field {name}");
        }
        assert!(instr.fields.set_literal(literal), "the literal form");
        instr
    }

    /// The uniform diamond in labels, so the two-dword VOP3 and VOP2-literal forms cannot
    /// silently shift a branch target.
    fn plain_diamond() -> Vec<Item> {
        vec![
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "T"),
            Item::Inst(mov_v(2, 3)),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
            Item::Inst(mov_v(2, 240)),
            Item::Inst(mov_v(3, 242)),
            Item::Inst(vop3(Opcode::VFmaF32, 2, 258, 259, 258)),
            Item::Label("J"),
            Item::Inst(vop2_literal(Opcode::VAddNcU32, 2, 1, 2)),
            Item::Inst(mov_v(4, 128)),
            Item::Inst(mov_v(5, 128)),
            Item::Inst(global(Opcode::GlobalStoreDword, 4, 2)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
        ]
    }

    #[test]
    fn plain_vop3_and_a_vop2_literal_lower() {
        // The allowlist in `plain_operands` names the encodings the C4 shapes accept; a
        // dropped `Vop3` or `Vop2InstLiteral` must fail here rather than only in a game.
        let function = function(&assemble(&plain_diamond()), &iface());
        let built = super::try_build(&function, &iface())
            .expect("the plain diamond lowers")
            .expect("the plain diamond is not the C3 path");
        assert_eq!(
            calls(&built.module, "dx.op.tertiary.f32").len(),
            1,
            "the modifier-free VOP3 FMA reaches DXIL"
        );
    }
}
