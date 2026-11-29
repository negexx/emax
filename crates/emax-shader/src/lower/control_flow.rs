//! The uniform SCC diamond: an entry block that compares two uniform dwords and branches on
//! SCC, two forward arms and one join that ends the program.
//!
//! C3 lowers one straight-line block. The first control-flow shape C4 supports is a branch
//! every invocation takes together: `s_cmp_eq_u32` on literals or proven-uniform scalar values,
//! `s_cbranch_scc0`/`s_cbranch_scc1`, two arms that both reach the same forward join, and an
//! `s_endpgm`. Inside an arm the instructions are still C3's exact subset; what this module adds
//! is the block structure, the dominating entry values and the dword merge at the join.
//!
//! The lowering emits a real DXIL `br i1` and two real blocks. The condition is the same on
//! every lane, but the module does not depend on a wave width: the driver runs every lane
//! through the winning arm. Values written in an arm are merged at the join with a `phi` over
//! the blocks the emitter actually branched to, never the serial EXEC SSA's original phis, and
//! every dword is carried as `i32` at the join, so an arm's `f32` definition is bitcast where it
//! enters the join.
//!
//! Entry inputs (the root CBV handle and its dwords) are materialized in the entry block before
//! either arm is lowered: a lazy `cbufferLoadLegacy` first requested inside an arm would not
//! dominate its sibling.
//!
//! Everything outside the shape is refused with a typed error at a relevant dword PC: loops,
//! nesting, extra edges, other SCC producers, `s_cbranch_execz` and per-lane compare operands
//! are [`ShaderError::Unsupported`]; a branch target the IR cannot mean (past the function, or
//! both ways to one block) is [`ShaderError::Malformed`].

use std::collections::HashSet;

use crate::dxil::bitcode::{Bin, Term, V, pred};
use crate::error::ShaderError;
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

/// Lowers the uniform diamond, or returns `None` for the C3 single-block `End` program that
/// [`super::build`] handles itself. Every other multi-block program is refused here.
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
    let diamond = recognize(function)?;
    build(function, iface, &diamond).map(Some)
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
) -> Result<Built, ShaderError> {
    let mut lowerer = Lowerer::new(iface);
    lowerer.inputs = function
        .inputs
        .iter()
        .map(|&(reg, value)| (value, reg))
        .collect();
    let entry = lowerer.block;
    dominate_inputs(&mut lowerer, function)?;

    // `recognize` proved the compare and the branch are the entry's last two instructions.
    let entry_insts = &function.blocks[0].insts;
    let compare_index = entry_insts.len() - 2;
    for inst in &entry_insts[..compare_index] {
        lowerer.lower_inst(inst)?;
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
        let Some(inst) = block.insts.last() else {
            return Err(ShaderError::Malformed {
                pc: block.pc,
                what: "an arm without instructions",
            });
        };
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
            let typed = lowerer.value(inst, arg)?;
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
        lowerer.lower_inst(inst)?;
    }
    lowerer.finish()
}

/// Materializes every entry SGPR the function reads in the entry block, so the root CBV handle
/// and its dwords dominate both arms and the join.
fn dominate_inputs(lowerer: &mut Lowerer, function: &ir::Function) -> Result<(), ShaderError> {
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
        if let Reg::S(code) = reg
            && code < lowerer.user_sgprs
        {
            let v = lowerer.user_dword(code)?;
            lowerer.values.insert(value, Typed { v, kind: Kind::I32 });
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
                lowerer.lower_inst(inst)?;
            }
        }
        Some(_) => {
            for inst in &arm_block.insts {
                lowerer.lower_inst(inst)?;
            }
        }
        None => {
            return Err(ShaderError::Malformed {
                pc: arm_block.pc,
                what: "an arm without instructions",
            });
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
}
