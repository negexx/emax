// Ported from VIctory (github.com/fxceless/victory-fork, GPL-3.0-or-later), crates/victory-shader/src/emit/bitcode/census.rs @ 4c60466140f4. Changes: a single count of the instructions the writer lays out instead of per-kind buckets, no `VICTORY_SHADER_CENSUS` switch and no thread-local note/take, and no panic on an unknown call kind.

//! A module's instruction count (a diagnostic): what a translated program costs before the
//! driver's compiler sees it.
//!
//! The count is of the instructions [`write_bitcode`](super::bitcode::write_bitcode) actually
//! lays out: the bodies of the blocks reached from the entry, plus the phis something reads. A
//! block nothing branches to and a phi nothing reads are not written and are not counted.

use super::bitcode::{Module, successors};

/// The number of instructions the writer emits for `m`: the bodies of the blocks reached from
/// the entry, plus the phis something reads. Blocks and function declarations are not counted.
pub fn instruction_count(m: &Module) -> usize {
    if m.blocks.is_empty() {
        return 0;
    }
    let mut reached = vec![false; m.blocks.len()];
    reached[0] = true;
    let mut stack = vec![0usize];
    while let Some(b) = stack.pop() {
        for &s in successors(m.blocks[b].term).iter() {
            if !reached[s] {
                reached[s] = true;
                stack.push(s);
            }
        }
    }
    let live = m.live();
    m.blocks
        .iter()
        .zip(reached)
        .filter(|(_, reached)| *reached)
        .map(|(block, _)| {
            block.body.len() + block.phis.iter().filter(|&&i| live[i as usize]).count()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dxil::bitcode::{Bin, Term, write_bitcode};
    use crate::dxil::opt::{OptProfile, optimise};

    // These tests are emax's, not VIctory's: they pin the meaning of the count this file's port
    // reduces to. No expected value came from the console SDK's compiler.

    /// A join with one live and one dead phi, and an orphan block nothing branches to.
    fn module_with_a_dead_phi_and_an_orphan() -> Module {
        let mut m = Module::default();
        let void = m.void();
        let i32t = m.int(32);
        let main_ty = m.func_ty(void, vec![]);
        m.function("main", main_ty, None, true);
        let (entry, join, orphan) = (m.new_block(), m.new_block(), m.new_block());
        m.terminate(entry, Term::Br(join)).expect("a branch");
        let read = m.phi(join, i32t).expect("a phi");
        let unread = m.phi(join, i32t).expect("a phi");
        let (one, two) = (m.i32(1), m.i32(2));
        m.set_phi(read, vec![(one, entry)]).expect("phi inputs");
        m.set_phi(unread, vec![(two, entry)]).expect("phi inputs");
        m.bin(join, Bin::Add, read, two).expect("an add");
        m.terminate(join, Term::Ret).expect("a return");
        // Nothing branches here: the writer does not lay it out.
        let three = m.i32(3);
        m.bin(orphan, Bin::Add, three, three).expect("an add");
        m.terminate(orphan, Term::Ret).expect("a return");
        m
    }

    #[test]
    fn instruction_count_counts_the_written_instructions_only() {
        let m = module_with_a_dead_phi_and_an_orphan();
        // The live phi and the add in the join; the dead phi and the orphan block are not
        // written.
        assert_eq!(instruction_count(&m), 2);
        write_bitcode(&m).expect("the module writes");
    }

    #[test]
    fn the_safe_profile_lowers_the_instruction_count() {
        let mut m = module_with_a_dead_phi_and_an_orphan();
        let before = instruction_count(&m);
        assert_eq!(before, 2);
        optimise(&mut m, OptProfile::Safe);
        // The dead phi and the unread add are gone: nothing is left in the entry or join.
        assert_eq!(instruction_count(&m), 0);
        write_bitcode(&m).expect("the module writes");
    }
}
