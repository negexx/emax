//! The C4 stage two emitter: per-invocation DXIL for acyclic per-lane control flow.
//!
//! [`super::prove`] has already checked Q1–Q13; this pass assumes them. Each DXIL invocation
//! carries only its own bit of every lane mask, so mask values lower to `i1` and are never
//! materialized as integers. The layout is stage one's: reverse postorder, one DXIL block per IR
//! block, an `i32` phi per live data phi and an `i1` phi per live mask phi, and one shared return.
//! A skipped region is a `CondBr` on the negated execz bit; a guarded VALU under a narrowed EXEC
//! computes its result and selects the reaching value per dword; guarded memory splits into an
//! `if (guard)` block plus a join, with a phi for a load's result.

use std::collections::{HashMap, HashSet};

use crate::dxil::bitcode::{Bin, Term, V, pred};
use crate::error::ShaderError;
use crate::generated::Encoding;
use crate::ir::{self, Exit, Reg};
use crate::isa::Operand;
use crate::lower::{Kind, Lowerer, Typed, unsupported};

use super::super::uniform;
use super::super::{dominate_inputs, lower_checked, lower_compare, plain_compare};
use super::mask::{MaskExpr, MaskMap, bit};
use super::prove::{Proof, live_lane_phis};

/// The IR's marker for a register dword with no reaching definition.
const NONE: ir::Value = ir::Value(u32::MAX);

/// Emits a proved stage two program into `lowerer`. The caller applies [`Lowerer::finish`].
pub(super) fn build(
    lowerer: &mut Lowerer,
    function: &ir::Function,
    proof: &Proof,
) -> Result<(), ShaderError> {
    let live = live_lane_phis(function);
    lowerer.inputs = function
        .inputs
        .iter()
        .map(|&(reg, value)| (value, reg))
        .collect();
    dominate_inputs(lowerer, function, true, Some(&live))?;

    let order = ir::block_order(function);
    if order.is_empty() {
        return Ok(());
    }
    let blocks = uniform::layout_blocks(lowerer, &order);
    let mut emitter = Emitter::new(function, proof);
    emitter.create_phis(lowerer, &order, &blocks, &live)?;
    for &ir_block in &order {
        emitter.lower_block(lowerer, ir_block, &blocks)?;
    }

    let mut ends = Vec::new();
    for (b, block) in function.blocks.iter().enumerate() {
        if !matches!(block.exit, Exit::End) {
            continue;
        }
        let dx = match emitter.final_blocks.get(&b) {
            Some(&dx) => dx,
            None => uniform::dx_of(&blocks, b)?,
        };
        ends.push(dx);
    }
    uniform::finish_return(lowerer, &ends)?;

    for &ir_block in &order {
        for phi in &function.blocks[ir_block].phis {
            if let Some(edge) = emitter.data_incoming.remove(&phi.value) {
                let typed =
                    lowerer.values.get(&phi.value).copied().ok_or_else(|| {
                        ShaderError::internal("a data phi without its DXIL value")
                    })?;
                lowerer.m.set_phi(typed.v, edge)?;
            }
            if let Some(edge) = emitter.mask_incoming.remove(&phi.value) {
                let value = emitter
                    .mask_values
                    .get(&phi.value)
                    .copied()
                    .ok_or_else(|| ShaderError::internal("a mask phi without its DXIL value"))?;
                lowerer.m.set_phi(value, edge)?;
            }
        }
    }
    Ok(())
}

/// The emission state that outlives one block: the mask leaves and the phi edges.
struct Emitter<'a> {
    function: &'a ir::Function,
    proof: &'a Proof,
    /// The entry EXEC SSA values, whose per-invocation bit is true.
    entry_exec: HashSet<ir::Value>,
    /// The raw `icmp` of each compare, keyed by the SSA value the mask evaluator made its leaf.
    compare_bits: HashMap<ir::Value, V>,
    /// The `i1` phi of each live mask phi, reused at the guards and edges that read it.
    mask_values: HashMap<ir::Value, V>,
    /// Deferred incoming edges of the `i1` mask phis.
    mask_incoming: HashMap<ir::Value, Vec<(V, usize)>>,
    /// Deferred incoming edges of the `i32` data phis.
    data_incoming: HashMap<ir::Value, Vec<(V, usize)>>,
    /// The final DXIL block of each IR block: the join when a guarded memory split the block.
    final_blocks: HashMap<usize, usize>,
}

impl<'a> Emitter<'a> {
    fn new(function: &'a ir::Function, proof: &'a Proof) -> Self {
        let entry_exec = function
            .inputs
            .iter()
            .filter(|&(reg, _)| matches!(reg, Reg::S(126) | Reg::S(127)))
            .map(|&(_, value)| value)
            .collect();
        Self {
            function,
            proof,
            entry_exec,
            compare_bits: HashMap::new(),
            mask_values: HashMap::new(),
            mask_incoming: HashMap::new(),
            data_incoming: HashMap::new(),
            final_blocks: HashMap::new(),
        }
    }

    /// One `i32` phi per live data phi and one `i1` phi per live mask phi, in the block's entry.
    /// The IR block's own phis stay there even when a guarded memory split moves the rest of the
    /// block's instructions to a join.
    fn create_phis(
        &mut self,
        lowerer: &mut Lowerer,
        order: &[usize],
        blocks: &HashMap<usize, usize>,
        live: &HashSet<ir::Value>,
    ) -> Result<(), ShaderError> {
        for &ir_block in order {
            let dx = uniform::dx_of(blocks, ir_block)?;
            for phi in &self.function.blocks[ir_block].phis {
                if !live.contains(&phi.value) {
                    continue;
                }
                if bit(&self.proof.mask_map, phi.value).is_some() {
                    let i1 = lowerer.m.int(1);
                    let value = lowerer.m.phi(dx, i1)?;
                    self.mask_values.insert(phi.value, value);
                    self.mask_incoming
                        .insert(phi.value, Vec::with_capacity(phi.args.len()));
                } else if phi.reg == Reg::Scc {
                    // SCC is a whole-wave observation or a branch condition; it is not a value.
                } else {
                    let value = lowerer.m.phi(dx, lowerer.types.i32)?;
                    lowerer.values.insert(
                        phi.value,
                        Typed {
                            v: value,
                            kind: Kind::I32,
                        },
                    );
                    self.data_incoming
                        .insert(phi.value, Vec::with_capacity(phi.args.len()));
                }
            }
        }
        Ok(())
    }

    fn lower_block(
        &mut self,
        lowerer: &mut Lowerer,
        ir_block: usize,
        blocks: &HashMap<usize, usize>,
    ) -> Result<(), ShaderError> {
        let block = &self.function.blocks[ir_block];
        lowerer.block = uniform::dx_of(blocks, ir_block)?;
        let terminator = block.insts.last().is_some_and(|inst| {
            matches!(
                inst.name(),
                "s_branch" | "s_cbranch_scc0" | "s_cbranch_scc1" | "s_cbranch_execz" | "s_endpgm"
            )
        });
        let body_len = block.insts.len() - usize::from(terminator);
        let compare = scc_compare_index(block);
        let mut condition = None;
        for (index, inst) in block.insts[..body_len].iter().enumerate() {
            if compare == Some(index) {
                condition = Some(lower_compare(lowerer, inst)?);
            } else {
                self.lower_instruction(lowerer, ir_block, index, inst)?;
            }
        }

        // A guarded memory split leaves the rest of the IR block in a join: the outgoing edges
        // and the successor phi incoming values come from that final block.
        let from_dx = lowerer.block;
        self.final_blocks.insert(ir_block, from_dx);
        self.emit_phi_edges(lowerer, ir_block, from_dx)?;

        match block.exit {
            Exit::Branch { taken, not_taken } => {
                let branch = block
                    .insts
                    .last()
                    .ok_or_else(|| ShaderError::internal("a conditional exit without a branch"))?;
                let condition = if branch.name() == "s_cbranch_execz" {
                    let bit =
                        *self.proof.execz.get(&ir_block).ok_or_else(|| {
                            ShaderError::internal("an execz exit without its bit")
                        })?;
                    let bit = self.guard_bit(lowerer, branch, bit)?;
                    let one = lowerer.m.bool(true);
                    lowerer.bin(Bin::Xor, bit, one)?
                } else {
                    let condition = condition.ok_or_else(|| {
                        ShaderError::internal("a conditional exit without its compare")
                    })?;
                    if branch.name() == "s_cbranch_scc0" {
                        let one = lowerer.m.bool(true);
                        lowerer.bin(Bin::Xor, condition, one)?
                    } else {
                        condition
                    }
                };
                lowerer.m.terminate(
                    from_dx,
                    Term::CondBr(
                        condition,
                        uniform::dx_of(blocks, taken)?,
                        uniform::dx_of(blocks, not_taken)?,
                    ),
                )?;
            }
            Exit::Jump(target) => {
                lowerer
                    .m
                    .terminate(from_dx, Term::Br(uniform::dx_of(blocks, target)?))?;
            }
            Exit::End => {}
            Exit::Indirect => {
                return Err(ShaderError::internal(
                    "an indirect exit the stage two proof accepted",
                ));
            }
        }
        Ok(())
    }

    fn lower_instruction(
        &mut self,
        lowerer: &mut Lowerer,
        ir_block: usize,
        index: usize,
        inst: &ir::Inst,
    ) -> Result<(), ShaderError> {
        if is_mask_operation(inst, &self.proof.mask_map) {
            return self.lower_mask_operation(lowerer, inst);
        }
        let guard = self.proof.guards[ir_block][index];
        let implied = self.proof.masks.implies_live(
            self.proof.mask_map.entry_exec(),
            self.proof.conditions[ir_block],
            guard,
        );
        if implied {
            return lower_checked(lowerer, inst);
        }
        if matches!(inst.name(), "global_load_dword" | "global_store_dword") {
            let guard = self.guard_bit(lowerer, inst, guard)?;
            return self.lower_guarded_memory(lowerer, inst, guard);
        }
        if crate::lower::is_vector_alu(inst.name()) {
            let guard = self.guard_bit(lowerer, inst, guard)?;
            return self.lower_guarded_valu(lowerer, inst, guard);
        }
        lower_checked(lowerer, inst)
    }

    /// A compare, a saveexec or a plain bitwise mask operation: only its mask values matter,
    /// and they lower to `i1`. The instruction's integer encoding has no DXIL effect.
    fn lower_mask_operation(
        &mut self,
        lowerer: &mut Lowerer,
        inst: &ir::Inst,
    ) -> Result<(), ShaderError> {
        if is_compare(inst) {
            let raw = raw_compare(lowerer, inst)?;
            for &(_, value) in &inst.writes {
                if bit(&self.proof.mask_map, value).is_some() {
                    self.compare_bits.insert(value, raw);
                }
            }
        }
        for &(reg, value) in &inst.writes {
            if reg == Reg::Scc {
                continue;
            }
            if bit(&self.proof.mask_map, value).is_none() {
                return Err(ShaderError::internal(
                    "a mask operation wrote a value with no mask bit",
                ));
            }
        }
        Ok(())
    }

    /// The `i1` of an instruction's guard, preferring the `i1` phi the layout materialized for
    /// the EXEC value the instruction reads.
    fn guard_bit(
        &mut self,
        lowerer: &mut Lowerer,
        inst: &ir::Inst,
        guard: MaskExpr,
    ) -> Result<V, ShaderError> {
        let materialized = inst
            .exec_mask
            .iter()
            .chain(&inst.reads)
            .find_map(|&(_, value)| {
                (bit(&self.proof.mask_map, value) == Some(guard)).then_some(value)
            })
            .and_then(|value| self.mask_values.get(&value).copied());
        match materialized {
            Some(bit) => Ok(bit),
            None => self.mask_bit(lowerer, guard),
        }
    }

    /// A VALU under a narrowed EXEC: compute it unconditionally and keep the reaching value on
    /// the lanes (invocations) outside the guard.
    fn lower_guarded_valu(
        &mut self,
        lowerer: &mut Lowerer,
        inst: &ir::Inst,
        guard: V,
    ) -> Result<(), ShaderError> {
        lower_checked(lowerer, inst)?;
        for &(reg, value) in &inst.writes {
            if reg == Reg::Scc || bit(&self.proof.mask_map, value).is_some() {
                continue;
            }
            let new = lowerer.values.get(&value).copied().ok_or_else(|| {
                ShaderError::internal("a guarded VALU write without its DXIL value")
            })?;
            let old = reaching_definition(inst, reg).ok_or_else(|| unsupported(inst))?;
            let old = lowerer.value(inst, old)?;
            let old = lowerer.as_kind(old, new.kind)?;
            let block = lowerer.block;
            let selected = lowerer.m.select(block, guard, new.v, old)?;
            lowerer.values.insert(
                value,
                Typed {
                    v: selected,
                    kind: new.kind,
                },
            );
        }
        Ok(())
    }

    /// A memory instruction under a narrowed EXEC: `if (guard) { op }` plus a join. A load's
    /// result is a phi against its reaching value on the pre-split edge; a store has no result.
    fn lower_guarded_memory(
        &mut self,
        lowerer: &mut Lowerer,
        inst: &ir::Inst,
        guard: V,
    ) -> Result<(), ShaderError> {
        let pre = lowerer.block;
        let mut olds: Vec<(ir::Value, V)> = Vec::new();
        if inst.name() == "global_load_dword" {
            for &(reg, value) in &inst.writes {
                let old = reaching_definition(inst, reg).ok_or_else(|| unsupported(inst))?;
                let old = lowerer.value(inst, old)?;
                let old = lowerer.as_kind(old, Kind::I32)?;
                olds.push((value, old));
            }
        }

        let then_dx = lowerer.m.new_block();
        let join_dx = lowerer.m.new_block();
        lowerer
            .m
            .terminate(pre, Term::CondBr(guard, then_dx, join_dx))?;
        lowerer.block = then_dx;
        lower_checked(lowerer, inst)?;
        lowerer.m.terminate(then_dx, Term::Br(join_dx))?;

        for &(written, old) in &olds {
            let new = lowerer
                .values
                .get(&written)
                .copied()
                .ok_or_else(|| ShaderError::internal("a load without its DXIL value"))?;
            let i32t = lowerer.types.i32;
            let phi = lowerer.m.phi(join_dx, i32t)?;
            lowerer.m.set_phi(phi, vec![(new.v, then_dx), (old, pre)])?;
            lowerer.values.insert(
                written,
                Typed {
                    v: phi,
                    kind: Kind::I32,
                },
            );
        }
        lowerer.block = join_dx;
        Ok(())
    }

    /// The incoming value each live phi of a successor takes on the edge from this block.
    fn emit_phi_edges(
        &mut self,
        lowerer: &mut Lowerer,
        ir_block: usize,
        from_dx: usize,
    ) -> Result<(), ShaderError> {
        let block = &self.function.blocks[ir_block];
        for successor in block.exit.successors() {
            let target = &self.function.blocks[successor];
            for phi in &target.phis {
                let data = self.data_incoming.contains_key(&phi.value);
                let mask = self.mask_incoming.contains_key(&phi.value);
                if !data && !mask {
                    continue;
                }
                let arg = uniform::phi_argument(self.function, ir_block, successor, phi)?;
                let value = if data {
                    let typed = match lowerer.values.get(&arg).copied() {
                        Some(typed) => typed,
                        None => {
                            let context = uniform::edge_context(block, target)?;
                            lowerer.value(context, arg)?
                        }
                    };
                    lowerer.as_kind(typed, Kind::I32)?
                } else {
                    let expr = bit(&self.proof.mask_map, arg).ok_or_else(|| {
                        ShaderError::internal("a live mask phi over an edge without a mask bit")
                    })?;
                    match self.mask_values.get(&arg).copied() {
                        Some(bit) => bit,
                        None => self.mask_bit(lowerer, expr)?,
                    }
                };
                if data {
                    if let Some(edge) = self.data_incoming.get_mut(&phi.value) {
                        edge.push((value, from_dx));
                    }
                } else if let Some(edge) = self.mask_incoming.get_mut(&phi.value) {
                    edge.push((value, from_dx));
                }
            }
        }
        Ok(())
    }

    /// The `i1` of a mask expression, built from the BDD: a terminal is a constant, a leaf is
    /// the compare's raw predicate (or true for the entry EXEC), and a node is
    /// `select(leaf, high, low)`. The entry EXEC leaf is true, so its node selects `high`.
    fn mask_bit(&self, lowerer: &mut Lowerer, expr: MaskExpr) -> Result<V, ShaderError> {
        if let Some(value) = self.proof.masks.terminal(expr) {
            return Ok(lowerer.m.bool(value));
        }
        let (leaf, low, high) = self
            .proof
            .masks
            .node(expr)
            .ok_or_else(|| ShaderError::internal("a mask handle with no BDD node"))?;
        if self.entry_exec.contains(&leaf) {
            return self.mask_bit(lowerer, high);
        }
        // A leaf variable's node is `ite(leaf, true, false)`: the bit itself, with no select.
        if self.proof.masks.terminal(low) == Some(false)
            && self.proof.masks.terminal(high) == Some(true)
        {
            return self.leaf_bit(lowerer, leaf);
        }
        let condition = self.leaf_bit(lowerer, leaf)?;
        let high = self.mask_bit(lowerer, high)?;
        let low = self.mask_bit(lowerer, low)?;
        let block = lowerer.block;
        lowerer.m.select(block, condition, high, low)
    }

    /// The `i1` of a BDD leaf: the raw compare predicate, or true for the entry EXEC.
    fn leaf_bit(&self, lowerer: &mut Lowerer, value: ir::Value) -> Result<V, ShaderError> {
        if let Some(&bit) = self.compare_bits.get(&value) {
            return Ok(bit);
        }
        if self.entry_exec.contains(&value) {
            return Ok(lowerer.m.bool(true));
        }
        Err(ShaderError::internal(
            "a mask leaf that is not the entry EXEC or a compare result",
        ))
    }
}

/// The reaching definition of `reg` at `inst`: the preserved value when the IR recorded one,
/// otherwise the read operand's value. `NONE` means no definition.
fn reaching_definition(inst: &ir::Inst, reg: Reg) -> Option<ir::Value> {
    inst.preserved
        .iter()
        .find(|&&(preserved, value)| preserved == reg && value != NONE)
        .map(|&(_, value)| value)
        .or_else(|| inst.read(reg).filter(|&value| value != NONE))
}

/// The index of the `s_cmp_eq_u32` that defines the block's `s_cbranch_scc0/1` SCC.
fn scc_compare_index(block: &ir::Block) -> Option<usize> {
    let branch = block.insts.last()?;
    if !matches!(branch.name(), "s_cbranch_scc0" | "s_cbranch_scc1") {
        return None;
    }
    let scc = branch.read(Reg::Scc)?;
    block
        .insts
        .iter()
        .position(|inst| inst.write(Reg::Scc) == Some(scc))
}

fn is_compare(inst: &ir::Inst) -> bool {
    inst.name().starts_with("v_cmp")
}

fn is_saveexec(inst: &ir::Inst) -> bool {
    inst.name().contains("saveexec")
}

/// The plain bitwise scalar forms the mask algebra is built from, on either width.
fn is_plain_bitwise(name: &str) -> bool {
    let Some(stem) = name.strip_prefix("s_") else {
        return false;
    };
    let Some(stem) = stem
        .strip_suffix("_b32")
        .or_else(|| stem.strip_suffix("_b64"))
    else {
        return false;
    };
    if stem.contains('_') {
        return false;
    }
    matches!(
        stem,
        "mov"
            | "not"
            | "and"
            | "or"
            | "xor"
            | "andn1"
            | "andn2"
            | "orn1"
            | "orn2"
            | "nand"
            | "nor"
            | "xnor"
    )
}

fn is_mask_register(reg: Reg) -> bool {
    matches!(reg, Reg::S(106 | 107 | 126 | 127))
}

fn mask_operand(operand: Operand) -> bool {
    match operand {
        Operand::Sgpr(code) => matches!(code, 106 | 107 | 126 | 127),
        Operand::Vcc | Operand::VccHi | Operand::Exec | Operand::ExecHi => true,
        _ => false,
    }
}

/// Whether the instruction is a mask operation: a compare, a saveexec, or a plain bitwise
/// operation that touches a mask. Only such an instruction's writes become `i1`.
fn is_mask_operation(inst: &ir::Inst, map: &MaskMap) -> bool {
    if is_compare(inst) || is_saveexec(inst) {
        return true;
    }
    if !is_plain_bitwise(inst.name()) {
        return false;
    }
    let destination = inst.writes.iter().any(|&(reg, _)| is_mask_register(reg));
    let operand = source_operands(inst)
        .is_ok_and(|operands| operands.iter().any(|&operand| mask_operand(operand)));
    let value = inst
        .reads
        .iter()
        .chain(&inst.writes)
        .any(|&(_, value)| bit(map, value).is_some());
    destination || operand || value
}

fn source_operands(inst: &ir::Inst) -> Result<Vec<Operand>, ShaderError> {
    let first = inst
        .instr
        .fields
        .source("SSRC0")
        .ok_or_else(|| unsupported(inst))?;
    let mut operands = vec![first];
    if inst.instr.fields.get("SSRC1").is_some() {
        operands.push(
            inst.instr
                .fields
                .source("SSRC1")
                .ok_or_else(|| unsupported(inst))?,
        );
    }
    Ok(operands)
}

/// The raw `icmp` of a stage two compare, without the EXEC guard: the mask evaluator's leaf.
/// [`plain_compare`] has already refused any modifier or encoding the unmodified `icmp` would
/// misrepresent; the two encoded operands are read here, and `Lowerer::operand` lowers a VGPR,
/// SGPR or constant source.
fn raw_compare(lowerer: &mut Lowerer, inst: &ir::Inst) -> Result<V, ShaderError> {
    plain_compare(inst)?;
    let fields = &inst.instr.fields;
    let (a, b) = match inst.instr.encoding {
        Encoding::Vopc | Encoding::VopcInstLiteral => (
            fields.source("SRC0").ok_or_else(|| unsupported(inst))?,
            fields.vector("VSRC1").ok_or_else(|| unsupported(inst))?,
        ),
        Encoding::Vop3 | Encoding::Vop3InstLiteral => (
            fields.source("SRC0").ok_or_else(|| unsupported(inst))?,
            fields.source("SRC1").ok_or_else(|| unsupported(inst))?,
        ),
        _ => return Err(unsupported(inst)),
    };
    let a = lowerer.operand(inst, a, Kind::I32)?;
    let b = lowerer.operand(inst, b, Kind::I32)?;
    let predicate = compare_predicate(inst)?;
    let block = lowerer.block;
    lowerer.m.cmp(block, predicate, a, b)
}

fn compare_predicate(inst: &ir::Inst) -> Result<u8, ShaderError> {
    let name = inst.name();
    let rest = name
        .strip_prefix("v_cmp")
        .ok_or_else(|| unsupported(inst))?;
    let rest = rest.strip_prefix('x').unwrap_or(rest);
    match rest {
        "_eq_u32" | "_eq_i32" => Ok(pred::EQ),
        "_ne_u32" | "_ne_i32" => Ok(pred::NE),
        "_lt_u32" => Ok(pred::ULT),
        "_le_u32" => Ok(pred::ULE),
        "_gt_u32" => Ok(pred::UGT),
        "_ge_u32" => Ok(pred::UGE),
        "_lt_i32" => Ok(pred::SLT),
        "_le_i32" => Ok(pred::SLE),
        "_gt_i32" => Ok(pred::SGT),
        "_ge_i32" => Ok(pred::SGE),
        _ => Err(unsupported(inst)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::dxil::bitcode::{Bin, Cast, Op, Term, V};
    use crate::generated::{Encoding, Opcode};
    use crate::ir::{self, Reg};
    use crate::isa::Instr;
    use crate::lower::test_support::{function, iface, mov_s, mov_v, vop2, vop3, with};
    use crate::lower::{ComputeInterface, Lowerer};

    use super::super::prove::prove;

    fn end() -> Instr {
        Instr::canonical(Opcode::SEndpgm)
    }

    /// A VOPC compare writing VCC (`v_cmpx` writes EXEC instead).
    fn vopc_compare(opcode: Opcode, src0: u32, src1: u8) -> Instr {
        let mut instr = Instr::new(opcode, Encoding::Vopc);
        assert!(instr.fields.set("SRC0", src0));
        assert!(instr.fields.set("VSRC1", u32::from(src1)));
        instr
    }

    fn saveexec(dst: u8) -> Instr {
        with(
            Opcode::SAndSaveexecB32,
            &[("SDST", u32::from(dst)), ("SSRC0", 106)],
        )
    }

    fn restore(saved: u8) -> Instr {
        with(
            Opcode::SOrB32,
            &[("SDST", 126), ("SSRC0", 126), ("SSRC1", u32::from(saved))],
        )
    }

    /// One instruction, a branch to a label, or the label itself. Branch offsets are patched
    /// from the assembled dword positions.
    enum Item {
        Inst(Instr),
        Branch(Opcode, &'static str),
        Label(&'static str),
    }

    fn assemble(items: &[Item]) -> Vec<Instr> {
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

    fn lowered(program: &[Instr], iface: &ComputeInterface) -> (ir::Function, Lowerer) {
        let function = function(program, iface);
        let proof = prove(&function, iface).expect("the fixture proves");
        let mut lowerer = Lowerer::new(iface);
        build(&mut lowerer, &function, &proof).expect("the fixture lowers");
        (function, lowerer)
    }

    fn find_inst<'a>(function: &'a ir::Function, name: &str) -> &'a ir::Inst {
        function
            .blocks
            .iter()
            .flat_map(|block| &block.insts)
            .find(|inst| inst.name() == name)
            .unwrap_or_else(|| panic!("the fixture has a `{name}`"))
    }

    fn block_of(m: &crate::dxil::bitcode::Module, value: crate::dxil::bitcode::V) -> Option<usize> {
        let crate::dxil::bitcode::V::Inst(index) = value else {
            return None;
        };
        m.blocks
            .iter()
            .position(|block| block.phis.contains(&index) || block.body.contains(&index))
    }

    #[test]
    fn a_guarded_rmw_valu_selects_the_incoming_operand() {
        let program = [
            mov_v(1, 133),
            mov_v(2, 129),
            vopc_compare(Opcode::VCmpEqU32, 128, 0),
            saveexec(5),
            vop2(Opcode::VAddNcU32, 1, 256 + 1, 2),
            restore(5),
            end(),
        ];
        let (function, lowerer) = lowered(&program, &iface());
        let add = find_inst(&function, "v_add_nc_u32");
        let incoming = add.read(Reg::V(1)).expect("the add reads v1");
        let written = add.write(Reg::V(1)).expect("the add writes v1");
        let old = lowerer.values[&incoming].v;
        let selected = lowerer.values[&written].v;

        assert!(
            lowerer
                .m
                .insts
                .iter()
                .any(|inst| matches!(inst.op, Op::Select(_, _, f) if f == old)),
            "the guarded write selects the incoming v1 on the false edge"
        );
        assert_eq!(
            block_of(&lowerer.m, selected),
            Some(0),
            "the select stays in the entry"
        );
    }

    #[test]
    fn a_guarded_store_splits_into_an_if_block() {
        let program = [
            vop2(Opcode::VLshlrevB32, 2, 130, 0),
            vop2(Opcode::VAddNcU32, 3, 192, 2),
            mov_v(4, 129),
            mov_v(1, 128),
            vopc_compare(Opcode::VCmpEqU32, 128, 0),
            saveexec(5),
            crate::lower::test_support::global(Opcode::GlobalStoreDword, 3, 1),
            restore(5),
            end(),
        ];
        let (_, lowerer) = lowered(&program, &iface());
        let m = &lowerer.m;
        let Some(Term::CondBr(_, store_block, join)) = m.blocks[0].term else {
            panic!("the guarded store splits the entry");
        };
        assert_ne!(store_block, join);
        assert_ne!(store_block, 0, "the store is not in the pre-split block");
        assert!(
            m.blocks[store_block]
                .body
                .iter()
                .any(|&index| matches!(m.insts[index as usize].op, Op::Call(..))),
            "the then block holds the raw-buffer store"
        );
        assert!(
            matches!(m.blocks[store_block].term, Some(Term::Br(target)) if target == join),
            "the store block joins the continuation"
        );
    }

    #[test]
    fn a_guarded_load_joins_with_its_old_value() {
        let program = [
            vop2(Opcode::VLshlrevB32, 2, 130, 0),
            vop2(Opcode::VAddNcU32, 3, 192, 2),
            mov_v(4, 128),
            mov_v(1, 133),
            vopc_compare(Opcode::VCmpEqU32, 128, 0),
            saveexec(5),
            crate::lower::test_support::global(Opcode::GlobalLoadDword, 3, 1),
            restore(5),
            end(),
        ];
        let (function, lowerer) = lowered(&program, &iface());
        let m = &lowerer.m;
        let load = find_inst(&function, "global_load_dword");
        let old = load
            .preserved
            .iter()
            .find_map(|&(reg, value)| (reg == Reg::V(1)).then_some(value))
            .expect("the load preserves v1");
        let old = lowerer.values[&old].v;
        let written = load.write(Reg::V(1)).expect("the load writes v1");

        let join = match m.blocks[0].term {
            Some(Term::CondBr(_, _, join)) => join,
            _ => panic!("the guarded load splits the entry"),
        };
        let phi = m.blocks[join]
            .phis
            .iter()
            .copied()
            .find(|&phi| {
                matches!(
                    &m.insts[phi as usize].op,
                    Op::Phi(incoming) if incoming.iter().any(|&(value, _)| value == old)
                )
            })
            .expect("the join's phi merges the old v1");
        assert_eq!(
            lowerer.values[&written].v,
            crate::dxil::bitcode::V::Inst(phi),
            "the load's value is the join phi"
        );
    }

    #[test]
    fn execz_branches_on_the_negated_bit() {
        let items = vec![
            Item::Inst(vopc_compare(Opcode::VCmpEqU32, 128, 0)),
            Item::Inst(saveexec(5)),
            Item::Branch(Opcode::SCbranchExecz, "END"),
            Item::Inst(mov_v(1, 133)),
            Item::Inst(mov_v(2, 130)),
            Item::Label("END"),
            Item::Inst(end()),
        ];
        let program = assemble(&items);
        let (_, lowerer) = lowered(&program, &iface());
        let m = &lowerer.m;
        let compare = m.blocks[0]
            .body
            .iter()
            .copied()
            .find(|&index| matches!(m.insts[index as usize].op, Op::Cmp(..)))
            .expect("the entry computes the compare");
        let Some(Term::CondBr(condition, _, _)) = m.blocks[0].term else {
            panic!("the execz block branches");
        };
        let V::Inst(condition) = condition else {
            panic!("the branch condition is an instruction");
        };
        let one = match m.insts[condition as usize].op {
            Op::Bin(Bin::Xor, bit, one) => {
                assert_eq!(bit, V::Inst(compare), "the execz branches on its EXEC bit");
                one
            }
            _ => panic!("the execz branch is negated"),
        };
        assert_eq!(m.int_value(one), Some(-1), "the negation xors with true");
    }

    #[test]
    fn a_modified_valu_in_stage_two_is_unsupported() {
        // A stage two VALU goes through the hand path's `lower_checked`, so an ABS/CLAMP/NEG/
        // OMOD/OP_SEL modifier is refused instead of being silently dropped. Without the shared
        // check the guarded VALU would emit an unmodified operation.
        for name in ["ABS", "CLAMP", "NEG", "OMOD", "OP_SEL"] {
            let mut fma = vop3(Opcode::VFmaF32, 1, 256, 257, 258);
            assert!(fma.fields.set(name, 1), "v_fma_f32 declares {name}");
            let program = [
                mov_v(1, 240),
                mov_v(2, 242),
                vopc_compare(Opcode::VCmpEqU32, 128, 0),
                saveexec(5),
                fma,
                restore(5),
                end(),
            ];
            let function = function(&program, &iface());
            let proof = prove(&function, &iface()).expect("the modified fma still proves");
            let mut lowerer = Lowerer::new(&iface());
            let error = build(&mut lowerer, &function, &proof)
                .expect_err("a modified VALU must be refused, not approximated");
            assert_eq!(
                error,
                ShaderError::Unsupported {
                    pc: 4,
                    mnemonic: "v_fma_f32",
                },
                "the `{name}` modifier"
            );
        }
    }

    #[test]
    fn signed_lt_uses_slt_and_unsigned_lt_uses_ult() {
        for (opcode, expected) in [
            (Opcode::VCmpLtI32, crate::dxil::bitcode::pred::SLT),
            (Opcode::VCmpLtU32, crate::dxil::bitcode::pred::ULT),
        ] {
            let program = [mov_v(1, 133), vopc_compare(opcode, 128, 1), end()];
            let (_, lowerer) = lowered(&program, &iface());
            let pred = lowerer
                .m
                .insts
                .iter()
                .find_map(|inst| match inst.op {
                    Op::Cmp(pred, _, _) => Some(pred),
                    _ => None,
                })
                .expect("the compare lowers");
            assert_eq!(
                pred,
                expected,
                "{} uses the matching integer predicate",
                opcode.mnemonic()
            );
        }
    }

    #[test]
    fn a_guarded_non_rmw_valu_selects_the_preserved_value() {
        let program = [
            mov_v(2, 128),
            mov_v(3, 133),
            mov_v(4, 129),
            vopc_compare(Opcode::VCmpEqU32, 128, 0),
            saveexec(5),
            vop2(Opcode::VAddNcU32, 2, 256 + 3, 4),
            restore(5),
            end(),
        ];
        let (function, lowerer) = lowered(&program, &iface());
        let add = find_inst(&function, "v_add_nc_u32");
        assert!(
            add.reads.iter().all(|&(reg, _)| reg != Reg::V(2)),
            "the add does not read v2, so only its preserved value can keep it"
        );
        let preserved = add
            .preserved
            .iter()
            .find_map(|&(reg, value)| (reg == Reg::V(2)).then_some(value))
            .expect("the guarded add preserves v2");
        let old = lowerer.values[&preserved].v;
        assert!(
            lowerer
                .m
                .insts
                .iter()
                .any(|inst| matches!(inst.op, Op::Select(_, _, false_edge) if false_edge == old)),
            "the guarded write selects the preserved v2 on the false edge"
        );
    }

    #[test]
    fn a_first_exec_write_without_an_entry_input_still_selects() {
        let program = [
            mov_s(126, 193),
            mov_v(2, 128),
            mov_v(3, 133),
            mov_v(4, 129),
            vopc_compare(Opcode::VCmpxEqU32, 128, 0),
            vop2(Opcode::VAddNcU32, 2, 256 + 2, 3),
            mov_s(126, 193),
            crate::lower::test_support::global(Opcode::GlobalStoreDword, 3, 2),
            end(),
        ];
        let (function, lowerer) = lowered(&program, &iface());
        assert!(
            function.inputs.iter().all(|&(reg, _)| reg != Reg::S(126)),
            "EXEC is written before it is ever read, so it is not an entry input"
        );
        let add = find_inst(&function, "v_add_nc_u32");
        let incoming = add.read(Reg::V(2)).expect("the add reads v2");
        let old = lowerer.values[&incoming].v;
        assert!(
            lowerer
                .m
                .insts
                .iter()
                .any(|inst| matches!(inst.op, Op::Select(_, _, false_edge) if false_edge == old)),
            "a compare is not the entry EXEC: the add must select its old value"
        );
    }

    #[test]
    fn an_entry_exec_guard_still_lowers_without_a_select() {
        let program = [mov_v(1, 133), end()];
        let (function, lowerer) = lowered(&program, &iface());
        assert!(
            function.inputs.iter().any(|&(reg, _)| reg == Reg::S(126)),
            "the entry EXEC is read before it is written"
        );
        assert!(
            !lowerer
                .m
                .insts
                .iter()
                .any(|inst| matches!(inst.op, Op::Select(..))),
            "a guard that is the entry EXEC itself needs no select"
        );
    }

    #[test]
    fn a_guarded_store_in_an_end_block_returns_from_the_join() {
        let program = [
            vop2(Opcode::VLshlrevB32, 2, 130, 0),
            vop2(Opcode::VAddNcU32, 3, 192, 2),
            mov_v(4, 129),
            mov_v(1, 128),
            vopc_compare(Opcode::VCmpEqU32, 128, 0),
            saveexec(5),
            crate::lower::test_support::global(Opcode::GlobalStoreDword, 3, 1),
            end(),
        ];
        let function = function(&program, &iface());
        let proof = prove(&function, &iface()).expect("the fixture proves");
        let mut lowerer = Lowerer::new(&iface());
        build(&mut lowerer, &function, &proof).expect("the fixture lowers");
        let Some(Term::CondBr(_, store_block, join)) = lowerer.m.blocks[0].term else {
            panic!("the guarded store splits the entry");
        };
        assert_ne!(store_block, join);
        assert_eq!(
            lowerer.block, join,
            "the end block's return belongs to the join, not the pre-split block"
        );
        assert!(
            lowerer.m.blocks[join].term.is_none(),
            "the join is left for the shared return"
        );
        let built = lowerer.finish().expect("the module finishes");
        assert!(
            matches!(built.module.blocks[join].term, Some(Term::Ret)),
            "the join receives the return"
        );
    }

    #[test]
    fn masks_are_never_zext_to_i32() {
        let program = [
            mov_v(1, 133),
            mov_v(2, 129),
            vopc_compare(Opcode::VCmpEqU32, 128, 0),
            saveexec(5),
            vop2(Opcode::VAddNcU32, 1, 256 + 1, 2),
            restore(5),
            end(),
        ];
        let function = function(&program, &iface());
        let proof = prove(&function, &iface()).expect("the fixture proves");
        let mut lowerer = Lowerer::new(&iface());
        build(&mut lowerer, &function, &proof).expect("the fixture lowers");
        assert!(
            !lowerer
                .m
                .insts
                .iter()
                .any(|inst| matches!(inst.op, Op::Cast(Cast::ZExt, _) | Op::Cast(Cast::SExt, _))),
            "mask bits stay i1 and are never extended to i32"
        );
        let masks: Vec<ir::Value> = function
            .inputs
            .iter()
            .map(|&(_, value)| value)
            .chain(
                function
                    .blocks
                    .iter()
                    .flat_map(|block| block.phis.iter().map(|phi| phi.value)),
            )
            .chain(function.blocks.iter().flat_map(|block| {
                block
                    .insts
                    .iter()
                    .flat_map(|inst| inst.writes.iter().map(|&(_, value)| value))
            }))
            .filter(|&value| bit(&proof.mask_map, value).is_some())
            .collect();
        assert!(!masks.is_empty(), "the fixture defines mask values");
        for value in masks {
            assert!(
                !lowerer.values.contains_key(&value),
                "mask value {value:?} is not materialized as an integer"
            );
        }
    }
}
