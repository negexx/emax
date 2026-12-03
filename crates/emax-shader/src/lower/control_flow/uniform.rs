//! The uniform control-flow proof and its DXIL emission: a reducible CFG whose conditional exits
//! are `s_cbranch_scc0/1` on an `s_cmp_eq_u32` in the same block, with no mask or system register
//! read or written.
//!
//! The proof is the security boundary for the generic lowering. It checks, in this order, that
//! every exit target is inside the function (P1), that no indirect or two-way exit exists (P2),
//! that no exit targets the entry (P3), that every block's predecessors match the exits (P4),
//! that every block is reachable (P5), that the CFG is reducible (P6), that every phi has one
//! argument per predecessor (P7), that no instruction reads or writes `S106`-`S127` (P8), that
//! every implicit EXEC value is the entry mask (P9), that every conditional exit is an
//! `s_cbranch_scc0/1` reading an `s_cmp_eq_u32` from its own block (P10), that a
//! multi-invocation program keeps memory out of cycles (P11), and that every block reaches an
//! end (P12). The design's rule table is normative; each rule reports its exact error.
//!
//! [`build`] lays the blocks out in reverse postorder, materializes the root inputs in the entry,
//! gives every live phi one `i32` DXIL phi, and terminates each block on the edge the IR's exit
//! names. The caller applies [`Lowerer::finish`].

use std::collections::HashMap;

use crate::dxil::bitcode::{Bin, Term, V};
use crate::error::ShaderError;
use crate::ir::{self, Exit, Reg};
use crate::lower::{ComputeInterface, Kind, Lowerer, Typed};

use super::{
    dominate_inputs, live_phis, lower_checked, lower_compare, unsupported, unsupported_at,
};

/// What the proof hands the emitter: the reverse-postorder layout, the block of every
/// conditional's `s_cmp_eq_u32` within its instruction list, and the blocks that end the program.
#[derive(Debug)]
pub(super) struct Proof {
    pub(super) order: Vec<usize>,
    pub(super) compares: HashMap<usize, usize>,
    pub(super) ends: Vec<usize>,
}

/// P1–P7 of the design, the structural checks both C4 proofs run in this order: every exit
/// target is inside the function, no indirect or two-way exit, no exit to the entry,
/// predecessors that match the exits, every block reachable, a reducible CFG and phis with one
/// argument per predecessor.
pub(super) fn prove_structure(function: &ir::Function) -> Result<(), ShaderError> {
    let n = function.blocks.len();

    // P1: every exit target is inside the function.
    for block in &function.blocks {
        match block.exit {
            Exit::Branch { taken, not_taken } => {
                if taken >= n || not_taken >= n {
                    return Err(ShaderError::Malformed {
                        pc: last_pc(block),
                        what: "a conditional branch target past the function",
                    });
                }
            }
            Exit::Jump(target) if target >= n => {
                return Err(ShaderError::Malformed {
                    pc: last_pc(block),
                    what: "a branch target past the function",
                });
            }
            _ => {}
        }
    }

    // P2: no indirect exit, and a conditional branch's two ways differ.
    for block in &function.blocks {
        if matches!(block.exit, Exit::Indirect) {
            return Err(unsupported_at(block));
        }
    }
    for block in &function.blocks {
        if let Exit::Branch { taken, not_taken } = block.exit
            && taken == not_taken
        {
            return Err(ShaderError::Malformed {
                pc: last_pc(block),
                what: "a conditional branch whose two ways are one block",
            });
        }
    }

    // P3: no exit targets the entry, because a DXIL entry block cannot be a loop header.
    for block in &function.blocks {
        if block.exit.successors().contains(&0) {
            return Err(unsupported_at(block));
        }
    }

    // P4: each block's predecessors equal, as a multiset, the blocks whose exits name it.
    let mut expected = vec![Vec::new(); n];
    for (b, block) in function.blocks.iter().enumerate() {
        for successor in block.exit.successors() {
            expected[successor].push(b);
        }
    }
    for (b, block) in function.blocks.iter().enumerate() {
        let mut actual = block.preds.clone();
        actual.sort_unstable();
        expected[b].sort_unstable();
        if actual != expected[b] {
            return Err(ShaderError::Malformed {
                pc: block.pc,
                what: "predecessors that do not match the branches",
            });
        }
    }

    // P5: every block is reachable from block 0.
    let mut reachable = vec![false; n];
    if n > 0 {
        reachable[0] = true;
        let mut stack = vec![0];
        while let Some(b) = stack.pop() {
            for successor in function.blocks[b].exit.successors() {
                if !reachable[successor] {
                    reachable[successor] = true;
                    stack.push(successor);
                }
            }
        }
    }
    if let Some(b) = (0..n).find(|&b| !reachable[b]) {
        return Err(ShaderError::Malformed {
            pc: function.blocks[b].pc,
            what: "a block the entry does not reach",
        });
    }

    // P6: no irreducible edge, checked with the IR's own dominator walk.
    if let Some((_, target)) = ir::irreducible_edge_in(function) {
        return Err(ShaderError::Malformed {
            pc: function.blocks[target].pc,
            what: "an irreducible loop",
        });
    }

    // P7: each phi has exactly one argument per predecessor.
    for block in &function.blocks {
        for phi in &block.phis {
            if phi.args.len() != block.preds.len() {
                return Err(ShaderError::Malformed {
                    pc: block.pc,
                    what: "a phi whose incoming values do not match its predecessors",
                });
            }
        }
    }
    Ok(())
}

/// P12 of the design: every block reaches an end. A block that does not sits on a cycle with no
/// way out; the emitter would leave the module without a `br` to that loop's exit, which the
/// pinned validator rejects ("Loop must have break"). Returns the end blocks.
pub(super) fn prove_ends(function: &ir::Function) -> Result<Vec<usize>, ShaderError> {
    let n = function.blocks.len();
    let ends: Vec<usize> = function
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| matches!(block.exit, Exit::End))
        .map(|(b, _)| b)
        .collect();

    let mut reaches_end = vec![false; n];
    for &b in &ends {
        reaches_end[b] = true;
    }
    let mut stack = ends.clone();
    while let Some(b) = stack.pop() {
        for &pred in &function.blocks[b].preds {
            if !reaches_end[pred] {
                reaches_end[pred] = true;
                stack.push(pred);
            }
        }
    }
    let order = ir::block_order(function);
    if let Some(b) = order.iter().copied().find(|&b| !reaches_end[b]) {
        return Err(unsupported_at(&function.blocks[b]));
    }
    Ok(ends)
}

/// Proves P1–P12 of the design, in order, before anything is emitted.
pub(super) fn prove(
    function: &ir::Function,
    iface: &ComputeInterface,
) -> Result<Proof, ShaderError> {
    prove_structure(function)?;

    // P8: no instruction reads or writes VCC, a trap temporary, M0 or EXEC. The implicit EXEC
    // mask is P9's, and a preserved lane value is bookkeeping the emitter never carries.
    for block in &function.blocks {
        for inst in &block.insts {
            if inst
                .reads
                .iter()
                .chain(&inst.writes)
                .any(|&(reg, _)| system(reg))
            {
                return Err(unsupported(inst));
            }
        }
    }

    // P9: every implicit EXEC value is the function's entry mask.
    let inputs: HashMap<Reg, ir::Value> = function.inputs.iter().copied().collect();
    for block in &function.blocks {
        for inst in &block.insts {
            for &(reg, value) in &inst.exec_mask {
                if inputs.get(&reg) != Some(&value) {
                    return Err(unsupported(inst));
                }
            }
        }
    }

    // P10: a conditional exit is `s_cbranch_scc0/1` whose SCC read this block defines with an
    // `s_cmp_eq_u32`.
    let mut compares = HashMap::new();
    for (b, block) in function.blocks.iter().enumerate() {
        if !matches!(block.exit, Exit::Branch { .. }) {
            continue;
        }
        let Some(branch) = block.insts.last() else {
            return Err(ShaderError::Malformed {
                pc: block.pc,
                what: "a conditional branch without an instruction",
            });
        };
        if !matches!(branch.name(), "s_cbranch_scc0" | "s_cbranch_scc1") {
            return Err(unsupported(branch));
        }
        let Some(scc) = branch.read(Reg::Scc) else {
            return Err(unsupported(branch));
        };
        let Some((index, producer)) = block
            .insts
            .iter()
            .enumerate()
            .find(|(_, inst)| inst.write(Reg::Scc) == Some(scc))
        else {
            return Err(unsupported(branch));
        };
        if producer.name() != "s_cmp_eq_u32" {
            return Err(unsupported(producer));
        }
        compares.insert(b, index);
    }

    // P11: with more than one invocation, no window-1 access sits in a block on a cycle.
    if iface.threads != [1, 1, 1] {
        for (b, block) in function.blocks.iter().enumerate() {
            if !on_cycle(function, b) {
                continue;
            }
            for inst in &block.insts {
                if matches!(inst.name(), "global_load_dword" | "global_store_dword") {
                    return Err(unsupported(inst));
                }
            }
        }
    }

    let order = ir::block_order(function);
    let ends = prove_ends(function)?;

    Ok(Proof {
        order,
        compares,
        ends,
    })
}

/// Emits a proved uniform program: one DXIL block per IR block in reverse postorder, an `i32`
/// phi for every live IR phi, and the IR's exits as DXIL terminators.
///
/// The proof is the security boundary; every rule it checks is assumed here. The caller applies
/// [`Lowerer::finish`].
pub(super) fn build(
    function: &ir::Function,
    iface: &ComputeInterface,
) -> Result<Lowerer, ShaderError> {
    let proof = prove(function, iface)?;
    // The one notion of phi liveness: the DXIL phis emitted below and the live-ins
    // `dominate_inputs` materializes must be the same set.
    let live = live_phis(function);
    let mut lowerer = Lowerer::new(iface);
    lowerer.inputs = function
        .inputs
        .iter()
        .map(|&(reg, value)| (value, reg))
        .collect();
    dominate_inputs(&mut lowerer, function, false, Some(&live))?;
    if proof.order.is_empty() {
        return Ok(lowerer);
    }

    let blocks = layout_blocks(&mut lowerer, &proof.order);

    // Every live phi exists before its block is lowered; its incoming values arrive on the edges.
    let mut incoming: HashMap<ir::Value, Vec<(V, usize)>> = HashMap::new();
    for &ir_block in &proof.order {
        let dx = dx_of(&blocks, ir_block)?;
        for phi in &function.blocks[ir_block].phis {
            if !live.contains(&phi.value) {
                continue;
            }
            let value = lowerer.m.phi(dx, lowerer.types.i32)?;
            lowerer.values.insert(
                phi.value,
                Typed {
                    v: value,
                    kind: Kind::I32,
                },
            );
            incoming.insert(phi.value, Vec::with_capacity(phi.args.len()));
        }
    }

    for &ir_block in &proof.order {
        let dx = dx_of(&blocks, ir_block)?;
        lowerer.block = dx;
        let block = &function.blocks[ir_block];
        let compare = proof.compares.get(&ir_block).copied();
        let terminator = block.insts.last().is_some_and(|inst| {
            matches!(
                inst.name(),
                "s_branch" | "s_cbranch_scc0" | "s_cbranch_scc1" | "s_endpgm"
            )
        });
        let mut condition = None;
        let body = &block.insts[..block.insts.len() - usize::from(terminator)];
        for (index, inst) in body.iter().enumerate() {
            if compare == Some(index) {
                condition = Some(lower_compare(&mut lowerer, inst)?);
            } else {
                lower_checked(&mut lowerer, inst)?;
            }
        }

        // Each successor's phi takes this block's argument at this block's position in the
        // successor's predecessor list, converted to `i32` inside this block.
        for successor in block.exit.successors() {
            let target = &function.blocks[successor];
            for phi in &target.phis {
                let Some(edge) = incoming.get_mut(&phi.value) else {
                    continue;
                };
                let arg = phi_argument(function, ir_block, successor, phi)?;
                // The context only names the missing-value refusal, so a value already
                // materialized lowers even when both blocks hold only dropped hints.
                let typed = match lowerer.values.get(&arg).copied() {
                    Some(typed) => typed,
                    None => {
                        let context = edge_context(block, target)?;
                        lowerer.value(context, arg)?
                    }
                };
                edge.push((lowerer.as_kind(typed, Kind::I32)?, dx));
            }
        }

        match block.exit {
            Exit::Branch { taken, not_taken } => {
                let branch = block
                    .insts
                    .last()
                    .ok_or_else(|| ShaderError::internal("a conditional exit without a branch"))?;
                let condition = condition.ok_or_else(|| {
                    ShaderError::internal("a conditional exit without its compare")
                })?;
                // `scc0` takes the branch when the equality is false.
                let condition = if branch.name() == "s_cbranch_scc0" {
                    let one = lowerer.m.bool(true);
                    lowerer.bin(Bin::Xor, condition, one)?
                } else {
                    condition
                };
                lowerer.m.terminate(
                    dx,
                    Term::CondBr(
                        condition,
                        dx_of(&blocks, taken)?,
                        dx_of(&blocks, not_taken)?,
                    ),
                )?;
            }
            Exit::Jump(target) => lowerer.m.terminate(dx, Term::Br(dx_of(&blocks, target)?))?,
            Exit::End => {}
            Exit::Indirect => {
                return Err(ShaderError::internal(
                    "an indirect exit the uniform proof accepted",
                ));
            }
        }
    }

    let dx_ends: Vec<usize> = proof
        .ends
        .iter()
        .map(|&end| dx_of(&blocks, end))
        .collect::<Result<_, _>>()?;
    finish_return(&mut lowerer, &dx_ends)?;

    for &ir_block in &proof.order {
        for phi in &function.blocks[ir_block].phis {
            let Some(edge) = incoming.remove(&phi.value) else {
                continue;
            };
            let typed = lowerer
                .values
                .get(&phi.value)
                .copied()
                .ok_or_else(|| ShaderError::internal("a phi without its DXIL value"))?;
            lowerer.m.set_phi(typed.v, edge)?;
        }
    }
    Ok(lowerer)
}

/// The layout's DXIL blocks: reverse postorder, one block per IR block, the entry reusing the
/// block the inputs were materialized in.
pub(super) fn layout_blocks(lowerer: &mut Lowerer, order: &[usize]) -> HashMap<usize, usize> {
    let mut blocks = HashMap::with_capacity(order.len());
    for (position, &ir_block) in order.iter().enumerate() {
        let dx = if position == 0 {
            lowerer.block
        } else {
            lowerer.m.new_block()
        };
        blocks.insert(ir_block, dx);
    }
    blocks
}

/// The shared return: a sole end block is the return block; several ends branch to a fresh one.
/// Leaves `lowerer.block` on the block that must hold the final [`Lowerer::finish`] `ret`.
pub(super) fn finish_return(lowerer: &mut Lowerer, ends: &[usize]) -> Result<(), ShaderError> {
    match ends {
        [] => Err(ShaderError::internal("a proved program without an end")),
        [end] => {
            lowerer.block = *end;
            Ok(())
        }
        _ => {
            let ret = lowerer.m.new_block();
            for &end in ends {
                lowerer.m.terminate(end, Term::Br(ret))?;
            }
            lowerer.block = ret;
            Ok(())
        }
    }
}

/// The DXIL block the layout gave an IR block.
pub(super) fn dx_of(blocks: &HashMap<usize, usize>, ir_block: usize) -> Result<usize, ShaderError> {
    blocks
        .get(&ir_block)
        .copied()
        .ok_or_else(|| ShaderError::internal("an exit to a block the layout does not contain"))
}

/// The value a phi takes on the edge `from -> to`.
pub(super) fn phi_argument(
    function: &ir::Function,
    from: usize,
    to: usize,
    phi: &ir::Phi,
) -> Result<ir::Value, ShaderError> {
    let position = function.blocks[to]
        .preds
        .iter()
        .position(|&pred| pred == from)
        .ok_or_else(|| ShaderError::internal("a successor that does not name this block"))?;
    phi.args
        .get(position)
        .copied()
        .ok_or_else(|| ShaderError::internal("a phi shorter than its block's predecessors"))
}

/// The instruction to report a phi argument's refusal at: the predecessor's last instruction, or
/// the successor's first when the predecessor has none.
pub(super) fn edge_context<'a>(
    from: &'a ir::Block,
    to: &'a ir::Block,
) -> Result<&'a ir::Inst, ShaderError> {
    from.insts
        .last()
        .or_else(|| to.insts.first())
        .ok_or(ShaderError::Malformed {
            pc: to.pc,
            what: "a block without instructions",
        })
}

/// The pc a block's exit error reports: its last instruction, or the block itself when empty.
fn last_pc(block: &ir::Block) -> usize {
    block.insts.last().map_or(block.pc, |inst| inst.pc)
}

/// VCC, a trap temporary, M0 or EXEC: a register the uniform path never reads or writes.
fn system(reg: Reg) -> bool {
    matches!(reg, Reg::S(code) if code >= 106)
}

/// Whether block `start` lies on a cycle: one of its successors reaches it again.
fn on_cycle(function: &ir::Function, start: usize) -> bool {
    let mut seen = vec![false; function.blocks.len()];
    let mut stack = function.blocks[start].exit.successors();
    while let Some(b) = stack.pop() {
        if b == start {
            return true;
        }
        if seen[b] {
            continue;
        }
        seen[b] = true;
        stack.extend(function.blocks[b].exit.successors());
    }
    false
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::dxil::bitcode::{Bin, Cast, Module, Op, Term, TypeDef, V, for_each_operand, pred};
    use crate::error::{DecodeError, ShaderError};
    use crate::generated::Opcode;
    use crate::ir::{self, Exit, Reg};
    use crate::isa::Instr;
    use crate::lower::test_support::*;
    use crate::lower::{ComputeInterface, Lowerer};

    use super::{build, prove};

    /// One instruction, a branch to a label, or the label itself. Branch offsets are patched
    /// from the assembled dword positions.
    enum Item {
        Inst(Instr),
        Branch(Opcode, &'static str),
        Label(&'static str),
    }

    fn single() -> ComputeInterface {
        ComputeInterface {
            wave64: false,
            vgprs: 4,
            user_sgprs: 4,
            threads: [1, 1, 1],
        }
    }

    fn group() -> ComputeInterface {
        ComputeInterface {
            threads: [8, 1, 1],
            ..single()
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

    /// The nested uniform loop of the oracle fixture: `bound = raw & 63`,
    /// `outer = outer_raw & 7`, two loop-carried scalars and the `j` counter.
    fn nested_items() -> Vec<Item> {
        vec![
            Item::Inst(sop2(Opcode::SAndB32, 6, 0, 128 + 63)),
            Item::Inst(sop2(Opcode::SAndB32, 8, 3, 128 + 7)),
            Item::Inst(mov_s(9, 128)),
            Item::Inst(mov_s(4, 128)),
            Item::Inst(mov_s(7, 1)),
            Item::Label("outer"),
            Item::Inst(cmp_eq(9, 8)),
            Item::Branch(Opcode::SCbranchScc1, "exit"),
            Item::Inst(mov_s(4, 128)),
            Item::Label("inner"),
            Item::Inst(cmp_eq(4, 6)),
            Item::Branch(Opcode::SCbranchScc1, "latch"),
            Item::Inst(sop2(Opcode::SAddU32, 7, 7, 2)),
            Item::Inst(sop2(Opcode::SAddU32, 4, 4, 128 + 1)),
            Item::Branch(Opcode::SBranch, "inner"),
            Item::Label("latch"),
            Item::Inst(sop2(Opcode::SAddU32, 9, 9, 128 + 1)),
            Item::Branch(Opcode::SBranch, "outer"),
            Item::Label("exit"),
            Item::Inst(mov_v(2, 128)),
            Item::Inst(mov_v(3, 129)),
            Item::Inst(mov_v(0, 7)),
            Item::Inst(store(0)),
            Item::Inst(mov_v(0, 4)),
            Item::Inst(store(4)),
            Item::Inst(mov_v(0, 9)),
            Item::Inst(store(8)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
        ]
    }

    /// The forward uniform diamond: the entry compares two inputs, the fall arm writes `v1 = 5`
    /// and jumps to the join, the branch target writes `v1 = 2` and falls into the join, and the
    /// join stores `v1`.
    fn diamond_items() -> Vec<Item> {
        vec![
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "T"),
            Item::Inst(mov_v(1, 133)),
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("T"),
            Item::Inst(mov_v(1, 130)),
            Item::Label("J"),
            Item::Inst(mov_v(4, 128)),
            Item::Inst(mov_v(5, 129)),
            Item::Inst(global(Opcode::GlobalStoreDword, 4, 1)),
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

    /// The block whose first instruction is at `pc`.
    fn block_at(function: &ir::Function, pc: usize) -> usize {
        function
            .blocks
            .iter()
            .position(|block| block.pc == pc)
            .unwrap_or_else(|| panic!("a block at pc {pc}"))
    }

    /// The block a fixture label starts.
    fn labelled(function: &ir::Function, items: &[Item], label: &str) -> usize {
        block_at(function, item_pc(items, label_index(items, label)))
    }

    /// The block the inner header sends its false way to.
    fn inner_body(function: &ir::Function, items: &[Item]) -> usize {
        let inner = labelled(function, items, "inner");
        match function.blocks[inner].exit {
            Exit::Branch { not_taken, .. } => not_taken,
            _ => panic!("the inner header is a conditional branch"),
        }
    }

    /// The block the outer header sends its true way to.
    fn outer_exit(function: &ir::Function, items: &[Item]) -> usize {
        let outer = labelled(function, items, "outer");
        match function.blocks[outer].exit {
            Exit::Branch { taken, .. } => taken,
            _ => panic!("the outer header is a conditional branch"),
        }
    }

    #[test]
    fn nested_uniform_loops_are_proved() {
        for iface in [single(), group()] {
            let items = nested_items();
            let function = function(&assemble(&items), &iface);
            let proof = prove(&function, &iface).expect("the nested loop is uniform");
            assert_eq!(proof.order[0], 0, "the entry leads the layout");
            assert_eq!(proof.ends.len(), 1, "one program end");
            assert_eq!(
                proof.compares.len(),
                2,
                "the outer and inner headers each own a compare"
            );
        }
    }

    #[test]
    fn a_jump_past_the_function_is_malformed() {
        let items = nested_items();
        let mut function = function(&assemble(&items), &single());
        function.blocks[0].exit = Exit::Jump(99);
        let pc = function.blocks[0]
            .insts
            .last()
            .expect("the entry has instructions")
            .pc;
        assert_eq!(
            prove(&function, &single()).expect_err("an exit past the function is malformed"),
            ShaderError::Malformed {
                pc,
                what: "a branch target past the function",
            }
        );
    }

    #[test]
    fn a_conditional_target_past_the_function_is_malformed() {
        let items = nested_items();
        let mut function = function(&assemble(&items), &single());
        let outer = labelled(&function, &items, "outer");
        let Exit::Branch { not_taken, .. } = function.blocks[outer].exit else {
            panic!("the outer header is a conditional branch");
        };
        function.blocks[outer].exit = Exit::Branch {
            taken: 99,
            not_taken,
        };
        let pc = function.blocks[outer]
            .insts
            .last()
            .expect("the header has the branch")
            .pc;
        assert_eq!(
            prove(&function, &single()).expect_err("a conditional target past the function"),
            ShaderError::Malformed {
                pc,
                what: "a conditional branch target past the function",
            }
        );
    }

    #[test]
    fn an_indirect_exit_is_unsupported() {
        let items = nested_items();
        let mut function = function(&assemble(&items), &single());
        let exit = outer_exit(&function, &items);
        function.blocks[exit].exit = Exit::Indirect;
        let end = function.blocks[exit]
            .insts
            .last()
            .expect("the exit ends the program");
        assert_eq!(
            prove(&function, &single()).expect_err("an indirect exit is unsupported"),
            ShaderError::Unsupported {
                pc: end.pc,
                mnemonic: "s_endpgm",
            }
        );
    }

    #[test]
    fn two_ways_to_one_block_are_malformed() {
        let items = nested_items();
        let mut function = function(&assemble(&items), &single());
        let inner = labelled(&function, &items, "inner");
        let body = inner_body(&function, &items);
        function.blocks[inner].exit = Exit::Branch {
            taken: body,
            not_taken: body,
        };
        let branch = function.blocks[inner]
            .insts
            .last()
            .expect("the header has the branch");
        assert_eq!(
            prove(&function, &single()).expect_err("one target on both ways is malformed"),
            ShaderError::Malformed {
                pc: branch.pc,
                what: "a conditional branch whose two ways are one block",
            }
        );
    }

    #[test]
    fn a_jump_to_the_entry_is_unsupported() {
        let items = nested_items();
        let mut function = function(&assemble(&items), &single());
        let latch = labelled(&function, &items, "latch");
        function.blocks[latch].exit = Exit::Jump(0);
        let branch = function.blocks[latch]
            .insts
            .last()
            .expect("the latch has the back edge");
        assert_eq!(
            prove(&function, &single()).expect_err("a DXIL entry cannot be a loop header"),
            ShaderError::Unsupported {
                pc: branch.pc,
                mnemonic: "s_branch",
            }
        );
    }

    #[test]
    fn inconsistent_predecessors_are_malformed() {
        let items = nested_items();
        let mut function = function(&assemble(&items), &single());
        let body = inner_body(&function, &items);
        function.blocks[body].preds.push(0);
        assert_eq!(
            prove(&function, &single()).expect_err("the extra edge contradicts the exits"),
            ShaderError::Malformed {
                pc: function.blocks[body].pc,
                what: "predecessors that do not match the branches",
            }
        );
    }

    #[test]
    fn an_unreachable_block_is_malformed() {
        let items = nested_items();
        let mut function = function(&assemble(&items), &single());
        let outer = labelled(&function, &items, "outer");
        let latch = labelled(&function, &items, "latch");
        let position = function.blocks[outer]
            .preds
            .iter()
            .position(|&pred| pred == latch)
            .expect("the latch is an outer predecessor");
        let mut clone = function.blocks[latch].clone();
        clone.exit = Exit::Jump(outer);
        clone.preds.clear();
        let clone_index = function.blocks.len();
        function.blocks.push(clone);
        function.blocks[outer].preds.push(clone_index);
        for phi in &mut function.blocks[outer].phis {
            let arg = phi.args[position];
            phi.args.push(arg);
        }
        assert_eq!(
            prove(&function, &single()).expect_err("an unreachable block is malformed"),
            ShaderError::Malformed {
                pc: function.blocks[clone_index].pc,
                what: "a block the entry does not reach",
            }
        );
    }

    #[test]
    fn an_irreducible_edge_is_malformed() {
        let items = diamond_items();
        let mut function = function(&assemble(&items), &single());
        let Exit::Branch {
            taken: target,
            not_taken: fall,
        } = function.blocks[0].exit
        else {
            panic!("the entry is a conditional branch");
        };
        let Exit::Jump(join) = function.blocks[fall].exit else {
            panic!("the fall arm jumps to the join");
        };
        function.blocks[fall].exit = Exit::Jump(target);
        function.blocks[target].exit = Exit::Branch {
            taken: fall,
            not_taken: join,
        };
        let exits: Vec<Exit> = function.blocks.iter().map(|block| block.exit).collect();
        for block in &mut function.blocks {
            block.preds.clear();
        }
        for (block, exit) in exits.iter().enumerate() {
            for successor in exit.successors() {
                function.blocks[successor].preds.push(block);
            }
        }
        assert_eq!(
            prove(&function, &single()).expect_err("a loop entered twice is irreducible"),
            ShaderError::Malformed {
                pc: function.blocks[target].pc,
                what: "an irreducible loop",
            }
        );
    }

    #[test]
    fn a_phi_arity_mismatch_is_malformed() {
        let items = nested_items();
        let mut function = function(&assemble(&items), &single());
        let outer = labelled(&function, &items, "outer");
        function.blocks[outer]
            .phis
            .first_mut()
            .expect("the outer header merges the loop")
            .args
            .pop();
        assert_eq!(
            prove(&function, &single()).expect_err("a short phi contradicts its predecessors"),
            ShaderError::Malformed {
                pc: function.blocks[outer].pc,
                what: "a phi whose incoming values do not match its predecessors",
            }
        );
    }

    #[test]
    fn a_mask_write_is_unsupported() {
        for (mask, mnemonic) in [
            (mov_s(126, 128), "s_mov_b32"),
            (sop2(Opcode::SAndB32, 106, 0, 1), "s_and_b32"),
            (mov_s(124, 128), "s_mov_b32"),
        ] {
            let mut items = nested_items();
            let at = label_index(&items, "outer");
            items.insert(at, Item::Inst(mask));
            let pc = item_pc(&items, at);
            let function = function(&assemble(&items), &single());
            assert_eq!(
                prove(&function, &single()).expect_err("a mask or system write is unsupported"),
                ShaderError::Unsupported { pc, mnemonic }
            );
        }
    }

    #[test]
    fn a_special_sgpr_read_is_unsupported() {
        let items = nested_items();
        let mut function = function(&assemble(&items), &single());
        let body = inner_body(&function, &items);
        function.blocks[body].insts[0]
            .reads
            .push((Reg::S(126), ir::Value(u32::MAX)));
        let add = &function.blocks[body].insts[0];
        assert_eq!(
            prove(&function, &single()).expect_err("a mask or system read is unsupported"),
            ShaderError::Unsupported {
                pc: add.pc,
                mnemonic: "s_add_u32",
            }
        );
    }

    #[test]
    fn a_foreign_exec_mask_is_unsupported() {
        let items = nested_items();
        let mut function = function(&assemble(&items), &single());
        let exit = outer_exit(&function, &items);
        let mov = &mut function.blocks[exit].insts[0];
        assert_eq!(mov.name(), "v_mov_b32", "the first exit instruction");
        mov.exec_mask[0].1 = ir::Value(u32::MAX);
        let pc = mov.pc;
        assert_eq!(
            prove(&function, &single()).expect_err("a foreign mask is unsupported"),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_mov_b32",
            }
        );
    }

    #[test]
    fn a_compare_other_than_eq_is_unsupported() {
        let mut items = nested_items();
        let at = item_index(&items, "s_cmp_eq_u32", 0);
        items[at] = Item::Inst(with(Opcode::SCmpLgU32, &[("SSRC0", 9), ("SSRC1", 8)]));
        let pc = item_pc(&items, at);
        let function = function(&assemble(&items), &single());
        assert_eq!(
            prove(&function, &single()).expect_err("only an equality producer is accepted"),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cmp_lg_u32",
            }
        );
    }

    #[test]
    fn a_branch_reading_a_foreign_scc_is_unsupported() {
        let items = nested_items();
        let mut function = function(&assemble(&items), &single());
        let inner = labelled(&function, &items, "inner");
        let branch = function.blocks[inner]
            .insts
            .last_mut()
            .expect("the inner header has the branch");
        let scc = branch
            .reads
            .iter_mut()
            .find(|(reg, _)| *reg == Reg::Scc)
            .expect("the branch reads SCC");
        scc.1 = ir::Value(u32::MAX);
        let pc = branch.pc;
        assert_eq!(
            prove(&function, &single()).expect_err("the SCC must come from this block"),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_scc1",
            }
        );
    }

    #[test]
    fn a_non_scc_branch_is_unsupported() {
        let mut items = nested_items();
        let at = branch_index(&items, Opcode::SCbranchScc1, 1);
        items[at] = Item::Branch(Opcode::SCbranchVccz, "latch");
        let mut function = function(&assemble(&items), &single());
        let inner = labelled(&function, &items, "inner");
        let branch = function.blocks[inner]
            .insts
            .last_mut()
            .expect("the inner header has the branch");
        assert_eq!(branch.name(), "s_cbranch_vccz");
        // `s_cbranch_vccz` reads VCC, so P8 would report first. The fixture breaks only P10,
        // so the synthetic mask read is removed; a decoder would not produce this shape.
        branch.reads.retain(|&(reg, _)| reg != Reg::S(106));
        let pc = branch.pc;
        assert_eq!(
            prove(&function, &single()).expect_err("a VCC branch is not a uniform branch"),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_cbranch_vccz",
            }
        );
    }

    #[test]
    fn memory_in_a_loop_needs_a_single_invocation() {
        let mut items = nested_items();
        let at = item_index(&items, "s_add_u32", 0) + 1;
        items.insert(at, Item::Inst(global(Opcode::GlobalStoreDword, 2, 0)));
        let pc = item_pc(&items, at);

        let many = function(&assemble(&items), &group());
        assert_eq!(
            prove(&many, &group()).expect_err("memory in a cycle needs one invocation"),
            ShaderError::Unsupported {
                pc,
                mnemonic: "global_store_dword",
            }
        );

        let one = function(&assemble(&items), &single());
        assert!(
            prove(&one, &single()).is_ok(),
            "one invocation may store inside the loop"
        );
    }

    /// A cycle with no `Exit::End` block: every block is on the loop, so none can reach an end.
    /// The first block of `ir::block_order` is the entry, and its jump is the refusal's site.
    #[test]
    fn p12_a_loop_with_no_end_is_refused() {
        let items = vec![
            Item::Branch(Opcode::SBranch, "H"),
            Item::Label("H"),
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "H"),
            Item::Branch(Opcode::SBranch, "H"),
        ];
        let function = function(&assemble(&items), &single());
        assert!(
            function
                .blocks
                .iter()
                .all(|block| !matches!(block.exit, Exit::End)),
            "the fixture has no end block"
        );
        let entry = ir::block_order(&function)[0];
        let branch = function.blocks[entry]
            .insts
            .last()
            .expect("the entry has its branch");
        assert_eq!(branch.name(), "s_branch", "the entry's jump");
        assert_eq!(
            prove(&function, &single()).expect_err("a loop with no end is refused"),
            ShaderError::Unsupported {
                pc: branch.pc,
                mnemonic: "s_branch",
            }
        );
    }

    /// The entry branches either to a store and an end or into a spin that never leaves. The
    /// first block in `ir::block_order` that cannot reach an end is the spin, whose last
    /// instruction is the back branch.
    #[test]
    fn p12_a_spin_beside_an_end_is_refused() {
        let items = vec![
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "SPIN"),
            Item::Inst(mov_v(4, 128)),
            Item::Inst(mov_v(5, 129)),
            Item::Inst(mov_v(6, 130)),
            Item::Inst(global(Opcode::GlobalStoreDword, 4, 6)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
            Item::Label("SPIN"),
            Item::Inst(sop2(Opcode::SAddU32, 2, 2, 128 + 1)),
            Item::Branch(Opcode::SBranch, "SPIN"),
        ];
        let function = function(&assemble(&items), &single());
        assert_eq!(
            function
                .blocks
                .iter()
                .filter(|block| matches!(block.exit, Exit::End))
                .count(),
            1,
            "one arm ends the program"
        );
        let spin = labelled(&function, &items, "SPIN");
        assert_eq!(
            function.blocks[spin].exit.successors(),
            vec![spin],
            "the spin block loops to itself"
        );
        let branch = function.blocks[spin]
            .insts
            .last()
            .expect("the spin block has its back branch");
        assert_eq!(branch.name(), "s_branch");
        assert_eq!(
            prove(&function, &single()).expect_err("a spin beside an end is refused"),
            ShaderError::Unsupported {
                pc: branch.pc,
                mnemonic: "s_branch",
            }
        );
    }

    #[test]
    fn a_special_sgpr_read_is_refused_by_the_lowering() {
        let mut items = nested_items();
        let at = item_index(&items, "s_add_u32", 0);
        set_field(&mut items, at, "SSRC0", 126);
        let function = function(&assemble(&items), &single());
        let body = inner_body(&function, &items);
        let add = &function.blocks[body].insts[0];
        assert_eq!(add.name(), "s_add_u32");
        assert!(
            add.reads.iter().any(|&(reg, _)| reg == Reg::S(126)),
            "the instruction reads a special SGPR"
        );
        let mut lowerer = Lowerer::new(&single());
        assert_eq!(
            super::super::lower_checked(&mut lowerer, add)
                .expect_err("the lowering refuses a mask register operand"),
            ShaderError::Unsupported {
                pc: add.pc,
                mnemonic: "s_add_u32",
            }
        );
    }

    // --- the generic emitter ---

    const RAW: u32 = 0;
    const SEED: u32 = 1;
    const STEP: u32 = 2;
    const BOUND: u8 = 6;
    const INDUCTION: u8 = 4;
    const ACC: u8 = 7;

    fn counted_iface() -> ComputeInterface {
        ComputeInterface {
            wave64: false,
            vgprs: 4,
            user_sgprs: 3,
            threads: [1, 1, 1],
        }
    }

    /// The counted fixture: the preheader computes the six-bit bound and the two initial values,
    /// the header compares the induction against the bound, the body updates both loop-carried
    /// values and jumps back, and the exit stores them.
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

    fn cbranch(opcode: Opcode, delta: i16) -> Instr {
        with(opcode, &[("SIMM16", u32::from(delta as u16))])
    }

    fn branch(delta: i16) -> Instr {
        with(Opcode::SBranch, &[("SIMM16", u32::from(delta as u16))])
    }

    /// The uniform diamond of `control_flow.rs`'s tests: entry compare, integer fall-through
    /// arm, f32 branch target, and a join that merges both arm values and stores the result.
    fn hand_diamond() -> Vec<Instr> {
        vec![
            cmp_eq(0, 1),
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

    /// A chained diamond: the entry's two ways meet at `J`, whose `v1` phi only the second
    /// diamond's join at `K` takes, as an argument, before the store reads it.
    fn chained_diamond_items() -> Vec<Item> {
        vec![
            Item::Inst(mov_v(1, 135)), // v1 = 7
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "J"),
            Item::Inst(mov_v(1, 128)), // fall: v1 = 0
            Item::Branch(Opcode::SBranch, "J"),
            Item::Label("J"),
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "K"),
            Item::Inst(mov_v(1, 130)), // J's false way: v1 = 2
            Item::Label("K"),
            Item::Inst(mov_v(4, 128)),
            Item::Inst(mov_v(5, 129)),
            Item::Inst(global(Opcode::GlobalStoreDword, 4, 1)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
        ]
    }

    /// A phi's incoming values, or a panic for a non-phi.
    fn phi_incoming(m: &Module, phi: u32) -> Vec<V> {
        match &m.insts[phi as usize].op {
            Op::Phi(incoming) => incoming.iter().map(|&(value, _)| value).collect(),
            _ => panic!("a phi instruction"),
        }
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

    /// The blocks whose terminator names `block`.
    fn dx_predecessors(m: &Module, block: usize) -> Vec<usize> {
        m.blocks
            .iter()
            .enumerate()
            .filter(|&(_, body)| match body.term {
                Some(Term::Br(target)) => target == block,
                Some(Term::CondBr(_, taken, falls)) => taken == block || falls == block,
                _ => false,
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// The refusal `build` gives; a lowered program is a test failure.
    fn build_refusal(function: &ir::Function, iface: &ComputeInterface) -> ShaderError {
        match build(function, iface).and_then(Lowerer::finish) {
            Err(error) => error,
            Ok(_) => panic!("the program lowered, expected a refusal"),
        }
    }

    #[test]
    fn nested_loops_emit_one_dx_block_per_ir_block() {
        let iface = single();
        let items = nested_items();
        let function = function(&assemble(&items), &iface);
        let registers = |ir_block: usize| -> Vec<Reg> {
            function.blocks[ir_block]
                .phis
                .iter()
                .map(|phi| phi.reg)
                .collect()
        };
        let outer_ir = labelled(&function, &items, "outer");
        let inner_ir = labelled(&function, &items, "inner");
        assert_eq!(
            registers(outer_ir),
            vec![Reg::S(4), Reg::S(7), Reg::S(9)],
            "the outer header merges i, acc and j"
        );
        assert_eq!(
            registers(inner_ir),
            vec![Reg::S(4), Reg::S(7)],
            "the inner header merges i and acc"
        );

        let built = build(&function, &iface)
            .and_then(Lowerer::finish)
            .expect("the nested loops lower");
        let m = &built.module;
        assert_eq!(
            m.blocks.len(),
            function.blocks.len(),
            "one DXIL block per IR block"
        );

        // The entry falls into the outer header; the outer header's false way runs the reset and
        // reaches the inner one.
        let Some(Term::Br(outer)) = m.blocks[0].term else {
            panic!("the entry falls into the outer header");
        };
        let Some(Term::CondBr(_, _, reset)) = m.blocks[outer].term else {
            panic!("the outer header branches");
        };
        let Some(Term::Br(inner)) = m.blocks[reset].term else {
            panic!("the reset block falls into the inner header");
        };
        for (header, ir_block) in [(outer, outer_ir), (inner, inner_ir)] {
            assert_eq!(
                m.blocks[header].phis.len(),
                function.blocks[ir_block].phis.len(),
                "every live header phi is emitted"
            );
            let mut predecessors = dx_predecessors(m, header);
            assert_eq!(predecessors.len(), 2, "a loop header has two predecessors");
            predecessors.sort_unstable();
            for &phi in &m.blocks[header].phis {
                assert!(
                    matches!(
                        m.types.get(m.insts[phi as usize].ty.0 as usize),
                        Some(TypeDef::Int(32))
                    ),
                    "a loop-carried value is an i32"
                );
                let Op::Phi(incoming) = &m.insts[phi as usize].op else {
                    panic!("a header phi");
                };
                let mut edges: Vec<usize> = incoming.iter().map(|&(_, block)| block).collect();
                edges.sort_unstable();
                assert_eq!(edges, predecessors, "one incoming per emitted predecessor");
            }
        }

        let exit = m
            .blocks
            .iter()
            .position(|block| matches!(block.term, Some(Term::Ret)))
            .expect("the exit ends the program");
        let stores = call_sites(m, "dx.op.rawBufferStore.i32");
        assert_eq!(stores.len(), 3, "the exit's three stores");
        assert!(
            stores.iter().all(|&(block, _)| block == exit),
            "the stores sit in the exit block"
        );
    }

    #[test]
    fn counted_loop_uses_two_i32_header_phis_on_real_edges() {
        let iface = counted_iface();
        let function = function(&assemble(&counted_items()), &iface);
        let built = build(&function, &iface)
            .and_then(Lowerer::finish)
            .expect("the counted loop lowers");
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

    /// A branch the decoder cannot place keeps its decode error: the range check runs before any
    /// control-flow proof.
    #[test]
    fn a_branch_out_of_range_keeps_the_decode_error() {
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
    }

    /// A scheduling hint the IR drops leaves the counted loop's shape and behaviour intact.
    #[test]
    fn a_dropped_waitcnt_hint_does_not_change_the_counted_loop() {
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

    #[test]
    fn scc0_branch_inverts_the_compare() {
        let iface = single();
        let mut items = diamond_items();
        let at = branch_index(&items, Opcode::SCbranchScc1, 0);
        items[at] = Item::Branch(Opcode::SCbranchScc0, "T");
        let function = function(&assemble(&items), &iface);
        let built = build(&function, &iface)
            .and_then(Lowerer::finish)
            .expect("the scc0 diamond lowers");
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
    }

    #[test]
    fn phi_args_follow_predecessor_positions() {
        let iface = single();
        let items = nested_items();
        let mut function = function(&assemble(&items), &iface);
        let outer = labelled(&function, &items, "outer");
        function.blocks[outer].preds.reverse();
        for phi in &mut function.blocks[outer].phis {
            phi.args.reverse();
        }
        let index = function.blocks[outer]
            .phis
            .iter()
            .position(|phi| phi.reg == Reg::S(4))
            .expect("the outer header merges i");
        let built = build(&function, &iface)
            .and_then(Lowerer::finish)
            .expect("the reordered predecessors lower");
        let m = &built.module;
        let outer_dx = m
            .blocks
            .iter()
            .position(|block| block.phis.len() == 3)
            .expect("the outer header");
        let phi = m.blocks[outer_dx].phis[index];
        let Op::Phi(incoming) = &m.insts[phi as usize].op else {
            panic!("a header phi");
        };
        let (value, _) = *incoming
            .iter()
            .find(|&&(_, block)| block == 0)
            .expect("the entry edge");
        assert_eq!(m.int_value(value), Some(0), "the entry edge carries i = 0");
    }

    #[test]
    fn a_phi_edge_between_hint_only_blocks_lowers() {
        // The entry lets `v1 = 5` reach `B` both directly and through the hint-only arm `A`; `L`
        // writes `v1 = 7` and branches back, so `B` merges three incoming values. Both `A` and the
        // join `B` hold only a dropped `s_waitcnt`, and `B` falls through to `J`.
        let items = vec![
            Item::Inst(mov_v(1, 133)), // v1 = 5
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "B"),
            Item::Label("A"),
            Item::Inst(Instr::canonical(Opcode::SWaitcnt)), // dropped: A is empty
            Item::Label("B"),
            Item::Inst(Instr::canonical(Opcode::SWaitcnt)), // dropped: B is empty
            Item::Label("J"),
            Item::Inst(mov_v(2, 257)), // v2 = v1
            Item::Inst(cmp_eq(2, 3)),
            // The IR only cuts a block where a branch names one, so `J`'s conditional names
            // itself; the fall-through is `L`.
            Item::Branch(Opcode::SCbranchScc1, "J"),
            Item::Label("L"),
            Item::Inst(mov_v(1, 135)), // v1 = 7
            Item::Inst(cmp_eq(2, 3)),
            Item::Branch(Opcode::SCbranchScc1, "B"),
            Item::Label("E"),
            Item::Inst(mov_v(4, 128)), // window 1, byte 0
            Item::Inst(mov_v(5, 129)),
            Item::Inst(global(Opcode::GlobalStoreDword, 4, 2)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
        ];
        let iface = single();
        let function = function(&assemble(&items), &iface);
        let a = labelled(&function, &items, "A");
        let b = labelled(&function, &items, "B");
        assert!(
            function.blocks[a].insts.is_empty(),
            "the s_waitcnt is dropped"
        );
        assert!(
            function.blocks[b].insts.is_empty(),
            "the s_waitcnt is dropped"
        );
        assert_eq!(
            function.blocks[b].preds.len(),
            3,
            "entry, A and L reach the join"
        );
        let phi = function.blocks[b]
            .phis
            .iter()
            .find(|phi| phi.reg == Reg::V(1))
            .expect("the join merges v1");
        assert_eq!(phi.args.len(), 3, "one argument per predecessor");
        build(&function, &iface)
            .and_then(Lowerer::finish)
            .expect("the hint-only edge lowers");
    }

    #[test]
    fn two_program_ends_share_one_return() {
        let items = vec![
            Item::Inst(cmp_eq(0, 1)),
            Item::Branch(Opcode::SCbranchScc1, "T"),
            Item::Inst(mov_v(4, 128)),
            Item::Inst(mov_v(5, 129)),
            Item::Inst(mov_v(6, 130)),
            Item::Inst(global(Opcode::GlobalStoreDword, 4, 6)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
            Item::Label("T"),
            Item::Inst(mov_v(4, 128)),
            Item::Inst(mov_v(5, 129)),
            Item::Inst(mov_v(6, 131)),
            Item::Inst(global(Opcode::GlobalStoreDword, 4, 6)),
            Item::Inst(Instr::canonical(Opcode::SEndpgm)),
        ];
        let iface = single();
        let function = function(&assemble(&items), &iface);
        assert_eq!(function.blocks.len(), 3, "the entry and two ends");
        let built = build(&function, &iface)
            .and_then(Lowerer::finish)
            .expect("both ends lower");
        let m = &built.module;
        let returns: Vec<usize> = m
            .blocks
            .iter()
            .enumerate()
            .filter(|&(_, block)| matches!(block.term, Some(Term::Ret)))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(returns.len(), 1, "the two ends share one return");
        let Some(Term::CondBr(_, taken, falls)) = m.blocks[0].term else {
            panic!("the entry branch");
        };
        for arm in [taken, falls] {
            let Some(Term::Br(target)) = m.blocks[arm].term else {
                panic!("an end block branches to the shared return");
            };
            assert_eq!(target, returns[0], "both ends branch to the return");
        }
    }

    #[test]
    fn a_value_undefined_on_one_path_is_unsupported() {
        let mut items = diamond_items();
        let at = item_index(&items, "v_mov_b32", 1);
        items[at] = Item::Inst(mov_v(2, 130));
        let pc = item_pc(&items, at);
        let iface = single();
        let function = function(&assemble(&items), &iface);
        assert_eq!(
            build_refusal(&function, &iface),
            ShaderError::Unsupported {
                pc,
                mnemonic: "v_mov_b32",
            }
        );
    }

    #[test]
    fn a_system_sgpr_live_in_is_unsupported() {
        let mut items = nested_items();
        let at = item_index(&items, "s_add_u32", 0);
        set_field(&mut items, at, "SSRC1", 20);
        let pc = item_pc(&items, at);
        let iface = single();
        let function = function(&assemble(&items), &iface);
        assert_eq!(
            build_refusal(&function, &iface),
            ShaderError::Unsupported {
                pc,
                mnemonic: "s_add_u32",
            }
        );
    }

    /// A phi read only as the masked-lane `preserved` background is dead: the join's `v6` write
    /// overwrites it, so no operand reads it. The arm that leaves `v6` alone would contribute the
    /// unmaterialised `V6` input, which the liveness filter never asks for.
    #[test]
    fn a_phi_read_only_as_a_preserved_value_is_not_materialized() {
        let iface = single();
        let mut items = diamond_items();
        let at = label_index(&items, "T") + 1;
        items.insert(at, Item::Inst(mov_v(6, 130))); // the T arm writes v6
        let at = label_index(&items, "J") + 1;
        items.insert(at, Item::Inst(mov_v(6, 130))); // the join overwrites v6
        let function = function(&assemble(&items), &iface);

        let join = labelled(&function, &items, "J");
        let phi = function.blocks[join]
            .phis
            .iter()
            .find(|phi| phi.reg == Reg::V(6))
            .expect("the join merges v6");
        assert_ne!(phi.args[0], phi.args[1], "the arms disagree on v6");
        assert!(
            function.blocks[join]
                .insts
                .iter()
                .any(|inst| inst.preserved.iter().any(|&(_, value)| value == phi.value)),
            "the join's write only preserves v6"
        );
        assert!(
            !function
                .blocks
                .iter()
                .flat_map(|block| &block.insts)
                .any(|inst| inst.reads.iter().any(|&(_, value)| value == phi.value)),
            "no operand reads the v6 phi"
        );

        let built = build(&function, &iface)
            .and_then(Lowerer::finish)
            .expect("the dead v6 phi is not materialized");
        let m = &built.module;
        let join_dx = m
            .blocks
            .iter()
            .position(|block| matches!(block.term, Some(Term::Ret)))
            .expect("the join");
        assert_eq!(
            m.blocks[join_dx].phis.len(),
            1,
            "only the stored v1 phi is emitted"
        );
    }

    /// A dead phi's arguments are not live-ins: the join's `s4` phi is read by nobody, so the
    /// root constant it would take must not materialize a `cbufferLoadLegacy` in the entry.
    #[test]
    fn a_dead_phi_does_not_materialize_its_root_argument() {
        let iface = ComputeInterface {
            user_sgprs: 8,
            ..single()
        };
        let items = diamond_items();
        let mut function = function(&assemble(&items), &iface);
        let join = labelled(&function, &items, "J");
        let root = ir::Value(u32::MAX - 1);
        let dead = ir::Value(u32::MAX - 2);
        let preds = function.blocks[join].preds.len();
        assert_eq!(preds, 2, "the join has two predecessors");
        function.inputs.push((Reg::S(4), root));
        function.blocks[join].phis.push(ir::Phi {
            reg: Reg::S(4),
            value: dead,
            args: vec![root; preds],
        });
        assert!(
            !function.blocks[join]
                .insts
                .iter()
                .any(|inst| inst.reads.iter().any(|&(_, value)| value == dead)),
            "no instruction reads the join's s4 phi"
        );

        let lowerer = build(&function, &iface).expect("the diamond with a dead phi lowers");
        let m = &lowerer.m;
        let entry_rows: Vec<u32> = call_sites(m, "dx.op.cbufferLoadLegacy.i32")
            .into_iter()
            .filter(|&(block, _)| block == 0)
            .map(|(_, index)| match &m.insts[index as usize].op {
                Op::Call(_, args) => m.int_value(args[2]).expect("an i32 row") as u32,
                _ => panic!("the legacy cbuffer load"),
            })
            .collect();
        assert!(
            !entry_rows.contains(&1),
            "the dead phi's s4 argument never materializes row 1: {entry_rows:?}"
        );
        assert!(
            entry_rows.contains(&0),
            "the compare's s0 and s1 still read row 0: {entry_rows:?}"
        );
    }

    /// The transitive half of the liveness fixpoint: `J`'s `v1` phi is used only as an argument
    /// of `K`'s, and no instruction reads it.
    #[test]
    fn a_phi_used_only_by_another_phi_is_materialized() {
        let iface = single();
        let items = chained_diamond_items();
        let function = function(&assemble(&items), &iface);
        let first = labelled(&function, &items, "J");
        let second = labelled(&function, &items, "K");
        assert_eq!(
            function.blocks[first].phis.len(),
            1,
            "the first join merges v1"
        );
        assert_eq!(
            function.blocks[second].phis.len(),
            1,
            "the second join merges v1"
        );
        let inner_ir = function.blocks[first].phis[0].value;
        assert!(
            function.blocks[second].phis[0].args.contains(&inner_ir),
            "the second phi takes the first as an argument"
        );
        assert!(
            !function
                .blocks
                .iter()
                .flat_map(|block| &block.insts)
                .any(|inst| inst.reads.iter().any(|&(_, value)| value == inner_ir)),
            "no instruction reads the first join's phi"
        );

        let built = build(&function, &iface)
            .and_then(Lowerer::finish)
            .expect("the chained diamond lowers");
        let m = &built.module;
        let phis: Vec<u32> = m
            .blocks
            .iter()
            .flat_map(|block| block.phis.iter().copied())
            .collect();
        assert_eq!(phis.len(), 2, "both joins emit their phi");
        let outer = phis
            .iter()
            .copied()
            .find(|&phi| {
                phi_incoming(m, phi).iter().any(|&value| {
                    phis.iter()
                        .any(|&other| other != phi && value == V::Inst(other))
                })
            })
            .expect("one phi takes the other as an argument");
        let inner = phis
            .iter()
            .copied()
            .find(|&phi| phi != outer)
            .expect("the other join's phi");
        assert!(
            phi_incoming(m, inner)
                .iter()
                .all(|&value| value != V::Inst(outer)),
            "the first phi does not take the second"
        );
        assert!(
            m.blocks.iter().all(|block| {
                block.body.iter().all(|&index| {
                    let mut uses = false;
                    for_each_operand(&m.insts[index as usize].op, |v| {
                        uses |= v == V::Inst(inner);
                    });
                    !uses
                })
            }),
            "the first join's phi is only an argument of the second"
        );
        let stores = call_sites(m, "dx.op.rawBufferStore.i32");
        assert_eq!(stores.len(), 1, "one store");
        let Op::Call(_, args) = &m.insts[stores[0].1 as usize].op else {
            panic!("the raw buffer store call");
        };
        assert_eq!(args[4], V::Inst(outer), "the store reads the outer phi");
    }

    /// `hand_diamond`'s join merges an `i32` arm with an `f32` one; each incoming value is
    /// converted to `i32` inside its own block, so the f32 edge carries a bitcast.
    #[test]
    fn a_mixed_kind_join_converts_every_incoming_to_i32() {
        let iface = iface();
        let function = function(&hand_diamond(), &iface);
        let built = build(&function, &iface)
            .and_then(Lowerer::finish)
            .expect("the diamond lowers");
        let m = &built.module;
        let join = m
            .blocks
            .iter()
            .position(|block| matches!(block.term, Some(Term::Ret)))
            .expect("the join");
        assert_eq!(
            m.blocks[join].phis.len(),
            1,
            "the mixed dword survives the folding"
        );
        let phi = m.blocks[join].phis[0];
        assert!(
            matches!(
                m.types.get(m.insts[phi as usize].ty.0 as usize),
                Some(TypeDef::Int(32))
            ),
            "the join value is an i32"
        );
        let Op::Phi(incoming) = &m.insts[phi as usize].op else {
            panic!("a join phi");
        };
        for &(value, _) in incoming {
            let ty = m.type_of(value).expect("the incoming value is typed");
            assert!(
                matches!(m.types.get(ty.0 as usize), Some(TypeDef::Int(32))),
                "every incoming value is i32"
            );
        }
        let Some(Term::CondBr(_, taken, _)) = m.blocks[0].term else {
            panic!("the entry branches");
        };
        let (value, _) = *incoming
            .iter()
            .find(|&&(_, edge)| edge == taken)
            .expect("the f32 arm's edge");
        let V::Inst(index) = value else {
            panic!("the f32 arm's argument is an instruction");
        };
        let Op::Cast(Cast::Bitcast, inner) = m.insts[index as usize].op else {
            panic!("the f32 argument is bitcast to i32 in its arm");
        };
        let ty = m.type_of(inner).expect("the arm's value is typed");
        assert!(
            matches!(m.types.get(ty.0 as usize), Some(TypeDef::Float)),
            "the arm's value is f32"
        );
    }

    /// The shader-compiler rule tracks one count per program so a lowering or optimiser
    /// regression shows up in review. The hand-written diamond emitted 15 instructions and the
    /// hand-written counted loop 16; the generic path must stay equal to both.
    #[test]
    fn uniform_instruction_counts_are_pinned() {
        let iface = iface();
        let diamond = function(&hand_diamond(), &iface);
        let generic = build(&diamond, &iface)
            .and_then(Lowerer::finish)
            .expect("the diamond lowers")
            .instruction_count;
        assert_eq!(
            generic, 15,
            "the uniform diamond's emitted instruction count"
        );

        let iface = counted_iface();
        let counted = function(&assemble(&counted_items()), &iface);
        let generic = build(&counted, &iface)
            .and_then(Lowerer::finish)
            .expect("the counted loop lowers")
            .instruction_count;
        assert_eq!(generic, 16, "the counted loop's emitted instruction count");
    }
}
