//! The stage two tests' shared encoder harness: one instruction, a branch to a label, or the
//! label itself, with branch offsets patched from the assembled dword positions.

use crate::generated::Opcode;
use crate::isa::Instr;

pub(crate) enum Item {
    Inst(Instr),
    Branch(Opcode, &'static str),
    Label(&'static str),
}

pub(crate) fn assemble(items: &[Item]) -> Vec<Instr> {
    let mut pcs = Vec::with_capacity(items.len());
    let mut labels: Vec<(&str, usize)> = Vec::new();
    let mut pc = 0usize;
    for item in items {
        pcs.push(pc);
        match item {
            Item::Inst(inst) => pc += usize::from(inst.len),
            Item::Branch(..) => pc += 1,
            Item::Label(name) => labels.push((*name, pc)),
        }
    }
    let mut instrs = Vec::new();
    for (index, item) in items.iter().enumerate() {
        match item {
            Item::Inst(inst) => instrs.push(inst.clone()),
            Item::Branch(opcode, label) => {
                let target = labels
                    .iter()
                    .find_map(|&(name, pc)| (name == *label).then_some(pc))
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
