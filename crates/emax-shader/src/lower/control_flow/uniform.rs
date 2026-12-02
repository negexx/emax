//! The uniform control-flow proof: a reducible CFG whose conditional exits are
//! `s_cbranch_scc0/1` on an `s_cmp_eq_u32` in the same block, with no mask or system register
//! read or written.
//!
//! The proof is the security boundary for the generic lowering. It checks, in this order, that
//! every exit target is inside the function (P1), that no indirect or two-way exit exists (P2),
//! that no exit targets the entry (P3), that every block's predecessors match the exits (P4),
//! that every block is reachable (P5), that the CFG is reducible (P6), that every phi has one
//! argument per predecessor (P7), that no instruction reads or writes `S106`-`S127` (P8), that
//! every implicit EXEC value is the entry mask (P9), that every conditional exit is an
//! `s_cbranch_scc0/1` reading an `s_cmp_eq_u32` from its own block (P10), and that a
//! multi-invocation program keeps memory out of cycles (P11). The design's rule table is
//! normative; each rule reports its exact error.
//!
//! Nothing is emitted here. The `build` the next task adds consumes the [`Proof`] this returns.

use std::collections::HashMap;

use crate::error::ShaderError;
use crate::ir::{self, Exit, Reg};
use crate::lower::ComputeInterface;

use super::{unsupported, unsupported_at};

/// What the proof hands the emitter: the reverse-postorder layout, the block of every
/// conditional's `s_cmp_eq_u32` within its instruction list, and the blocks that end the program.
#[derive(Debug)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "read by uniform::build in task 4")
)]
pub(super) struct Proof {
    pub(super) order: Vec<usize>,
    pub(super) compares: HashMap<usize, usize>,
    pub(super) ends: Vec<usize>,
}

/// Proves P1–P11 of the design, in order, before anything is emitted.
pub(super) fn prove(
    function: &ir::Function,
    iface: &ComputeInterface,
) -> Result<Proof, ShaderError> {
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

    let ends = function
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| matches!(block.exit, Exit::End))
        .map(|(b, _)| b)
        .collect();
    Ok(Proof {
        order: ir::block_order(function),
        compares,
        ends,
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

    use crate::error::ShaderError;
    use crate::generated::Opcode;
    use crate::ir::{self, Exit, Reg};
    use crate::isa::Instr;
    use crate::lower::test_support::*;
    use crate::lower::{ComputeInterface, Lowerer};

    use super::prove;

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
}
